use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Result;
use indicatif::ProgressBar;
use rayon::prelude::*;
use wing_photovault_core::config::{Config, StorageConfig};
use wing_photovault_core::copy::safe_join_rel_path;
use wing_photovault_core::hashing::{hash_file, partial_hash_file, FileHashResult};
use wing_photovault_core::ingest::{
    build_ingest_rel_path_with_camera_dir, extract_camera_subdir, IngestDateLayout,
};
use wing_photovault_core::metadata::MetadataSession;
use wing_photovault_core::model::{
    is_sidecar_extension, AccessMode, BackupMode, ExtractedMetadata, MediaType, StorageTier,
};
use wing_photovault_core::scanner::{discover_storage_files, DiscoveredFile};
use wing_photovault_db::Database;

use super::execute::{IngestItemResult, IngestReport};

pub(super) struct CopyJob {
    pub(super) file: DiscoveredFile,
    pub(super) src_str: String,
    pub(super) is_sidecar: bool,
    pub(super) dst_rel_path: String,
    pub(super) dst_abs: PathBuf,
    pub(super) pre_hash: Option<FileHashResult>,
    pub(super) pre_partial_hash: Option<String>,
    pub(super) meta: Option<ExtractedMetadata>,
}

pub(super) struct IngestPlanState {
    pub(super) seen_hashes_this_run: HashSet<String>,
    pub(super) seen_partials_this_run: HashSet<String>,
    pub(super) planned_dsts: HashSet<PathBuf>,
    pub(super) db_sizes: HashSet<u64>,
    pub(super) card_size_counts: HashMap<u64, usize>,
}

pub(super) struct IngestPlanContext<'a> {
    pub(super) cfg: &'a Config,
    pub(super) dst_storage: &'a StorageConfig,
    pub(super) layout: IngestDateLayout,
    pub(super) subdir_clean: Option<&'a str>,
    pub(super) preserve_camera_dir: bool,
    pub(super) source_root_name: Option<&'a str>,
    pub(super) dry_run: bool,
    pub(super) meta_session: &'a MetadataSession,
}

struct PreScanItem {
    file: DiscoveredFile,
    is_sidecar: bool,
    db_size_hit: bool,
    card_size_hit: bool,
    partial_hash: Option<Result<String, String>>,
    meta: Option<ExtractedMetadata>,
}

struct Stage2Candidate {
    item: PreScanItem,
    src_str: String,
    pre_partial_hash: Option<String>,
    need_full_pre_hash: bool,
}

pub(super) fn discover_ingest_files(
    cfg: &Config,
    source: &Path,
    include_sidecars: bool,
) -> (Vec<DiscoveredFile>, u64) {
    // Build read-only ephemeral walker config (NEVER registered in `storages` table!)
    let card_walker_cfg = StorageConfig {
        id: "__ephemeral_ingest_card__".to_string(),
        root: source.to_path_buf(),
        media: MediaType::Removable,
        tier: StorageTier::Inbox,
        access_mode: AccessMode::ReadOnly,
        backup_mode: BackupMode::None,
        failure_domain: None,
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: None,
        io_workers: None,
        io_group: None,
        exclude_paths: Vec::new(),
        remote_scan: None,
    };
    let allowed_exts = cfg.normalized_extensions();
    let discovery = discover_storage_files(&card_walker_cfg, &allowed_exts, false);
    let discovery_errors = discovery.errors.len() as u64;
    let card_files: Vec<DiscoveredFile> = discovery
        .files
        .into_iter()
        .filter(|f| include_sidecars || !is_sidecar_extension(&f.ext))
        .collect();
    (card_files, discovery_errors)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn plan_ingest_chunk(
    chunk: Vec<DiscoveredFile>,
    pool: &rayon::ThreadPool,
    db: &Database,
    ctx: &IngestPlanContext<'_>,
    state: &mut IngestPlanState,
    pb: &ProgressBar,
    skipped_count_atomic: &AtomicU64,
    report: &mut IngestReport,
) -> Result<Vec<CopyJob>> {
    // Stage 1 (parallel): compute 128 KiB partial hash only for size-collision candidates,
    // and extract lightweight EXIF headers for destination date-folder layout.
    let db_sizes = &state.db_sizes;
    let card_size_counts = &state.card_size_counts;
    let pre_scanned: Vec<PreScanItem> = pool.install(|| {
        chunk
            .into_par_iter()
            .map(|f| {
                let is_sidecar = is_sidecar_extension(&f.ext);
                let db_size_hit = db_sizes.contains(&f.byte_size);
                let card_size_hit =
                    card_size_counts.get(&f.byte_size).copied().unwrap_or(0) > 1;
                let partial_hash = if db_size_hit || card_size_hit {
                    Some(partial_hash_file(&f.abs_path).map_err(|e| e.to_string()))
                } else {
                    None
                };
                let meta = if is_sidecar {
                    None
                } else {
                    ctx.meta_session.extract(&f.abs_path, &f.ext)
                };
                PreScanItem {
                    file: f,
                    is_sidecar,
                    db_size_hit,
                    card_size_hit,
                    partial_hash,
                    meta,
                }
            })
            .collect()
    });

    // Stage 2a (main thread): fast DB partial-hash lookup.
    // In --dry-run preview mode, a (byte_size + 128 KiB partial_hash) match is sufficient to
    // classify already-ingested files in milliseconds without reading entire cards.
    // Actual ingest (--dry-run=false) still verifies full content hashes (in parallel in Stage 2b).
    let mut candidates: Vec<Stage2Candidate> = Vec::with_capacity(pre_scanned.len());
    let mut any_full_hash_needed = false;
    for item in pre_scanned {
        let src_str = item.file.abs_path.to_string_lossy().into_owned();
        let mut pre_partial_hash: Option<String> = None;
        let (partial_hit, partial_err) = match &item.partial_hash {
            Some(Ok(ph)) => {
                let db_partial_hit = if item.db_size_hit {
                    db.has_present_content_size_and_partial(item.file.byte_size, ph)?
                } else {
                    false
                };
                let card_partial_hit =
                    item.card_size_hit && !state.seen_partials_this_run.insert(ph.clone());
                pre_partial_hash = Some(ph.clone());
                (db_partial_hit || card_partial_hit, None)
            }
            Some(Err(err)) => (false, Some(err.clone())),
            None => (false, None),
        };

        if ctx.dry_run {
            if let Some(err) = partial_err {
                pb.inc(1);
                report.errors += 1;
                report.items.push(IngestItemResult {
                    src_path: src_str,
                    dst_rel_path: None,
                    byte_size: item.file.byte_size,
                    status: "error".into(),
                    detail: Some(err),
                });
                continue;
            }
            if partial_hit {
                pb.inc(1);
                skipped_count_atomic.fetch_add(1, Ordering::Relaxed);
                report.skipped_in_catalog += 1;
                report.items.push(IngestItemResult {
                    src_path: src_str,
                    dst_rel_path: None,
                    byte_size: item.file.byte_size,
                    status: "skipped_in_catalog".into(),
                    detail: Some(
                        "size + partial hash already present in catalog (preview fast-skip)"
                            .into(),
                    ),
                });
                continue;
            }
        }

        let need_full_pre_hash = !ctx.dry_run && (partial_hit || partial_err.is_some());
        if need_full_pre_hash {
            any_full_hash_needed = true;
        }
        candidates.push(Stage2Candidate {
            item,
            src_str,
            pre_partial_hash,
            need_full_pre_hash,
        });
    }

    // Stage 2b (parallel): verify full content hashes for duplicate candidates across `workers`
    // threads instead of stalling on a single thread.
    let hashed_candidates: Vec<(Stage2Candidate, Option<Result<FileHashResult, String>>)> =
        if any_full_hash_needed {
            pool.install(|| {
                candidates
                    .into_par_iter()
                    .map(|cand| {
                        let hash_res = if cand.need_full_pre_hash {
                            Some(
                                hash_file(
                                    &cand.item.file.abs_path,
                                    ctx.cfg.hash.algorithm,
                                    ctx.cfg.hash.partial_hash_enabled,
                                )
                                .map_err(|e| e.to_string()),
                            )
                        } else {
                            None
                        };
                        (cand, hash_res)
                    })
                    .collect()
            })
        } else {
            candidates.into_iter().map(|cand| (cand, None)).collect()
        };

    // Stage 2c (main thread): deterministic DB duplicate filter + destination path conflict guard
    // before parallel copy dispatch so no two workers race on the same destination path.
    let mut copy_jobs: Vec<CopyJob> = Vec::with_capacity(hashed_candidates.len());
    for (cand, hash_res) in hashed_candidates {
        let item = cand.item;
        let f = item.file;
        let src_str = cand.src_str;
        let pre_partial_hash = cand.pre_partial_hash;

        let pre_hash = match hash_res {
            Some(Ok(h)) => {
                let already_in_db = db.has_present_content_hash(h.algorithm, &h.hash_hex)?;
                if already_in_db || !state.seen_hashes_this_run.insert(h.hash_hex.clone()) {
                    pb.inc(1);
                    skipped_count_atomic.fetch_add(1, Ordering::Relaxed);
                    report.skipped_in_catalog += 1;
                    report.items.push(IngestItemResult {
                        src_path: src_str,
                        dst_rel_path: None,
                        byte_size: f.byte_size,
                        status: "skipped_in_catalog".into(),
                        detail: Some("content hash already present in catalog".into()),
                    });
                    continue;
                }
                Some(h)
            }
            Some(Err(err)) => {
                pb.inc(1);
                report.errors += 1;
                report.items.push(IngestItemResult {
                    src_path: src_str,
                    dst_rel_path: None,
                    byte_size: f.byte_size,
                    status: "error".into(),
                    detail: Some(err),
                });
                continue;
            }
            None => None,
        };

        let captured_at = item.meta.as_ref().and_then(|m| m.captured_at.as_deref());
        let camera_subdir = if ctx.preserve_camera_dir {
            extract_camera_subdir(&f.rel_path, ctx.source_root_name)
        } else {
            None
        };
        let dst_rel_path = build_ingest_rel_path_with_camera_dir(
            ctx.layout,
            captured_at,
            f.mtime_ns,
            ctx.subdir_clean,
            camera_subdir.as_deref(),
            &f.file_name,
        );
        let dst_abs = match safe_join_rel_path(&ctx.dst_storage.root, &dst_rel_path, false) {
            Ok(p) => p,
            Err(err) => {
                pb.inc(1);
                report.errors += 1;
                report.items.push(IngestItemResult {
                    src_path: src_str,
                    dst_rel_path: Some(dst_rel_path),
                    byte_size: f.byte_size,
                    status: "error".into(),
                    detail: Some(err),
                });
                continue;
            }
        };

        if !state.planned_dsts.insert(dst_abs.clone()) {
            pb.inc(1);
            report.conflicts += 1;
            report.items.push(IngestItemResult {
                src_path: src_str,
                dst_rel_path: Some(dst_rel_path),
                byte_size: f.byte_size,
                status: "conflict".into(),
                detail: Some(
                    "multiple source files map to the same destination path (refusing overwrite)"
                        .into(),
                ),
            });
            continue;
        }

        copy_jobs.push(CopyJob {
            file: f,
            src_str,
            is_sidecar: item.is_sidecar,
            dst_rel_path,
            dst_abs,
            pre_hash,
            pre_partial_hash,
            meta: item.meta,
        });
    }

    Ok(copy_jobs)
}
