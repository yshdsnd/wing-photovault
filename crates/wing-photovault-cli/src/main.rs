#![forbid(unsafe_code)]

mod trash;
mod ux;

use trash::{
    cmd_quarantine_to_trash, cmd_trash, compute_trash_expires_at, move_file_to_hidden_box,
    parse_id_spec,
};

use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, IsTerminal, Write};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use rayon::prelude::*;
use serde::Serialize;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;
use wing_photovault_core::config::{Config, ExifBackend, StatsConfig, StorageConfig};
use wing_photovault_core::copy::{
    find_wingpv_copy_tmp_files, safe_join_rel_path, verified_copy_file, CopyStatus,
    VerifiedCopyResult,
};
use wing_photovault_core::coverage_svg::{
    render_coverage_svg, CoverageSvgInput, CoverageSvgMetric, CoverageSvgSegment,
    CoverageSvgStorage,
};
use wing_photovault_core::diagnose::{
    diagnose_file_on_disk, first_diff_offset, FileDiagnosticReport, FileHealthVerdict,
};
use wing_photovault_core::hashing::{hash_file, partial_hash_file};
use wing_photovault_core::ingest::{
    build_ingest_rel_path_with_camera_dir, extract_camera_subdir, sanitize_subdir_suffix,
    IngestDateLayout,
};
use wing_photovault_core::manifest_emit::{
    emit_manifest_jsonl, validate_emit_root, EmitManifestOptions,
};
use wing_photovault_core::metadata::{
    apply_lens_aliases, extract_native, resolve_focal_length_35mm, MetadataSession,
};
use wing_photovault_core::model::{
    current_host_os, is_sidecar_extension, AccessMode, BackupMode, FileRole, HashAlgorithm,
    MediaType, Presence, ScanManifestRecord, StorageStatus, StorageTier,
};
use wing_photovault_core::platform::{
    available_disk_bytes, default_app_paths, resolve_default_config_path, META_BACKUP_DIR_NAME,
    QUARANTINE_DIR_NAME, TRASH_DIR_NAME,
};
use wing_photovault_core::scanner::{discover_storage_files, walk_storage_files, DiscoveredFile};
use wing_photovault_core::timeline_svg::{
    render_timeline_svg, AnnualBar, TimelineBar, TimelineSvgInput,
};
use wing_photovault_core::volume::{verify_volume_identity, VolumeCheck};
use wing_photovault_db::{
    matches_rel_path_filter, Database, DerivativeConfidence, DerivativeLinkOptions,
    DuplicateFilter, FindCursor, FindFilter, FocalDistributionReport, JournalEntryInput,
    JournalFilter, PruneMissingFilter, QuarantineRecordInput, ScanRunSummary, StatsFilter,
    StorageCoverageReport, TrashRecordInput, UpsertFileInput,
};

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum OutputFormat {
    Text,
    Json,
    Jsonl,
}

#[derive(Debug, Parser)]
#[command(
    name = "wingpv",
    version = env!("WINGPV_BUILD_VERSION"),
    infer_subcommands = true,
    about = "WING PhotoVault CLI — fast, safe photo asset indexing and management"
)]
struct Cli {
    /// Path to TOML configuration file (default: WINGPV_CONFIG -> ./wing-photovault.toml -> OS standard app dir)
    #[arg(short = 'c', long, global = true)]
    config: Option<PathBuf>,

    /// Output format
    #[arg(long, global = true, value_enum, default_value_t = OutputFormat::Text)]
    format: OutputFormat,

    /// Display language override (auto, en, ja / jp)
    #[arg(long, global = true)]
    lang: Option<String>,

    /// Show help including all expert & scripting subcommands
    #[arg(long = "help-expert", global = true)]
    help_expert: bool,

    /// Enable verbose logging on stderr
    #[arg(long, global = true)]
    verbose: bool,

    /// Suppress informational logs on stderr
    #[arg(short = 'q', long, global = true)]
    quiet: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliDerivativeConfidence {
    High,
    Medium,
    Low,
}

impl From<CliDerivativeConfidence> for DerivativeConfidence {
    fn from(v: CliDerivativeConfidence) -> Self {
        match v {
            CliDerivativeConfidence::High => DerivativeConfidence::High,
            CliDerivativeConfidence::Medium => DerivativeConfidence::Medium,
            CliDerivativeConfidence::Low => DerivativeConfidence::Low,
        }
    }
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// [基本] 対話式の設定ウィザード（初回設定の作成・既存 toml のコメント保持差分編集）
    Setup,

    /// [基本] 全体の状態・バックアップ達成率・注意項目を 1 画面で確認（読み取り専用）
    Check {
        /// 各ストレージのルートパスや未バックアップ内訳をすべて表示
        #[arg(long)]
        details: bool,

        /// 事前集計キャッシュを使わず DB から再計算する
        #[arg(long)]
        no_cache: bool,
    },

    /// [基本] SD/CFexpress カードから安全に写真を取り込む（1パス検証コピー・自動日付整理）
    Import(Box<ImportArgs>),

    /// [基本] 設定済みの Managed Backup 先へ未バックアップ分をまとめて同期（`-n` でプレビュー、`--restore` で復元）
    Backup(Box<BackupArgs>),

    /// Non-destructively scan storages and update the index database
    Scan {
        /// Optional target storage ID (e.g. `hdd_archive_f`)
        #[arg(value_name = "TARGET")]
        target: Option<String>,

        /// Re-hash and re-extract metadata even for unchanged files
        #[arg(long)]
        full: bool,

        /// Stream scanned records as JSONL to stdout (for NAS remote scan workflow)
        #[arg(long)]
        export_jsonl: bool,

        /// Pause for cooldown after processing every N files (0 = disabled; great for NAS HDD thermals)
        #[arg(long, default_value_t = 0)]
        cooldown_every: usize,

        /// Cooldown sleep duration in seconds when --cooldown-every triggers
        #[arg(long, default_value_t = 0)]
        cooldown_secs: u64,

        /// Process at most N new/changed files in this run (skips missing-file marking when truncated)
        #[arg(long)]
        max_files: Option<usize>,
    },

    /// Inspect, preview, link, or unlink retouched/exported derivative JPEGs against their original logical Assets
    Derivatives(Box<DerivativesArgs>),

    /// Show asset, content, format, camera, lens, focal-length, and backup statistics
    Stats(Box<StatsArgs>),

    /// Detect exact duplicate files (read-only by default; use `--quarantine` to safely move redundant copies)
    Duplicates {
        /// Optional target in `<storage>` or `<storage>:<rel_path_prefix>` format (e.g. `hdd_archive_f:2017/`)
        #[arg(value_name = "TARGET")]
        target: Option<String>,

        /// Case-insensitive substring filter against relative path (works across all storages, e.g. `2017_05`)
        #[arg(long = "path", alias = "path-contains")]
        path: Option<String>,

        /// List duplicate groups (default read-only behavior)
        #[arg(short = 'l', long)]
        list: bool,

        /// Safely move redundant managed duplicate copies to quarantine (copy -> hash verify -> journal -> remove source; never touches backups or last copy)
        #[arg(long)]
        quarantine: bool,

        /// Override quarantine destination directory for `--quarantine` (defaults to configured writable `tier = "quarantine"` storage or `<storage_root>/.wing-photovault-quarantine/`)
        #[arg(long)]
        quarantine_dir: Option<PathBuf>,

        /// Also include within-storage duplicates inside read-only/backup storages (marked protected; list mode only)
        #[arg(long)]
        include_backups: bool,

        /// Also include sidecar files (.xmp, .thm; list mode only)
        #[arg(long)]
        include_sidecars: bool,

        /// Minimum single-file size in bytes (e.g. 1048576 for 1 MB)
        #[arg(long, default_value_t = 0)]
        min_bytes: u64,

        /// Maximum number of duplicate groups to show or process (0 = unlimited)
        #[arg(long, default_value_t = 50)]
        limit: usize,

        /// With `--quarantine`, preview plan without creating directories, moving files, or modifying DB/journal
        #[arg(short = 'n', long)]
        dry_run: bool,
    },

    /// Search indexed files (and optionally perform verified safe copy to a working directory)
    Find(Box<FindArgs>),

    /// Verify on-disk file hashes against DB records to detect silent bit-rot or missing files (read-only on disk)
    Verify {
        /// Optional target storage ID (e.g. `hdd_archive_f`)
        #[arg(value_name = "TARGET")]
        target: Option<String>,

        /// Only verify files never verified or last verified more than N days ago
        #[arg(long)]
        older_than_days: Option<u64>,

        /// Maximum number of files to verify per storage (0 = unlimited)
        #[arg(long, default_value_t = 0)]
        limit: usize,

        /// Pause for `--cooldown-secs` after every N verified files (HDD thermal protection)
        #[arg(long, default_value_t = 0)]
        cooldown_every: usize,

        /// Cooldown pause duration in seconds when `--cooldown-every` is enabled
        #[arg(long, default_value_t = 0)]
        cooldown_secs: u64,

        /// Compute and check hashes without updating DB timestamps, presence, or operation journal
        #[arg(short = 'n', long)]
        dry_run: bool,
    },

    /// Inspect the operation journal, reconcile incomplete/failed entries, or clean stale `.wingpv-copy-*.tmp` files
    Journal {
        /// Optional target writable storage ID for `--cleanup-tmp` (e.g. `hdd_archive_f`)
        #[arg(value_name = "TARGET")]
        target: Option<String>,

        /// List journal entries and diagnose failed rows (default read-only behavior)
        #[arg(short = 'l', long)]
        list: bool,

        /// Filter by operation type (import, backup, move, quarantine, trash_put, verify, etc.)
        #[arg(long = "op", alias = "op-type")]
        op_type: Option<String>,

        /// Filter by state (planned, copied, verified, committed, failed, resolved, ignored, rolled_back)
        #[arg(long)]
        state: Option<String>,

        /// Show only incomplete entries (not committed, failed, resolved, ignored, or rolled_back)
        #[arg(long)]
        incomplete: bool,

        /// Reconcile incomplete operation journal entries safely
        #[arg(long)]
        recover: bool,

        /// Auto-resolve `failed` journal entries already satisfied in the catalog (transitions to `resolved`, preserving audit history)
        #[arg(long)]
        resolve_failed: bool,

        /// Manually acknowledge specific `failed` journal entries as `resolved` (single ID, range `10-20`, comma list, or `group:<op_group_id>`)
        #[arg(long = "ack")]
        ack_ids: Vec<String>,

        /// Intentionally mark specific `failed` journal entries as `ignored` (single ID, range `10-20`, comma list, or `group:<op_group_id>`)
        #[arg(long = "ignore")]
        ignore_ids: Vec<String>,

        /// Optional reason/note recorded in the journal when using `--ack` or `--ignore`
        #[arg(long)]
        reason: Option<String>,

        /// Scan online writable managed storages and remove stale `.wingpv-copy-<pid>-<seq>.tmp` files (never touches read_only/external backups)
        #[arg(long)]
        cleanup_tmp: bool,

        /// Minimum age in minutes before a `.wingpv-copy-*.tmp` file is eligible for cleanup (active-process guard)
        #[arg(long, default_value_t = 30)]
        min_age_mins: u64,

        /// Maximum number of entries to display or reconcile (default: 50 for list, unlimited for recover; 0 = unlimited)
        #[arg(long)]
        limit: Option<usize>,

        /// Preview recovery/ack/ignore/cleanup plan without modifying the database or removing temporary files
        #[arg(short = 'n', long)]
        dry_run: bool,
    },

    /// Inspect quarantined files, restore them preserving Asset ID, or move confirmed unwanted items to trash
    Quarantine {
        /// List currently active quarantined files (default read-only behavior)
        #[arg(short = 'l', long)]
        list: bool,

        /// Restore quarantine record ID(s) back to their original path (e.g. `12`, `1-5,10`)
        #[arg(long, value_name = "SPEC", conflicts_with_all = ["restore_all", "trash", "trash_all"])]
        restore: Option<String>,

        /// Restore all active quarantined records
        #[arg(long, conflicts_with_all = ["restore", "trash", "trash_all"])]
        restore_all: bool,

        /// Move confirmed unwanted quarantine record ID(s) to trash (e.g. `12`, `1-5,10`)
        #[arg(long, value_name = "SPEC", conflicts_with_all = ["restore", "restore_all", "trash_all"])]
        trash: Option<String>,

        /// Move all active quarantined records to trash
        #[arg(long, conflicts_with_all = ["restore", "restore_all", "trash"])]
        trash_all: bool,

        /// Allow moving the last remaining copy of a file into trash (with warning)
        #[arg(long)]
        allow_last_copy: bool,

        /// Skip interactive y/N confirmation prompt
        #[arg(long)]
        yes: bool,

        /// Maximum number of quarantined records to list (0 = unlimited)
        #[arg(long, default_value_t = 50)]
        limit: usize,

        /// Preview restore/trash plan without moving files or modifying DB/journal
        #[arg(short = 'n', long)]
        dry_run: bool,
    },

    /// Benchmark scanning/hashing/EXIF on a directory, or SQLite query/aggregation scale via `--db-scale <N>`
    Benchmark {
        /// Target directory to benchmark (read-only)
        #[arg(conflicts_with = "db_scale")]
        path: Option<PathBuf>,

        /// Maximum number of files to process (directory benchmark mode)
        #[arg(long, default_value_t = 500)]
        limit: usize,

        /// Also benchmark ExifTool CLI for comparison (directory benchmark mode)
        #[arg(long)]
        with_exiftool: bool,

        /// Benchmark DB query/aggregation performance on a temporary synthetic DB with N files (e.g. 100000)
        #[arg(long)]
        db_scale: Option<usize>,
    },

    /// Inspect or prune `presence = 'missing'` rows from the SQLite catalog (never touches disk)
    Missing {
        /// Optional target in `<storage>` or `<storage>:<rel_path_prefix>` format (e.g. `hdd_archive_f:2017/`)
        #[arg(value_name = "TARGET")]
        target: Option<String>,

        /// Case-insensitive substring filter against relative path (works across all storages, e.g. `._`)
        #[arg(long = "path", alias = "path-contains")]
        path_contains: Option<String>,

        /// List `presence = 'missing'` catalog rows without modifying the database (default behavior)
        #[arg(short = 'l', long)]
        list: bool,

        /// Remove confirmed-unwanted `presence = 'missing'` rows from the SQLite catalog (never touches disk)
        #[arg(long)]
        prune: bool,

        /// Maximum number of rows to display (list mode, default 50) or prune (prune mode, default unlimited; `0` = unlimited)
        #[arg(long)]
        limit: Option<usize>,

        /// With `--prune`, preview matching missing records without modifying the database
        #[arg(short = 'n', long)]
        dry_run: bool,
    },

    /// Detect and resolve same-path differing-content conflicts across managed storages
    Conflict(Box<ConflictArgs>),

    /// SQLite database maintenance (`init`, `status`, `backup`, `restore`, `normalize-lenses`)
    Db(Box<DbArgs>),

    /// Portable JSONL manifest operations (`export`, `emit`, `import`) for NAS / wingpv-agent workflows
    Manifest(Box<ManifestArgs>),

    /// Reversible same-volume trash for unwanted managed files (`--put`, `--list`, `--restore`, `--delete`, `--clean`)
    Trash(Box<TrashArgs>),

    /// Safely migrate folders across Hot / Warm / Archive tiers (preserving Asset IDs, sidecars, and backup/pin guards)
    Move(Box<MoveArgs>),
}

#[derive(Debug, Args)]
#[command(infer_subcommands = true)]
struct DbArgs {
    #[command(subcommand)]
    subcommand: DbSubcommand,
}

#[derive(Debug, Subcommand)]
enum DbSubcommand {
    /// Initialize SQLite database and register configured storages
    Init {
        /// Create a starter config file if it does not exist
        #[arg(long)]
        write_config: bool,
    },

    /// Show database schema, table counts, and storage status
    Status,

    /// Create a WAL-consistent SQLite database snapshot via `VACUUM INTO` (with optional separate-failure-domain mirror)
    Backup(Box<DbBackupArgs>),

    /// Safely restore the SQLite database (and optional config) from a verified snapshot
    Restore(Box<DbRestoreArgs>),

    /// Re-apply [exif.lens_aliases] to existing DB records from lens_model_raw (no rescan required)
    NormalizeLenses {
        /// Preview changes without modifying the database
        #[arg(short = 'n', long)]
        dry_run: bool,
    },
}

#[derive(Debug, Args)]
#[command(infer_subcommands = true)]
struct ManifestArgs {
    #[command(subcommand)]
    subcommand: ManifestSubcommand,
}

#[derive(Debug, Subcommand)]
enum ManifestSubcommand {
    /// Export a storage's indexed files (hashes + EXIF) as a portable JSONL manifest
    Export {
        /// Storage ID to export
        #[arg(long)]
        storage: String,

        /// Output JSONL file path (prints to stdout if omitted)
        #[arg(short, long)]
        output: Option<PathBuf>,
    },

    /// Stream a JSONL manifest directly from a directory without opening any SQLite DB (O(1) RAM, ideal for low-RAM NAS)
    Emit {
        /// Source directory to scan (read-only)
        source: PathBuf,

        /// Storage ID written into each JSONL manifest record (e.g. nas_backup_1)
        #[arg(long)]
        storage: String,

        /// Output JSONL file path (streams to stdout if omitted)
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Also extract pure-Rust native EXIF (JPEG/CR2/CR3/CRW-THM)
        #[arg(long)]
        native_exif: bool,

        /// Pause for `--cooldown-secs` every N files
        #[arg(long, default_value_t = 0)]
        cooldown_every: usize,

        /// Cooldown sleep duration in seconds
        #[arg(long, default_value_t = 0)]
        cooldown_secs: u64,

        /// Stop after emitting N files
        #[arg(long)]
        max_files: Option<usize>,

        /// Lightweight TSV state cache (`size\tmtime_ns\trel_path`) to skip unchanged files on incremental runs
        #[arg(long)]
        state_cache: Option<PathBuf>,

        /// Skip files whose `max(ctime, mtime)` is older than this cutoff (O(1) RAM; e.g. `24h`, `7d`, `2026-12-01`)
        #[arg(long)]
        changed_since: Option<String>,
    },

    /// Import a JSONL manifest generated by a remote/NAS local scan (or `-` for stdin) into this host's DB
    Import {
        /// Path to the JSONL manifest file (or `-` to read from stdin)
        input: PathBuf,

        /// Override storage_id in the manifest with a configured storage ID
        #[arg(long)]
        storage: Option<String>,
    },
}

#[derive(Debug, Args)]
struct DbBackupArgs {
    /// Output snapshot .db path (defaults to `<backup_dir>/wing-photovault-<YYYYMMDD-HHMMSS>.db`)
    output: Option<PathBuf>,

    /// Number of recent auto-named snapshots to retain in the destination directory (0 = keep all)
    #[arg(long, default_value_t = 5)]
    keep: usize,

    /// Also mirror the DB snapshot and wing-photovault.toml into `<root>/.wing-photovault-meta/` on a separate-failure-domain writable managed storage
    #[arg(long)]
    mirror: bool,

    /// Explicitly select the writable managed storage ID for mirroring (refuses read_only/external backups)
    #[arg(long)]
    mirror_storage: Option<String>,

    /// Preview snapshot output, mirror target, and rotation plan without writing or deleting files
    #[arg(short = 'n', long)]
    dry_run: bool,
}

#[derive(Debug, Args)]
struct DbRestoreArgs {
    /// Source SQLite snapshot .db file to restore from
    backup_db: PathBuf,

    /// Destination DB path (defaults to general.db_path from config)
    #[arg(long)]
    to: Option<PathBuf>,

    /// Optional wing-photovault.toml backup file to restore alongside the database
    #[arg(long)]
    config_from: Option<PathBuf>,

    /// Verify snapshot integrity and preview restore plan without modifying existing DB or config
    #[arg(short = 'n', long)]
    dry_run: bool,
}

#[derive(Debug, Args)]
pub(crate) struct TrashArgs {
    /// Target file in `storage:rel_path` format for `--put` (e.g. `ssd_hot_j:2026/2026_12_01/IMG_0099.CR3`)
    #[arg(value_name = "TARGET")]
    target: Option<String>,

    /// List files currently in trash (default read-only behavior)
    #[arg(short = 'l', long)]
    list: bool,

    /// Move specified managed file(s)/asset(s) into `<storage_root>/.wing-photovault-trash/` via O(1) rename
    #[arg(long, conflicts_with_all = ["restore", "restore_all", "delete", "clean"])]
    put: bool,

    /// Restore trashed record ID(s) back to their original path and Asset ID (e.g. `5`, `1-3,7`)
    #[arg(long, value_name = "SPEC", conflicts_with_all = ["put", "restore_all", "delete", "clean"])]
    restore: Option<String>,

    /// Restore all active trashed files back to their original paths
    #[arg(long, conflicts_with_all = ["put", "restore", "delete", "clean"])]
    restore_all: bool,

    /// Permanently delete specified trashed record ID(s) from disk and DB (e.g. `1-3,7`)
    #[arg(long, value_name = "SPEC", conflicts_with_all = ["put", "restore", "restore_all", "clean"])]
    delete: Option<String>,

    /// Empty trash permanently (combine with `--expired` to delete only expired items)
    #[arg(long, conflicts_with_all = ["put", "restore", "restore_all", "delete"])]
    clean: bool,

    /// Restrict `--list` or `--clean` to items past `[trash].retention_days`
    #[arg(long)]
    expired: bool,

    /// Target file ID(s) for `--put` (repeatable)
    #[arg(long = "file-id")]
    file_ids: Vec<i64>,

    /// Target Asset ID(s) for `--put` (selects present files on writable non-backup storages; repeatable)
    #[arg(long = "asset-id")]
    asset_ids: Vec<i64>,

    /// Allow moving the LAST remaining copy of a content into trash (with warning)
    #[arg(long)]
    allow_last_copy: bool,

    /// Maximum number of trashed records to list (0 = unlimited)
    #[arg(long, default_value_t = 50)]
    limit: usize,

    /// Skip interactive y/N confirmation prompt
    #[arg(long)]
    yes: bool,

    /// Preview trash action without moving/deleting files or modifying the database
    #[arg(short = 'n', long)]
    dry_run: bool,
}

#[derive(Debug, Args)]
struct MoveArgs {
    /// Source target: `<storage[:path]>` or tier name (`hot` / `warm` / `archive`; optional with `-l` or date + `--to`/`--demote`)
    #[arg(value_name = "SRC_TARGET")]
    src_target: Option<String>,

    /// Destination writable storage ID or tier name (`hot` / `warm` / `archive`; omit with `-l` or `--to`/`--demote`)
    #[arg(value_name = "DST_STORAGE")]
    dst_storage: Option<String>,

    /// Destination writable storage ID or tier name (`hot` / `warm` / `archive`; auto-selects highest-priority drive with free space)
    #[arg(long, value_name = "TIER_OR_STORAGE")]
    to: Option<String>,

    /// Demote by 1 or 2 tiers (`1`: hot->warm / warm->archive, `2`: hot->archive)
    #[arg(long, value_name = "STEPS", num_args = 0..=1, default_missing_value = "1")]
    demote: Option<u8>,

    /// List tier distribution and event/date folders sorted oldest-first (cross-tier when source is omitted)
    #[arg(short = 'l', long = "list", alias = "list-folders")]
    list_folders: bool,

    /// Restrict move/list to a specific 4-digit capture year (e.g. 2025)
    #[arg(long)]
    year: Option<String>,

    /// Restrict move/list to a specific capture date (`YYYY`, `YYYY-MM`, or `YYYY-MM-DD`)
    #[arg(long, value_name = "DATE")]
    date: Option<String>,

    /// Capture date lower bound (`YYYY`, `YYYY-MM`, `YYYY-MM-DD`, or ISO timestamp)
    #[arg(long, value_name = "DATE")]
    since: Option<String>,

    /// Capture date upper bound (`YYYY`, `YYYY-MM`, `YYYY-MM-DD`, or ISO timestamp)
    #[arg(long, value_name = "DATE")]
    until: Option<String>,

    /// Select folders whose newest capture date is older than N days
    #[arg(long)]
    older_than_days: Option<u64>,

    /// Auto-select oldest eligible folders until at least this amount of space is freed (e.g. `1TB`, `500GB`, `200GiB`)
    #[arg(long, value_name = "SIZE")]
    free: Option<String>,

    /// Auto-select oldest eligible folders until at least this many GB are freed from source
    #[arg(long)]
    free_gb: Option<f64>,

    /// Cascade oldest folders down tiers (`HOT -> WARM -> ARCHIVE`) to make room for `--free` / `--free-gb`
    #[arg(long)]
    cascade: bool,

    /// With `--cascade`, allow deleting backed-up oldest folders from `ARCHIVE` when `ARCHIVE` is full (requires backup copy)
    #[arg(long)]
    evict_backed_archive: bool,

    /// Allow moving files that do not yet have a backup copy (default: skip unbacked files)
    #[arg(long)]
    allow_unbacked: bool,

    /// Also move assets marked `hot_pinned` (default: protect pinned assets on Hot storages)
    #[arg(long)]
    include_pinned: bool,

    /// Override parallel I/O worker count for copy/verify
    #[arg(long)]
    workers: Option<usize>,

    /// Skip interactive confirmation prompt
    #[arg(long)]
    yes: bool,

    /// Preview folders, file counts, and space simulation without moving files or modifying DB
    #[arg(short = 'n', long)]
    dry_run: bool,
}

#[derive(Debug, Args)]
struct DerivativesArgs {
    /// Optional target in `<storage>` or `<storage>:<rel_path_prefix>` format (e.g. `hdd_archive_f:2017/`)
    #[arg(value_name = "TARGET")]
    target: Option<String>,

    /// Case-insensitive substring filter against relative path (works across all storages, e.g. `Export`)
    #[arg(long = "path", alias = "path-contains")]
    path_contains: Option<String>,

    /// List currently linked exported derivatives (default read-only behavior)
    #[arg(short = 'l', long)]
    list: bool,

    /// Preview unlinked derivative JPEG candidates without modifying the database
    #[arg(long)]
    candidates: bool,

    /// Link candidate derivative JPEGs to their original logical Assets (use `-n/--dry-run` to preview)
    #[arg(long)]
    link: bool,

    /// Unlink a linked derivative (`role=exported`) back into an independent original Asset (DB-only; requires `<storage>:<rel_path>` or `--file-id`)
    #[arg(long)]
    unlink: bool,

    /// Specific file ID to unlink (alternative to positional `<storage>:<rel_path>` with `--unlink`)
    #[arg(long)]
    file_id: Option<i64>,

    /// Only link/preview RAW-backed original Assets (skip JPEG-only -> JPEG-only derivatives)
    #[arg(long)]
    raw_only: bool,

    /// Minimum confidence level to include/apply (high = serial/WPV ID/ts+subsec+model+stem, medium = ts+model etc., low = all)
    #[arg(long, value_enum, default_value_t = CliDerivativeConfidence::Low)]
    min_confidence: CliDerivativeConfidence,

    /// Restrict candidates/linking to a single exact confidence level (e.g. `--candidates --confidence low`)
    #[arg(long, value_enum)]
    confidence: Option<CliDerivativeConfidence>,

    /// Case-insensitive substring filter against match evidence (e.g. "j2j:", "ts+model+stem+exposure", "no-serial")
    #[arg(long)]
    evidence: Option<String>,

    /// Filter by capture year (e.g. 2006; shorthand for `--since YYYY --until YYYY`)
    #[arg(long)]
    year: Option<u16>,

    /// Capture date lower bound (`YYYY`, `YYYY-MM`, `YYYY-MM-DD`, or ISO timestamp)
    #[arg(long)]
    since: Option<String>,

    /// Capture date upper bound (`YYYY`, `YYYY-MM`, `YYYY-MM-DD`, or ISO timestamp)
    #[arg(long)]
    until: Option<String>,

    /// Maximum number of rows/samples to display (0 = all)
    #[arg(long, default_value_t = 30)]
    limit: usize,

    /// Preview linking/unlinking without modifying the database
    #[arg(short = 'n', long)]
    dry_run: bool,
}

#[derive(Debug, Args)]
struct ImportArgs {
    /// 取り込み元のカードまたはフォルダ（例: L:\DCIM）
    source: PathBuf,

    /// 取り込み先ストレージ ID（省略時はオンラインの最も優先度が高い hot ストレージを自動選択）
    #[arg(long)]
    to: Option<String>,

    /// 日付フォルダ末尾に付けるイベント名（例: vacation -> 2026_08_15_vacation）
    #[arg(long = "event", alias = "subdir")]
    event: Option<String>,

    /// 日付フォルダ構成（YYYY/YYYY_MM_DD [既定], YYYY/MM/YYYY_MM_DD, YYYY-MM-DD, flat）
    #[arg(long = "layout", alias = "date-layout", default_value = "YYYY/YYYY_MM_DD")]
    layout: String,

    /// カメラ側サブフォルダ（100EOSR5 等）を維持せず日付フォルダ直下へ配置（既定: 維持して連番衝突を防止）
    #[arg(long)]
    no_camera_dir: bool,

    /// カード内のサイドカーファイル（.xmp, .thm）を除外（既定: 同梱）
    #[arg(long)]
    no_sidecars: bool,

    /// 並列処理ワーカー数を上書き（例: CFexpress なら 8、SD なら 2〜4）
    #[arg(long)]
    workers: Option<usize>,

    /// スクリプト互換用のノーオペオプション（import は非破壊のため確認なしで即実行）
    #[arg(long, hide = true)]
    yes: bool,

    /// プレビューのみ表示して終了（ファイル・DB 非変更）
    #[arg(short = 'n', long)]
    dry_run: bool,
}

#[derive(Debug, Args)]
struct BackupArgs {
    /// 優先バックアップ対象（`<storage>` または `<storage>:<相対フォルダ>`、例: `ssd_hot_j:2026/2026_12_01_Tsuiki`）
    #[arg(value_name = "TARGET")]
    target: Option<String>,

    /// 同期先 Managed Backup（または `--restore` 時の復元先管理ストレージ／ティア `hot`/`warm`/`archive`）を指定
    #[arg(long)]
    to: Option<String>,

    /// 媒体故障・誤削除・作業用呼び戻し時にバックアップから `--to <DST|hot|warm|archive>` へ元パス・Asset ID 維持で非破壊コピー復元（`<BACKUP[:path]>`、日付指定時は省略可）
    #[arg(
        long,
        value_name = "BACKUP_TARGET",
        num_args = 0..=1,
        default_missing_value = "auto",
        conflicts_with_all = ["target", "skip_exported"]
    )]
    restore: Option<String>,

    /// `--restore` 時の撮影日絞り込み（`YYYY`, `YYYY-MM`, `YYYY-MM-DD`）
    #[arg(long, value_name = "DATE")]
    date: Option<String>,

    /// `--restore` 時の撮影日下限（`YYYY`, `YYYY-MM`, `YYYY-MM-DD`）
    #[arg(long, value_name = "DATE")]
    since: Option<String>,

    /// `--restore` 時の撮影日上限（`YYYY`, `YYYY-MM`, `YYYY-MM-DD`）
    #[arg(long, value_name = "DATE")]
    until: Option<String>,

    /// 親 Asset のオリジナルがバックアップ済みの派生 JPEG（role=exported）を除外
    #[arg(long)]
    skip_exported: bool,

    /// サイドカーファイル（.xmp, .thm）を同期対象から除外（既定: 同梱）
    #[arg(long)]
    no_sidecars: bool,

    /// 今回の実行で同期するユニークコンテンツの最大件数（0 = 無制限）
    #[arg(long, default_value_t = 0)]
    limit: usize,

    /// N 件同期ごとに `--cooldown-secs` 秒休止（HDD 発熱対策）
    #[arg(long, default_value_t = 0)]
    cooldown_every: usize,

    /// クールダウン休止の秒数
    #[arg(long, default_value_t = 0)]
    cooldown_secs: u64,

    /// 確認プロンプトを省略して実行（スケジュール実行向け）
    #[arg(long)]
    yes: bool,

    /// プレビューのみ表示して終了（ファイル・DB 非変更）
    #[arg(short = 'n', long)]
    dry_run: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum CoverageMetric {
    Assets,
    Bytes,
}

#[derive(Debug, Subcommand)]
enum StatsSubcommand {
    /// Storage, backup failure-domain, file-format, and cross-storage coverage statistics
    Storage {
        /// Include breakdown by backup failure domain
        #[arg(long)]
        by_domain: bool,

        /// Include breakdown by file format (cr3, jpeg, mp4, etc.)
        #[arg(long)]
        by_format: bool,

        /// Show cross-storage content coverage, local overlaps, and unbacked breakdown
        #[arg(long)]
        coverage: bool,

        /// Scale horizontal ribbon widths in `--export-svg` by `assets` (default) or `bytes`
        #[arg(long, value_enum, default_value_t = CoverageMetric::Assets)]
        coverage_metric: CoverageMetric,

        /// Export a standalone SVG storage coverage & overlap ribbon diagram to this path
        #[arg(long)]
        export_svg: Option<PathBuf>,
    },

    /// Camera, lens, teleconverter, gear timeline, and cost-per-shot statistics
    Gear {
        /// Include chronological camera and lens usage timeline (first..last capture dates)
        #[arg(long, alias = "gear-history")]
        history: bool,

        /// Show cost per shot for cameras/lenses configured in [stats.camera_prices] / [stats.lens_prices]
        #[arg(long, alias = "cost-per-shot")]
        cost: bool,

        /// Split lens + teleconverter entries (e.g. "+ EXTENDER RF1.4x") so both parent lens and extender are counted
        #[arg(long)]
        split_extenders: bool,

        /// Export a standalone dark-theme SVG camera/lens/extender timeline chart to this path
        #[arg(long)]
        export_svg: Option<PathBuf>,

        /// Minimum shot count for cameras/lenses included in `--export-svg`
        #[arg(long, default_value_t = 100)]
        min_shots: i64,

        /// Exclude camera models matching this substring from `--export-svg` (repeatable)
        #[arg(long)]
        exclude_camera: Vec<String>,
    },

    /// Shooting trends: yearly counts/active days and focal-length (actual & 35mm-equivalent) distributions
    Photos {
        /// Include yearly asset counts, active shooting days, and top camera/lens per year
        #[arg(long)]
        by_year: bool,

        /// Show focal-length distribution histogram and top exact focal lengths (mm)
        #[arg(long, alias = "focal-dist")]
        focal: bool,

        /// Show 35mm-equivalent focal-length distribution (using EXIF 35mm, built-in crop factors, and [stats.camera_crop_factors])
        #[arg(long = "35mm", alias = "focal-35mm")]
        focal_35mm: bool,
    },
}

#[derive(Debug, Args)]
#[command(infer_subcommands = true)]
struct StatsArgs {
    /// Subcommand (`storage`, `gear`, or `photos`; omit for overall summary)
    #[command(subcommand)]
    subcommand: Option<StatsSubcommand>,

    /// Also show percentage share for backup coverage, formats, cameras, and lenses
    #[arg(long, global = true)]
    percent: bool,

    /// Filter statistics to a specific 4-digit capture year (e.g. 2025)
    #[arg(long, global = true)]
    year: Option<String>,

    /// Filter statistics by camera model substring (case-insensitive)
    #[arg(long, global = true)]
    camera: Option<String>,

    /// Filter statistics by lens model substring (case-insensitive)
    #[arg(long, global = true)]
    lens: Option<String>,

    /// Bypass summary cache and recompute directly from database
    #[arg(long, global = true)]
    no_cache: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "kebab-case")]
enum ResolveConflictMode {
    /// Quarantine the managed source file and replace it with a hash-verified copy from the backup storage
    UseBackup,
    /// Safely rename the managed source file in place (e.g. IMG_1047.JPG -> IMG_1047_picasa.JPG) and update the catalog immediately
    #[value(alias = "rename-src")]
    Rename,
    /// Move the conflicting source file into quarantine without copying from backup (reversible)
    Quarantine,
    /// Move the conflicting source file into `<storage_root>/.wing-photovault-trash/` via O(1) rename (reversible)
    Trash,
}

#[derive(Debug, Args)]
struct ConflictArgs {
    /// Optional target in `<storage>` or `<storage>:<rel_path>` format (e.g. `hdd_archive_f:2017/` or `hdd_archive_f:2017/2017_12_24/IMG_1044.JPG`)
    #[arg(value_name = "TARGET")]
    target: Option<String>,

    /// List same-path differing-content conflicts across managed storages (default read-only behavior)
    #[arg(short = 'l', long)]
    list: bool,

    /// Inspect conflicting files on disk (zero-fill, container/header structure, EXIF, first diff offset) and classify corruption
    #[arg(long)]
    diagnose: bool,

    /// Restrict `--diagnose` or `--resolve` to conflicts diagnosed on disk as `SRC CORRUPT`
    #[arg(long)]
    only_corrupt: bool,

    /// Resolve matching conflict(s): `use-backup`, `rename`, `quarantine`, or `trash`
    #[arg(long, value_enum)]
    resolve: Option<ResolveConflictMode>,

    /// Operation journal entry ID of a failed conflict (auto-fills target storage, path, and backup storage)
    #[arg(long)]
    journal_id: Option<i64>,

    /// Backup/source-of-truth storage ID holding the original file (auto-inferred when unambiguous)
    #[arg(long)]
    backup: Option<String>,

    /// Filename suffix appended before the extension when using `--resolve rename` (default: `_conflict`)
    #[arg(long, default_value = "_conflict")]
    suffix: String,

    /// Override quarantine directory for `--resolve use-backup` or `--resolve quarantine`
    #[arg(long)]
    quarantine_dir: Option<PathBuf>,

    /// Batch `--resolve use-backup` only: allow replacing even when `src_byte_size >= dst_byte_size` (default: Fail Closed skips non-smaller src)
    #[arg(long)]
    allow_larger_src: bool,

    /// With `--resolve trash`, allow trashing a conflicting source file that has no other copy of its content hash
    #[arg(long)]
    allow_last_copy: bool,

    /// Maximum number of sample rows to print in list or batch output (0 = all)
    #[arg(long, default_value_t = 30)]
    limit: usize,

    /// Preview conflict resolution plan without modifying disk or database
    #[arg(short = 'n', long)]
    dry_run: bool,

    /// Skip interactive confirmation prompt
    #[arg(long)]
    yes: bool,
}

#[derive(Debug)]
struct ResolveConflictArgs {
    journal_id: Option<i64>,
    storage: Option<String>,
    path: Option<String>,
    path_prefix: Option<String>,
    all: bool,
    from: Option<String>,
    mode: ResolveConflictMode,
    suffix: String,
    quarantine_to: Option<PathBuf>,
    allow_larger_src: bool,
    limit: usize,
    dry_run: bool,
    yes: bool,
}

#[derive(Debug, Args)]
struct FindArgs {
    /// Optional target in `<storage>` or `<storage>:<rel_path>` format (e.g. `hdd_archive_f:2017/`)
    #[arg(value_name = "TARGET")]
    target: Option<String>,
    /// File extension / format filter (e.g. cr3, jpeg, mp4)
    #[arg(long = "ext", alias = "ext-format")]
    ext: Option<String>,
    #[arg(long)]
    camera: Option<String>,
    #[arg(long)]
    lens: Option<String>,
    /// Filter by capture year (e.g. 2025; shorthand for `--since YYYY --until YYYY`)
    #[arg(long)]
    year: Option<u16>,
    /// Capture date lower bound (`YYYY`, `YYYY-MM`, `YYYY-MM-DD`, or ISO timestamp)
    #[arg(long)]
    since: Option<String>,
    /// Capture date upper bound (`YYYY`, `YYYY-MM`, `YYYY-MM-DD`, or ISO timestamp)
    #[arg(long)]
    until: Option<String>,
    /// Minimum focal length in mm (e.g. 500)
    #[arg(long)]
    min_focal: Option<f64>,
    /// Maximum focal length in mm
    #[arg(long)]
    max_focal: Option<f64>,
    /// Minimum ISO sensitivity (e.g. 3200)
    #[arg(long)]
    min_iso: Option<i64>,
    /// Maximum ISO sensitivity
    #[arg(long)]
    max_iso: Option<i64>,
    /// Minimum aperture F-number (e.g. 2.8)
    #[arg(long)]
    min_f: Option<f64>,
    /// Maximum aperture F-number (e.g. 2.8)
    #[arg(long)]
    max_f: Option<f64>,
    /// Case-insensitive substring match against relative path (e.g. 2024_11_03)
    #[arg(long, alias = "path-contains")]
    path: Option<String>,
    /// Exact logical asset_id filter
    #[arg(long)]
    asset_id: Option<i64>,
    /// Exact catalog file_id filter (e.g. from `#12345` shown in `find` output)
    #[arg(long)]
    file_id: Option<i64>,
    /// Filter by file role (original, backup, exported, sidecar)
    #[arg(long)]
    role: Option<String>,
    /// Filter by file presence (present, missing, corrupted, all; default: present)
    #[arg(long, default_value = "present")]
    presence: String,
    /// Only show files whose content is NOT backed up on any backup-tier storage
    #[arg(long)]
    unbacked: bool,
    /// Only show files whose content also exists on this storage (repeatable)
    #[arg(long = "on", value_name = "STORAGE")]
    on_storages: Vec<String>,
    /// Only show files whose content does NOT exist on this storage (repeatable)
    #[arg(long = "not-on", value_name = "STORAGE")]
    not_on_storages: Vec<String>,
    /// Only show files first cataloged at or after this time (e.g. `10m`, `24h`, `7d`, `2026-12-07`)
    #[arg(long, value_name = "DURATION_OR_DATE")]
    added_since: Option<String>,
    /// Only show files whose catalog record was updated at or after this time (e.g. `10m`, `24h`, `7d`, `2026-12-07`)
    #[arg(long, value_name = "DURATION_OR_DATE")]
    updated_since: Option<String>,
    /// Maximum number of results to return (`0` = unlimited)
    #[arg(long, default_value_t = 100)]
    limit: usize,
    /// Keyset pagination cursor returned by a previous page (`v1:<file_id>:<captured_at>`)
    #[arg(long)]
    cursor: Option<String>,
    /// With `--format json`, wrap results in `{ items, has_more, next_cursor }`
    #[arg(long)]
    page_info: bool,
    /// Show rich per-file catalog details (exact bytes, hash, mtime, resolution, and all copies across storages)
    #[arg(long)]
    details: bool,

    /// Inspect matched files on disk (read-only: zero-fill, container/header structure, EXIF, and hash verification)
    #[arg(long)]
    diagnose: bool,

    /// Show native OS full filesystem paths instead of `<storage>:/<rel_path>` in text list output
    #[arg(long)]
    full_path: bool,

    /// Perform hash-verified non-destructive copy of matched files to this destination directory
    #[arg(long)]
    copy_to: Option<PathBuf>,
    /// With `--copy-to`, also copy paired RAW/JPEG and linked .xmp/.thm sidecars of matched assets
    #[arg(long)]
    with_companions: bool,
    /// With `--copy-to`, place copied files directly in `<copy-to>/<filename>` instead of preserving subdirectories
    #[arg(long)]
    flat: bool,
    /// With `--copy-to`, prefix filenames with `<PREFIX>_<ASSETID>_` (default prefix `WPV`) to avoid frame-number collisions while keeping RAW/JPEG/XMP paired
    #[arg(long)]
    unique_names: bool,
    /// Custom filename prefix for `--copy-to --unique-names` (default: `WPV`; specifying this also enables unique naming)
    #[arg(long)]
    name_prefix: Option<String>,
    /// With `--copy-to`, preview the copy plan without creating directories or writing files
    #[arg(short = 'n', long)]
    dry_run: bool,
}

fn main() -> Result<()> {
    // Windows default main-thread stack is 1 MiB, which can overflow in unoptimized debug builds
    // when clap constructs large subcommand trees. Run on an explicit 8 MiB stack across platforms.
    let handle = thread::Builder::new()
        .name("wingpv-main".to_string())
        .stack_size(8 * 1024 * 1024)
        .spawn(run_main)
        .context("failed to spawn main worker thread")?;
    match handle.join() {
        Ok(res) => res,
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

fn run_main() -> Result<()> {
    let boot = ux::bootstrap_cli_help();
    let mut cmd = ux::localize_cli_command(Cli::command(), boot.lang, boot.help_expert);
    if boot.help_expert {
        print!("{}", cmd.render_long_help());
        return Ok(());
    }
    let matches = cmd.get_matches();
    let cli = Cli::from_arg_matches(&matches)?;
    init_logging(cli.verbose, cli.quiet);
    let config_path = resolve_default_config_path(cli.config.as_deref());

    match cli.command {
        Commands::Setup => ux::cmd_setup(&config_path),
        Commands::Check { details, no_cache } => {
            ux::cmd_check(&config_path, details, no_cache, cli.quiet, boot.lang, cli.format)
        }
        Commands::Import(args) => cmd_import(&config_path, &args, cli.quiet, cli.format),
        Commands::Backup(args) => cmd_backup(&config_path, &args, cli.quiet, cli.format),
        Commands::Scan {
            target,
            full,
            export_jsonl,
            cooldown_every,
            cooldown_secs,
            max_files,
        } => {
            let resolved_storage = resolve_storage_only_target(
                &config_path,
                target.as_deref(),
                None,
            )?;
            cmd_scan(
                &config_path,
                ScanOpts {
                    storage_filter: resolved_storage.as_deref(),
                    full,
                    export_jsonl,
                    cooldown_every,
                    cooldown_secs,
                    max_files,
                    quiet: cli.quiet,
                    format: cli.format,
                },
            )
        }
        Commands::Derivatives(args) => {
            cmd_derivatives(&config_path, &args, cli.quiet, cli.format)
        }
        Commands::Stats(args) => {
            let StatsArgs {
                subcommand,
                percent,
                year,
                camera,
                lens,
                no_cache,
            } = *args;
            let mut opts = StatsOpts {
                show_percent: percent,
                show_by_domain: false,
                show_by_format: false,
                show_by_camera: false,
                show_by_lens: false,
                show_all: false,
                show_by_year: false,
                show_gear_history: false,
                show_cost_per_shot: false,
                split_extenders: false,
                show_focal_dist: false,
                show_focal_35mm: false,
                year,
                camera,
                lens,
                export_timeline_svg: None,
                min_shots: 100,
                exclude_camera: Vec::new(),
                show_coverage: false,
                export_coverage_svg: None,
                coverage_by_bytes: false,
                no_cache,
                quiet: cli.quiet,
            };
            match subcommand {
                None => {}
                Some(StatsSubcommand::Storage {
                    by_domain,
                    by_format,
                    coverage,
                    coverage_metric,
                    export_svg,
                }) => {
                    let any_selected = by_domain || by_format || coverage || export_svg.is_some();
                    opts.show_by_domain = by_domain || !any_selected;
                    opts.show_by_format = by_format || !any_selected;
                    opts.show_coverage = coverage || !any_selected;
                    opts.coverage_by_bytes = matches!(coverage_metric, CoverageMetric::Bytes);
                    opts.export_coverage_svg = export_svg;
                }
                Some(StatsSubcommand::Gear {
                    history,
                    cost,
                    split_extenders,
                    export_svg,
                    min_shots,
                    exclude_camera,
                }) => {
                    opts.show_by_camera = true;
                    opts.show_by_lens = true;
                    opts.show_gear_history = history;
                    opts.show_cost_per_shot = cost;
                    opts.split_extenders = split_extenders;
                    opts.export_timeline_svg = export_svg;
                    opts.min_shots = min_shots;
                    opts.exclude_camera = exclude_camera;
                }
                Some(StatsSubcommand::Photos {
                    by_year,
                    focal,
                    focal_35mm,
                }) => {
                    let any_selected = by_year || focal || focal_35mm;
                    opts.show_by_year = by_year || !any_selected;
                    opts.show_focal_dist = focal || !any_selected;
                    opts.show_focal_35mm = focal_35mm;
                }
            }
            cmd_stats(&config_path, opts, cli.format)
        }
        Commands::Duplicates {
            target,
            path,
            list,
            quarantine,
            quarantine_dir,
            include_backups,
            include_sidecars,
            min_bytes,
            limit,
            dry_run,
        } => {
            if list && quarantine {
                anyhow::bail!("cannot combine `--list` and `--quarantine`");
            }
            let (resolved_storage, resolved_prefix) = resolve_storage_and_path_target(
                &config_path,
                target.as_deref(),
                None,
                None,
            )?;
            if quarantine {
                cmd_quarantine(
                    &config_path,
                    QuarantineOpts {
                        list_only: false,
                        duplicates: true,
                        to_dir: quarantine_dir.as_deref(),
                        storage_id: resolved_storage,
                        path_prefix: resolved_prefix,
                        path_contains: path,
                        min_bytes,
                        limit: (limit > 0).then_some(limit),
                        dry_run,
                    },
                    cli.format,
                )
            } else {
                cmd_duplicates(
                    &config_path,
                    DuplicateFilter {
                        storage_id: resolved_storage,
                        path_prefix: resolved_prefix,
                        path_contains: path,
                        include_backups,
                        include_sidecars,
                        min_bytes,
                        limit: (limit > 0).then_some(limit),
                    },
                    cli.quiet,
                    cli.format,
                )
            }
        }
        Commands::Find(args) => {
            let FindArgs {
                target,
                ext,
                camera,
                lens,
                year,
                since,
                until,
                min_focal,
                max_focal,
                min_iso,
                max_iso,
                min_f,
                max_f,
                path,
                asset_id,
                file_id,
                role,
                presence,
                unbacked,
                on_storages,
                not_on_storages,
                added_since,
                updated_since,
                limit,
                cursor,
                page_info,
                details,
                diagnose,
                full_path,
                copy_to,
                with_companions,
                flat,
                unique_names,
                name_prefix,
                dry_run,
            } = *args;
            let (resolved_storage, resolved_prefix) = resolve_storage_and_path_target(
                &config_path,
                target.as_deref(),
                None,
                None,
            )?;
            let from_date = since
                .or_else(|| year.map(|y| format!("{y:04}")))
                .map(|s| normalize_cli_date_from(&s));
            let to_date = until
                .or_else(|| year.map(|y| format!("{y:04}")))
                .map(|s| normalize_cli_date_to(&s));
            let added_since_rfc = added_since
                .as_deref()
                .map(parse_since_rfc3339)
                .transpose()?;
            let updated_since_rfc = updated_since
                .as_deref()
                .map(parse_since_rfc3339)
                .transpose()?;
            let decoded_cursor = match cursor {
                Some(raw) => Some(
                    FindCursor::decode(&raw)
                        .map_err(|msg| anyhow::anyhow!("invalid --cursor: {msg}"))?,
                ),
                None => None,
            };
            cmd_find(
                &config_path,
                FindFilter {
                    storage_id: resolved_storage,
                    format: ext,
                    camera,
                    lens,
                    from_date,
                    to_date,
                    min_focal_mm: min_focal,
                    max_focal_mm: max_focal,
                    min_iso,
                    max_iso,
                    min_f_number: min_f,
                    max_f_number: max_f,
                    path_prefix: resolved_prefix,
                    path_contains: path,
                    asset_id,
                    file_id,
                    role,
                    presence: Some(presence),
                    unbacked_only: unbacked,
                    on_storages,
                    not_on_storages,
                    added_since: added_since_rfc,
                    updated_since: updated_since_rfc,
                    limit: (limit > 0).then_some(limit as i64),
                    cursor: decoded_cursor,
                },
                FindExecOpts {
                    page_info,
                    details,
                    diagnose,
                    full_path,
                    quiet: cli.quiet,
                    copy_to,
                    with_companions,
                    flat,
                    unique_names: unique_names || name_prefix.is_some(),
                    name_prefix,
                    dry_run,
                },
                cli.format,
            )
        }
        Commands::Verify {
            target,
            older_than_days,
            limit,
            cooldown_every,
            cooldown_secs,
            dry_run,
        } => {
            let resolved_storage = resolve_storage_only_target(
                &config_path,
                target.as_deref(),
                None,
            )?;
            cmd_verify(
                &config_path,
                VerifyOpts {
                    storage_filter: resolved_storage.as_deref(),
                    older_than_days,
                    limit: (limit > 0).then_some(limit),
                    cooldown_every,
                    cooldown_secs,
                    dry_run,
                    quiet: cli.quiet,
                },
                cli.format,
            )
        }
        Commands::Journal {
            target,
            list,
            op_type,
            state,
            incomplete,
            recover,
            resolve_failed,
            ack_ids,
            ignore_ids,
            reason,
            cleanup_tmp,
            min_age_mins,
            limit,
            dry_run,
        } => {
            let is_recover_action = recover
                || resolve_failed
                || !ack_ids.is_empty()
                || !ignore_ids.is_empty()
                || cleanup_tmp;
            if list && is_recover_action {
                anyhow::bail!(
                    "cannot combine `--list` with `--recover` / `--resolve-failed` / `--ack` / `--ignore` / `--cleanup-tmp`"
                );
            }
            if is_recover_action {
                if op_type.is_some() || state.is_some() || incomplete {
                    anyhow::bail!(
                        "cannot combine list filters (`--op` / `--state` / `--incomplete`) with mutating journal actions (`--recover` / `--resolve-failed` / `--ack` / `--ignore` / `--cleanup-tmp`); Fail Closed"
                    );
                }
                let resolved_storage =
                    resolve_storage_only_target(&config_path, target.as_deref(), None)?;
                cmd_recover(
                    &config_path,
                    RecoverOpts {
                        reconcile_incomplete: recover,
                        cleanup_tmp,
                        storage_filter: resolved_storage.as_deref(),
                        min_age_mins,
                        limit: limit.filter(|&n| n > 0),
                        resolve_failed,
                        ack_ids: &ack_ids,
                        ignore_ids: &ignore_ids,
                        reason: reason.as_deref(),
                        dry_run,
                    },
                    cli.quiet,
                    cli.format,
                )
            } else {
                cmd_journal(
                    &config_path,
                    JournalFilter {
                        op_type,
                        state,
                        incomplete_only: incomplete,
                        limit: limit.or(Some(50)).filter(|&n| n > 0),
                    },
                    cli.format,
                )
            }
        }
        Commands::Quarantine {
            list,
            restore,
            restore_all,
            trash,
            trash_all,
            allow_last_copy,
            yes,
            limit,
            dry_run,
        } => {
            let has_action =
                restore.is_some() || restore_all || trash.is_some() || trash_all;
            if list && has_action {
                anyhow::bail!(
                    "cannot combine `--list` with `--restore`, `--restore-all`, `--trash`, or `--trash-all`"
                );
            }
            if restore.is_some() || restore_all {
                cmd_restore(
                    &config_path,
                    restore.as_deref(),
                    restore_all,
                    dry_run,
                    yes,
                    cli.format,
                )
            } else if trash.is_some() || trash_all {
                cmd_quarantine_to_trash(
                    &config_path,
                    trash.as_deref(),
                    trash_all,
                    allow_last_copy,
                    dry_run,
                    yes,
                    cli.quiet,
                    cli.format,
                )
            } else {
                cmd_quarantine(
                    &config_path,
                    QuarantineOpts {
                        list_only: true,
                        duplicates: false,
                        to_dir: None,
                        storage_id: None,
                        path_prefix: None,
                        path_contains: None,
                        min_bytes: 0,
                        limit: (limit > 0).then_some(limit),
                        dry_run: false,
                    },
                    cli.format,
                )
            }
        }
        Commands::Benchmark {
            path,
            limit,
            with_exiftool,
            db_scale,
        } => {
            if let Some(n) = db_scale {
                cmd_benchmark_db_scale(n, cli.format)
            } else if let Some(target) = path {
                cmd_benchmark(&config_path, &target, limit, with_exiftool, cli.format)
            } else {
                anyhow::bail!(
                    "benchmark requires either a target directory <PATH> or --db-scale <N>"
                );
            }
        }
        Commands::Missing {
            target,
            path_contains,
            list,
            prune,
            limit,
            dry_run,
        } => {
            if list && prune {
                anyhow::bail!("cannot combine `--list` and `--prune`");
            }
            let (resolved_storage, resolved_prefix) =
                resolve_storage_and_path_target(&config_path, target.as_deref(), None, None)?;
            if prune {
                cmd_prune_missing(
                    &config_path,
                    resolved_storage,
                    resolved_prefix,
                    path_contains,
                    limit.filter(|&n| n > 0),
                    limit.or(Some(50)).filter(|&n| n > 0),
                    dry_run,
                    false,
                    cli.format,
                )
            } else {
                cmd_prune_missing(
                    &config_path,
                    resolved_storage,
                    resolved_prefix,
                    path_contains,
                    None,
                    limit.or(Some(50)).filter(|&n| n > 0),
                    true,
                    true,
                    cli.format,
                )
            }
        }
        Commands::Conflict(args) => cmd_conflict(&config_path, &args, cli.quiet, cli.format),
        Commands::Db(args) => match args.subcommand {
            DbSubcommand::Init { write_config } => {
                cmd_init(&config_path, write_config, cli.format)
            }
            DbSubcommand::Status => cmd_status(&config_path, cli.quiet, cli.format),
            DbSubcommand::Backup(b) => cmd_db_backup(
                &config_path,
                DbBackupOpts {
                    output: b.output.as_deref(),
                    keep: b.keep,
                    mirror: b.mirror,
                    mirror_storage: b.mirror_storage.as_deref(),
                    dry_run: b.dry_run,
                },
                cli.format,
            ),
            DbSubcommand::Restore(r) => cmd_db_restore(
                &config_path,
                DbRestoreOpts {
                    backup_db: &r.backup_db,
                    to_db: r.to.as_deref(),
                    config_from: r.config_from.as_deref(),
                    dry_run: r.dry_run,
                },
                cli.format,
            ),
            DbSubcommand::NormalizeLenses { dry_run } => {
                cmd_normalize_lenses(&config_path, dry_run, cli.format)
            }
        },
        Commands::Manifest(args) => match args.subcommand {
            ManifestSubcommand::Export { storage, output } => {
                cmd_export_manifest(&config_path, &storage, output.as_deref(), cli.format)
            }
            ManifestSubcommand::Emit {
                source,
                storage,
                output,
                native_exif,
                cooldown_every,
                cooldown_secs,
                max_files,
                state_cache,
                changed_since,
            } => cmd_emit_manifest(
                &config_path,
                &source,
                &storage,
                output.as_deref(),
                native_exif,
                cooldown_every,
                cooldown_secs,
                max_files,
                state_cache,
                changed_since.as_deref(),
                cli.format,
            ),
            ManifestSubcommand::Import { input, storage } => cmd_import_manifest(
                &config_path,
                &input,
                storage.as_deref(),
                cli.quiet,
                cli.format,
            ),
        },
        Commands::Trash(args) => cmd_trash(&config_path, &args, cli.quiet, cli.format),
        Commands::Move(args) => cmd_move_dispatch(&config_path, &args, cli.quiet, cli.format),
    }
}

fn init_logging(verbose: bool, quiet: bool) {
    let level = if quiet {
        "error"
    } else if verbose {
        "debug"
    } else {
        "info"
    };
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(level));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
}

/// Format a catalog storage + relative path in canonical UNIX-style `<storage>:/<rel_path>` notation.
pub(crate) fn fmt_vault_path(storage_id: &str, rel_path: &str) -> String {
    let clean = rel_path.replace('\\', "/");
    let trimmed = clean.trim_start_matches('/');
    format!("{storage_id}:/{trimmed}")
}

/// Parse a CLI v2 target specifier `<storage_id>` or `<storage_id>:<rel_path>`.
///
/// - Rejects Windows drive-letter local paths such as `F:\Photos\...` (1-char prefix before `:`)
///   so they are never misread as catalog storage IDs.
/// - Normalizes `\` to `/` and strips leading `/` from the relative path part
///   (so `hdd_archive_f:/2017/...` and `hdd_archive_f:2017/...` are equivalent).
/// - When `storages` is non-empty, validates that the storage ID exists in config.
fn parse_storage_target(
    raw: &str,
    storages: &[StorageConfig],
) -> Result<(String, Option<String>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!("storage target must not be empty");
    }

    let (storage_id, rel_opt) = match trimmed.find(':') {
        Some(idx) => {
            let head = &trimmed[..idx];
            let tail = &trimmed[idx + 1..];
            if head.len() == 1 && head.as_bytes()[0].is_ascii_alphabetic() {
                anyhow::bail!(
                    "'{}' looks like a local OS path, not a catalog storage target (use `<storage_id>` or `<storage_id>:<rel_path>`, e.g. `hdd_archive_f:2017/`)",
                    trimmed
                );
            }
            if head.is_empty() {
                anyhow::bail!(
                    "invalid storage target '{}': missing storage ID before ':'",
                    trimmed
                );
            }
            let norm = tail
                .replace('\\', "/")
                .trim_start_matches('/')
                .to_string();
            (
                head.to_string(),
                if norm.is_empty() { None } else { Some(norm) },
            )
        }
        None => (trimmed.to_string(), None),
    };

    if !storages.is_empty() && !storages.iter().any(|s| s.id == storage_id) {
        let known: Vec<&str> = storages.iter().map(|s| s.id.as_str()).collect();
        anyhow::bail!(
            "unknown storage ID '{}' (configured: {})",
            storage_id,
            known.join(", ")
        );
    }

    Ok((storage_id, rel_opt))
}

fn resolve_storage_only_target(
    config_path: &Path,
    target: Option<&str>,
    storage_flag: Option<&str>,
) -> Result<Option<String>> {
    match (target, storage_flag) {
        (Some(raw), flag) => {
            let storages = load_config_or_default(config_path)
                .map(|c| c.storages)
                .unwrap_or_default();
            let (st, path_opt) = parse_storage_target(raw, &storages)?;
            if let Some(p) = path_opt {
                anyhow::bail!(
                    "target '{}:{}' includes a relative path, but this command only accepts a storage ID (e.g. '{}')",
                    st,
                    p,
                    st
                );
            }
            if let Some(f) = flag {
                if f != st {
                    anyhow::bail!("conflicting storage targets: '{}' vs '--storage {}'", st, f);
                }
            }
            Ok(Some(st))
        }
        (None, Some(f)) => Ok(Some(f.to_string())),
        (None, None) => Ok(None),
    }
}

pub(crate) fn resolve_storage_and_path_target(
    config_path: &Path,
    target: Option<&str>,
    storage_flag: Option<&str>,
    path_flag: Option<&str>,
) -> Result<(Option<String>, Option<String>)> {
    let (t_storage, t_path) = match target {
        Some(raw) => {
            let storages = load_config_or_default(config_path)
                .map(|c| c.storages)
                .unwrap_or_default();
            let (st, rel) = parse_storage_target(raw, &storages)?;
            (Some(st), rel)
        }
        None => (None, None),
    };
    let final_storage = match (t_storage, storage_flag) {
        (Some(a), Some(b)) if a != b => {
            anyhow::bail!("conflicting storage targets: '{}' vs '--storage {}'", a, b);
        }
        (Some(a), _) => Some(a),
        (None, Some(b)) => Some(b.to_string()),
        (None, None) => None,
    };
    let final_path = match (t_path, path_flag) {
        (Some(a), Some(b)) if a != b => {
            anyhow::bail!("conflicting path targets: '{}' vs '{}'", a, b);
        }
        (Some(a), _) => Some(a),
        (None, Some(b)) => Some(b.to_string()),
        (None, None) => None,
    };
    Ok((final_storage, final_path))
}

fn normalize_cli_date_from(raw: &str) -> String {
    let s = raw.trim();
    match s.len() {
        4 => format!("{s}-01-01T00:00:00"),
        7 => format!("{s}-01T00:00:00"),
        10 => format!("{s}T00:00:00"),
        _ => s.to_string(),
    }
}

fn normalize_cli_date_to(raw: &str) -> String {
    let s = raw.trim();
    match s.len() {
        4 => format!("{s}-12-31T23:59:59"),
        7 => format!("{s}-31T23:59:59"),
        10 => format!("{s}T23:59:59"),
        _ => s.to_string(),
    }
}

/// Parse a relative duration (`10m`, `24h`, `7d`, `60s`) or local/RFC3339 date/time
/// (`YYYY`, `YYYY-MM`, `YYYY-MM-DD`, `YYYY-MM-DDTHH:MM:SS`, RFC3339) into an RFC3339 UTC string
/// suitable for comparing against `files.created_at` / `files.updated_at`.
fn parse_since_rfc3339(raw: &str) -> Result<String> {
    let s = raw.trim();
    if s.is_empty() {
        anyhow::bail!("timestamp/duration value cannot be empty");
    }
    let lower = s.to_ascii_lowercase();
    if let Some(num_str) = lower.strip_suffix('s') {
        if let Ok(n) = num_str.parse::<i64>() {
            if n >= 0 {
                return Ok((chrono::Utc::now() - chrono::Duration::seconds(n)).to_rfc3339());
            }
        }
    }
    if let Some(num_str) = lower.strip_suffix('m') {
        if let Ok(n) = num_str.parse::<i64>() {
            if n >= 0 {
                return Ok((chrono::Utc::now() - chrono::Duration::minutes(n)).to_rfc3339());
            }
        }
    }
    if let Some(num_str) = lower.strip_suffix('h') {
        if let Ok(n) = num_str.parse::<i64>() {
            if n >= 0 {
                return Ok((chrono::Utc::now() - chrono::Duration::hours(n)).to_rfc3339());
            }
        }
    }
    if let Some(num_str) = lower.strip_suffix('d') {
        if let Ok(n) = num_str.parse::<i64>() {
            if n >= 0 {
                return Ok((chrono::Utc::now() - chrono::Duration::days(n)).to_rfc3339());
            }
        }
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return Ok(dt.with_timezone(&chrono::Utc).to_rfc3339());
    }
    let norm = normalize_cli_date_from(s);
    if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(&norm, "%Y-%m-%dT%H:%M:%S") {
        use chrono::TimeZone;
        let utc_dt = chrono::Local
            .from_local_datetime(&naive)
            .earliest()
            .map(|dt| dt.with_timezone(&chrono::Utc))
            .unwrap_or_else(|| chrono::Utc.from_utc_datetime(&naive));
        return Ok(utc_dt.to_rfc3339());
    }
    anyhow::bail!(
        "invalid time/duration '{raw}'; expected e.g. `10m`, `24h`, `7d`, `2026-12-07`, or RFC3339"
    );
}

pub(crate) fn load_config_or_default(path: &Path) -> Result<Config> {
    if path.exists() {
        Config::load(path).with_context(|| format!("failed to load config: {}", path.display()))
    } else {
        Ok(Config {
            host: Default::default(),
            general: Default::default(),
            scan: Default::default(),
            hash: Default::default(),
            performance: Default::default(),
            exif: Default::default(),
            stats: Default::default(),
            trash: Default::default(),
            storages: Vec::new(),
        })
    }
}

fn cmd_init(config_path: &Path, write_config: bool, format: OutputFormat) -> Result<()> {
    if write_config && !config_path.exists() {
        let example = include_str!("../../../config.example.toml");
        std::fs::write(config_path, example)
            .with_context(|| format!("failed to write {}", config_path.display()))?;
        info!(path = %config_path.display(), "wrote starter config");
    }

    let cfg = load_config_or_default(config_path)?;
    let db = Database::open(&cfg.general.db_path)
        .with_context(|| format!("failed to open DB: {}", cfg.general.db_path.display()))?;

    db.upsert_host(&cfg.host.id, &cfg.host.name, current_host_os())?;

    for s in &cfg.storages {
        let status = if s.root.exists() {
            StorageStatus::Online
        } else {
            StorageStatus::Offline
        };
        db.upsert_storage(s, &cfg.host.id, status)?;
    }

    #[derive(Serialize)]
    struct InitResult {
        db_path: String,
        storages_registered: usize,
    }

    let res = InitResult {
        db_path: cfg.general.db_path.to_string_lossy().into_owned(),
        storages_registered: cfg.storages.len(),
    };

    match format {
        OutputFormat::Json | OutputFormat::Jsonl => {
            println!("{}", serde_json::to_string_pretty(&res)?);
        }
        OutputFormat::Text => {
            println!("Initialized database: {}", res.db_path);
            println!("Registered storages: {}", res.storages_registered);
        }
    }
    Ok(())
}

struct PauseGate {
    paused: Mutex<bool>,
    cvar: Condvar,
    stop: AtomicBool,
}

impl PauseGate {
    fn new() -> Self {
        Self {
            paused: Mutex::new(false),
            cvar: Condvar::new(),
            stop: AtomicBool::new(false),
        }
    }

    fn wait_if_paused(&self) -> bool {
        if self.stop.load(Ordering::Acquire) {
            return false;
        }
        let mut paused = self.paused.lock().unwrap_or_else(|e| e.into_inner());
        while *paused && !self.stop.load(Ordering::Acquire) {
            paused = self.cvar.wait(paused).unwrap_or_else(|e| e.into_inner());
        }
        !self.stop.load(Ordering::Acquire)
    }

    fn pause(&self) {
        if let Ok(mut paused) = self.paused.lock() {
            *paused = true;
        }
    }

    fn resume(&self) {
        if let Ok(mut paused) = self.paused.lock() {
            *paused = false;
        }
        self.cvar.notify_all();
    }

    fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.cvar.notify_all();
    }
}

enum PipelineMsg {
    Unchanged(i64),
    DiscoveryError(String),
    Processed(Box<UpsertFileInput>, u64),
    ProcessError(String),
}

struct ScanOpts<'a> {
    storage_filter: Option<&'a str>,
    full: bool,
    export_jsonl: bool,
    cooldown_every: usize,
    cooldown_secs: u64,
    max_files: Option<usize>,
    quiet: bool,
    format: OutputFormat,
}

fn cmd_scan(config_path: &Path, opts: ScanOpts<'_>) -> Result<()> {
    let ScanOpts {
        storage_filter,
        full,
        export_jsonl,
        cooldown_every,
        cooldown_secs,
        max_files,
        quiet,
        format,
    } = opts;
    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    let mut db = Database::open(&cfg.general.db_path)?;
    db.upsert_host(&cfg.host.id, &cfg.host.name, current_host_os())?;
    let allowed_exts = cfg.normalized_extensions();

    let targets: Vec<&StorageConfig> = cfg
        .storages
        .iter()
        .filter(|s| storage_filter.is_none_or(|id| s.id == id))
        .collect();

    if targets.is_empty() {
        anyhow::bail!("no matching storages found in {}", config_path.display());
    }

    let mut summaries = Vec::new();
    let mode = if full || !cfg.scan.incremental {
        "full"
    } else {
        "incremental"
    };
    let total_targets = targets.len();
    let stderr_is_tty = io::stderr().is_terminal();

    for (target_idx, storage) in targets.into_iter().enumerate() {
        let storage_pos = target_idx + 1;
        if !quiet {
            eprintln!(
                "[scan {storage_pos}/{total_targets}] {} ({}) 接続確認中...",
                storage.id,
                storage.root.display()
            );
        }
        if !storage.root.exists() {
            if !quiet {
                eprintln!(
                    "[scan {storage_pos}/{total_targets}] {} 未接続のためスキップ (offline)",
                    storage.id
                );
            }
            warn!(
                storage_id = %storage.id,
                root = %storage.root.display(),
                "storage root is offline/inaccessible; skipping without marking files missing"
            );
            db.upsert_storage(storage, &cfg.host.id, StorageStatus::Offline)?;
            continue;
        }

        let expected_vid = storage
            .volume_id
            .clone()
            .or_else(|| db.get_storage_volume_id(&storage.id).ok().flatten());
        match verify_volume_identity(&storage.root, expected_vid.as_deref()) {
            VolumeCheck::Matched(_) => {}
            VolumeCheck::Unconstrained { detected } => {
                if let Some(vid) = detected {
                    db.upsert_storage(storage, &cfg.host.id, StorageStatus::Online)?;
                    db.set_storage_volume_id(&storage.id, &vid)?;
                }
            }
            VolumeCheck::MissingMarker { expected } => {
                warn!(
                    storage_id = %storage.id,
                    root = %storage.root.display(),
                    expected_volume_id = %expected,
                    "volume_id marker missing on removable storage (Fail Closed); skipping without marking files missing"
                );
                db.upsert_storage(storage, &cfg.host.id, StorageStatus::Offline)?;
                continue;
            }
            VolumeCheck::Mismatch { expected, found } => {
                warn!(
                    storage_id = %storage.id,
                    root = %storage.root.display(),
                    expected_volume_id = %expected,
                    found_volume_id = %found,
                    "wrong removable volume mounted (Fail Closed); skipping without marking files missing"
                );
                db.upsert_storage(storage, &cfg.host.id, StorageStatus::Offline)?;
                continue;
            }
        }

        db.upsert_storage(storage, &cfg.host.id, StorageStatus::Online)?;
        let scan_run_id = db.start_scan_run(&storage.id, mode)?;
        let started = Instant::now();

        let existing = db.load_storage_file_index(&storage.id)?;
        if !quiet {
            eprintln!(
                "[scan {storage_pos}/{total_targets}] {} 走査開始 (既登録: {} 件, mode={mode})",
                storage.id,
                existing.len()
            );
        }

        let mut summary = ScanRunSummary {
            scan_run_id,
            storage_id: storage.id.clone(),
            mode: mode.to_string(),
            status: "completed".to_string(),
            ..Default::default()
        };

        let workers = cfg.performance.workers_for_storage(storage);
        let cooldown_enabled = cooldown_every > 0 && cooldown_secs > 0;
        let base_batch = cfg.performance.db_batch_size.max(1);
        let batch_size = if cooldown_enabled {
            base_batch.min(cooldown_every)
        } else {
            base_batch
        };
        let role = storage.tier.default_file_role();

        // Bounded channel capacities keep peak memory O(batch_size) even for 1M+ files (32-bit safe).
        // When thermal cooldown is active, keep work queue tight so HDD I/O pauses immediately.
        let work_cap = if cooldown_enabled {
            (workers * 2).max(2)
        } else {
            batch_size.clamp(64, 1024).max(workers * 4)
        };
        let done_cap = batch_size.clamp(64, 1024).max(workers * 4);

        let scan_pb = if quiet {
            ProgressBar::hidden()
        } else {
            let pb = ProgressBar::with_draw_target(None, ProgressDrawTarget::stderr());
            pb.set_style(
                ProgressStyle::with_template(
                    "{spinner:.cyan} [{prefix}] {pos} processed ({msg}) {elapsed_precise}",
                )
                .unwrap(),
            );
            pb.set_prefix(storage.id.clone());
            pb.set_message("scanning...");
            pb.enable_steady_tick(Duration::from_millis(120));
            pb
        };

        let bytes_counter = AtomicU64::new(0);
        let discovered_counter = AtomicU64::new(0);
        let truncated_by_max_files = AtomicBool::new(false);
        let walker_done = AtomicBool::new(false);
        let in_flight = AtomicUsize::new(0);
        let gate = PauseGate::new();
        let proc_started = Instant::now();
        let meta_session = MetadataSession::new(cfg.exif.clone());

        let pipeline_result: Result<()> = thread::scope(|scope| {
            let (work_tx, work_rx) = mpsc::sync_channel::<DiscoveredFile>(work_cap);
            let (done_tx, done_rx) = mpsc::sync_channel::<PipelineMsg>(done_cap);
            let work_rx = Arc::new(Mutex::new(work_rx));

            // Stage 1: Streaming directory walker (never buffers whole catalog in a Vec)
            let done_tx_walker = done_tx.clone();
            let existing_ref = &existing;
            let allowed_exts_ref = &allowed_exts;
            let gate_ref = &gate;
            let discovered_ref = &discovered_counter;
            let truncated_ref = &truncated_by_max_files;
            let walker_done_ref = &walker_done;
            let in_flight_ref = &in_flight;

            scope.spawn(move || {
                let mut queued_for_processing: usize = 0;
                walk_storage_files(storage, allowed_exts_ref, cfg.scan.follow_symlinks, |ev| {
                    if !gate_ref.wait_if_paused() {
                        return ControlFlow::Break(());
                    }
                    match ev {
                        Err(err) => {
                            if done_tx_walker.send(PipelineMsg::DiscoveryError(err)).is_err() {
                                return ControlFlow::Break(());
                            }
                        }
                        Ok(f) => {
                            if mode == "incremental" {
                                if let Some(prev) = existing_ref.get(&f.rel_path) {
                                    if prev.byte_size == f.byte_size
                                        && prev.mtime_ns == f.mtime_ns
                                        && prev.content_id.is_some()
                                    {
                                        discovered_ref.fetch_add(1, Ordering::Relaxed);
                                        if done_tx_walker
                                            .send(PipelineMsg::Unchanged(prev.file_id))
                                            .is_err()
                                        {
                                            return ControlFlow::Break(());
                                        }
                                        return ControlFlow::Continue(());
                                    }
                                }
                            }

                            if let Some(limit) = max_files {
                                if queued_for_processing >= limit {
                                    truncated_ref.store(true, Ordering::Release);
                                    return ControlFlow::Break(());
                                }
                            }

                            queued_for_processing += 1;
                            discovered_ref.fetch_add(1, Ordering::Relaxed);
                            in_flight_ref.fetch_add(1, Ordering::AcqRel);
                            if work_tx.send(f).is_err() {
                                in_flight_ref.fetch_sub(1, Ordering::AcqRel);
                                return ControlFlow::Break(());
                            }
                        }
                    }
                    ControlFlow::Continue(())
                });
                walker_done_ref.store(true, Ordering::Release);
                drop(work_tx);
                drop(done_tx_walker);
            });

            // Stage 2: Device-concurrency-controlled Hash + EXIF workers
            let meta_ref = &meta_session;
            let bytes_ref = &bytes_counter;
            let pb_ref = &scan_pb;

            for _ in 0..workers {
                let rx_clone = Arc::clone(&work_rx);
                let tx_clone = done_tx.clone();
                let hash_algo = cfg.hash.algorithm;
                let partial_hash_enabled = cfg.hash.partial_hash_enabled;

                scope.spawn(move || loop {
                    if !gate_ref.wait_if_paused() {
                        break;
                    }
                    let next_file = {
                        let rx_guard = rx_clone.lock().unwrap_or_else(|e| e.into_inner());
                        rx_guard.recv().ok()
                    };
                    let Some(f) = next_file else {
                        break;
                    };
                    if !gate_ref.wait_if_paused() {
                        in_flight_ref.fetch_sub(1, Ordering::AcqRel);
                        break;
                    }

                    let msg = match hash_file(&f.abs_path, hash_algo, partial_hash_enabled) {
                        Ok(hash) => {
                            let is_sidecar = is_sidecar_extension(&f.ext);
                            let meta = if is_sidecar {
                                None
                            } else {
                                meta_ref.extract(&f.abs_path, &f.ext)
                            };
                            let file_role = if is_sidecar { FileRole::Sidecar } else { role };
                            let done_bytes =
                                bytes_ref.fetch_add(hash.bytes_read, Ordering::Relaxed)
                                    + hash.bytes_read;
                            pb_ref.inc(1);
                            let secs = proc_started.elapsed().as_secs_f64().max(0.001);
                            let mb_s = (done_bytes as f64 / 1_000_000.0) / secs;
                            pb_ref.set_message(format!(
                                "{}, {:.1} MB/s",
                                human_bytes(done_bytes),
                                mb_s
                            ));
                            let input = UpsertFileInput {
                                storage_id: storage.id.clone(),
                                rel_path: f.rel_path,
                                file_name: f.file_name,
                                file_stem: f.file_stem,
                                ext: f.ext,
                                byte_size: f.byte_size,
                                mtime_ns: f.mtime_ns,
                                ctime_ns: f.ctime_ns,
                                media_kind: f.media_kind,
                                format: f.format,
                                role: file_role,
                                hash_algo: hash.algorithm,
                                hash_hex: hash.hash_hex,
                                partial_hash: hash.partial_hash,
                                metadata: meta,
                            };
                            PipelineMsg::Processed(Box::new(input), hash.bytes_read)
                        }
                        Err(err) => PipelineMsg::ProcessError(err.to_string()),
                    };

                    let send_ok = tx_clone.send(msg).is_ok();
                    in_flight_ref.fetch_sub(1, Ordering::AcqRel);
                    if !send_ok {
                        break;
                    }
                });
            }

            // Drop parent handles so channels close cleanly if workers/consumer exit early
            drop(work_rx);
            drop(done_tx);

            // Stage 3: Batched SQLite writer, JSONL exporter, and HDD cooldown controller
            let mut unchanged_batch: Vec<i64> = Vec::with_capacity(batch_size.max(5_000));
            let unchanged_batch_cap = batch_size.max(5_000);
            let mut batch_inputs: Vec<UpsertFileInput> = Vec::with_capacity(batch_size);
            let mut processed_since_cooldown: usize = 0;
            let mut processed_total: u64 = 0;
            let mut last_progress_emit = Instant::now();
            let emit_plain_progress = !quiet && !stderr_is_tty;

            let drain_res: Result<()> = (|| {
                for msg in done_rx {
                    match msg {
                        PipelineMsg::DiscoveryError(err) => {
                            summary.error_count += 1;
                            warn!(storage_id = %storage.id, error = %err, "discovery error");
                        }
                        PipelineMsg::Unchanged(file_id) => {
                            summary.files_skipped += 1;
                            unchanged_batch.push(file_id);
                            if unchanged_batch.len() >= unchanged_batch_cap {
                                db.touch_unchanged_files(&unchanged_batch, scan_run_id)?;
                                unchanged_batch.clear();
                            }
                        }
                        PipelineMsg::ProcessError(err) => {
                            summary.error_count += 1;
                            processed_total += 1;
                            processed_since_cooldown += 1;
                            warn!(storage_id = %storage.id, error = %err, "file processing error");
                        }
                        PipelineMsg::Processed(input_box, bytes) => {
                            let input = *input_box;
                            summary.bytes_hashed += bytes;
                            if export_jsonl {
                                let rec = ScanManifestRecord {
                                    storage_id: input.storage_id.clone(),
                                    rel_path: input.rel_path.clone(),
                                    file_name: input.file_name.clone(),
                                    file_stem: input.file_stem.clone(),
                                    ext: input.ext.clone(),
                                    byte_size: input.byte_size,
                                    mtime_ns: input.mtime_ns,
                                    ctime_ns: input.ctime_ns,
                                    media_kind: input.media_kind,
                                    format: input.format.clone(),
                                    hash_algo: input.hash_algo,
                                    hash_hex: input.hash_hex.clone(),
                                    partial_hash: input.partial_hash.clone(),
                                    metadata: input.metadata.clone(),
                                };
                                println!("{}", serde_json::to_string(&rec)?);
                            }
                            batch_inputs.push(input);
                            processed_total += 1;
                            processed_since_cooldown += 1;

                            if batch_inputs.len() >= batch_size {
                                let (added, updated) =
                                    db.upsert_scanned_batch(&batch_inputs, scan_run_id)?;
                                summary.files_added += added;
                                summary.files_updated += updated;
                                batch_inputs.clear();
                            }
                        }
                    }

                    if emit_plain_progress && last_progress_emit.elapsed() >= Duration::from_secs(2)
                    {
                        last_progress_emit = Instant::now();
                        let seen = discovered_counter.load(Ordering::Relaxed);
                        let done_bytes = bytes_counter.load(Ordering::Relaxed);
                        let secs = proc_started.elapsed().as_secs_f64().max(0.001);
                        let mb_s = (done_bytes as f64 / 1_000_000.0) / secs;
                        eprintln!(
                            "[scan {storage_pos}/{total_targets}] {}: 走査 {} 件 (未変更スキップ: {} / 新規・更新処理: {} / ハッシュ済: {}, {:.1} MB/s)",
                            storage.id,
                            seen,
                            summary.files_skipped,
                            processed_total,
                            human_bytes(done_bytes),
                            mb_s
                        );
                    }

                    if cooldown_enabled && processed_since_cooldown >= cooldown_every {
                        if !batch_inputs.is_empty() {
                            let (added, updated) =
                                db.upsert_scanned_batch(&batch_inputs, scan_run_id)?;
                            summary.files_added += added;
                            summary.files_updated += updated;
                            batch_inputs.clear();
                        }
                        if !unchanged_batch.is_empty() {
                            db.touch_unchanged_files(&unchanged_batch, scan_run_id)?;
                            unchanged_batch.clear();
                        }
                        processed_since_cooldown = 0;

                        let more_pending = !walker_done_ref.load(Ordering::Acquire)
                            || in_flight_ref.load(Ordering::Acquire) > 0;
                        if more_pending {
                            gate_ref.pause();
                            pb_ref.set_message(format!(
                                "cooling down {}s ({} done)",
                                cooldown_secs,
                                human_bytes(summary.bytes_hashed)
                            ));
                            info!(
                                storage_id = %storage.id,
                                processed = processed_total,
                                cooldown_secs,
                                "batch committed; pausing pipeline for cooldown"
                            );
                            thread::sleep(Duration::from_secs(cooldown_secs));
                            gate_ref.resume();
                        }
                    }
                }

                if !unchanged_batch.is_empty() {
                    db.touch_unchanged_files(&unchanged_batch, scan_run_id)?;
                }
                if !batch_inputs.is_empty() {
                    let (added, updated) = db.upsert_scanned_batch(&batch_inputs, scan_run_id)?;
                    summary.files_added += added;
                    summary.files_updated += updated;
                }
                Ok(())
            })();

            if drain_res.is_err() {
                gate_ref.stop();
            }
            drain_res
        });

        scan_pb.finish_and_clear();
        pipeline_result?;
        summary.files_scanned = discovered_counter.load(Ordering::Relaxed);

        if !truncated_by_max_files.load(Ordering::Acquire) {
            summary.files_missing = db.mark_unseen_as_missing(&storage.id, scan_run_id)?;
        }
        let needs_post_sweep =
            mode == "full" || summary.files_added > 0 || summary.files_updated > 0;
        let (pair_report, sidecar_report) = if needs_post_sweep {
            let pr = db.pair_raw_jpeg_assets(&storage.id)?;
            let sr = db.link_sidecar_files(&storage.id)?;
            (pr, sr)
        } else {
            (Default::default(), Default::default())
        };
        summary.raw_jpeg_merged = pair_report.pairs_merged;
        db.finish_scan_run(&summary, None)?;

        if !quiet {
            eprintln!(
                "[scan {storage_pos}/{total_targets}] {} 完了 ({:.1}s): 走査 {} / 追加 {} / 更新 {} / スキップ {} / missing {}",
                storage.id,
                started.elapsed().as_secs_f64(),
                summary.files_scanned,
                summary.files_added,
                summary.files_updated,
                summary.files_skipped,
                summary.files_missing
            );
        }

        info!(
            storage_id = %storage.id,
            elapsed_ms = started.elapsed().as_millis(),
            scanned = summary.files_scanned,
            added = summary.files_added,
            updated = summary.files_updated,
            skipped = summary.files_skipped,
            missing = summary.files_missing,
            raw_jpeg_merged = summary.raw_jpeg_merged,
            sidecars_linked = sidecar_report.linked,
            "scan completed"
        );
        summaries.push(summary);
    }

    if !export_jsonl
        && summaries
            .iter()
            .any(|s| s.files_added + s.files_updated + s.files_missing + s.raw_jpeg_merged > 0)
    {
        refresh_summaries_with_spinner(&db, quiet);
    }

    if !export_jsonl {
        match format {
            OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&summaries)?),
            OutputFormat::Jsonl => {
                for s in &summaries {
                    println!("{}", serde_json::to_string(s)?);
                }
            }
            OutputFormat::Text => {
                for s in &summaries {
                    println!(
                        "[{}] mode={} scanned={} added={} updated={} skipped={} missing={} paired={} hashed={} errors={}",
                        s.storage_id,
                        s.mode,
                        s.files_scanned,
                        s.files_added,
                        s.files_updated,
                        s.files_skipped,
                        s.files_missing,
                        s.raw_jpeg_merged,
                        human_bytes(s.bytes_hashed),
                        s.error_count,
                    );
                }
            }
        }
    }

    Ok(())
}

fn cmd_export_manifest(
    config_path: &Path,
    storage_id: &str,
    output_path: Option<&Path>,
    format: OutputFormat,
) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    let db = Database::open(&cfg.general.db_path)?;

    let exported = match output_path {
        Some(path) => {
            let file = File::create(path)
                .with_context(|| format!("failed to create manifest file: {}", path.display()))?;
            let mut writer = BufWriter::new(file);
            let count = db.stream_storage_manifest(storage_id, |rec| {
                let line = serde_json::to_string(&rec).map_err(io::Error::other)?;
                writeln!(writer, "{line}")
            })?;
            writer.flush()?;
            count
        }
        None => {
            let stdout = io::stdout();
            let mut writer = BufWriter::new(stdout.lock());
            let _count = db.stream_storage_manifest(storage_id, |rec| {
                let line = serde_json::to_string(&rec).map_err(io::Error::other)?;
                writeln!(writer, "{line}")
            })?;
            writer.flush()?;
            return Ok(());
        }
    };

    #[derive(Serialize)]
    struct ExportSummary {
        storage_id: String,
        output_path: String,
        records_exported: u64,
    }

    let summary = ExportSummary {
        storage_id: storage_id.to_string(),
        output_path: output_path
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
        records_exported: exported,
    };

    match format {
        OutputFormat::Json | OutputFormat::Jsonl => {
            println!("{}", serde_json::to_string_pretty(&summary)?);
        }
        OutputFormat::Text => {
            println!(
                "Exported {} records for storage '{}' -> {}",
                summary.records_exported, summary.storage_id, summary.output_path
            );
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cmd_emit_manifest(
    config_path: &Path,
    source: &Path,
    storage_id: &str,
    output_path: Option<&Path>,
    native_exif: bool,
    cooldown_every: usize,
    cooldown_secs: u64,
    max_files: Option<usize>,
    state_cache: Option<PathBuf>,
    changed_since: Option<&str>,
    format: OutputFormat,
) -> Result<()> {
    validate_emit_root(source).map_err(|e| anyhow::anyhow!(e))?;
    let changed_since_ns = match changed_since {
        Some(raw) => Some(
            wing_photovault_core::manifest_emit::parse_changed_since_ns(raw)
                .map_err(|e| anyhow::anyhow!(e))?,
        ),
        None => None,
    };
    let cfg = load_config_or_default(config_path)?;
    let opts = EmitManifestOptions {
        storage_id: storage_id.to_string(),
        root: source.to_path_buf(),
        hash_algo: cfg.hash.algorithm,
        partial_hash: cfg.hash.partial_hash_enabled,
        native_exif,
        follow_symlinks: cfg.scan.follow_symlinks,
        exclude_paths: Vec::new(),
        cooldown_every,
        cooldown_secs,
        max_files,
        allowed_exts: Some(cfg.normalized_extensions()),
        state_cache,
        changed_since_ns,
    };

    let mut last_report = Instant::now();
    let summary = match output_path {
        Some(path) => {
            let file = File::create(path)
                .with_context(|| format!("failed to create manifest file: {}", path.display()))?;
            let mut writer = BufWriter::new(file);
            emit_manifest_jsonl(&opts, &mut writer, |p| {
                if (p.emitted > 0 && p.emitted.is_multiple_of(1000))
                    || last_report.elapsed() >= Duration::from_secs(5)
                {
                    eprintln!(
                        "scanned={} emitted={} skipped={} ({})",
                        p.scanned,
                        p.emitted,
                        p.skipped,
                        human_bytes(p.bytes_hashed)
                    );
                    last_report = Instant::now();
                }
            })?
        }
        None => {
            let stdout = io::stdout();
            let mut writer = BufWriter::new(stdout.lock());
            let _ = emit_manifest_jsonl(&opts, &mut writer, |_| {})?;
            return Ok(());
        }
    };

    match format {
        OutputFormat::Json | OutputFormat::Jsonl => {
            println!("{}", serde_json::to_string_pretty(&summary)?);
        }
        OutputFormat::Text => {
            println!(
                "Emitted {} records ({}, errors={}, {:.2}s) for '{}' -> {}",
                summary.files_emitted,
                human_bytes(summary.bytes_hashed),
                summary.errors,
                summary.elapsed_ms as f64 / 1000.0,
                summary.storage_id,
                output_path
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default()
            );
        }
    }
    Ok(())
}

fn cmd_import_manifest(
    config_path: &Path,
    input_path: &Path,
    storage_override: Option<&str>,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;

    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    let mut db = Database::open(&cfg.general.db_path)?;
    db.upsert_host(&cfg.host.id, &cfg.host.name, current_host_os())?;

    let (mut reader, total_bytes): (Box<dyn BufRead>, u64) = if input_path == Path::new("-") {
        (Box::new(BufReader::new(io::stdin())), 0)
    } else {
        let file = File::open(input_path)
            .with_context(|| format!("failed to open manifest file: {}", input_path.display()))?;
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        (Box::new(BufReader::new(file)), len)
    };
    let batch_size = cfg.performance.db_batch_size.max(1);

    let pb = if quiet || total_bytes == 0 {
        ProgressBar::hidden()
    } else {
        let p = ProgressBar::with_draw_target(Some(total_bytes), ProgressDrawTarget::stderr());
        p.set_style(
            ProgressStyle::with_template(
                "[{elapsed_precise}] [{bar:24.cyan/blue}] {bytes}/{total_bytes} ({percent}%) {msg} ETA {eta}",
            )
            .unwrap_or_else(|_| ProgressStyle::default_bar())
            .progress_chars("=> "),
        );
        p
    };
    let started = Instant::now();
    let mut bytes_read: u64 = 0;

    let mut line = String::new();
    let mut line_no: u64 = 0;
    let mut total_read: u64 = 0;
    let mut total_added: u64 = 0;
    let mut total_updated: u64 = 0;
    let mut total_rejected: u64 = 0;
    let mut batches: std::collections::HashMap<String, Vec<UpsertFileInput>> =
        std::collections::HashMap::new();
    let mut scan_runs: std::collections::HashMap<String, i64> = std::collections::HashMap::new();

    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        bytes_read += n as u64;
        line_no += 1;
        if line.len() > MAX_LINE_BYTES {
            warn!(line_no, "manifest line exceeds size limit; rejecting");
            total_rejected += 1;
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let mut rec: ScanManifestRecord = match serde_json::from_str(trimmed) {
            Ok(r) => r,
            Err(err) => {
                warn!(line_no, error = %err, "failed to parse manifest JSONL line");
                total_rejected += 1;
                continue;
            }
        };
        if let Some(override_id) = storage_override {
            rec.storage_id = override_id.to_string();
        }
        if let Err(reason) = rec.validate() {
            warn!(line_no, reason = %reason, "rejected invalid manifest record");
            total_rejected += 1;
            continue;
        }
        if let Some(meta) = rec.metadata.as_mut() {
            apply_lens_aliases(meta, &cfg.exif.lens_aliases);
        }

        let Some(storage_cfg) = cfg.storages.iter().find(|s| s.id == rec.storage_id) else {
            anyhow::bail!(
                "manifest references storage_id '{}' which is not configured in {} (use --storage to map it)",
                rec.storage_id,
                config_path.display()
            );
        };

        let run_id = if let Some(&rid) = scan_runs.get(&storage_cfg.id) {
            rid
        } else {
            let status = if storage_cfg.root.exists() {
                StorageStatus::Online
            } else {
                StorageStatus::Offline
            };
            db.upsert_storage(storage_cfg, &cfg.host.id, status)?;
            let rid = db.start_scan_run(&storage_cfg.id, "manifest-import")?;
            scan_runs.insert(storage_cfg.id.clone(), rid);
            rid
        };

        let file_role = if is_sidecar_extension(&rec.ext) {
            FileRole::Sidecar
        } else {
            storage_cfg.tier.default_file_role()
        };
        let input = UpsertFileInput {
            storage_id: storage_cfg.id.clone(),
            rel_path: rec.rel_path,
            file_name: rec.file_name,
            file_stem: rec.file_stem,
            ext: rec.ext,
            byte_size: rec.byte_size,
            mtime_ns: rec.mtime_ns,
            ctime_ns: rec.ctime_ns,
            media_kind: rec.media_kind,
            format: rec.format,
            role: file_role,
            hash_algo: rec.hash_algo,
            hash_hex: rec.hash_hex,
            partial_hash: rec.partial_hash,
            metadata: rec.metadata,
        };
        total_read += 1;

        let entry = batches.entry(storage_cfg.id.clone()).or_default();
        entry.push(input);
        if entry.len() >= batch_size {
            let to_flush = std::mem::take(entry);
            let (added, updated) = db.upsert_scanned_batch(&to_flush, run_id)?;
            total_added += added;
            total_updated += updated;
            let elapsed = started.elapsed().as_secs_f64().max(0.001);
            let rate = (total_read as f64 / elapsed) as u64;
            pb.set_position(bytes_read.min(total_bytes));
            pb.set_message(format!(
                "{total_read} recs (add={total_added} upd={total_updated} {rate}/s)"
            ));
        } else if line_no.is_multiple_of(512) {
            pb.set_position(bytes_read.min(total_bytes));
        }
    }

    pb.set_position(total_bytes);
    let mut total_paired: u64 = 0;
    for (storage_id, items) in batches {
        let run_id = *scan_runs.get(&storage_id).unwrap();
        if !items.is_empty() {
            let (added, updated) = db.upsert_scanned_batch(&items, run_id)?;
            total_added += added;
            total_updated += updated;
        }
        pb.set_message(format!(
            "pairing RAW+JPEG & sidecars for [{storage_id}] ({total_read} recs)..."
        ));
        let pair_rep = db.pair_raw_jpeg_assets(&storage_id)?;
        let _ = db.link_sidecar_files(&storage_id)?;
        total_paired += pair_rep.pairs_merged;

        let summary = ScanRunSummary {
            scan_run_id: run_id,
            storage_id: storage_id.clone(),
            mode: "manifest-import".to_string(),
            status: "completed".to_string(),
            files_scanned: total_read,
            files_added: total_added,
            files_updated: total_updated,
            raw_jpeg_merged: pair_rep.pairs_merged,
            error_count: total_rejected,
            ..Default::default()
        };
        db.finish_scan_run(&summary, None)?;
    }
    pb.finish_and_clear();
    if total_added + total_updated > 0 {
        refresh_summaries_with_spinner(&db, quiet);
    }

    #[derive(Serialize)]
    struct ImportSummary {
        input_path: String,
        records_read: u64,
        files_added: u64,
        files_updated: u64,
        raw_jpeg_merged: u64,
        records_rejected: u64,
    }

    let summary = ImportSummary {
        input_path: input_path.to_string_lossy().into_owned(),
        records_read: total_read,
        files_added: total_added,
        files_updated: total_updated,
        raw_jpeg_merged: total_paired,
        records_rejected: total_rejected,
    };

    match format {
        OutputFormat::Json | OutputFormat::Jsonl => {
            println!("{}", serde_json::to_string_pretty(&summary)?);
        }
        OutputFormat::Text => {
            println!(
                "Imported manifest {}: read={} added={} updated={} paired={} rejected={}",
                summary.input_path,
                summary.records_read,
                summary.files_added,
                summary.files_updated,
                summary.raw_jpeg_merged,
                summary.records_rejected
            );
        }
    }
    Ok(())
}

fn cmd_normalize_lenses(config_path: &Path, dry_run: bool, format: OutputFormat) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    let mut db = if dry_run {
        if !cfg.general.db_path.exists() {
            anyhow::bail!(
                "database does not exist (dry-run will not create it): {}",
                cfg.general.db_path.display()
            );
        }
        Database::open_read_only(&cfg.general.db_path)?
    } else {
        Database::open(&cfg.general.db_path)?
    };

    let report = db.reapply_lens_aliases(&cfg.exif.lens_aliases, dry_run)?;
    if !dry_run && (report.assets_updated + report.contents_updated > 0) {
        refresh_summaries_with_spinner(&db, false);
    }

    match format {
        OutputFormat::Json | OutputFormat::Jsonl => {
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        OutputFormat::Text => {
            let prefix = if report.dry_run { "[dry-run] " } else { "" };
            let verb = if report.dry_run {
                "would update"
            } else {
                "updated"
            };
            println!(
                "{prefix}Normalized lenses (aliases={}): {verb} assets={} contents={}",
                report.aliases_configured, report.assets_updated, report.contents_updated
            );
            for ch in &report.changes {
                println!(
                    "  - {:?} ({} -> {}): assets={} contents={}",
                    ch.raw_lens,
                    ch.previous_lens.as_deref().unwrap_or("(null)"),
                    ch.normalized_lens.as_deref().unwrap_or("(null)"),
                    ch.assets_affected,
                    ch.contents_affected
                );
            }
        }
    }
    Ok(())
}

#[derive(Debug, Serialize)]
struct DerivativeUnlinkReport {
    dry_run: bool,
    file_id: i64,
    storage_id: String,
    rel_path: String,
    old_asset_id: i64,
    new_asset_id: Option<i64>,
}

fn cmd_derivatives(
    config_path: &Path,
    args: &DerivativesArgs,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let action_count = usize::from(args.list)
        + usize::from(args.candidates)
        + usize::from(args.link)
        + usize::from(args.unlink);
    if action_count > 1 {
        anyhow::bail!(
            "specify at most one of `--list`, `--candidates`, `--link`, or `--unlink`"
        );
    }

    let (resolved_storage, resolved_path) = resolve_storage_and_path_target(
        config_path,
        args.target.as_deref(),
        None,
        None,
    )?;

    if args.unlink {
        return cmd_derivatives_unlink(
            config_path,
            resolved_storage.as_deref(),
            resolved_path.as_deref(),
            args.file_id,
            args.dry_run,
            quiet,
            format,
        );
    }

    if args.candidates || args.link {
        let captured_from = args
            .since
            .clone()
            .or_else(|| args.year.map(|y| format!("{y:04}")));
        let captured_to = args
            .until
            .clone()
            .or_else(|| args.year.map(|y| format!("{y:04}")));
        return cmd_link_derivatives(
            config_path,
            DerivativeLinkOptions {
                dry_run: args.candidates || args.dry_run,
                storage_id: resolved_storage,
                path_prefix: resolved_path,
                path_contains: args.path_contains.clone(),
                include_jpeg_to_jpeg: !args.raw_only,
                min_confidence: args.min_confidence.into(),
                exact_confidence: args.confidence.map(Into::into),
                evidence_contains: args.evidence.clone(),
                captured_from,
                captured_to,
            },
            args.limit,
            quiet,
            format,
        );
    }

    // Default or `-l/--list`: list currently linked exported derivatives
    let from_date = args
        .since
        .as_deref()
        .or_else(|| args.year.map(|_| ""))
        .and_then(|_| {
            args.since
                .clone()
                .or_else(|| args.year.map(|y| format!("{y:04}")))
                .map(|s| normalize_cli_date_from(&s))
        });
    let to_date = args
        .until
        .clone()
        .or_else(|| args.year.map(|y| format!("{y:04}")))
        .map(|s| normalize_cli_date_to(&s));

    cmd_derivatives_list(
        config_path,
        resolved_storage,
        resolved_path,
        args.path_contains.clone(),
        from_date,
        to_date,
        args.limit,
        quiet,
        format,
    )
}

#[derive(Debug, Serialize)]
struct LinkedDerivativeFileItem {
    file_id: i64,
    storage_id: String,
    rel_path: String,
    full_path: String,
    format: String,
    byte_size: i64,
    extra_copies: usize,
}

#[derive(Debug, Serialize)]
struct LinkedDerivativeGroup {
    asset_id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    captured_at: Option<String>,
    originals: Vec<LinkedDerivativeFileItem>,
    derivatives: Vec<LinkedDerivativeFileItem>,
}

#[derive(Debug, Serialize)]
struct LinkedDerivativesReport {
    total_assets: usize,
    returned_assets: usize,
    groups: Vec<LinkedDerivativeGroup>,
}

#[allow(clippy::too_many_arguments)]
fn cmd_derivatives_list(
    config_path: &Path,
    storage_id: Option<String>,
    path_prefix: Option<String>,
    path_contains: Option<String>,
    from_date: Option<String>,
    to_date: Option<String>,
    limit: usize,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }
    let db = Database::open_read_only(&cfg.general.db_path)?;
    let storage_map: std::collections::HashMap<&str, &StorageConfig> = cfg
        .storages
        .iter()
        .map(|s| (s.id.as_str(), s))
        .collect();

    let sp = start_spinner(quiet, "紐付け済み派生物一覧を集計中...");
    let exported_rows = db.find(&FindFilter {
        storage_id,
        path_prefix,
        path_contains,
        from_date,
        to_date,
        role: Some("exported".to_string()),
        presence: Some("present".to_string()),
        limit: None,
        ..Default::default()
    })?;

    // Preserve newest-first asset order while deduplicating across backup storages
    let mut ordered_assets: Vec<(i64, Option<String>)> = Vec::new();
    let mut seen_assets: std::collections::HashSet<i64> = std::collections::HashSet::new();
    for r in &exported_rows {
        if let Some(aid) = r.asset_id {
            if seen_assets.insert(aid) {
                ordered_assets.push((aid, r.captured_at.clone()));
            }
        }
    }

    let total_assets = ordered_assets.len();
    let show_count = if limit == 0 {
        total_assets
    } else {
        limit.min(total_assets)
    };

    let storage_rank = |sid: &str| -> (u8, i32) {
        match storage_map.get(sid) {
            Some(st) => {
                let is_backup = u8::from(
                    st.tier == StorageTier::Backup || st.backup_mode != BackupMode::None,
                );
                let prio = st.effective_priority();
                (is_backup, -prio)
            }
            None => (2, 0),
        }
    };
    let resolve_full_path = |sid: &str, rel_path: &str| -> String {
        storage_map
            .get(sid)
            .map(|st| {
                st.root
                    .join(rel_path.replace('/', std::path::MAIN_SEPARATOR_STR))
                    .display()
                    .to_string()
            })
            .unwrap_or_else(|| fmt_vault_path(sid, rel_path))
    };

    let collapse_copies = |mut files: Vec<wing_photovault_db::FindRow>| -> Vec<LinkedDerivativeFileItem> {
        files.sort_by(|a, b| {
            storage_rank(&a.storage_id)
                .cmp(&storage_rank(&b.storage_id))
                .then_with(|| a.rel_path.cmp(&b.rel_path))
                .then_with(|| a.file_id.cmp(&b.file_id))
        });
        // Group identical copies across storages (same filename + format + byte_size within the same asset & role)
        // so backup replicas collapse into `[+N copies]`.
        let mut by_key: Vec<(String, Vec<wing_photovault_db::FindRow>)> = Vec::new();
        for f in files {
            let fname = f
                .rel_path
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(&f.rel_path)
                .to_ascii_lowercase();
            let key = format!("{fname}|{}|{}", f.format, f.byte_size);
            if let Some((_, bucket)) = by_key.iter_mut().find(|(k, _)| *k == key) {
                bucket.push(f);
            } else {
                by_key.push((key, vec![f]));
            }
        }
        by_key
            .into_iter()
            .map(|(_, bucket)| {
                let extra_copies = bucket.len().saturating_sub(1);
                let rep = &bucket[0];
                LinkedDerivativeFileItem {
                    file_id: rep.file_id,
                    storage_id: rep.storage_id.clone(),
                    rel_path: rep.rel_path.clone(),
                    full_path: resolve_full_path(&rep.storage_id, &rep.rel_path),
                    format: rep.format.clone(),
                    byte_size: rep.byte_size,
                    extra_copies,
                }
            })
            .collect()
    };

    let mut groups: Vec<LinkedDerivativeGroup> = Vec::with_capacity(show_count);
    for (aid, captured_at) in ordered_assets.into_iter().take(show_count) {
        let asset_files = db.find(&FindFilter {
            asset_id: Some(aid),
            presence: Some("present".to_string()),
            limit: None,
            ..Default::default()
        })?;
        let mut orig_rows = Vec::new();
        let mut exp_rows = Vec::new();
        for f in asset_files {
            if f.role.eq_ignore_ascii_case("exported") {
                exp_rows.push(f);
            } else if !f.role.eq_ignore_ascii_case("sidecar") {
                orig_rows.push(f);
            }
        }
        groups.push(LinkedDerivativeGroup {
            asset_id: aid,
            captured_at,
            originals: collapse_copies(orig_rows),
            derivatives: collapse_copies(exp_rows),
        });
    }
    sp.finish_and_clear();

    let report = LinkedDerivativesReport {
        total_assets,
        returned_assets: groups.len(),
        groups,
    };

    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        OutputFormat::Jsonl => {
            for g in &report.groups {
                println!("{}", serde_json::to_string(g)?);
            }
        }
        OutputFormat::Text => {
            if report.groups.is_empty() {
                println!("No linked derivative files (`role = exported`) found.");
                println!("Tip: Run `wingpv derivatives --candidates` to preview linkable JPEG derivatives.");
            } else {
                println!(
                    "Linked Derivatives: {} assets (showing {})",
                    report.total_assets, report.returned_assets
                );
                for (idx, g) in report.groups.iter().enumerate() {
                    println!(
                        "\n[{}] asset #{} ({})",
                        idx + 1,
                        g.asset_id,
                        g.captured_at.as_deref().unwrap_or("-")
                    );
                    if g.originals.is_empty() {
                        println!("  - [original] (no present original file found)");
                    } else {
                        for o in &g.originals {
                            let copies = if o.extra_copies > 0 {
                                format!("  [+{} copies]", o.extra_copies)
                            } else {
                                String::new()
                            };
                            println!(
                                "  - [original] {} ({}){}",
                                fmt_vault_path(&o.storage_id, &o.rel_path),
                                human_bytes(o.byte_size.max(0) as u64),
                                copies
                            );
                        }
                    }
                    for d in &g.derivatives {
                        let copies = if d.extra_copies > 0 {
                            format!("  [+{} copies]", d.extra_copies)
                        } else {
                            String::new()
                        };
                        println!(
                            "  - [exported] {} ({}, file #{}){}",
                            fmt_vault_path(&d.storage_id, &d.rel_path),
                            human_bytes(d.byte_size.max(0) as u64),
                            d.file_id,
                            copies
                        );
                    }
                }
                println!(
                    "\nTip: Use `wingpv derivatives <storage>:/<rel_path> --unlink -n` (or `--file-id <ID>`) to unlink a mis-linked derivative."
                );
            }
        }
    }
    Ok(())
}

fn cmd_derivatives_unlink(
    config_path: &Path,
    storage_id: Option<&str>,
    rel_path: Option<&str>,
    file_id: Option<i64>,
    dry_run: bool,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }
    let mut db = if dry_run {
        Database::open_read_only(&cfg.general.db_path)?
    } else {
        Database::open(&cfg.general.db_path)?
    };

    let (target_file_id, st_id, rel, old_asset_id) = if let Some(fid) = file_id {
        let row = db
            .find(&FindFilter {
                role: Some("exported".to_string()),
                presence: Some("present".to_string()),
                limit: None,
                ..Default::default()
            })?
            .into_iter()
            .find(|r| r.file_id == fid)
            .with_context(|| {
                format!(
                    "present exported derivative file #{fid} not found (only `role = 'exported'` present files can be unlinked)"
                )
            })?;
        (
            row.file_id,
            row.storage_id,
            row.rel_path,
            row.asset_id
                .with_context(|| format!("file #{} has no parent asset_id", row.file_id))?,
        )
    } else {
        let st = storage_id.context(
            "`derivatives --unlink` requires `<storage>:<rel_path>` or `--file-id <ID>`",
        )?;
        let rp = rel_path.context(
            "`derivatives --unlink` requires `<storage>:/<rel_path>` or `--file-id <ID>`",
        )?;
        let detail = db
            .get_file_conflict_detail(st, rp)?
            .with_context(|| format!("file '{}' not found in catalog", fmt_vault_path(st, rp)))?;
        if detail.presence != "present" {
            anyhow::bail!(
                "file '{}' is not present (presence={})",
                fmt_vault_path(st, rp),
                detail.presence
            );
        }
        if detail.role != "exported" {
            anyhow::bail!(
                "file '{}' is not a linked derivative (role={}); only `role = 'exported'` files can be unlinked",
                fmt_vault_path(st, rp),
                detail.role
            );
        }
        let aid = detail
            .asset_id
            .with_context(|| format!("file '{}' has no parent asset_id", fmt_vault_path(st, rp)))?;
        (detail.file_id, detail.storage_id, detail.rel_path, aid)
    };

    let report = if dry_run {
        DerivativeUnlinkReport {
            dry_run: true,
            file_id: target_file_id,
            storage_id: st_id,
            rel_path: rel,
            old_asset_id,
            new_asset_id: None,
        }
    } else {
        let (old_aid, new_aid, unlinked_st, unlinked_rel) =
            db.unlink_derivative_file(target_file_id)?;
        let op_group_id = format!("unlink-derivative-{}", chrono::Utc::now().timestamp_millis());
        let jid = db.insert_journal_entry(&JournalEntryInput {
            op_group_id,
            op_type: "unlink_derivative".to_string(),
            state: "committed".to_string(),
            host_id: Some(cfg.host.id.clone()),
            asset_id: Some(new_aid),
            file_id: Some(target_file_id),
            src_storage_id: Some(unlinked_st.clone()),
            src_rel_path: Some(unlinked_rel.clone()),
            dst_storage_id: None,
            dst_rel_path: None,
            expected_algo: None,
            expected_hash: None,
            actual_hash: None,
            byte_size: None,
            error_message: Some(format!(
                "unlinked file #{target_file_id} from asset #{old_aid} -> new asset #{new_aid}"
            )),
        })?;
        let _ = jid;
        refresh_summaries_with_spinner(&db, quiet);
        DerivativeUnlinkReport {
            dry_run: false,
            file_id: target_file_id,
            storage_id: unlinked_st,
            rel_path: unlinked_rel,
            old_asset_id: old_aid,
            new_asset_id: Some(new_aid),
        }
    };

    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&report)?),
        OutputFormat::Jsonl => println!("{}", serde_json::to_string(&report)?),
        OutputFormat::Text => {
            if report.dry_run {
                println!(
                    "[dry-run] Would unlink derivative file #{} ({}) from asset #{} into a new independent original Asset (DB-only).",
                    report.file_id,
                    fmt_vault_path(&report.storage_id, &report.rel_path),
                    report.old_asset_id
                );
            } else {
                println!(
                    "Unlinked derivative file #{} ({}) from asset #{} -> new independent Asset #{} (role=original, DB-only).",
                    report.file_id,
                    fmt_vault_path(&report.storage_id, &report.rel_path),
                    report.old_asset_id,
                    report.new_asset_id.unwrap_or_default()
                );
            }
        }
    }
    Ok(())
}

fn cmd_link_derivatives(
    config_path: &Path,
    opts: DerivativeLinkOptions,
    limit: usize,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }

    let report = if opts.dry_run {
        let db = Database::open_read_only(&cfg.general.db_path)?;
        let sp = start_spinner(quiet, "派生物 JPEG の一致候補を解析中...");
        let res = db.plan_derivative_jpegs(&opts);
        sp.finish_and_clear();
        res?
    } else {
        let mut db = Database::open(&cfg.general.db_path)?;
        let sp = start_spinner(quiet, "派生物 JPEG の紐付けを解析・適用中...");
        let res = db.link_derivative_jpegs(&opts);
        sp.finish_and_clear();
        let rep = res?;
        if !rep.matches.is_empty() {
            refresh_summaries_with_spinner(&db, quiet);
        }
        rep
    };

    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        OutputFormat::Jsonl => {
            for m in &report.matches {
                println!("{}", serde_json::to_string(m)?);
            }
        }
        OutputFormat::Text => {
            let prefix = if report.dry_run { "[dry-run] " } else { "" };
            let verb = if report.dry_run {
                "would link"
            } else {
                "linked"
            };
            let conf_filtered_note = if report.filtered_by_confidence > 0 {
                format!("  filtered_by_confidence={}", report.filtered_by_confidence)
            } else {
                String::new()
            };
            let ev_filtered_note = if report.filtered_by_evidence > 0 {
                format!("  filtered_by_evidence={}", report.filtered_by_evidence)
            } else {
                String::new()
            };
            println!(
                "{prefix}Derivative JPEG linking: scanned_jpeg_assets={}  {verb}={} assets ({} files){}{}  ambiguous_skipped={}",
                report.scanned_jpeg_assets,
                report.linked_assets,
                report.linked_files,
                conf_filtered_note,
                ev_filtered_note,
                report.ambiguous_skipped
            );
            if !report.by_confidence.is_empty() {
                println!("\nBy Confidence:");
                for (key, desc) in [
                    ("high", "WPV ID / serial / ts+subsec+model+stem"),
                    ("medium", "ts+model / ts+subsec+stem (no-serial)"),
                    ("low", "EXIF stripped: ts+stem / ts+unique only (review recommended)"),
                ] {
                    if let Some(cnt) = report.by_confidence.get(key) {
                        println!("  - {:<6} {:>8}  ({})", key, cnt, desc);
                    }
                }
                if report.dry_run
                    && opts.exact_confidence.is_none()
                    && (report.by_confidence.contains_key("medium")
                        || report.by_confidence.contains_key("low"))
                {
                    println!(
                        "  Tip: `--min-confidence high` で確証・高のみ一括適用、`--confidence low` で要確認分のみ抽出できます。"
                    );
                }
            }
            if !report.by_evidence.is_empty() {
                println!("\nBy Evidence:");
                let mut ev_rows: Vec<(&String, &u64)> = report.by_evidence.iter().collect();
                let tier_rank = |k: &str| -> u8 {
                    if k.starts_with("[HIGH]") {
                        0
                    } else if k.starts_with("[MED]") {
                        1
                    } else {
                        2
                    }
                };
                ev_rows.sort_by(|(ka, ca), (kb, cb)| {
                    tier_rank(ka)
                        .cmp(&tier_rank(kb))
                        .then_with(|| cb.cmp(ca))
                        .then_with(|| ka.cmp(kb))
                });
                for (ev, cnt) in ev_rows {
                    println!("  - {:<48} {:>8}", ev, cnt);
                }
            }
            if !report.matches.is_empty() {
                let show_n = if limit == 0 {
                    report.matches.len()
                } else {
                    limit.min(report.matches.len())
                };
                // When truncating across multiple tiers, prioritize showing low/medium samples
                // alongside high samples so lower-confidence matches are never hidden.
                let mut sample_rows: Vec<&wing_photovault_db::DerivativeMatchRow> =
                    Vec::with_capacity(show_n);
                if show_n >= report.matches.len() {
                    sample_rows.extend(report.matches.iter());
                } else {
                    let lows: Vec<_> = report
                        .matches
                        .iter()
                        .filter(|m| m.confidence == DerivativeConfidence::Low)
                        .collect();
                    let meds: Vec<_> = report
                        .matches
                        .iter()
                        .filter(|m| m.confidence == DerivativeConfidence::Medium)
                        .collect();
                    let highs: Vec<_> = report
                        .matches
                        .iter()
                        .filter(|m| m.confidence == DerivativeConfidence::High)
                        .collect();
                    let non_empty_tiers = usize::from(!lows.is_empty())
                        + usize::from(!meds.is_empty())
                        + usize::from(!highs.is_empty());
                    if non_empty_tiers <= 1 {
                        sample_rows.extend(report.matches.iter().take(show_n));
                    } else {
                        let base = (show_n / non_empty_tiers).max(1);
                        let mut take_low = lows.len().min(base);
                        let mut take_med = meds.len().min(base);
                        let mut take_high = highs.len().min(base);
                        let mut rem = show_n.saturating_sub(take_low + take_med + take_high);
                        for (avail, taken) in [
                            (lows.len(), &mut take_low),
                            (meds.len(), &mut take_med),
                            (highs.len(), &mut take_high),
                        ] {
                            let add = (avail - *taken).min(rem);
                            *taken += add;
                            rem -= add;
                        }
                        sample_rows.extend(lows.into_iter().take(take_low));
                        sample_rows.extend(meds.into_iter().take(take_med));
                        sample_rows.extend(highs.into_iter().take(take_high));
                    }
                }
                println!(
                    "\nMatched Derivatives (showing {} of {}):",
                    sample_rows.len(),
                    report.matches.len()
                );
                for m in sample_rows {
                    println!(
                        "  - [{} | {}] {}  ->  {}  (asset #{}, {})",
                        m.confidence.short_label().trim(),
                        m.evidence,
                        m.derivative_path,
                        m.target_path,
                        m.target_asset_id,
                        m.captured_at
                    );
                }
            }
            if !report.ambiguous_samples.is_empty() {
                println!(
                    "\nAmbiguous Skipped (Fail Closed, showing {} of {}):",
                    report.ambiguous_samples.len(),
                    report.ambiguous_skipped
                );
                for a in &report.ambiguous_samples {
                    println!(
                        "  - {} ({})  candidates=[{}]",
                        a.derivative_path,
                        a.captured_at,
                        a.candidate_paths.join(", ")
                    );
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn start_spinner(quiet: bool, msg: &str) -> ProgressBar {
    if quiet {
        return ProgressBar::hidden();
    }
    let pb = ProgressBar::with_draw_target(None, ProgressDrawTarget::stderr());
    pb.set_style(
        ProgressStyle::with_template("{spinner:.cyan} {msg} ({elapsed_precise})")
            .unwrap_or_else(|_| ProgressStyle::default_spinner()),
    );
    pb.set_message(msg.to_string());
    pb.enable_steady_tick(std::time::Duration::from_millis(120));
    pb
}

pub(crate) fn refresh_summaries_with_spinner(db: &Database, quiet: bool) {
    let sp = start_spinner(quiet, "集計キャッシュを更新中...");
    let _ = db.refresh_standard_summaries();
    sp.finish_and_clear();
}

fn cmd_status(config_path: &Path, quiet: bool, format: OutputFormat) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    let db = if cfg.general.db_path.exists() {
        Database::open_read_only(&cfg.general.db_path)?
    } else {
        Database::open(&cfg.general.db_path)?
    };
    let db_gen = db.catalog_generation().unwrap_or(0);
    let st = match db.read_summary_cache::<wing_photovault_db::StatusReport>("status")? {
        Some(cached) => cached,
        None => {
            let sp = start_spinner(quiet, "ステータスを集計中...");
            let computed = db.status_uncached()?;
            sp.finish_and_clear();
            Database::try_cache_summary_at_path(&cfg.general.db_path, "status", db_gen, &computed);
            computed
        }
    };

    match format {
        OutputFormat::Json | OutputFormat::Jsonl => {
            println!("{}", serde_json::to_string_pretty(&st)?);
        }
        OutputFormat::Text => {
            println!("Schema version : v{}", st.schema_version);
            println!("Assets         : {}", st.total_assets);
            println!("Contents       : {}", st.total_contents);
            println!(
                "Present files  : {} ({})",
                st.total_present_files,
                human_bytes(st.total_present_bytes.max(0) as u64)
            );
            println!("Missing files  : {}", st.total_missing_files);
            println!("\nStorages:");
            for s in &st.storages {
                println!(
                    "  - {:<18} [{:<7} / {:<4} / {:<9} / {:<7}] prio={:<3} present={:<7} missing={:<5} size={:<10} domain={} root={}",
                    s.storage_id,
                    s.tier,
                    s.media_type,
                    s.access_mode,
                    s.status,
                    s.priority,
                    s.present_files,
                    s.missing_files,
                    human_bytes(s.total_bytes.max(0) as u64),
                    s.failure_domain.as_deref().unwrap_or("-"),
                    s.root_path
                );
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Default)]
struct StatsOpts {
    show_percent: bool,
    show_by_domain: bool,
    show_by_format: bool,
    show_by_camera: bool,
    show_by_lens: bool,
    show_all: bool,
    show_by_year: bool,
    show_gear_history: bool,
    show_cost_per_shot: bool,
    split_extenders: bool,
    show_focal_dist: bool,
    show_focal_35mm: bool,
    year: Option<String>,
    camera: Option<String>,
    lens: Option<String>,
    export_timeline_svg: Option<PathBuf>,
    min_shots: i64,
    exclude_camera: Vec<String>,
    show_coverage: bool,
    export_coverage_svg: Option<PathBuf>,
    coverage_by_bytes: bool,
    no_cache: bool,
    quiet: bool,
}

fn calc_percent(part: i64, total: i64) -> f64 {
    if total <= 0 || part <= 0 {
        0.0
    } else {
        (part as f64 / total as f64) * 100.0
    }
}

/// Never round partial backup coverage (e.g. 400,959 / 400,960) up to 100.00%.
fn calc_backup_percent(backed_up: i64, total: i64) -> f64 {
    let pct = calc_percent(backed_up, total);
    if total > 0 && backed_up < total && pct >= 99.995 {
        99.99
    } else {
        pct
    }
}

fn round_pct2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn calc_cost_per_shot(price: Option<f64>, count: i64) -> Option<f64> {
    let p = price?;
    if count > 0 {
        Some(p / count as f64)
    } else {
        None
    }
}

fn format_cost_per_shot(cost: f64, currency: &str) -> String {
    if cost >= 100.0 {
        format!("{cost:.0} {currency}/shot")
    } else {
        format!("{cost:.1} {currency}/shot")
    }
}

fn format_stats_text(
    report: &wing_photovault_db::StatsReport,
    by_year: Option<&[wing_photovault_db::YearStatsRow]>,
    gear_history: Option<&wing_photovault_db::GearHistoryReport>,
    focal_dist: Option<&FocalDistributionReport>,
    stats_cfg: &StatsConfig,
    opts: &StatsOpts,
) -> String {
    use std::fmt::Write as _;

    let show_percent = opts.show_percent;
    let show_cost = opts.show_cost_per_shot;
    let show_domain = opts.show_by_domain || opts.show_all;
    let show_format = opts.show_by_format || opts.show_all;
    let show_camera =
        opts.show_by_camera || opts.show_all || (opts.show_cost_per_shot && !opts.show_gear_history);
    let show_lens = opts.show_by_lens
        || opts.show_all
        || (opts.show_cost_per_shot && !opts.show_gear_history)
        || (opts.split_extenders && !opts.show_gear_history);
    let currency = if stats_cfg.currency.trim().is_empty() {
        "JPY"
    } else {
        stats_cfg.currency.trim()
    };

    let mut out = String::new();
    let mut filter_parts: Vec<String> = Vec::new();
    if let Some(y) = &opts.year {
        filter_parts.push(format!("year={y}"));
    }
    if let Some(c) = &opts.camera {
        filter_parts.push(format!("camera~\"{c}\""));
    }
    if let Some(l) = &opts.lens {
        filter_parts.push(format!("lens~\"{l}\""));
    }
    if !filter_parts.is_empty() {
        let _ = writeln!(out, "Filter            : {}", filter_parts.join(", "));
    }
    let _ = writeln!(out, "Logical Assets    : {}", report.total_assets);
    let _ = writeln!(out, "Unique Contents   : {}", report.total_contents);
    let unbacked = (report.total_contents - report.backed_up_contents).max(0);
    if show_percent {
        let bp = calc_backup_percent(report.backed_up_contents, report.total_contents);
        if unbacked > 0 {
            let _ = writeln!(
                out,
                "Backed-up Contents: {} / {} ({:.2}%, unbacked: {})",
                report.backed_up_contents, report.total_contents, bp, unbacked
            );
        } else {
            let _ = writeln!(
                out,
                "Backed-up Contents: {} / {} ({:.2}%)",
                report.backed_up_contents, report.total_contents, bp
            );
        }
    } else if unbacked > 0 {
        let _ = writeln!(
            out,
            "Backed-up Contents: {} / {} (unbacked: {})",
            report.backed_up_contents, report.total_contents, unbacked
        );
    } else {
        let _ = writeln!(
            out,
            "Backed-up Contents: {} / {}",
            report.backed_up_contents, report.total_contents
        );
    }
    let _ = writeln!(
        out,
        "Physical Files    : {} ({})",
        report.total_present_files,
        human_bytes(report.total_present_bytes.max(0) as u64)
    );
    if report.by_backup_domain.len() >= 2 || report.backed_up_2plus_domains > 0 {
        if show_percent {
            let p2 = calc_backup_percent(report.backed_up_2plus_domains, report.total_contents);
            let _ = writeln!(
                out,
                "2+ Backup Domains : {} / {} ({:.2}%)",
                report.backed_up_2plus_domains, report.total_contents, p2
            );
        } else {
            let _ = writeln!(
                out,
                "2+ Backup Domains : {} / {}",
                report.backed_up_2plus_domains, report.total_contents
            );
        }
        if show_domain {
            let _ = writeln!(out, "\nBy Backup Domain (Unique Contents):");
            for d in &report.by_backup_domain {
                let pct_col = if show_percent {
                    format!(
                        " ({:>6.2}%)",
                        calc_backup_percent(d.count, report.total_contents)
                    )
                } else {
                    String::new()
                };
                let _ = writeln!(
                    out,
                    "  - {:<20} {:>8} contents{}  ({})",
                    d.label,
                    d.count,
                    pct_col,
                    human_bytes(d.total_bytes.max(0) as u64)
                );
            }
        }
    }

    if show_format {
        let _ = writeln!(out, "\nBy Format:");
        for b in &report.by_format {
            if show_percent {
                let cnt_p = calc_percent(b.count, report.total_present_files);
                let bytes_p = calc_percent(b.total_bytes, report.total_present_bytes);
                let _ = writeln!(
                    out,
                    "  - {:<10} {:>8} files ({:>6.2}%)  ({}, {:>6.2}%)",
                    b.label,
                    b.count,
                    cnt_p,
                    human_bytes(b.total_bytes.max(0) as u64),
                    bytes_p
                );
            } else {
                let _ = writeln!(
                    out,
                    "  - {:<10} {:>8} files  ({})",
                    b.label,
                    b.count,
                    human_bytes(b.total_bytes.max(0) as u64)
                );
            }
        }
    }

    if show_camera {
        let _ = writeln!(out, "\nBy Camera (Assets):");
        for b in &report.by_camera {
            let pct_col = if show_percent {
                format!("  ({:>6.2}%)", calc_percent(b.count, report.total_assets))
            } else {
                String::new()
            };
            let cost_col = if show_cost {
                calc_cost_per_shot(stats_cfg.camera_prices.get(&b.label).copied(), b.count)
                    .map(|c| format!("  [{}]", format_cost_per_shot(c, currency)))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            let _ = writeln!(out, "  - {:<32} {:>8}{}{}", b.label, b.count, pct_col, cost_col);
        }
    }

    if show_lens {
        if opts.split_extenders {
            let _ = writeln!(out, "\nBy Lens (Assets, split extenders):");
        } else {
            let _ = writeln!(out, "\nBy Lens (Assets):");
        }
        for b in &report.by_lens {
            let pct_col = if show_percent {
                format!("  ({:>6.2}%)", calc_percent(b.count, report.total_assets))
            } else {
                String::new()
            };
            let cost_col = if show_cost {
                calc_cost_per_shot(stats_cfg.lens_prices.get(&b.label).copied(), b.count)
                    .map(|c| format!("  [{}]", format_cost_per_shot(c, currency)))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            let _ = writeln!(out, "  - {:<32} {:>8}{}{}", b.label, b.count, pct_col, cost_col);
        }
    }

    if let Some(years) = by_year {
        let _ = writeln!(out, "\nBy Year (Assets):");
        for y in years {
            let pct_col = if show_percent {
                format!(" ({:>6.2}%)", calc_percent(y.assets, report.total_assets))
            } else {
                String::new()
            };
            let cam = y.top_camera.as_deref().unwrap_or("-");
            let lens = y.top_lens.as_deref().unwrap_or("-");
            let _ = writeln!(
                out,
                "  - {:<9} {:>8}{}  ({:>3} days)  top_camera={:<22}  top_lens={}",
                y.year, y.assets, pct_col, y.active_days, cam, lens
            );
        }
    }

    if let Some(gh) = gear_history {
        let _ = writeln!(out, "\nCamera Timeline (by first capture):");
        for c in &gh.cameras {
            let span = format!(
                "{} .. {}",
                c.first_captured.as_deref().unwrap_or("----------"),
                c.last_captured.as_deref().unwrap_or("----------")
            );
            let pct_col = if show_percent {
                format!(" ({:>6.2}%)", calc_percent(c.assets, report.total_assets))
            } else {
                String::new()
            };
            let cost_col = if show_cost {
                calc_cost_per_shot(stats_cfg.camera_prices.get(&c.name).copied(), c.assets)
                    .map(|cost| format!("  [{}]", format_cost_per_shot(cost, currency)))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            let partner = c.top_partner.as_deref().unwrap_or("-");
            let _ = writeln!(
                out,
                "  - {:<26}  {}  {:>8}{}  ({:>4} days)  top_lens={}{}",
                c.name, span, c.assets, pct_col, c.active_days, partner, cost_col
            );
        }

        if opts.split_extenders {
            let _ = writeln!(out, "\nLens Timeline (by first capture, split extenders):");
        } else {
            let _ = writeln!(out, "\nLens Timeline (by first capture):");
        }
        for l in &gh.lenses {
            let span = format!(
                "{} .. {}",
                l.first_captured.as_deref().unwrap_or("----------"),
                l.last_captured.as_deref().unwrap_or("----------")
            );
            let pct_col = if show_percent {
                format!(" ({:>6.2}%)", calc_percent(l.assets, report.total_assets))
            } else {
                String::new()
            };
            let cost_col = if show_cost {
                calc_cost_per_shot(stats_cfg.lens_prices.get(&l.name).copied(), l.assets)
                    .map(|cost| format!("  [{}]", format_cost_per_shot(cost, currency)))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            let partner = l.top_partner.as_deref().unwrap_or("-");
            let _ = writeln!(
                out,
                "  - {:<44}  {}  {:>8}{}  ({:>4} days)  top_camera={}{}",
                l.name, span, l.assets, pct_col, l.active_days, partner, cost_col
            );
        }
    }

    if show_cost {
        let mut priced_items: Vec<(&str, &str, f64, i64, f64)> = Vec::new();
        for b in &report.by_camera {
            if let Some(&price) = stats_cfg.camera_prices.get(&b.label) {
                if let Some(cps) = calc_cost_per_shot(Some(price), b.count) {
                    priced_items.push(("camera", &b.label, price, b.count, cps));
                }
            }
        }
        for b in &report.by_lens {
            if let Some(&price) = stats_cfg.lens_prices.get(&b.label) {
                if let Some(cps) = calc_cost_per_shot(Some(price), b.count) {
                    priced_items.push(("lens", &b.label, price, b.count, cps));
                }
            }
        }
        let _ = writeln!(out, "\nCost Per Shot Summary ({currency}):");
        if priced_items.is_empty() {
            let _ = writeln!(
                out,
                "  (no matching gear prices configured in [stats.camera_prices] / [stats.lens_prices])"
            );
        } else {
            priced_items.sort_by(|a, b| a.4.total_cmp(&b.4));
            let total_spend: f64 = priced_items.iter().map(|x| x.2).sum();
            let best = priced_items.first().unwrap();
            let priciest = priced_items.last().unwrap();
            let _ = writeln!(
                out,
                "  - Matched priced gear : {} items (total {:.0} {currency})",
                priced_items.len(),
                total_spend
            );
            let _ = writeln!(
                out,
                "  - Best value          : [{}] {} — {} ({} assets)",
                best.0,
                best.1,
                format_cost_per_shot(best.4, currency),
                best.3
            );
            let _ = writeln!(
                out,
                "  - Priciest per shot   : [{}] {} — {} ({} assets)",
                priciest.0,
                priciest.1,
                format_cost_per_shot(priciest.4, currency),
                priciest.3
            );
        }
    }

    if let Some(fd) = focal_dist {
        if opts.show_focal_dist {
            let _ = writeln!(
                out,
                "\nFocal Length Distribution (Actual mm, Assets with EXIF focal length: {}):",
                fd.total_with_focal
            );
            if let (Some(mn), Some(mx), Some(avg)) = (fd.min_mm, fd.max_mm, fd.avg_mm) {
                let _ = writeln!(out, "  Range: {mn:.0}mm .. {mx:.0}mm  (avg: {avg:.1}mm)");
            }
            let max_bucket = fd.buckets.iter().map(|b| b.count).max().unwrap_or(0).max(1);
            for b in &fd.buckets {
                if b.count == 0 {
                    continue;
                }
                let bar_len = ((b.count as f64 / max_bucket as f64) * 28.0).round() as usize;
                let bar = "#".repeat(bar_len.max(1));
                let pct_col = if show_percent {
                    format!(" ({:>6.2}%)", calc_percent(b.count, fd.total_with_focal))
                } else {
                    String::new()
                };
                let _ = writeln!(out, "  - {:<10} {:>8}{}  {}", b.label, b.count, pct_col, bar);
            }
            if !fd.top_exact_mm.is_empty() {
                let _ = writeln!(out, "\nTop Exact Focal Lengths (rounded mm):");
                for e in &fd.top_exact_mm {
                    let pct_col = if show_percent {
                        format!(" ({:>6.2}%)", calc_percent(e.count, fd.total_with_focal))
                    } else {
                        String::new()
                    };
                    let _ = writeln!(out, "  - {:>4}mm     {:>8}{}", e.focal_mm, e.count, pct_col);
                }
            }
        }

        if let Some(eq) = &fd.equiv_35mm {
            if opts.show_focal_35mm || eq.converted_non_ff_count > 0 {
                let _ = writeln!(
                    out,
                    "\nFocal Length Distribution (35mm Equivalent, resolved: {} / {}, non-FF converted: {}):",
                    eq.resolved_count, fd.total_with_focal, eq.converted_non_ff_count
                );
                if let (Some(mn), Some(mx), Some(avg)) = (eq.min_mm, eq.max_mm, eq.avg_mm) {
                    let _ = writeln!(out, "  Range: {mn:.0}mm .. {mx:.0}mm  (avg: {avg:.1}mm eq)");
                }
                let max_bucket = eq.buckets.iter().map(|b| b.count).max().unwrap_or(0).max(1);
                for b in &eq.buckets {
                    if b.count == 0 {
                        continue;
                    }
                    let bar_len = ((b.count as f64 / max_bucket as f64) * 28.0).round() as usize;
                    let bar = "#".repeat(bar_len.max(1));
                    let pct_col = if show_percent {
                        format!(" ({:>6.2}%)", calc_percent(b.count, eq.resolved_count))
                    } else {
                        String::new()
                    };
                    let _ = writeln!(out, "  - {:<10} {:>8}{}  {}", b.label, b.count, pct_col, bar);
                }
                if !eq.top_exact_mm.is_empty() {
                    let _ = writeln!(out, "\nTop Exact 35mm-Equivalent Focal Lengths (rounded mm):");
                    for e in &eq.top_exact_mm {
                        let pct_col = if show_percent {
                            format!(" ({:>6.2}%)", calc_percent(e.count, eq.resolved_count))
                        } else {
                            String::new()
                        };
                        let _ = writeln!(out, "  - {:>4}mm eq  {:>8}{}", e.focal_mm, e.count, pct_col);
                    }
                }
                if !eq.applied_crop_factors.is_empty() {
                    let _ = writeln!(out, "\nNon-Full-Frame Crop Factors Applied:");
                    for c in eq.applied_crop_factors.iter().take(12) {
                        let _ = writeln!(
                            out,
                            "  - {:<28} {:>5.2}x  ({:<7} {:>8} assets)",
                            c.camera,
                            c.crop_factor,
                            format!("{},", c.source),
                            c.count
                        );
                    }
                    if eq.applied_crop_factors.len() > 12 {
                        let _ = writeln!(
                            out,
                            "  ... and {} more non-FF camera(s)",
                            eq.applied_crop_factors.len() - 12
                        );
                    }
                }
                if eq.unresolved_count > 0 {
                    let _ = writeln!(
                        out,
                        "  Note: {} asset(s) excluded from 35mm eq (unknown crop factor: {}; set [stats.camera_crop_factors] to include)",
                        eq.unresolved_count,
                        eq.unresolved_cameras.join(", ")
                    );
                }
            } else if opts.show_focal_dist && eq.resolved_count > 0 {
                let _ = writeln!(
                    out,
                    "\n35mm Equivalent: all {} resolved asset(s) are Full Frame (1.0x)",
                    eq.resolved_count
                );
            }
        }
    }

    out
}

fn is_extender_label(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("extender ")
        || lower.starts_with("teleconverter ")
        || lower.starts_with("tc-")
        || lower.starts_with("tc ")
}

fn cmd_stats(config_path: &Path, opts: StatsOpts, format: OutputFormat) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }
    let db = Database::open_read_only(&cfg.general.db_path)?;
    let db_gen = db.catalog_generation().unwrap_or(0);
    let filter = StatsFilter {
        year: opts.year.clone(),
        camera: opts.camera.clone(),
        lens: opts.lens.clone(),
        split_extenders: opts.split_extenders,
    };

    let stats_key = filter.cache_key("stats", "");
    let report = if !opts.no_cache {
        if let Some(cached) = db.read_summary_cache::<wing_photovault_db::StatsReport>(&stats_key)? {
            cached
        } else {
            let sp = start_spinner(opts.quiet, "統計を集計中...");
            let computed = db.stats_filtered_uncached(&filter)?;
            sp.finish_and_clear();
            Database::try_cache_summary_at_path(&cfg.general.db_path, &stats_key, db_gen, &computed);
            computed
        }
    } else {
        let sp = start_spinner(opts.quiet, "統計を再計算中...");
        let computed = db.stats_filtered_uncached(&filter)?;
        sp.finish_and_clear();
        computed
    };

    let need_year = opts.show_by_year || opts.export_timeline_svg.is_some();
    let need_gear = opts.show_gear_history || opts.export_timeline_svg.is_some();
    let by_year = if need_year {
        let key = filter.cache_key("by_year", "");
        let val = if !opts.no_cache {
            if let Some(cached) = db.read_summary_cache::<Vec<wing_photovault_db::YearStatsRow>>(&key)? {
                cached
            } else {
                let sp = start_spinner(opts.quiet, "年別統計を集計中...");
                let computed = db.stats_by_year_filtered(&filter)?;
                sp.finish_and_clear();
                Database::try_cache_summary_at_path(&cfg.general.db_path, &key, db_gen, &computed);
                computed
            }
        } else {
            let sp = start_spinner(opts.quiet, "年別統計を再計算中...");
            let computed = db.stats_by_year_filtered(&filter)?;
            sp.finish_and_clear();
            computed
        };
        Some(val)
    } else {
        None
    };

    let gear_history = if need_gear {
        let key = filter.cache_key("gear_history", "");
        let val = if !opts.no_cache {
            if let Some(cached) = db.read_summary_cache::<wing_photovault_db::GearHistoryReport>(&key)? {
                cached
            } else {
                let sp = start_spinner(opts.quiet, "機材タイムラインを集計中...");
                let computed = db.gear_history_filtered(&filter)?;
                sp.finish_and_clear();
                Database::try_cache_summary_at_path(&cfg.general.db_path, &key, db_gen, &computed);
                computed
            }
        } else {
            let sp = start_spinner(opts.quiet, "機材タイムラインを再計算中...");
            let computed = db.gear_history_filtered(&filter)?;
            sp.finish_and_clear();
            computed
        };
        Some(val)
    } else {
        None
    };

    let focal_dist = if opts.show_focal_dist || opts.show_focal_35mm {
        let mut crop_pairs: Vec<String> = cfg
            .stats
            .camera_crop_factors
            .iter()
            .map(|(k, v)| format!("{k}={v:.4}"))
            .collect();
        crop_pairs.sort();
        let crop_sig = crop_pairs.join(",");
        let key = filter.cache_key("focal_dist", &crop_sig);
        let val = if !opts.no_cache {
            if let Some(cached) =
                db.read_summary_cache::<wing_photovault_db::FocalDistributionReport>(&key)?
            {
                cached
            } else {
                let sp = start_spinner(opts.quiet, "焦点距離分布を集計中...");
                let computed =
                    db.focal_distribution_with_crops(&filter, &cfg.stats.camera_crop_factors)?;
                sp.finish_and_clear();
                Database::try_cache_summary_at_path(&cfg.general.db_path, &key, db_gen, &computed);
                computed
            }
        } else {
            let sp = start_spinner(opts.quiet, "焦点距離分布を再計算中...");
            let computed =
                db.focal_distribution_with_crops(&filter, &cfg.stats.camera_crop_factors)?;
            sp.finish_and_clear();
            computed
        };
        Some(val)
    } else {
        None
    };

    let coverage = if opts.show_coverage || opts.export_coverage_svg.is_some() {
        let val = if !opts.no_cache {
            if let Some(cached) =
                db.read_summary_cache::<wing_photovault_db::StorageCoverageReport>("coverage")?
            {
                cached
            } else {
                let sp = start_spinner(opts.quiet, "ストレージカバレッジを集計中...");
                let computed = db.storage_coverage_matrix_uncached()?;
                sp.finish_and_clear();
                Database::try_cache_summary_at_path(
                    &cfg.general.db_path,
                    "coverage",
                    db_gen,
                    &computed,
                );
                computed
            }
        } else {
            let sp = start_spinner(opts.quiet, "ストレージカバレッジを再計算中...");
            let computed = db.storage_coverage_matrix_uncached()?;
            sp.finish_and_clear();
            computed
        };
        Some(val)
    } else {
        None
    };

    let mut coverage_svg_written_path: Option<String> = None;
    if let (Some(cov_svg_path), Some(cov)) = (&opts.export_coverage_svg, &coverage) {
        let metric = if opts.coverage_by_bytes {
            CoverageSvgMetric::Bytes
        } else {
            CoverageSvgMetric::Count
        };
        let svg_input = CoverageSvgInput {
            title: "WING PhotoVault — Storage Coverage & Overlap Map".to_string(),
            subtitle: String::new(),
            metric,
            total_contents: cov.total_contents,
            total_bytes: cov.total_bytes,
            backed_up_contents: cov.backed_up_contents,
            backed_up_bytes: cov.backed_up_bytes,
            backed_up_2plus_contents: cov.backed_up_2plus_contents,
            unbacked_contents: cov.unbacked_contents,
            unbacked_bytes: cov.unbacked_bytes,
            local_overlap_contents: cov.local_overlap_contents,
            local_overlap_bytes: cov.local_overlap_bytes,
            storages: cov
                .storages
                .iter()
                .map(|s| CoverageSvgStorage {
                    storage_id: s.storage_id.clone(),
                    tier: s.tier.clone(),
                    media_type: s.media_type.clone(),
                    priority: s.priority,
                    is_backup: s.is_backup,
                    present_contents: s.present_contents,
                    total_bytes: s.total_bytes,
                })
                .collect(),
            segments: cov
                .segments
                .iter()
                .map(|seg| CoverageSvgSegment {
                    storage_ids: seg.storage_ids.clone(),
                    content_count: seg.content_count,
                    total_bytes: seg.total_bytes,
                    has_backup: seg.has_backup,
                    backup_domains: seg.backup_domains,
                    local_copy_count: seg.local_copy_count,
                })
                .collect(),
        };
        let svg_content = render_coverage_svg(&svg_input);
        if let Some(parent) = cov_svg_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        std::fs::write(cov_svg_path, svg_content)
            .with_context(|| format!("failed to write coverage SVG: {}", cov_svg_path.display()))?;
        let path_str = cov_svg_path.to_string_lossy().into_owned();
        eprintln!(
            "Exported storage coverage SVG ({}): {} ({} storages, {} segments)",
            metric.label_ja(),
            path_str,
            cov.storages.len(),
            cov.segments.len()
        );
        coverage_svg_written_path = Some(path_str);
    }

    let mut svg_written_path: Option<String> = None;
    if let Some(svg_path) = &opts.export_timeline_svg {
        let gh = gear_history.as_ref().unwrap();
        let ys = by_year.as_deref().unwrap_or(&[]);
        let min_shots = opts.min_shots.max(1);
        let excluded: Vec<String> = opts
            .exclude_camera
            .iter()
            .map(|s| s.to_ascii_lowercase())
            .collect();

        let cameras: Vec<TimelineBar> = gh
            .cameras
            .iter()
            .filter(|c| c.assets >= min_shots && c.first_captured.is_some())
            .filter(|c| {
                let lower = c.name.to_ascii_lowercase();
                !excluded.iter().any(|ex| lower.contains(ex))
            })
            .map(|c| TimelineBar {
                name: c.name.clone(),
                first_date: c.first_captured.clone().unwrap_or_default(),
                last_date: c.last_captured.clone().unwrap_or_default(),
                shots: c.assets,
                active_days: c.active_days,
            })
            .collect();

        let mut lenses: Vec<TimelineBar> = Vec::new();
        let mut extenders: Vec<TimelineBar> = Vec::new();
        for l in &gh.lenses {
            if l.assets < min_shots || l.first_captured.is_none() {
                continue;
            }
            let bar = TimelineBar {
                name: l.name.clone(),
                first_date: l.first_captured.clone().unwrap_or_default(),
                last_date: l.last_captured.clone().unwrap_or_default(),
                shots: l.assets,
                active_days: l.active_days,
            };
            if opts.split_extenders && is_extender_label(&l.name) {
                extenders.push(bar);
            } else {
                lenses.push(bar);
            }
        }

        let annual: Vec<AnnualBar> = ys
            .iter()
            .filter_map(|y| {
                let yr = y.year.parse::<i32>().ok()?;
                Some(AnnualBar {
                    year: yr,
                    shots: y.assets,
                })
            })
            .collect();

        let (min_y, max_y) = annual
            .iter()
            .fold((i32::MAX, i32::MIN), |(mn, mx), a| (mn.min(a.year), mx.max(a.year)));
        let title = if min_y <= max_y {
            format!("Camera & Lens History ({min_y} - {max_y})")
        } else {
            "Camera & Lens History".to_string()
        };
        let subtitle = format!(
            "{} assets / {} files ({})  |  min_shots >= {}{}",
            report.total_assets,
            report.total_present_files,
            human_bytes(report.total_present_bytes.max(0) as u64),
            min_shots,
            if opts.split_extenders { "  |  --split-extenders" } else { "" }
        );

        let svg = render_timeline_svg(&TimelineSvgInput {
            title,
            subtitle,
            cameras,
            lenses,
            extenders,
            annual,
        });
        if let Some(parent) = svg_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        std::fs::write(svg_path, svg)?;
        svg_written_path = Some(svg_path.to_string_lossy().into_owned());
        eprintln!("Exported SVG timeline -> {}", svg_path.display());
    }

    let show_percent = opts.show_percent;
    let show_cost = opts.show_cost_per_shot;
    let split_extenders = opts.split_extenders;
    let currency = if cfg.stats.currency.trim().is_empty() {
        "JPY"
    } else {
        cfg.stats.currency.trim()
    };

    let by_year_out = if opts.show_by_year {
        by_year.as_deref()
    } else {
        None
    };
    let gear_history_out = if opts.show_gear_history {
        gear_history.as_ref()
    } else {
        None
    };

    match format {
        OutputFormat::Json | OutputFormat::Jsonl => {
            if !show_percent
                && !show_cost
                && !split_extenders
                && by_year_out.is_none()
                && gear_history_out.is_none()
                && focal_dist.is_none()
                && svg_written_path.is_none()
                && coverage.is_none()
                && coverage_svg_written_path.is_none()
            {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                #[derive(Serialize)]
                struct FormatBucketJson<'a> {
                    label: &'a str,
                    count: i64,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    count_percent: Option<f64>,
                    total_bytes: i64,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    bytes_percent: Option<f64>,
                }
                #[derive(Serialize)]
                struct AssetBucketJson<'a> {
                    label: &'a str,
                    count: i64,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    percent: Option<f64>,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    purchase_price: Option<f64>,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    cost_per_shot: Option<f64>,
                }
                #[derive(Serialize)]
                struct YearStatsJson<'a> {
                    year: &'a str,
                    assets: i64,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    percent: Option<f64>,
                    active_days: i64,
                    top_camera: Option<&'a str>,
                    top_lens: Option<&'a str>,
                }
                #[derive(Serialize)]
                struct GearTimelineJson<'a> {
                    name: &'a str,
                    assets: i64,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    percent: Option<f64>,
                    active_days: i64,
                    first_captured: Option<&'a str>,
                    last_captured: Option<&'a str>,
                    top_partner: Option<&'a str>,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    purchase_price: Option<f64>,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    cost_per_shot: Option<f64>,
                }
                #[derive(Serialize)]
                struct GearHistoryJson<'a> {
                    cameras: Vec<GearTimelineJson<'a>>,
                    lenses: Vec<GearTimelineJson<'a>>,
                }
                #[derive(Serialize)]
                struct StatsReportExtended<'a> {
                    total_assets: i64,
                    total_contents: i64,
                    total_present_files: i64,
                    total_present_bytes: i64,
                    backed_up_contents: i64,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    backed_up_percent: Option<f64>,
                    backed_up_2plus_domains: i64,
                    by_backup_domain: &'a [wing_photovault_db::BucketCount],
                    #[serde(skip_serializing_if = "Option::is_none")]
                    currency: Option<&'a str>,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    split_extenders: Option<bool>,
                    by_format: Vec<FormatBucketJson<'a>>,
                    by_camera: Vec<AssetBucketJson<'a>>,
                    by_lens: Vec<AssetBucketJson<'a>>,
                    by_storage: &'a [wing_photovault_db::StorageStatsRow],
                    #[serde(skip_serializing_if = "Option::is_none")]
                    by_year: Option<Vec<YearStatsJson<'a>>>,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    gear_history: Option<GearHistoryJson<'a>>,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    focal_distribution: Option<&'a FocalDistributionReport>,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    timeline_svg_path: Option<&'a str>,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    storage_coverage: Option<&'a StorageCoverageReport>,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    coverage_svg_path: Option<&'a str>,
                }

                let enriched = StatsReportExtended {
                    total_assets: report.total_assets,
                    total_contents: report.total_contents,
                    total_present_files: report.total_present_files,
                    total_present_bytes: report.total_present_bytes,
                    backed_up_contents: report.backed_up_contents,
                    backed_up_percent: show_percent.then(|| {
                        round_pct2(calc_backup_percent(
                            report.backed_up_contents,
                            report.total_contents,
                        ))
                    }),
                    backed_up_2plus_domains: report.backed_up_2plus_domains,
                    by_backup_domain: &report.by_backup_domain,
                    currency: show_cost.then_some(currency),
                    split_extenders: split_extenders.then_some(true),
                    by_format: report
                        .by_format
                        .iter()
                        .map(|b| FormatBucketJson {
                            label: &b.label,
                            count: b.count,
                            count_percent: show_percent.then(|| {
                                round_pct2(calc_percent(b.count, report.total_present_files))
                            }),
                            total_bytes: b.total_bytes,
                            bytes_percent: show_percent.then(|| {
                                round_pct2(calc_percent(b.total_bytes, report.total_present_bytes))
                            }),
                        })
                        .collect(),
                    by_camera: report
                        .by_camera
                        .iter()
                        .map(|b| {
                            let price = show_cost
                                .then(|| cfg.stats.camera_prices.get(&b.label).copied())
                                .flatten();
                            AssetBucketJson {
                                label: &b.label,
                                count: b.count,
                                percent: show_percent.then(|| {
                                    round_pct2(calc_percent(b.count, report.total_assets))
                                }),
                                purchase_price: price,
                                cost_per_shot: calc_cost_per_shot(price, b.count).map(round_pct2),
                            }
                        })
                        .collect(),
                    by_lens: report
                        .by_lens
                        .iter()
                        .map(|b| {
                            let price = show_cost
                                .then(|| cfg.stats.lens_prices.get(&b.label).copied())
                                .flatten();
                            AssetBucketJson {
                                label: &b.label,
                                count: b.count,
                                percent: show_percent.then(|| {
                                    round_pct2(calc_percent(b.count, report.total_assets))
                                }),
                                purchase_price: price,
                                cost_per_shot: calc_cost_per_shot(price, b.count).map(round_pct2),
                            }
                        })
                        .collect(),
                    by_storage: &report.by_storage,
                    by_year: by_year_out.map(|list| {
                        list.iter()
                            .map(|y| YearStatsJson {
                                year: &y.year,
                                assets: y.assets,
                                percent: show_percent.then(|| {
                                    round_pct2(calc_percent(y.assets, report.total_assets))
                                }),
                                active_days: y.active_days,
                                top_camera: y.top_camera.as_deref(),
                                top_lens: y.top_lens.as_deref(),
                            })
                            .collect()
                    }),
                    gear_history: gear_history_out.map(|gh| GearHistoryJson {
                        cameras: gh
                            .cameras
                            .iter()
                            .map(|c| {
                                let price = show_cost
                                    .then(|| cfg.stats.camera_prices.get(&c.name).copied())
                                    .flatten();
                                GearTimelineJson {
                                    name: &c.name,
                                    assets: c.assets,
                                    percent: show_percent.then(|| {
                                        round_pct2(calc_percent(c.assets, report.total_assets))
                                    }),
                                    active_days: c.active_days,
                                    first_captured: c.first_captured.as_deref(),
                                    last_captured: c.last_captured.as_deref(),
                                    top_partner: c.top_partner.as_deref(),
                                    purchase_price: price,
                                    cost_per_shot: calc_cost_per_shot(price, c.assets)
                                        .map(round_pct2),
                                }
                            })
                            .collect(),
                        lenses: gh
                            .lenses
                            .iter()
                            .map(|l| {
                                let price = show_cost
                                    .then(|| cfg.stats.lens_prices.get(&l.name).copied())
                                    .flatten();
                                GearTimelineJson {
                                    name: &l.name,
                                    assets: l.assets,
                                    percent: show_percent.then(|| {
                                        round_pct2(calc_percent(l.assets, report.total_assets))
                                    }),
                                    active_days: l.active_days,
                                    first_captured: l.first_captured.as_deref(),
                                    last_captured: l.last_captured.as_deref(),
                                    top_partner: l.top_partner.as_deref(),
                                    purchase_price: price,
                                    cost_per_shot: calc_cost_per_shot(price, l.assets)
                                        .map(round_pct2),
                                }
                            })
                            .collect(),
                    }),
                    focal_distribution: focal_dist.as_ref(),
                    timeline_svg_path: svg_written_path.as_deref(),
                    storage_coverage: coverage.as_ref(),
                    coverage_svg_path: coverage_svg_written_path.as_deref(),
                };
                println!("{}", serde_json::to_string_pretty(&enriched)?);
            }
        }
        OutputFormat::Text => {
            print!(
                "{}",
                format_stats_text(
                    &report,
                    by_year_out,
                    gear_history_out,
                    focal_dist.as_ref(),
                    &cfg.stats,
                    &opts
                )
            );
            if opts.show_coverage {
                if let Some(cov) = &coverage {
                    println!("\nStorage Coverage & Overlap Matrix:");
                    println!(
                        "  Total: {} contents ({}) | Backed-up: {} ({}) | 2+ Domains: {} | Local Overlap: {} ({}) | Unbacked: {} ({})",
                        cov.total_contents,
                        human_bytes(cov.total_bytes),
                        cov.backed_up_contents,
                        human_bytes(cov.backed_up_bytes),
                        cov.backed_up_2plus_contents,
                        cov.local_overlap_contents,
                        human_bytes(cov.local_overlap_bytes),
                        cov.unbacked_contents,
                        human_bytes(cov.unbacked_bytes),
                    );
                    for seg in &cov.segments {
                        let tag = if !seg.has_backup {
                            "UNBACKED"
                        } else if seg.backup_domains >= 2 && seg.local_copy_count >= 2 {
                            "3-2-1+OVERLAP"
                        } else if seg.backup_domains >= 2 {
                            "3-2-1"
                        } else if seg.local_copy_count >= 2 {
                            "OVERLAP"
                        } else {
                            "BACKED"
                        };
                        let pct_val = if cov.total_contents > 0 {
                            (seg.content_count as f64 / cov.total_contents as f64) * 100.0
                        } else {
                            0.0
                        };
                        println!(
                            "  - [{:<13}] {:>8} contents ({:>5.1}%, {:>10})  {}",
                            tag,
                            seg.content_count,
                            pct_val,
                            human_bytes(seg.total_bytes),
                            seg.storage_ids.join(" + "),
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

fn cmd_duplicates(
    config_path: &Path,
    filter: DuplicateFilter,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }
    let db = Database::open_read_only(&cfg.general.db_path)?;
    let sp = start_spinner(quiet, "重複ファイルグループを集計中...");
    let report = db.find_duplicates(&filter);
    sp.finish_and_clear();
    let report = report?;

    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        OutputFormat::Jsonl => {
            for g in &report.groups {
                println!("{}", serde_json::to_string(g)?);
            }
        }
        OutputFormat::Text => {
            println!("Duplicate Groups     : {} (showing {})", report.total_groups, report.returned_groups);
            println!(
                "  - Actionable       : {} groups ({} redundant files, {} reclaimable)",
                report.actionable_groups,
                report.actionable_redundant_files,
                human_bytes(report.reclaimable_bytes.max(0) as u64)
            );
            println!(
                "  - Protected only   : {} groups ({} total redundant files, {} total redundant)",
                report.protected_only_groups,
                report.total_redundant_files,
                human_bytes(report.total_redundant_bytes.max(0) as u64)
            );
            if report.groups.is_empty() {
                if !filter.include_backups && filter.storage_id.is_none() {
                    println!("\nNo actionable managed duplicates found. (Use --include-backups to also inspect within-storage duplicates on read-only/backup storages.)");
                } else {
                    println!("\nNo duplicate files found.");
                }
            } else {
                for (idx, g) in report.groups.iter().enumerate() {
                    let short_hash = &g.hash_hex[..g.hash_hex.len().min(12)];
                    println!(
                        "\n[{}] {} {} x{} ({}:{})  reclaimable={}  redundant={}",
                        idx + 1,
                        g.format,
                        human_bytes(g.byte_size.max(0) as u64),
                        g.total_copies,
                        g.hash_algo,
                        short_hash,
                        human_bytes(g.reclaimable_bytes.max(0) as u64),
                        human_bytes(g.redundant_bytes.max(0) as u64),
                    );
                    for f in &g.files {
                        println!(
                            "  - [{:<9}] ({}/{}) {}",
                            f.recommendation,
                            f.tier,
                            f.access_mode,
                            fmt_vault_path(&f.storage_id, &f.rel_path)
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

struct FindExecOpts {
    page_info: bool,
    details: bool,
    diagnose: bool,
    full_path: bool,
    quiet: bool,
    copy_to: Option<PathBuf>,
    with_companions: bool,
    flat: bool,
    unique_names: bool,
    name_prefix: Option<String>,
    dry_run: bool,
}

#[derive(Debug, Clone, Serialize)]
struct FindDetailItem {
    #[serde(flatten)]
    file: wing_photovault_db::FindRow,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<wing_photovault_db::FileDetailRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    diagnosis: Option<FileDiagnosticReport>,
}

fn cmd_find(
    config_path: &Path,
    filter: FindFilter,
    exec_opts: FindExecOpts,
    format: OutputFormat,
) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }
    if exec_opts.copy_to.is_some()
        && !matches!(
            filter.presence.as_deref().map(|s| s.to_ascii_lowercase()).as_deref(),
            None | Some("present")
        )
    {
        anyhow::bail!(
            "--copy-to requires --presence present (cannot copy missing/corrupted records)"
        );
    }
    let db = Database::open_read_only(&cfg.general.db_path)?;
    let mut page = db.find_page(&filter)?;
    let storage_roots: std::collections::HashMap<&str, &Path> = cfg
        .storages
        .iter()
        .map(|s| (s.id.as_str(), s.root.as_path()))
        .collect();
    for row in &mut page.items {
        if let Some(root) = storage_roots.get(row.storage_id.as_str()) {
            let mut full = root.to_path_buf();
            for seg in row.rel_path.split('/').filter(|s| !s.is_empty()) {
                full.push(seg);
            }
            row.full_path = Some(full.to_string_lossy().into_owned());
        }
        if let Some(fl) = row.focal_length_mm {
            if let Some(res) = resolve_focal_length_35mm(
                fl,
                row.focal_length_35mm,
                row.camera_model.as_deref(),
                &cfg.stats.camera_crop_factors,
            ) {
                row.focal_length_35mm = Some((res.focal_35mm * 10.0).round() / 10.0);
            }
        }
    }

    if let Some(dest_dir) = exec_opts.copy_to.as_deref() {
        return run_verified_copy_to(
            &cfg,
            &db,
            &page.items,
            dest_dir,
            exec_opts.with_companions,
            exec_opts.flat,
            exec_opts.unique_names,
            exec_opts.name_prefix.as_deref(),
            exec_opts.dry_run,
            format,
        );
    }

    if exec_opts.details || exec_opts.diagnose {
        let file_ids: Vec<i64> = page.items.iter().map(|r| r.file_id).collect();
        let detail_map = db.get_file_details_batch(&file_ids)?;
        let sp = if exec_opts.diagnose {
            Some(start_spinner(
                exec_opts.quiet || !matches!(format, OutputFormat::Text),
                &format!("ヒットした {} 件の実ファイルを診断中...", page.items.len()),
            ))
        } else {
            None
        };

        let mut detailed_items: Vec<FindDetailItem> = Vec::with_capacity(page.items.len());
        for row in page.items {
            let detail = detail_map.get(&row.file_id).cloned();
            let diagnosis = if exec_opts.diagnose {
                let st_root = storage_roots.get(row.storage_id.as_str()).copied();
                match st_root {
                    None => Some(FileDiagnosticReport {
                        verdict: FileHealthVerdict::Offline,
                        exists: false,
                        disk_bytes: None,
                        size_matches: None,
                        hash_matches: None,
                        actual_hash: None,
                        format_ok: None,
                        exif_ok: None,
                        zero_filled_head: false,
                        zero_filled_tail: false,
                        issues: vec![format!("storage '{}' is not configured", row.storage_id)],
                    }),
                    Some(root) if !root.is_dir() => Some(FileDiagnosticReport {
                        verdict: FileHealthVerdict::Offline,
                        exists: false,
                        disk_bytes: None,
                        size_matches: None,
                        hash_matches: None,
                        actual_hash: None,
                        format_ok: None,
                        exif_ok: None,
                        zero_filled_head: false,
                        zero_filled_tail: false,
                        issues: vec![format!(
                            "storage '{}' is offline/inaccessible ({})",
                            row.storage_id,
                            root.display()
                        )],
                    }),
                    Some(root) => match safe_join_rel_path(root, &row.rel_path, false) {
                        Ok(abs) => {
                            let exp_hash = detail.as_ref().and_then(|d| {
                                let hex = d.hash_hex.as_deref()?;
                                let algo = d
                                    .hash_algo
                                    .as_deref()
                                    .map(parse_hash_algo_str)
                                    .unwrap_or(HashAlgorithm::Blake3);
                                Some((algo, hex))
                            });
                            Some(diagnose_file_on_disk(
                                &abs,
                                Some(row.byte_size.max(0) as u64),
                                exp_hash,
                                true,
                            ))
                        }
                        Err(err) => Some(FileDiagnosticReport {
                            verdict: FileHealthVerdict::Unreadable,
                            exists: false,
                            disk_bytes: None,
                            size_matches: None,
                            hash_matches: None,
                            actual_hash: None,
                            format_ok: None,
                            exif_ok: None,
                            zero_filled_head: false,
                            zero_filled_tail: false,
                            issues: vec![err],
                        }),
                    },
                }
            } else {
                None
            };
            detailed_items.push(FindDetailItem {
                file: row,
                detail,
                diagnosis,
            });
        }
        if let Some(s) = sp {
            s.finish_and_clear();
        }

        match format {
            OutputFormat::Json => {
                if exec_opts.page_info {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "items": detailed_items,
                            "has_more": page.has_more,
                            "next_cursor": page.next_cursor,
                        }))?
                    );
                } else {
                    println!("{}", serde_json::to_string_pretty(&detailed_items)?);
                }
            }
            OutputFormat::Jsonl => {
                for item in &detailed_items {
                    println!("{}", serde_json::to_string(item)?);
                }
                if let Some(next) = &page.next_cursor {
                    eprintln!("next_cursor={next}");
                }
            }
            OutputFormat::Text => {
                if detailed_items.is_empty() {
                    println!("No matching files.");
                }
                for item in &detailed_items {
                    let r = &item.file;
                    let vault_path = fmt_vault_path(&r.storage_id, &r.rel_path);
                    let health_badge = item
                        .diagnosis
                        .as_ref()
                        .map(|d| format!("[{}] ", d.verdict.as_badge()))
                        .unwrap_or_default();
                    let asset_str = r
                        .asset_id
                        .map(|a| a.to_string())
                        .unwrap_or_else(|| "-".to_string());
                    println!(
                        "{health_badge}{vault_path}  (file_id={}, asset_id={}, role={}, presence={})",
                        r.file_id, asset_str, r.role, r.presence
                    );
                    if let Some(ref fp) = r.full_path {
                        println!("  disk     : {fp}");
                    }
                    let res_str = item
                        .detail
                        .as_ref()
                        .and_then(|d| format_resolution(d.width, d.height))
                        .unwrap_or_else(|| "-".to_string());
                    println!(
                        "  size     : {} ({} bytes)  format={}  res={}",
                        human_bytes(r.byte_size.max(0) as u64),
                        r.byte_size,
                        r.format,
                        res_str
                    );
                    println!(
                        "  capture  : {}  camera={}  lens={}  focal={}  f={}  ss={}  iso={}",
                        r.captured_at.as_deref().unwrap_or("-"),
                        r.camera_model.as_deref().unwrap_or("-"),
                        r.lens_model.as_deref().unwrap_or("-"),
                        r.focal_length_mm
                            .map(|f| format!("{f:.0}mm"))
                            .unwrap_or_else(|| "-".to_string()),
                        r.f_number
                            .map(|f| format!("f/{f:.1}"))
                            .unwrap_or_else(|| "-".to_string()),
                        r.shutter_speed_str.as_deref().unwrap_or("-"),
                        r.iso
                            .map(|i| i.to_string())
                            .unwrap_or_else(|| "-".to_string()),
                    );
                    if let Some(d) = &item.detail {
                        let hash_str = match (&d.hash_algo, &d.hash_hex) {
                            (Some(a), Some(h)) => format!("{a}:{h}"),
                            _ => "-".to_string(),
                        };
                        println!(
                            "  hash     : {}  verified={}",
                            hash_str,
                            d.last_verified_at.as_deref().unwrap_or("never")
                        );
                        if !d.copies.is_empty() {
                            let locs: Vec<String> = d
                                .copies
                                .iter()
                                .map(|c| {
                                    format!(
                                        "{} ({})",
                                        fmt_vault_path(&c.storage_id, &c.rel_path),
                                        c.role
                                    )
                                })
                                .collect();
                            println!("  copies({}): {}", d.copies.len(), locs.join(" | "));
                        }
                    }
                    if let Some(diag) = &item.diagnosis {
                        let fmt_s = diag
                            .format_ok
                            .map(|b| if b { "ok" } else { "NG" })
                            .unwrap_or("-");
                        let exif_s = diag
                            .exif_ok
                            .map(|b| if b { "ok" } else { "NG" })
                            .unwrap_or("-");
                        let hash_s = diag
                            .hash_matches
                            .map(|b| if b { "match" } else { "MISMATCH" })
                            .unwrap_or("-");
                        println!(
                            "  diagnose : verdict={}  format={}  exif={}  hash={}  zero_head={}  zero_tail={}",
                            diag.verdict.as_badge(),
                            fmt_s,
                            exif_s,
                            hash_s,
                            diag.zero_filled_head,
                            diag.zero_filled_tail
                        );
                        for issue in &diag.issues {
                            println!("    ! {issue}");
                        }
                    }
                }
                if page.has_more {
                    if let Some(next) = &page.next_cursor {
                        println!("... more results available; pass `--cursor {next}`");
                    }
                }
            }
        }
        return Ok(());
    }

    match format {
        OutputFormat::Json => {
            if exec_opts.page_info {
                println!("{}", serde_json::to_string_pretty(&page)?);
            } else {
                println!("{}", serde_json::to_string_pretty(&page.items)?);
            }
        }
        OutputFormat::Jsonl => {
            for r in &page.items {
                println!("{}", serde_json::to_string(r)?);
            }
            if let Some(next) = &page.next_cursor {
                eprintln!("next_cursor={next}");
            }
        }
        OutputFormat::Text => {
            for r in &page.items {
                let is_video = matches!(
                    r.format.to_ascii_lowercase().as_str(),
                    "mp4" | "mov" | "m4v" | "avi" | "mts" | "m2ts" | "mkv" | "wmv" | "3gp"
                );
                let metric = if is_video {
                    if let Some(ms) = r.duration_ms {
                        format!("{:.1}s", ms as f64 / 1000.0)
                    } else {
                        "-".to_string()
                    }
                } else if let Some(iso) = r.iso {
                    format!("ISO{iso}")
                } else if let Some(ms) = r.duration_ms {
                    format!("{:.1}s", ms as f64 / 1000.0)
                } else {
                    "-".to_string()
                };
                let role_tag = match r.role.as_str() {
                    "exported" => " [exported]",
                    "sidecar" => " [sidecar]",
                    _ => "",
                };
                let presence_tag = match r.presence.as_str() {
                    "present" => "",
                    "missing" => " [missing]",
                    "corrupted" => " [corrupted]",
                    _ => "",
                };
                let display_path = if exec_opts.full_path {
                    r.full_path
                        .clone()
                        .unwrap_or_else(|| fmt_vault_path(&r.storage_id, &r.rel_path))
                } else {
                    fmt_vault_path(&r.storage_id, &r.rel_path)
                };
                println!(
                    "#{:<7} | {:<5} | {:<6} | {:<19} | {:<18} | {}{}{}",
                    r.file_id,
                    r.format,
                    metric,
                    r.captured_at.as_deref().unwrap_or("-"),
                    r.camera_model.as_deref().unwrap_or("-"),
                    display_path,
                    role_tag,
                    presence_tag
                );
            }
            if let Some(next) = &page.next_cursor {
                eprintln!("Found {} file(s). Next page: --cursor {next}", page.items.len());
            } else {
                eprintln!("Found {} file(s).", page.items.len());
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cmd_prune_missing(
    config_path: &Path,
    storage_id: Option<String>,
    path_prefix: Option<String>,
    path_contains: Option<String>,
    max_delete: Option<usize>,
    sample_limit: Option<usize>,
    dry_run: bool,
    list_mode: bool,
    format: OutputFormat,
) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }
    let mut db = if dry_run {
        Database::open_read_only(&cfg.general.db_path)?
    } else {
        Database::open(&cfg.general.db_path)?
    };
    let report = db.prune_missing(
        &PruneMissingFilter {
            storage_id,
            path_prefix,
            path_contains,
            max_delete,
            sample_limit,
        },
        dry_run,
    )?;
    if !dry_run && report.deleted_files > 0 {
        refresh_summaries_with_spinner(&db, false);
    }

    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        OutputFormat::Jsonl => {
            println!("{}", serde_json::to_string(&report)?);
        }
        OutputFormat::Text => {
            if list_mode {
                println!(
                    "Missing file records: {} (skipped_quarantined={}).",
                    report.matched_files, report.skipped_quarantined
                );
            } else if report.dry_run {
                println!(
                    "[dry-run] Matched {} missing file record(s) eligible to prune (skipped_quarantined={}).",
                    report.matched_files, report.skipped_quarantined
                );
            } else {
                println!(
                    "Pruned {} missing file record(s) (orphan assets removed={}, orphan contents removed={}, skipped_quarantined={}).",
                    report.deleted_files,
                    report.deleted_orphan_assets,
                    report.deleted_orphan_contents,
                    report.skipped_quarantined
                );
            }
            if !report.sample_paths.is_empty() {
                let heading = if list_mode || report.dry_run {
                    "Sample matching paths:"
                } else {
                    "Sample pruned paths:"
                };
                println!("{heading}");
                for p in &report.sample_paths {
                    println!("  - {p}");
                }
                if (report.sample_paths.len() as u64) < report.matched_files {
                    println!(
                        "  ... and {} more",
                        report.matched_files - report.sample_paths.len() as u64
                    );
                }
            }
            if list_mode && report.matched_files > 0 {
                println!(
                    "\nTip: Run `wingpv missing --prune -n` to preview pruning, or `wingpv missing --prune` to remove these catalog entries (never touches disk)."
                );
            }
        }
    }
    Ok(())
}

struct VerifyOpts<'a> {
    storage_filter: Option<&'a str>,
    older_than_days: Option<u64>,
    limit: Option<usize>,
    cooldown_every: usize,
    cooldown_secs: u64,
    dry_run: bool,
    quiet: bool,
}

#[derive(Debug, Clone, Serialize)]
struct VerifyAnomalyRow {
    file_id: i64,
    storage_id: String,
    rel_path: String,
    kind: String, // "corrupted" | "modified" | "missing" | "io_error"
    expected_hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    actual_hash: Option<String>,
    message: String,
    healthy_copies_elsewhere: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct VerifyStorageReport {
    storage_id: String,
    skipped_offline: bool,
    dry_run: bool,
    checked: u64,
    ok: u64,
    corrupted: u64,
    modified: u64,
    missing: u64,
    io_errors: u64,
    bytes_read: u64,
    elapsed_ms: u128,
    anomalies: Vec<VerifyAnomalyRow>,
}

fn system_time_to_unix_ns(st: std::time::SystemTime) -> i64 {
    match st.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_nanos().min(i64::MAX as u128) as i64,
        Err(e) => -(e.duration().as_nanos().min(i64::MAX as u128) as i64),
    }
}

fn cmd_verify(config_path: &Path, opts: VerifyOpts<'_>, format: OutputFormat) -> Result<()> {
    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }

    let targets: Vec<&StorageConfig> = match opts.storage_filter {
        Some(id) => cfg.storages.iter().filter(|s| s.id == id).collect(),
        None => cfg.storages.iter().collect(),
    };
    if targets.is_empty() {
        anyhow::bail!("no matching storages configured in {}", config_path.display());
    }

    let cutoff_iso = opts.older_than_days.map(|days| {
        (chrono::Utc::now() - chrono::Duration::days(days as i64)).to_rfc3339()
    });
    let op_group_id = format!("verify-{}", chrono::Utc::now().timestamp_millis());

    let mut db = if opts.dry_run {
        Database::open_read_only(&cfg.general.db_path)?
    } else {
        let db = Database::open(&cfg.general.db_path)?;
        db.upsert_host(&cfg.host.id, &cfg.host.name, current_host_os())?;
        db
    };

    let mut reports: Vec<VerifyStorageReport> = Vec::new();

    for storage in targets {
        let started = Instant::now();
        // Offline != Missing invariant: never mark files missing if storage root is unreachable.
        if !storage.root.is_dir() {
            if !opts.dry_run {
                db.upsert_storage(storage, &cfg.host.id, StorageStatus::Offline)?;
            }
            warn!(storage_id = %storage.id, root = %storage.root.display(), "storage offline; skipping verify");
            reports.push(VerifyStorageReport {
                storage_id: storage.id.clone(),
                skipped_offline: true,
                dry_run: opts.dry_run,
                checked: 0,
                ok: 0,
                corrupted: 0,
                modified: 0,
                missing: 0,
                io_errors: 0,
                bytes_read: 0,
                elapsed_ms: started.elapsed().as_millis(),
                anomalies: Vec::new(),
            });
            continue;
        }

        let expected_vid = storage
            .volume_id
            .clone()
            .or_else(|| db.get_storage_volume_id(&storage.id).ok().flatten());
        match verify_volume_identity(&storage.root, expected_vid.as_deref()) {
            VolumeCheck::Matched(_) | VolumeCheck::Unconstrained { .. } => {}
            VolumeCheck::MissingMarker { expected } => {
                if !opts.dry_run {
                    db.upsert_storage(storage, &cfg.host.id, StorageStatus::Offline)?;
                }
                warn!(
                    storage_id = %storage.id,
                    expected_volume_id = %expected,
                    "volume_id marker missing (Fail Closed); skipping verify"
                );
                reports.push(VerifyStorageReport {
                    storage_id: storage.id.clone(),
                    skipped_offline: true,
                    dry_run: opts.dry_run,
                    checked: 0,
                    ok: 0,
                    corrupted: 0,
                    modified: 0,
                    missing: 0,
                    io_errors: 0,
                    bytes_read: 0,
                    elapsed_ms: started.elapsed().as_millis(),
                    anomalies: Vec::new(),
                });
                continue;
            }
            VolumeCheck::Mismatch { expected, found } => {
                if !opts.dry_run {
                    db.upsert_storage(storage, &cfg.host.id, StorageStatus::Offline)?;
                }
                warn!(
                    storage_id = %storage.id,
                    expected_volume_id = %expected,
                    found_volume_id = %found,
                    "wrong removable volume mounted (Fail Closed); skipping verify"
                );
                reports.push(VerifyStorageReport {
                    storage_id: storage.id.clone(),
                    skipped_offline: true,
                    dry_run: opts.dry_run,
                    checked: 0,
                    ok: 0,
                    corrupted: 0,
                    modified: 0,
                    missing: 0,
                    io_errors: 0,
                    bytes_read: 0,
                    elapsed_ms: started.elapsed().as_millis(),
                    anomalies: Vec::new(),
                });
                continue;
            }
        }

        if !opts.dry_run {
            db.upsert_storage(storage, &cfg.host.id, StorageStatus::Online)?;
        }

        let candidates =
            db.select_verify_candidates(&storage.id, cutoff_iso.as_deref(), opts.limit)?;
        let total = candidates.len() as u64;
        let workers = cfg.performance.workers_for_storage(storage).max(1);

        let pb = if opts.quiet || total == 0 {
            ProgressBar::hidden()
        } else {
            let p = ProgressBar::with_draw_target(Some(total), ProgressDrawTarget::stderr());
            p.set_style(
                ProgressStyle::with_template(
                    "[{elapsed_precise}] verify {prefix} {pos}/{len} ({percent}%) {msg}",
                )
                .unwrap_or_else(|_| ProgressStyle::default_bar()),
            );
            p.set_prefix(storage.id.clone());
            p
        };

        struct CheckAnomaly {
            cand: wing_photovault_db::VerifyCandidateRow,
            kind: &'static str,
            actual_hash: Option<String>,
            message: String,
            bytes_read: u64,
        }
        enum CheckResult {
            Ok {
                file_id: i64,
                bytes_read: u64,
            },
            Anomaly(Box<CheckAnomaly>),
        }

        let check_one = |cand: wing_photovault_db::VerifyCandidateRow| -> CheckResult {
            let abs_path = match safe_join_rel_path(&storage.root, &cand.rel_path, false) {
                Ok(p) => p,
                Err(err) => {
                    return CheckResult::Anomaly(Box::new(CheckAnomaly {
                        cand,
                        kind: "io_error",
                        actual_hash: None,
                        message: format!("invalid rel_path: {err}"),
                        bytes_read: 0,
                    }));
                }
            };
            let meta = match std::fs::metadata(&abs_path) {
                Ok(m) => m,
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    return CheckResult::Anomaly(Box::new(CheckAnomaly {
                        cand,
                        kind: "missing",
                        actual_hash: None,
                        message: "file missing on online storage".to_string(),
                        bytes_read: 0,
                    }));
                }
                Err(err) => {
                    return CheckResult::Anomaly(Box::new(CheckAnomaly {
                        cand,
                        kind: "io_error",
                        actual_hash: None,
                        message: format!("metadata error: {err}"),
                        bytes_read: 0,
                    }));
                }
            };
            let disk_size = meta.len();
            let disk_mtime = meta.modified().map(system_time_to_unix_ns).unwrap_or(0);

            match hash_file(&abs_path, cand.hash_algo, false) {
                Ok(h) => {
                    if h.hash_hex == cand.expected_hash {
                        CheckResult::Ok {
                            file_id: cand.file_id,
                            bytes_read: h.bytes_read,
                        }
                    } else if disk_size == cand.byte_size && disk_mtime == cand.mtime_ns {
                        CheckResult::Anomaly(Box::new(CheckAnomaly {
                            cand,
                            kind: "corrupted",
                            actual_hash: Some(h.hash_hex),
                            message: "silent bit-rot: hash mismatch with unchanged size and mtime"
                                .to_string(),
                            bytes_read: h.bytes_read,
                        }))
                    } else {
                        let message = format!(
                            "file modified outside WING (size {} -> {}, mtime {} -> {})",
                            cand.byte_size, disk_size, cand.mtime_ns, disk_mtime
                        );
                        CheckResult::Anomaly(Box::new(CheckAnomaly {
                            cand,
                            kind: "modified",
                            actual_hash: Some(h.hash_hex),
                            message,
                            bytes_read: h.bytes_read,
                        }))
                    }
                }
                Err(err) => CheckResult::Anomaly(Box::new(CheckAnomaly {
                    cand,
                    kind: "io_error",
                    actual_hash: None,
                    message: format!("read/hash error: {err}"),
                    bytes_read: 0,
                })),
            }
        };

        let mut ok_ids: Vec<i64> = Vec::new();
        let mut ok_count = 0u64;
        let mut corrupted_count = 0u64;
        let mut modified_count = 0u64;
        let mut missing_count = 0u64;
        let mut io_error_count = 0u64;
        let mut bytes_read_total = 0u64;
        let mut anomalies: Vec<VerifyAnomalyRow> = Vec::new();

        let chunk_size = if opts.cooldown_every > 0 && opts.cooldown_secs > 0 {
            opts.cooldown_every
        } else {
            cfg.performance.db_batch_size.max(256)
        };

        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(workers)
            .build()
            .context("failed to build verify thread pool")?;

        let mut cand_iter = candidates.into_iter();
        loop {
            let chunk: Vec<_> = cand_iter.by_ref().take(chunk_size).collect();
            if chunk.is_empty() {
                break;
            }
            let results: Vec<CheckResult> =
                pool.install(|| chunk.into_par_iter().map(check_one).collect());

            for res in results {
                pb.inc(1);
                match res {
                    CheckResult::Ok {
                        file_id,
                        bytes_read,
                    } => {
                        ok_count += 1;
                        bytes_read_total += bytes_read;
                        ok_ids.push(file_id);
                    }
                    CheckResult::Anomaly(anom) => {
                        let CheckAnomaly {
                            cand,
                            kind,
                            actual_hash,
                            message,
                            bytes_read,
                        } = *anom;
                        bytes_read_total += bytes_read;
                        match kind {
                            "corrupted" => {
                                corrupted_count += 1;
                                if !opts.dry_run {
                                    db.mark_file_presence(cand.file_id, Presence::Corrupted)?;
                                }
                            }
                            "missing" => {
                                missing_count += 1;
                                if !opts.dry_run {
                                    db.mark_file_presence(cand.file_id, Presence::Missing)?;
                                }
                            }
                            "modified" => modified_count += 1,
                            _ => io_error_count += 1,
                        }
                        if !opts.dry_run {
                            db.insert_journal_entry(&JournalEntryInput {
                                op_group_id: op_group_id.clone(),
                                op_type: "verify".to_string(),
                                state: "failed".to_string(),
                                host_id: Some(cfg.host.id.clone()),
                                asset_id: cand.asset_id,
                                file_id: Some(cand.file_id),
                                src_storage_id: Some(cand.storage_id.clone()),
                                src_rel_path: Some(cand.rel_path.clone()),
                                dst_storage_id: None,
                                dst_rel_path: None,
                                expected_algo: Some(cand.hash_algo.as_str().to_string()),
                                expected_hash: Some(cand.expected_hash.clone()),
                                actual_hash: actual_hash.clone(),
                                byte_size: Some(cand.byte_size as i64),
                                error_message: Some(format!("[{kind}] {message}")),
                            })?;
                        }
                        let healthy_copies =
                            db.find_healthy_copies_elsewhere(cand.content_id, cand.file_id)?;
                        anomalies.push(VerifyAnomalyRow {
                            file_id: cand.file_id,
                            storage_id: cand.storage_id,
                            rel_path: cand.rel_path,
                            kind: kind.to_string(),
                            expected_hash: cand.expected_hash,
                            actual_hash,
                            message,
                            healthy_copies_elsewhere: healthy_copies,
                        });
                    }
                }
            }

            if !opts.dry_run && !ok_ids.is_empty() {
                db.record_verify_ok_batch(&ok_ids)?;
                ok_ids.clear();
            }

            let secs = started.elapsed().as_secs_f64().max(0.001);
            let mb_s = (bytes_read_total as f64 / 1_000_000.0) / secs;
            pb.set_message(format!("{}, {:.1} MB/s", human_bytes(bytes_read_total), mb_s));

            if opts.cooldown_every > 0 && opts.cooldown_secs > 0 && cand_iter.len() > 0 {
                pb.set_message(format!("cooling down {}s", opts.cooldown_secs));
                thread::sleep(Duration::from_secs(opts.cooldown_secs));
            }
        }

        pb.finish_and_clear();

        reports.push(VerifyStorageReport {
            storage_id: storage.id.clone(),
            skipped_offline: false,
            dry_run: opts.dry_run,
            checked: total,
            ok: ok_count,
            corrupted: corrupted_count,
            modified: modified_count,
            missing: missing_count,
            io_errors: io_error_count,
            bytes_read: bytes_read_total,
            elapsed_ms: started.elapsed().as_millis(),
            anomalies,
        });
    }

    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&reports)?);
        }
        OutputFormat::Jsonl => {
            for r in &reports {
                println!("{}", serde_json::to_string(r)?);
            }
        }
        OutputFormat::Text => {
            for r in &reports {
                let prefix = if r.dry_run { "[dry-run] " } else { "" };
                if r.skipped_offline {
                    println!("{prefix}[{}] OFFLINE (skipped; no files marked missing)", r.storage_id);
                    continue;
                }
                println!(
                    "{prefix}[{}] checked={} ok={} corrupted={} modified={} missing={} io_errors={} read={} ({:.2}s)",
                    r.storage_id,
                    r.checked,
                    r.ok,
                    r.corrupted,
                    r.modified,
                    r.missing,
                    r.io_errors,
                    human_bytes(r.bytes_read),
                    r.elapsed_ms as f64 / 1000.0
                );
                for a in &r.anomalies {
                    let backup_note = if a.healthy_copies_elsewhere.is_empty() {
                        "NO other healthy copy in catalog!".to_string()
                    } else {
                        format!("healthy copy: {}", a.healthy_copies_elsewhere.join(", "))
                    };
                    println!(
                        "  - [{}] {} — {} ({})",
                        a.kind, a.rel_path, a.message, backup_note
                    );
                }
            }
        }
    }

    Ok(())
}

struct FailedJournalDiagnosis {
    auto_resolvable: bool,
    auto_resolve_reason: Option<String>,
    hint: String,
}

fn diagnose_failed_journal_entry(
    db: &Database,
    row: &wing_photovault_db::JournalRow,
) -> Result<FailedJournalDiagnosis> {
    // 1. Already satisfied at the exact destination path with matching hash
    if let (Some(dst_st), Some(dst_rel)) =
        (row.dst_storage_id.as_deref(), row.dst_rel_path.as_deref())
    {
        if db.has_present_file_at(dst_st, dst_rel, row.expected_hash.as_deref())? {
            return Ok(FailedJournalDiagnosis {
                auto_resolvable: true,
                auto_resolve_reason: Some(
                    "destination already present in catalog with matching hash".to_string(),
                ),
                hint: "解消済み（宛先に同一ファイル存在）: `wingpv journal --resolve-failed` でクローズできます".to_string(),
            });
        }
        // 2. Matching content hash already exists elsewhere on the destination storage (e.g. renamed)
        if let Some(hash) = row.expected_hash.as_deref() {
            if db.has_present_content_hash_on_storage(dst_st, hash)? {
                return Ok(FailedJournalDiagnosis {
                    auto_resolvable: true,
                    auto_resolve_reason: Some(
                        "matching content hash already present on destination storage".to_string(),
                    ),
                    hint: "解消済み（宛先ストレージの別パスに同一ハッシュ存在）: `wingpv journal --resolve-failed` でクローズできます".to_string(),
                });
            }
        }
    }

    // 3. Source file was linked as derivative (exported) or removed/quarantined
    if matches!(row.op_type.as_str(), "backup" | "copy") {
        if let (Some(src_st), Some(src_rel)) =
            (row.src_storage_id.as_deref(), row.src_rel_path.as_deref())
        {
            match db.get_file_role_and_presence(src_st, src_rel)? {
                Some((role, _)) if role == "exported" => {
                    return Ok(FailedJournalDiagnosis {
                        auto_resolvable: true,
                        auto_resolve_reason: Some(
                            "source file was linked as derivative (role=exported)".to_string(),
                        ),
                        hint: "解消済み（派生JPEGとして統合済み）: `wingpv journal --resolve-failed` でクローズできます".to_string(),
                    });
                }
                Some((_, presence)) if presence != "present" => {
                    return Ok(FailedJournalDiagnosis {
                        auto_resolvable: true,
                        auto_resolve_reason: Some(format!(
                            "source file is no longer present in catalog (presence={presence})"
                        )),
                        hint: "解消済み（元ファイルは隔離/削除済み）: `wingpv journal --resolve-failed` でクローズできます".to_string(),
                    });
                }
                None => {
                    return Ok(FailedJournalDiagnosis {
                        auto_resolvable: true,
                        auto_resolve_reason: Some(
                            "source file record no longer exists in catalog".to_string(),
                        ),
                        hint: "解消済み（元ファイルはカタログから削除済み）: `wingpv journal --resolve-failed` でクローズできます".to_string(),
                    });
                }
                _ => {}
            }
        }
    }

    // 4. Not yet auto-resolved: classify root cause and provide actionable guidance
    let err_lower = row
        .error_message
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_jpeg = row
        .src_rel_path
        .as_deref()
        .or(row.dst_rel_path.as_deref())
        .map(|p| {
            let l = p.to_ascii_lowercase();
            l.ends_with(".jpg") || l.ends_with(".jpeg")
        })
        .unwrap_or(false);

    let hint = if row.op_type.eq_ignore_ascii_case("quarantine") {
        format!(
            "隔離失敗（元ファイルは安全に保持されています）: 隔離先の空き容量・権限を確認して再実行、または不要なら `wingpv journal --ignore {}` で無視してください",
            row.id
        )
    } else if row.op_type.eq_ignore_ascii_case("restore") {
        format!(
            "復元失敗: 元パスに別ファイルが既に存在する場合は退避してから `wingpv quarantine --restore` を再実行、不要なら `wingpv journal --ignore {}` で無視してください",
            row.id
        )
    } else if err_lower.contains("different size/content")
        || err_lower.contains("different content")
        || err_lower.contains("conflict")
        || err_lower.contains("refusing overwrite")
    {
        if is_jpeg {
            format!(
                "同名・内容違いの衝突: 宛先原本で差し替え(元は隔離)→ `wingpv conflict --journal-id {} --resolve use-backup -n` / 元を別名で残す→ `--resolve rename --suffix _picasa -n`（派生物統合: `derivatives --candidates` / 無視: `journal --ignore {}`）",
                row.id, row.id
            )
        } else {
            format!(
                "同名・別内容の衝突: 宛先原本で差し替え(元は隔離)→ `wingpv conflict --journal-id {} --resolve use-backup -n` / 元を別名で残す→ `--resolve rename -n`（無視: `journal --ignore {}`）",
                row.id, row.id
            )
        }
    } else if err_lower.contains("no space")
        || err_lower.contains("disk full")
        || err_lower.contains("os error 112")
        || err_lower.contains("os error 28")
        || err_lower.contains("空き容量")
    {
        "ディスク容量不足: 宛先ストレージの空き容量を確保してから再実行すると自動で resolved になります".to_string()
    } else if err_lower.contains("permission denied")
        || err_lower.contains("access is denied")
        || err_lower.contains("アクセスが拒否")
        || err_lower.contains("os error 5")
        || err_lower.contains("os error 32")
        || err_lower.contains("being used by another process")
    {
        format!(
            "権限エラーまたはファイルロック: 他アプリ（現像ソフト等）を閉じて権限を確認後に再実行してください（無視: `wingpv journal --ignore {}`）",
            row.id
        )
    } else if err_lower.contains("offline")
        || err_lower.contains("inaccessible")
        || err_lower.contains("not found")
        || err_lower.contains("missing")
        || err_lower.contains("timed out")
        || err_lower.contains("network")
    {
        "ストレージオフライン/一時I/Oエラー: 接続後に `wingpv backup`（または `import`）を再実行すると自動で resolved になります".to_string()
    } else if row.op_type.eq_ignore_ascii_case("verify") {
        format!(
            "整合性検証エラー: 他ストレージの健全コピーから復元し `wingpv verify` で再確認後、`wingpv journal --ack {}`（意図的に無視する場合は `--ignore {}`）",
            row.id, row.id
        )
    } else {
        format!(
            "原因に対処して再実行するか、確認済みなら `wingpv journal --ack {}`（無視する場合は `--ignore {}`）",
            row.id, row.id
        )
    };

    Ok(FailedJournalDiagnosis {
        auto_resolvable: false,
        auto_resolve_reason: None,
        hint,
    })
}

fn cmd_journal(config_path: &Path, filter: JournalFilter, format: OutputFormat) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }
    let db = Database::open_read_only(&cfg.general.db_path)?;
    let rows = db.list_journal_entries(&filter)?;

    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&rows)?);
        }
        OutputFormat::Jsonl => {
            for r in &rows {
                println!("{}", serde_json::to_string(r)?);
            }
        }
        OutputFormat::Text => {
            if rows.is_empty() {
                println!("No operation journal entries found.");
            } else {
                println!("Operation Journal ({} entries):", rows.len());
                let mut auto_resolvable_count = 0usize;
                let mut failed_groups: std::collections::BTreeMap<String, (usize, i64, i64)> =
                    std::collections::BTreeMap::new();
                for r in &rows {
                    let src = match (&r.src_storage_id, &r.src_rel_path) {
                        (Some(s), Some(p)) => fmt_vault_path(s, p),
                        (None, Some(p)) => p.clone(),
                        _ => "-".to_string(),
                    };
                    let dst = match (&r.dst_storage_id, &r.dst_rel_path) {
                        (Some(s), Some(p)) => format!(" -> {}", fmt_vault_path(s, p)),
                        (None, Some(p)) => format!(" -> {p}"),
                        _ => String::new(),
                    };
                    let err = r
                        .error_message
                        .as_deref()
                        .map(|e| format!("  err={e}"))
                        .unwrap_or_default();
                    println!(
                        "  - #{} [{} | {:<10}] {}  group={}  {}{}{}",
                        r.id, r.op_type, r.state, r.updated_at, r.op_group_id, src, dst, err
                    );
                    if r.state.eq_ignore_ascii_case("failed") {
                        let entry = failed_groups
                            .entry(r.op_group_id.clone())
                            .or_insert((0, r.id, r.id));
                        entry.0 += 1;
                        entry.1 = entry.1.min(r.id);
                        entry.2 = entry.2.max(r.id);
                        if let Ok(diag) = diagnose_failed_journal_entry(&db, r) {
                            if diag.auto_resolvable {
                                auto_resolvable_count += 1;
                            }
                            println!("      -> {}", diag.hint);
                        }
                    }
                }
                let multi_groups: Vec<_> = failed_groups
                    .into_iter()
                    .filter(|(_, (cnt, _, _))| *cnt >= 2)
                    .collect();
                if !multi_groups.is_empty() {
                    println!("\nFailed entries grouped by operation:");
                    for (gid, (cnt, min_id, max_id)) in multi_groups {
                        println!(
                            "  - group={} ({} failed, #{}..#{}) -> `wingpv journal --ack group:{} -n` or `--ignore group:{} -n`",
                            gid, cnt, min_id, max_id, gid, gid
                        );
                    }
                }
                if auto_resolvable_count > 0 {
                    println!(
                        "\nHint: {} failed entry/entries are already resolved in catalog -> run `wingpv journal --resolve-failed -n`",
                        auto_resolvable_count
                    );
                }
            }
        }
    }
    Ok(())
}

/// Parse journal target specifications for `recover --ack` / `--ignore`:
/// - Single ID: `"12"` or `"#12"` (strict: errors if not found or not `failed`)
/// - Range (inclusive, max 10,000): `"10-20"` (non-strict: applies to all `failed` entries in range)
/// - Comma-separated combinations: `"10,12,15-18"`
/// - Operation group: `"group:<op_group_id>"` (expands to all `failed` entries in that group)
fn parse_journal_target_specs(db: &Database, specs: &[String]) -> Result<Vec<(i64, bool)>> {
    const MAX_RANGE_SPAN: i64 = 10_000;
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();

    for raw in specs {
        for part in raw.split(',') {
            let tok = part.trim();
            if tok.is_empty() {
                continue;
            }
            if let Some(group_id) = tok.strip_prefix("group:").or_else(|| tok.strip_prefix("GROUP:"))
            {
                let gid = group_id.trim();
                if gid.is_empty() {
                    anyhow::bail!("invalid journal group spec '{tok}': group ID cannot be empty");
                }
                let ids = db.list_failed_journal_ids_by_group(gid)?;
                if ids.is_empty() {
                    anyhow::bail!("no 'failed' journal entries found in group '{gid}'");
                }
                for id in ids {
                    if seen.insert(id) {
                        out.push((id, false));
                    }
                }
                continue;
            }

            let cleaned = tok.strip_prefix('#').unwrap_or(tok);
            if let Some((a_str, b_str)) = cleaned.split_once('-') {
                let start: i64 = a_str
                    .trim()
                    .strip_prefix('#')
                    .unwrap_or(a_str.trim())
                    .parse()
                    .with_context(|| format!("invalid journal ID range start in '{tok}'"))?;
                let end: i64 = b_str
                    .trim()
                    .strip_prefix('#')
                    .unwrap_or(b_str.trim())
                    .parse()
                    .with_context(|| format!("invalid journal ID range end in '{tok}'"))?;
                if start <= 0 || end < start {
                    anyhow::bail!(
                        "invalid journal ID range '{tok}': expected positive START-END with START <= END"
                    );
                }
                if end - start >= MAX_RANGE_SPAN {
                    anyhow::bail!(
                        "journal ID range '{tok}' exceeds safety limit of {MAX_RANGE_SPAN} entries"
                    );
                }
                for id in start..=end {
                    if seen.insert(id) {
                        out.push((id, false));
                    }
                }
            } else {
                let id: i64 = cleaned
                    .parse()
                    .with_context(|| format!("invalid journal target '{tok}' (expected ID, START-END, or group:<op_group_id>)"))?;
                if id <= 0 {
                    anyhow::bail!("invalid journal ID '{tok}': must be > 0");
                }
                if seen.insert(id) {
                    out.push((id, true));
                }
            }
        }
    }
    Ok(out)
}

struct RecoverOpts<'a> {
    reconcile_incomplete: bool,
    cleanup_tmp: bool,
    storage_filter: Option<&'a str>,
    min_age_mins: u64,
    limit: Option<usize>,
    resolve_failed: bool,
    ack_ids: &'a [String],
    ignore_ids: &'a [String],
    reason: Option<&'a str>,
    dry_run: bool,
}

#[derive(Debug, Serialize)]
struct RecoverJournalAction {
    id: i64,
    op_type: String,
    previous_state: String,
    new_state: String,
    disposition: String,
    destination: Option<String>,
    reason: String,
}

#[derive(Debug, Serialize)]
struct RecoverTmpAction {
    storage_id: String,
    path: String,
    byte_size: u64,
    pid: u32,
    age_mins: u64,
    status: String,
}

#[derive(Debug, Serialize)]
struct RecoverSummary {
    dry_run: bool,
    incomplete_found: usize,
    journal_reconciled: usize,
    journal_superseded: usize,
    journal_interrupted: usize,
    failed_checked: usize,
    failed_resolved: usize,
    failed_acked: usize,
    failed_ignored: usize,
    tmp_scanned_storages: usize,
    tmp_removed: usize,
    tmp_removed_bytes: u64,
    tmp_skipped_recent: usize,
    journal_actions: Vec<RecoverJournalAction>,
    tmp_actions: Vec<RecoverTmpAction>,
}

fn cmd_recover(
    config_path: &Path,
    opts: RecoverOpts<'_>,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }
    let mut db = if opts.dry_run {
        Database::open_read_only(&cfg.general.db_path)?
    } else {
        Database::open(&cfg.general.db_path)?
    };

    let sp = start_spinner(quiet, "ジャーナルを確認中...");
    let mut pending_journal_updates: Vec<(i64, &'static str, String)> = Vec::new();
    let incomplete = if opts.reconcile_incomplete {
        db.list_journal_entries(&JournalFilter {
            op_type: None,
            state: None,
            incomplete_only: true,
            limit: opts.limit,
        })?
    } else {
        Vec::new()
    };

    let mut summary = RecoverSummary {
        dry_run: opts.dry_run,
        incomplete_found: incomplete.len(),
        journal_reconciled: 0,
        journal_superseded: 0,
        journal_interrupted: 0,
        failed_checked: 0,
        failed_resolved: 0,
        failed_acked: 0,
        failed_ignored: 0,
        tmp_scanned_storages: 0,
        tmp_removed: 0,
        tmp_removed_bytes: 0,
        tmp_skipped_recent: 0,
        journal_actions: Vec::new(),
        tmp_actions: Vec::new(),
    };

    for row in &incomplete {
        let already_present = match (&row.dst_storage_id, &row.dst_rel_path) {
            (Some(dst_st), Some(dst_rel)) => {
                db.has_present_file_at(dst_st, dst_rel, row.expected_hash.as_deref())?
            }
            _ => false,
        };

        let (disposition, reason) = if already_present {
            summary.journal_superseded += 1;
            (
                "superseded".to_string(),
                "recovered: destination already present in catalog (completed by a subsequent run)"
                    .to_string(),
            )
        } else if row.state.eq_ignore_ascii_case("planned") {
            summary.journal_interrupted += 1;
            (
                "interrupted_planned".to_string(),
                "recovered: interrupted while planned (no catalog mutation committed)".to_string(),
            )
        } else {
            summary.journal_interrupted += 1;
            (
                "interrupted_uncommitted".to_string(),
                format!(
                    "recovered: interrupted in state '{}' before DB commit (re-run scan/backup/import if needed)",
                    row.state
                ),
            )
        };

        if !opts.dry_run {
            pending_journal_updates.push((row.id, "rolled_back", reason.clone()));
            summary.journal_reconciled += 1;
        }

        let destination = match (&row.dst_storage_id, &row.dst_rel_path) {
            (Some(s), Some(p)) => Some(format!("{s}:{p}")),
            (None, Some(p)) => Some(p.clone()),
            _ => None,
        };

        summary.journal_actions.push(RecoverJournalAction {
            id: row.id,
            op_type: row.op_type.clone(),
            previous_state: row.state.clone(),
            new_state: "rolled_back".to_string(),
            disposition,
            destination,
            reason,
        });
    }

    let mut resolved_ids: std::collections::HashSet<i64> = std::collections::HashSet::new();

    if opts.resolve_failed {
        sp.set_message("失敗ジャーナルを取得中...");
        let failed_rows = db.list_journal_entries(&JournalFilter {
            op_type: None,
            state: Some("failed".to_string()),
            incomplete_only: false,
            limit: opts.limit,
        })?;
        summary.failed_checked = failed_rows.len();
        let total_failed = failed_rows.len();
        for (idx, row) in failed_rows.iter().enumerate() {
            if idx == 0 || (idx + 1) % 25 == 0 || idx + 1 == total_failed {
                sp.set_message(format!(
                    "失敗ジャーナルを診断中... ({}/{})",
                    idx + 1,
                    total_failed
                ));
            }
            let diag = diagnose_failed_journal_entry(&db, row)?;
            if !diag.auto_resolvable {
                continue;
            }
            let reason = diag
                .auto_resolve_reason
                .unwrap_or_else(|| "resolved in catalog".to_string());
            let merged_msg = match row.error_message.as_deref() {
                Some(prev) if !prev.is_empty() => format!("{prev} | resolved: {reason}"),
                _ => format!("resolved: {reason}"),
            };
            if !opts.dry_run {
                pending_journal_updates.push((row.id, "resolved", merged_msg));
            }
            resolved_ids.insert(row.id);
            summary.failed_resolved += 1;

            let destination = match (&row.dst_storage_id, &row.dst_rel_path) {
                (Some(s), Some(p)) => Some(format!("{s}:{p}")),
                (None, Some(p)) => Some(p.clone()),
                _ => None,
            };
            summary.journal_actions.push(RecoverJournalAction {
                id: row.id,
                op_type: row.op_type.clone(),
                previous_state: row.state.clone(),
                new_state: "resolved".to_string(),
                disposition: "auto_resolved_failed".to_string(),
                destination,
                reason,
            });
        }
    }

    let ack_targets = parse_journal_target_specs(&db, opts.ack_ids)?;
    for (ack_id, strict) in ack_targets {
        if resolved_ids.contains(&ack_id) {
            continue;
        }
        let Some(row) = db.get_journal_entry(ack_id)? else {
            if strict {
                anyhow::bail!("journal entry #{ack_id} not found");
            }
            continue;
        };
        if !row.state.eq_ignore_ascii_case("failed") {
            if strict {
                anyhow::bail!(
                    "journal entry #{ack_id} is in state '{}' (only 'failed' entries can be acknowledged with --ack)",
                    row.state
                );
            }
            continue;
        }
        let reason = match opts.reason.map(str::trim).filter(|s| !s.is_empty()) {
            Some(r) => format!("acknowledged by user: {r}"),
            None => "acknowledged by user via `wingpv journal --ack`".to_string(),
        };
        let merged_msg = match row.error_message.as_deref() {
            Some(prev) if !prev.is_empty() => format!("{prev} | resolved: {reason}"),
            _ => format!("resolved: {reason}"),
        };
        if !opts.dry_run {
            pending_journal_updates.push((row.id, "resolved", merged_msg));
        }
        resolved_ids.insert(row.id);
        summary.failed_acked += 1;

        let destination = match (&row.dst_storage_id, &row.dst_rel_path) {
            (Some(s), Some(p)) => Some(format!("{s}:{p}")),
            (None, Some(p)) => Some(p.clone()),
            _ => None,
        };
        summary.journal_actions.push(RecoverJournalAction {
            id: row.id,
            op_type: row.op_type.clone(),
            previous_state: row.state.clone(),
            new_state: "resolved".to_string(),
            disposition: "acked_failed".to_string(),
            destination,
            reason,
        });
    }

    let ignore_targets = parse_journal_target_specs(&db, opts.ignore_ids)?;
    for (ignore_id, strict) in ignore_targets {
        if resolved_ids.contains(&ignore_id) {
            continue;
        }
        let Some(row) = db.get_journal_entry(ignore_id)? else {
            if strict {
                anyhow::bail!("journal entry #{ignore_id} not found");
            }
            continue;
        };
        if !row.state.eq_ignore_ascii_case("failed") {
            if strict {
                anyhow::bail!(
                    "journal entry #{ignore_id} is in state '{}' (only 'failed' entries can be ignored with --ignore)",
                    row.state
                );
            }
            continue;
        }
        let reason = match opts.reason.map(str::trim).filter(|s| !s.is_empty()) {
            Some(r) => format!("ignored by user: {r}"),
            None => "ignored by user via `wingpv journal --ignore`".to_string(),
        };
        let merged_msg = match row.error_message.as_deref() {
            Some(prev) if !prev.is_empty() => format!("{prev} | ignored: {reason}"),
            _ => format!("ignored: {reason}"),
        };
        if !opts.dry_run {
            pending_journal_updates.push((row.id, "ignored", merged_msg));
        }
        resolved_ids.insert(row.id);
        summary.failed_ignored += 1;

        let destination = match (&row.dst_storage_id, &row.dst_rel_path) {
            (Some(s), Some(p)) => Some(format!("{s}:{p}")),
            (None, Some(p)) => Some(p.clone()),
            _ => None,
        };
        summary.journal_actions.push(RecoverJournalAction {
            id: row.id,
            op_type: row.op_type.clone(),
            previous_state: row.state.clone(),
            new_state: "ignored".to_string(),
            disposition: "ignored_failed".to_string(),
            destination,
            reason,
        });
    }

    if !opts.dry_run && !pending_journal_updates.is_empty() {
        sp.set_message(format!(
            "ジャーナル更新をコミット中... ({}件)",
            pending_journal_updates.len()
        ));
        let refs: Vec<(i64, &str, Option<&str>, Option<&str>)> = pending_journal_updates
            .iter()
            .map(|(id, st, msg)| (*id, *st, None, Some(msg.as_str())))
            .collect();
        db.batch_update_journal_states(&refs)?;
    }

    if opts.cleanup_tmp {
        let current_pid = std::process::id();
        let min_age_secs = opts.min_age_mins.saturating_mul(60);

        for st in &cfg.storages {
            if let Some(filter) = opts.storage_filter {
                if st.id != filter {
                    continue;
                }
            }
            // Fail Closed: never touch read_only / external backup storages or offline roots.
            if !st.allows_mutation() || !st.root.is_dir() {
                continue;
            }
            summary.tmp_scanned_storages += 1;
            sp.set_message(format!("一時ファイル (.tmp) を走査中: {}...", st.id));

            for cand in find_wingpv_copy_tmp_files(&st.root) {
                let age_mins = cand.age_secs / 60;

                if cand.pid == current_pid || cand.age_secs < min_age_secs {
                    summary.tmp_skipped_recent += 1;
                    summary.tmp_actions.push(RecoverTmpAction {
                        storage_id: st.id.clone(),
                        path: cand.path.to_string_lossy().into_owned(),
                        byte_size: cand.byte_size,
                        pid: cand.pid,
                        age_mins,
                        status: "skipped_recent_or_active".to_string(),
                    });
                    continue;
                }

                let status = if opts.dry_run {
                    "would_remove".to_string()
                } else {
                    match std::fs::remove_file(&cand.path) {
                        Ok(()) => {
                            summary.tmp_removed += 1;
                            summary.tmp_removed_bytes =
                                summary.tmp_removed_bytes.saturating_add(cand.byte_size);
                            "removed".to_string()
                        }
                        Err(err) => format!("failed: {err}"),
                    }
                };

                summary.tmp_actions.push(RecoverTmpAction {
                    storage_id: st.id.clone(),
                    path: cand.path.to_string_lossy().into_owned(),
                    byte_size: cand.byte_size,
                    pid: cand.pid,
                    age_mins,
                    status,
                });
            }
        }
    }

    sp.finish_and_clear();

    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&summary)?),
        OutputFormat::Jsonl => println!("{}", serde_json::to_string(&summary)?),
        OutputFormat::Text => {
            if summary.dry_run {
                println!("=== Recover Dry-Run (no DB or disk changes made) ===");
            } else {
                println!("=== Recover Summary ===");
            }
            println!(
                "Incomplete journal entries : {} (superseded: {}, interrupted: {}, reconciled: {})",
                summary.incomplete_found,
                summary.journal_superseded,
                summary.journal_interrupted,
                summary.journal_reconciled
            );
            for act in &summary.journal_actions {
                let dst = act.destination.as_deref().unwrap_or("-");
                println!(
                    "  - #{} [{} | {} -> {}] ({})  {}",
                    act.id, act.op_type, act.previous_state, act.new_state, act.disposition, dst
                );
            }
            if opts.resolve_failed || !opts.ack_ids.is_empty() || !opts.ignore_ids.is_empty() {
                println!(
                    "Failed journal resolution: checked={}, auto_resolved={}, acked={}, ignored={}",
                    summary.failed_checked,
                    summary.failed_resolved,
                    summary.failed_acked,
                    summary.failed_ignored
                );
            }
            if opts.cleanup_tmp {
                println!(
                    "\nTemp file cleanup (.wingpv-copy-*.tmp): scanned {} writable storage(s), removed {} ({}), skipped recent/active {}",
                    summary.tmp_scanned_storages,
                    summary.tmp_removed,
                    human_bytes(summary.tmp_removed_bytes),
                    summary.tmp_skipped_recent
                );
                for t in &summary.tmp_actions {
                    println!(
                        "  - [{}] {} ({}, age={}m, pid={}) {}",
                        t.status,
                        t.storage_id,
                        human_bytes(t.byte_size),
                        t.age_mins,
                        t.pid,
                        t.path
                    );
                }
            }
            if summary.dry_run
                && (summary.incomplete_found > 0
                    || summary.failed_resolved > 0
                    || summary.failed_acked > 0
                    || summary.failed_ignored > 0
                    || !summary.tmp_actions.is_empty())
            {
                println!("\nRun without `--dry-run` to apply recovery.");
            }
        }
    }

    Ok(())
}

#[derive(Debug, Serialize)]
struct ResolveConflictReport {
    dry_run: bool,
    mode: ResolveConflictMode,
    src_storage_id: String,
    src_rel_path: String,
    src_byte_size: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    src_resolution: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dst_storage_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dst_rel_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dst_byte_size: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dst_resolution: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    quarantine_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    quarantine_record_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    renamed_rel_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    resolved_journal_id: Option<i64>,
}

fn build_renamed_rel_path(rel_path: &str, suffix: &str) -> Result<(String, String, String)> {
    let clean_suffix = suffix.trim();
    if clean_suffix.is_empty()
        || clean_suffix.len() > 40
        || !clean_suffix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        anyhow::bail!(
            "invalid --suffix '{}': must be 1..=40 ASCII alphanumeric, '_', or '-' characters",
            suffix
        );
    }
    let normalized = rel_path.replace('\\', "/");
    let (parent, file_name) = match normalized.rfind('/') {
        Some(idx) => (&normalized[..idx], &normalized[idx + 1..]),
        None => ("", normalized.as_str()),
    };
    if file_name.is_empty() {
        anyhow::bail!("invalid relative path '{}': missing filename", rel_path);
    }

    // Preserve double extensions such as `IMG_0001.CR3.xmp`
    let (stem, ext_part) = match file_name.rfind('.') {
        Some(dot) if dot > 0 => {
            let ext1 = &file_name[dot + 1..];
            let base1 = &file_name[..dot];
            if is_sidecar_extension(&ext1.to_ascii_lowercase()) {
                if let Some(dot2) = base1.rfind('.') {
                    if dot2 > 0 {
                        (&base1[..dot2], &file_name[dot2..])
                    } else {
                        (base1, &file_name[dot..])
                    }
                } else {
                    (base1, &file_name[dot..])
                }
            } else {
                (base1, &file_name[dot..])
            }
        }
        _ => (file_name, ""),
    };

    let new_stem = format!("{stem}{clean_suffix}");
    let new_file_name = format!("{new_stem}{ext_part}");
    let new_rel_path = if parent.is_empty() {
        new_file_name.clone()
    } else {
        format!("{parent}/{new_file_name}")
    };
    Ok((new_rel_path, new_file_name, new_stem))
}

fn format_resolution(w: Option<i64>, h: Option<i64>) -> Option<String> {
    match (w, h) {
        (Some(w), Some(h)) if w > 0 && h > 0 => Some(format!("{w}x{h}")),
        _ => None,
    }
}

fn hash_algo_from_str(s: Option<&str>, fallback: HashAlgorithm) -> HashAlgorithm {
    match s.map(|v| v.to_ascii_lowercase()).as_deref() {
        Some("blake3") => HashAlgorithm::Blake3,
        Some("sha256") => HashAlgorithm::Sha256,
        _ => fallback,
    }
}

#[derive(Debug, Serialize)]
struct ConflictListPairSummary {
    src_storage_id: String,
    dst_storage_id: String,
    total_conflicts: usize,
    smaller_src_count: usize,
    non_smaller_src_count: usize,
}

#[derive(Debug, Serialize)]
struct ConflictListFolderSummary {
    src_storage_id: String,
    dst_storage_id: String,
    folder: String,
    total_conflicts: usize,
    smaller_src_count: usize,
    non_smaller_src_count: usize,
}

#[derive(Debug, Serialize)]
struct ConflictListItem {
    src_storage_id: String,
    dst_storage_id: String,
    rel_path: String,
    src_byte_size: i64,
    dst_byte_size: i64,
    src_copies: u64,
    dst_copies: u64,
    src_missing_exif: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    src_resolution: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dst_resolution: Option<String>,
    src_smaller_than_dst: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    diagnosis: Option<ConflictPairDiagnosis>,
}

#[derive(Debug, Clone, Serialize)]
struct ConflictPairDiagnosis {
    verdict: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    first_diff_offset: Option<u64>,
    src_verdict: FileHealthVerdict,
    dst_verdict: FileHealthVerdict,
    src_issues: Vec<String>,
    dst_issues: Vec<String>,
    recommended_action: String,
}

fn diagnose_conflict_pair(
    cfg: &Config,
    src: &wing_photovault_db::ConflictFileDetail,
    dst: &wing_photovault_db::ConflictFileDetail,
) -> ConflictPairDiagnosis {
    let storage_map: std::collections::HashMap<&str, &StorageConfig> =
        cfg.storages.iter().map(|s| (s.id.as_str(), s)).collect();

    let inspect_side = |side: &wing_photovault_db::ConflictFileDetail| -> (Option<PathBuf>, FileDiagnosticReport) {
        let Some(&st) = storage_map.get(side.storage_id.as_str()) else {
            return (
                None,
                FileDiagnosticReport {
                    verdict: FileHealthVerdict::Offline,
                    exists: false,
                    disk_bytes: None,
                    size_matches: None,
                    hash_matches: None,
                    actual_hash: None,
                    format_ok: None,
                    exif_ok: None,
                    zero_filled_head: false,
                    zero_filled_tail: false,
                    issues: vec![format!("storage '{}' is not configured", side.storage_id)],
                },
            );
        };
        if !st.root.is_dir() {
            return (
                None,
                FileDiagnosticReport {
                    verdict: FileHealthVerdict::Offline,
                    exists: false,
                    disk_bytes: None,
                    size_matches: None,
                    hash_matches: None,
                    actual_hash: None,
                    format_ok: None,
                    exif_ok: None,
                    zero_filled_head: false,
                    zero_filled_tail: false,
                    issues: vec![format!("storage '{}' is offline", side.storage_id)],
                },
            );
        }
        match safe_join_rel_path(&st.root, &side.rel_path, false) {
            Ok(abs) => {
                let exp_hash = side.hash_hex.as_deref().map(|h| {
                    let algo = side
                        .hash_algo
                        .as_deref()
                        .map(parse_hash_algo_str)
                        .unwrap_or(HashAlgorithm::Blake3);
                    (algo, h)
                });
                let rep = diagnose_file_on_disk(
                    &abs,
                    Some(side.byte_size.max(0) as u64),
                    exp_hash,
                    false,
                );
                (Some(abs), rep)
            }
            Err(err) => (
                None,
                FileDiagnosticReport {
                    verdict: FileHealthVerdict::Unreadable,
                    exists: false,
                    disk_bytes: None,
                    size_matches: None,
                    hash_matches: None,
                    actual_hash: None,
                    format_ok: None,
                    exif_ok: None,
                    zero_filled_head: false,
                    zero_filled_tail: false,
                    issues: vec![err],
                },
            ),
        }
    };

    let (src_abs, src_diag) = inspect_side(src);
    let (dst_abs, dst_diag) = inspect_side(dst);

    let diff_off = match (&src_abs, &dst_abs) {
        (Some(a), Some(b)) if src_diag.exists && dst_diag.exists => {
            first_diff_offset(a, b).ok().flatten()
        }
        _ => None,
    };

    let src_bad = matches!(
        src_diag.verdict,
        FileHealthVerdict::Corrupt | FileHealthVerdict::HashMismatch
    );
    let dst_bad = matches!(
        dst_diag.verdict,
        FileHealthVerdict::Corrupt | FileHealthVerdict::HashMismatch
    );
    let any_offline = matches!(
        src_diag.verdict,
        FileHealthVerdict::Offline | FileHealthVerdict::Missing | FileHealthVerdict::Unreadable
    ) || matches!(
        dst_diag.verdict,
        FileHealthVerdict::Offline | FileHealthVerdict::Missing | FileHealthVerdict::Unreadable
    );

    let (verdict, recommended_action) = if any_offline {
        (
            "OFFLINE/MISSING",
            "bring both storages online and re-run `wingpv conflict --diagnose`".to_string(),
        )
    } else if src_bad && !dst_bad {
        (
            "SRC CORRUPT",
            format!(
                "wingpv conflict {} --backup {} --resolve use-backup --allow-larger-src -n  (or --resolve trash --allow-last-copy -n)",
                fmt_vault_path(&src.storage_id, &src.rel_path),
                dst.storage_id
            ),
        )
    } else if dst_bad && !src_bad {
        (
            "BAK CORRUPT",
            "DO NOT use-backup (backup copy appears corrupt; inspect backup storage)".to_string(),
        )
    } else if src_bad && dst_bad {
        (
            "BOTH CORRUPT",
            "both copies failed structural check; inspect other backups before modifying".to_string(),
        )
    } else if src.byte_size < dst.byte_size {
        (
            "RESIZED/SHRUNK",
            format!(
                "wingpv conflict {} --backup {} --resolve use-backup -n",
                fmt_vault_path(&src.storage_id, &src.rel_path),
                dst.storage_id
            ),
        )
    } else {
        (
            "BOTH VALID (DIFF)",
            format!(
                "inspect visually, then `--resolve rename` or `--resolve quarantine` (src={})",
                fmt_vault_path(&src.storage_id, &src.rel_path)
            ),
        )
    };

    ConflictPairDiagnosis {
        verdict: verdict.to_string(),
        first_diff_offset: diff_off,
        src_verdict: src_diag.verdict,
        dst_verdict: dst_diag.verdict,
        src_issues: src_diag.issues,
        dst_issues: dst_diag.issues,
        recommended_action,
    }
}

#[derive(Debug, Serialize)]
struct ConflictListReport {
    total_conflicts: usize,
    smaller_src_count: usize,
    non_smaller_src_count: usize,
    by_pair: Vec<ConflictListPairSummary>,
    by_folder: Vec<ConflictListFolderSummary>,
    items: Vec<ConflictListItem>,
}

fn managed_non_backup_storage_ids(cfg: &Config) -> Vec<&str> {
    cfg.storages
        .iter()
        .filter(|s| {
            s.allows_mutation()
                && s.tier != StorageTier::Backup
                && s.tier != StorageTier::Quarantine
                && s.backup_mode == BackupMode::None
        })
        .map(|s| s.id.as_str())
        .collect()
}

fn cmd_conflict(
    config_path: &Path,
    args: &ConflictArgs,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    if args.list && args.resolve.is_some() {
        anyhow::bail!("cannot combine `--list` and `--resolve`");
    }

    let (resolved_storage, resolved_path) = resolve_storage_and_path_target(
        config_path,
        args.target.as_deref(),
        None,
        None,
    )?;

    let Some(mode) = args.resolve else {
        return cmd_conflict_list(
            config_path,
            resolved_storage.as_deref(),
            resolved_path.as_deref(),
            args.backup.as_deref(),
            args.limit,
            args.diagnose || args.only_corrupt,
            args.only_corrupt,
            quiet,
            format,
        );
    };

    if matches!(
        mode,
        ResolveConflictMode::Quarantine | ResolveConflictMode::Trash
    ) {
        return cmd_conflict_remove_src(
            config_path,
            resolved_storage.as_deref(),
            resolved_path.as_deref(),
            args,
            mode,
            quiet,
            format,
        );
    }

    // Resolve mode: decide single-file vs batch mode
    let path_is_prefix = resolved_path
        .as_deref()
        .map(|p| {
            let norm = p.replace('\\', "/");
            norm.ends_with('/') || norm.ends_with('*')
        })
        .unwrap_or(false);
    let is_single =
        args.journal_id.is_some() || (resolved_path.is_some() && !path_is_prefix);

    if is_single {
        let req = ResolveConflictArgs {
            journal_id: args.journal_id,
            storage: resolved_storage,
            path: resolved_path,
            path_prefix: None,
            all: false,
            from: args.backup.clone(),
            mode,
            suffix: args.suffix.clone(),
            quarantine_to: args.quarantine_dir.clone(),
            allow_larger_src: args.allow_larger_src,
            limit: args.limit,
            dry_run: args.dry_run,
            yes: args.yes,
        };
        return cmd_resolve_conflict(config_path, &req, quiet, format);
    }

    // Batch mode: auto-infer (src_storage, backup_storage) if unambiguous
    let mut src_st = resolved_storage;
    let mut dst_st = args.backup.clone();
    let effective_prefix = resolved_path.as_deref().map(|p| {
        p.replace('\\', "/")
            .trim_end_matches('*')
            .to_string()
    });

    if src_st.is_none() || dst_st.is_none() {
        let cfg = load_config_or_default(config_path)?;
        if !cfg.general.db_path.exists() {
            anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
        }
        let db = Database::open_read_only(&cfg.general.db_path)?;
        let managed_ids: Vec<&str> = match src_st.as_deref() {
            Some(s) => vec![s],
            None => managed_non_backup_storage_ids(&cfg),
        };
        let sp = start_spinner(
            quiet || !matches!(format, OutputFormat::Text),
            "同パス内容衝突をカタログから検索中...",
        );
        let pairs = db.list_all_managed_conflicts(&managed_ids, effective_prefix.as_deref())?;
        sp.finish_and_clear();
        let mut distinct_pairs: std::collections::BTreeSet<(String, String)> =
            std::collections::BTreeSet::new();
        for (s, d) in &pairs {
            if let Some(ref b) = dst_st {
                if &d.storage_id != b {
                    continue;
                }
            }
            distinct_pairs.insert((s.storage_id.clone(), d.storage_id.clone()));
        }
        if distinct_pairs.is_empty() {
            if matches!(format, OutputFormat::Text) {
                println!("No same-path conflicts found matching the specified target.");
            } else {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "total_conflicts": 0,
                        "message": "no same-path conflicts found"
                    }))?
                );
            }
            return Ok(());
        }
        if distinct_pairs.len() > 1 {
            let pair_list: Vec<String> = distinct_pairs
                .iter()
                .map(|(s, d)| format!("{s} <- {d}"))
                .collect();
            anyhow::bail!(
                "multiple storage pairs have conflicts ({}); specify `<storage>` and/or `--backup <backup_storage_id>` to disambiguate (Fail Closed)",
                pair_list.join(", ")
            );
        }
        let (inferred_src, inferred_dst) = distinct_pairs.into_iter().next().unwrap();
        if src_st.is_none() {
            src_st = Some(inferred_src);
        }
        if dst_st.is_none() {
            dst_st = Some(inferred_dst);
        }
    }

    let req = ResolveConflictArgs {
        journal_id: None,
        storage: src_st,
        path: None,
        path_prefix: effective_prefix.clone(),
        all: effective_prefix.is_none(),
        from: dst_st,
        mode,
        suffix: args.suffix.clone(),
        quarantine_to: args.quarantine_dir.clone(),
        allow_larger_src: args.allow_larger_src,
        limit: args.limit,
        dry_run: args.dry_run,
        yes: args.yes,
    };
    cmd_resolve_conflict(config_path, &req, quiet, format)
}

#[allow(clippy::too_many_arguments)]
fn cmd_conflict_list(
    config_path: &Path,
    storage_filter: Option<&str>,
    path_prefix: Option<&str>,
    backup_filter: Option<&str>,
    limit: usize,
    diagnose: bool,
    only_corrupt: bool,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }
    let db = Database::open_read_only(&cfg.general.db_path)?;
    let managed_ids: Vec<&str> = match storage_filter {
        Some(s) => vec![s],
        None => managed_non_backup_storage_ids(&cfg),
    };
    let clean_prefix = path_prefix.map(|p| p.replace('\\', "/").trim_end_matches('*').to_string());
    let sp = start_spinner(
        quiet || !matches!(format, OutputFormat::Text),
        "同パス内容衝突をカタログから検索中...",
    );
    let filtered = match (storage_filter, backup_filter) {
        (Some(src), Some(dst)) => {
            db.list_same_path_conflicts(src, dst, clean_prefix.as_deref())?
        }
        _ => {
            let raw_pairs = db.list_all_managed_conflicts(&managed_ids, clean_prefix.as_deref())?;
            raw_pairs
                .into_iter()
                .filter(|(_, d)| backup_filter.map(|b| d.storage_id == b).unwrap_or(true))
                .collect()
        }
    };
    let all_cids: Vec<i64> = filtered
        .iter()
        .flat_map(|(s, d)| [s.content_id, d.content_id].into_iter().flatten())
        .collect::<std::collections::HashSet<i64>>()
        .into_iter()
        .collect();
    let copy_counts = db.count_present_copies_by_content_ids(&all_cids)?;
    sp.finish_and_clear();

    let diag_sp = if diagnose && !filtered.is_empty() {
        Some(start_spinner(
            quiet || !matches!(format, OutputFormat::Text),
            &format!("衝突ペア {} 件の実ファイルを診断中...", filtered.len()),
        ))
    } else {
        None
    };

    let mut pair_map: std::collections::BTreeMap<(String, String), (usize, usize, usize)> =
        std::collections::BTreeMap::new();
    let mut folder_map: std::collections::BTreeMap<(String, String, String), (usize, usize, usize)> =
        std::collections::BTreeMap::new();
    let mut smaller_src_count = 0usize;
    let mut non_smaller_src_count = 0usize;
    let mut items = Vec::with_capacity(filtered.len());

    for (s, d) in &filtered {
        let diag = if diagnose {
            Some(diagnose_conflict_pair(&cfg, s, d))
        } else {
            None
        };
        if only_corrupt
            && diag.as_ref().map(|x| x.verdict.as_str()) != Some("SRC CORRUPT")
        {
            continue;
        }
        let smaller = s.byte_size < d.byte_size;
        if smaller {
            smaller_src_count += 1;
        } else {
            non_smaller_src_count += 1;
        }
        let pe = pair_map
            .entry((s.storage_id.clone(), d.storage_id.clone()))
            .or_insert((0, 0, 0));
        pe.0 += 1;
        if smaller {
            pe.1 += 1;
        } else {
            pe.2 += 1;
        }
        let folder = s
            .rel_path
            .rfind('/')
            .map(|i| format!("{}/", &s.rel_path[..i]))
            .unwrap_or_else(|| "/".to_string());
        let fe = folder_map
            .entry((s.storage_id.clone(), d.storage_id.clone(), folder))
            .or_insert((0, 0, 0));
        fe.0 += 1;
        if smaller {
            fe.1 += 1;
        } else {
            fe.2 += 1;
        }
        let src_copies = s
            .content_id
            .and_then(|c| copy_counts.get(&c).copied())
            .unwrap_or(1);
        let dst_copies = d
            .content_id
            .and_then(|c| copy_counts.get(&c).copied())
            .unwrap_or(1);
        let src_has_exif =
            s.width.is_some() || s.height.is_some() || s.captured_at.is_some() || s.camera_model.is_some();
        let dst_has_exif =
            d.width.is_some() || d.height.is_some() || d.captured_at.is_some() || d.camera_model.is_some();
        items.push(ConflictListItem {
            src_storage_id: s.storage_id.clone(),
            dst_storage_id: d.storage_id.clone(),
            rel_path: s.rel_path.clone(),
            src_byte_size: s.byte_size,
            dst_byte_size: d.byte_size,
            src_copies,
            dst_copies,
            src_missing_exif: !src_has_exif && dst_has_exif,
            src_resolution: format_resolution(s.width, s.height),
            dst_resolution: format_resolution(d.width, d.height),
            src_smaller_than_dst: smaller,
            diagnosis: diag,
        });
    }
    if let Some(sp) = diag_sp {
        sp.finish_and_clear();
    }

    let by_pair: Vec<ConflictListPairSummary> = pair_map
        .into_iter()
        .map(|((src_storage_id, dst_storage_id), (total, sm, nsm))| ConflictListPairSummary {
            src_storage_id,
            dst_storage_id,
            total_conflicts: total,
            smaller_src_count: sm,
            non_smaller_src_count: nsm,
        })
        .collect();

    let by_folder: Vec<ConflictListFolderSummary> = folder_map
        .into_iter()
        .map(|((src_storage_id, dst_storage_id, folder), (total, sm, nsm))| {
            ConflictListFolderSummary {
                src_storage_id,
                dst_storage_id,
                folder,
                total_conflicts: total,
                smaller_src_count: sm,
                non_smaller_src_count: nsm,
            }
        })
        .collect();

    let report = ConflictListReport {
        total_conflicts: items.len(),
        smaller_src_count,
        non_smaller_src_count,
        by_pair,
        by_folder,
        items,
    };

    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&report)?),
        OutputFormat::Jsonl => {
            for item in &report.items {
                println!("{}", serde_json::to_string(item)?);
            }
        }
        OutputFormat::Text => {
            if report.total_conflicts == 0 {
                println!("No same-path differing-content conflicts found.");
                return Ok(());
            }
            println!(
                "Same-Path Conflicts: total={}  (src < backup: {}, src >= backup: {})",
                report.total_conflicts, report.smaller_src_count, report.non_smaller_src_count
            );
            println!("\nBy Storage Pair:");
            for p in &report.by_pair {
                println!(
                    "  - {} <- {} : {} conflict(s) (src < backup: {}, src >= backup: {})",
                    p.src_storage_id,
                    p.dst_storage_id,
                    p.total_conflicts,
                    p.smaller_src_count,
                    p.non_smaller_src_count
                );
            }
            if !report.by_folder.is_empty() {
                println!("\nBy Folder (top 15):");
                let mut sorted_folders: Vec<&ConflictListFolderSummary> =
                    report.by_folder.iter().collect();
                sorted_folders.sort_by(|a, b| {
                    b.total_conflicts
                        .cmp(&a.total_conflicts)
                        .then_with(|| a.folder.cmp(&b.folder))
                });
                for f in sorted_folders.iter().take(15) {
                    println!(
                        "  - {:>5}  {}  (backup: {}, src<bak={}, src>=bak={})",
                        f.total_conflicts,
                        fmt_vault_path(&f.src_storage_id, &f.folder),
                        f.dst_storage_id,
                        f.smaller_src_count,
                        f.non_smaller_src_count
                    );
                }
                if sorted_folders.len() > 15 {
                    println!("  ... and {} more folder(s)", sorted_folders.len() - 15);
                }
            }
            let show_n = if limit == 0 {
                report.items.len()
            } else {
                limit.min(report.items.len())
            };
            if show_n > 0 {
                println!("\nSample Conflicts ({show_n} of {}):", report.items.len());
                for item in report.items.iter().take(show_n) {
                    let s_res = item.src_resolution.as_deref().unwrap_or("-");
                    let d_res = item.dst_resolution.as_deref().unwrap_or("-");
                    let marker = if let Some(diag) = &item.diagnosis {
                        diag.verdict.as_str()
                    } else if item.src_smaller_than_dst {
                        "src<bak"
                    } else {
                        "src>=bak"
                    };
                    let delta = item.src_byte_size - item.dst_byte_size;
                    let delta_note = if delta == 0 {
                        "same-bytes".to_string()
                    } else if delta > 0 {
                        format!("+{}B", delta)
                    } else {
                        format!("-{}B", delta.unsigned_abs())
                    };
                    let exif_tag = if item.src_missing_exif {
                        " [src:EXIF欠損]"
                    } else {
                        ""
                    };
                    println!(
                        "  - [{}] {}  src={} ({})  vs  {}={} ({})  [{} | copies={}v{}]{}",
                        marker,
                        fmt_vault_path(&item.src_storage_id, &item.rel_path),
                        human_bytes(item.src_byte_size.max(0) as u64),
                        s_res,
                        item.dst_storage_id,
                        human_bytes(item.dst_byte_size.max(0) as u64),
                        d_res,
                        delta_note,
                        item.src_copies,
                        item.dst_copies,
                        exif_tag
                    );
                    if let Some(diag) = &item.diagnosis {
                        let diff_s = diag
                            .first_diff_offset
                            .map(|o| format!("0x{o:X} ({o} B)"))
                            .unwrap_or_else(|| "-".to_string());
                        println!(
                            "      diagnose: src={}  bak={}  first_diff={}  -> {}",
                            diag.src_verdict.as_badge(),
                            diag.dst_verdict.as_badge(),
                            diff_s,
                            diag.recommended_action
                        );
                        for iss in &diag.src_issues {
                            println!("        src! {iss}");
                        }
                        for iss in &diag.dst_issues {
                            println!("        bak! {iss}");
                        }
                    }
                }
                if report.items.len() > show_n {
                    println!(
                        "  ... and {} more (use `--limit 0` to show all)",
                        report.items.len() - show_n
                    );
                }
            }
            if let Some(first_pair) = report.by_pair.first() {
                println!("\nNext steps (preview with `-n`):");
                println!(
                    "  wingpv conflict {} --backup {} --diagnose",
                    first_pair.src_storage_id, first_pair.dst_storage_id
                );
                println!(
                    "  wingpv conflict {} --backup {} --resolve use-backup -n",
                    first_pair.src_storage_id, first_pair.dst_storage_id
                );
                println!(
                    "  wingpv conflict {} --backup {} --resolve trash --only-corrupt --allow-last-copy -n",
                    first_pair.src_storage_id, first_pair.dst_storage_id
                );
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
struct ConflictRemoveSrcItem {
    src_storage_id: String,
    dst_storage_id: String,
    rel_path: String,
    byte_size: u64,
    is_last_copy: bool,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    record_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct ConflictRemoveSrcReport {
    mode: String,
    dry_run: bool,
    matched: usize,
    succeeded: usize,
    would_apply: usize,
    last_copy_count: usize,
    skipped: usize,
    errors: usize,
    total_bytes: u64,
    items: Vec<ConflictRemoveSrcItem>,
}

/// Handle `wingpv conflict [TARGET] --resolve quarantine` and `--resolve trash`:
/// moves the conflicting `src` file into quarantine or `.wing-photovault-trash/` without touching `bak`.
fn cmd_conflict_remove_src(
    config_path: &Path,
    storage_filter: Option<&str>,
    path_filter: Option<&str>,
    args: &ConflictArgs,
    mode: ResolveConflictMode,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }

    let mut db = if args.dry_run {
        Database::open_read_only(&cfg.general.db_path)?
    } else {
        let db = Database::open(&cfg.general.db_path)?;
        db.upsert_host(&cfg.host.id, &cfg.host.name, current_host_os())?;
        db
    };

    let managed_ids: Vec<&str> = match storage_filter {
        Some(s) => vec![s],
        None => managed_non_backup_storage_ids(&cfg),
    };
    let clean_prefix = path_filter.map(|p| p.replace('\\', "/").trim_end_matches('*').to_string());
    let sp = start_spinner(
        quiet || !matches!(format, OutputFormat::Text),
        "同パス内容衝突をカタログから検索中...",
    );
    let raw_pairs = match (storage_filter, args.backup.as_deref()) {
        (Some(src), Some(dst)) => {
            db.list_same_path_conflicts(src, dst, clean_prefix.as_deref())?
        }
        _ => {
            let all = db.list_all_managed_conflicts(&managed_ids, clean_prefix.as_deref())?;
            all.into_iter()
                .filter(|(_, d)| {
                    args.backup
                        .as_deref()
                        .map(|b| d.storage_id == b)
                        .unwrap_or(true)
                })
                .collect()
        }
    };
    sp.finish_and_clear();

    // Deduplicate by src.file_id (in case multiple backup storages conflict with the same src file)
    let mut seen_src: std::collections::HashSet<i64> = std::collections::HashSet::new();
    let mut pairs = Vec::new();
    for (s, d) in raw_pairs {
        if seen_src.insert(s.file_id) {
            if args.only_corrupt {
                let diag = diagnose_conflict_pair(&cfg, &s, &d);
                if diag.verdict != "SRC CORRUPT" {
                    continue;
                }
            }
            pairs.push((s, d));
        }
    }

    let storage_map: std::collections::HashMap<&str, &StorageConfig> =
        cfg.storages.iter().map(|s| (s.id.as_str(), s)).collect();

    let mut prepared = Vec::with_capacity(pairs.len());
    let mut last_copy_count = 0usize;
    let mut total_bytes = 0u64;
    for (s, d) in pairs {
        let is_last_copy = match s.content_id {
            Some(cid) => db.count_present_copies_for_content(cid, Some(s.file_id))? == 0,
            None => true,
        };
        if is_last_copy {
            last_copy_count += 1;
        }
        total_bytes = total_bytes.saturating_add(s.byte_size.max(0) as u64);
        prepared.push((s, d, is_last_copy));
    }

    let mode_label = match mode {
        ResolveConflictMode::Quarantine => "quarantine",
        ResolveConflictMode::Trash => "trash",
        _ => unreachable!(),
    };

    if !args.dry_run {
        if mode == ResolveConflictMode::Trash && last_copy_count > 0 && !args.allow_last_copy {
            anyhow::bail!(
                "refusing to trash {last_copy_count} conflicting source file(s) with no other copy of their content hash; preview with `-n` or pass `--allow-last-copy`"
            );
        }
        if !args.yes && !prepared.is_empty() && matches!(format, OutputFormat::Text) {
            let dest_desc = if mode == ResolveConflictMode::Trash {
                "ゴミ箱（.wing-photovault-trash）"
            } else {
                "隔離ボックス（quarantine）"
            };
            let warn = if last_copy_count > 0 {
                format!("（うち LAST COPY {last_copy_count} 件を含む）")
            } else {
                String::new()
            };
            if !ux::confirm_yes_no(&format!(
                "衝突している管理対象ファイル {} 件（{}）{}を{dest_desc}へ移動しますか？（バックアップ側は非破壊）",
                prepared.len(),
                human_bytes(total_bytes),
                warn
            ))? {
                println!("処理をキャンセルしました。");
                return Ok(());
            }
        }
    }

    let explicit_q_root: Option<PathBuf> = if let Some(dir) = args.quarantine_dir.as_ref() {
        Some(dir.clone())
    } else {
        cfg.storages
            .iter()
            .find(|s| s.tier == StorageTier::Quarantine && s.allows_mutation())
            .map(|qs| qs.root.clone())
    };
    let op_stamp = chrono::Utc::now().format("%Y%m%dT%H%M%S_%3f").to_string();
    let op_group_id = format!("conflict-{mode_label}-{}", chrono::Utc::now().timestamp_millis());
    let expires_at = compute_trash_expires_at(cfg.trash.retention_days);

    let mut report = ConflictRemoveSrcReport {
        mode: mode_label.to_string(),
        dry_run: args.dry_run,
        matched: prepared.len(),
        succeeded: 0,
        would_apply: 0,
        last_copy_count,
        skipped: 0,
        errors: 0,
        total_bytes: 0,
        items: Vec::with_capacity(prepared.len()),
    };

    for (src, dst, is_last_copy) in prepared {
        let sz = src.byte_size.max(0) as u64;
        let Some(&st) = storage_map.get(src.storage_id.as_str()) else {
            report.errors += 1;
            report.items.push(ConflictRemoveSrcItem {
                src_storage_id: src.storage_id,
                dst_storage_id: dst.storage_id,
                rel_path: src.rel_path,
                byte_size: sz,
                is_last_copy,
                status: "error".into(),
                record_id: None,
                detail: Some("source storage not configured".into()),
            });
            continue;
        };
        if !st.allows_mutation() || st.tier == StorageTier::Backup || !st.root.is_dir() {
            report.skipped += 1;
            report.items.push(ConflictRemoveSrcItem {
                src_storage_id: src.storage_id,
                dst_storage_id: dst.storage_id,
                rel_path: src.rel_path,
                byte_size: sz,
                is_last_copy,
                status: "skipped_unsafe".into(),
                record_id: None,
                detail: Some("source storage is protected or offline (Fail Closed)".into()),
            });
            continue;
        }
        let src_abs = match safe_join_rel_path(&st.root, &src.rel_path, false) {
            Ok(p) => p,
            Err(err) => {
                report.errors += 1;
                report.items.push(ConflictRemoveSrcItem {
                    src_storage_id: src.storage_id,
                    dst_storage_id: dst.storage_id,
                    rel_path: src.rel_path,
                    byte_size: sz,
                    is_last_copy,
                    status: "error".into(),
                    record_id: None,
                    detail: Some(err),
                });
                continue;
            }
        };
        if !src_abs.is_file() {
            report.errors += 1;
            report.items.push(ConflictRemoveSrcItem {
                src_storage_id: src.storage_id,
                dst_storage_id: dst.storage_id,
                rel_path: src.rel_path,
                byte_size: sz,
                is_last_copy,
                status: "error".into(),
                record_id: None,
                detail: Some(format!("source file missing on disk: {}", src_abs.display())),
            });
            continue;
        }
        let Some(content_id) = src.content_id else {
            report.errors += 1;
            report.items.push(ConflictRemoveSrcItem {
                src_storage_id: src.storage_id,
                dst_storage_id: dst.storage_id,
                rel_path: src.rel_path,
                byte_size: sz,
                is_last_copy,
                status: "error".into(),
                record_id: None,
                detail: Some("missing content_id in catalog".into()),
            });
            continue;
        };
        let hash_algo_str = src
            .hash_algo
            .clone()
            .unwrap_or_else(|| "blake3".to_string());
        let hash_hex = src.hash_hex.clone().unwrap_or_default();
        let algo = parse_hash_algo_str(&hash_algo_str);

        let (box_root, box_rel) = match mode {
            ResolveConflictMode::Quarantine => match explicit_q_root.as_ref() {
                Some(qr) => (qr.clone(), format!("{op_stamp}/{}/{}", src.storage_id, src.rel_path)),
                None => (
                    st.root.join(QUARANTINE_DIR_NAME),
                    format!("{op_stamp}/{}", src.rel_path),
                ),
            },
            ResolveConflictMode::Trash => (
                st.root.join(TRASH_DIR_NAME),
                format!("{op_stamp}/{}", src.rel_path),
            ),
            _ => unreachable!(),
        };
        let box_abs = match safe_join_rel_path(&box_root, &box_rel, false) {
            Ok(p) => p,
            Err(err) => {
                report.errors += 1;
                report.items.push(ConflictRemoveSrcItem {
                    src_storage_id: src.storage_id,
                    dst_storage_id: dst.storage_id,
                    rel_path: src.rel_path,
                    byte_size: sz,
                    is_last_copy,
                    status: "error".into(),
                    record_id: None,
                    detail: Some(err),
                });
                continue;
            }
        };
        let box_abs_str = box_abs.to_string_lossy().into_owned();

        if args.dry_run {
            report.would_apply += 1;
            report.total_bytes += sz;
            report.items.push(ConflictRemoveSrcItem {
                src_storage_id: src.storage_id,
                dst_storage_id: dst.storage_id,
                rel_path: src.rel_path,
                byte_size: sz,
                is_last_copy,
                status: format!("would_{mode_label}"),
                record_id: None,
                detail: Some(box_abs_str),
            });
            continue;
        }

        let jid = db.insert_journal_entry(&JournalEntryInput {
            op_group_id: op_group_id.clone(),
            op_type: format!("conflict_{mode_label}"),
            state: "planned".to_string(),
            host_id: Some(cfg.host.id.clone()),
            asset_id: src.asset_id,
            file_id: Some(src.file_id),
            src_storage_id: Some(src.storage_id.clone()),
            src_rel_path: Some(src.rel_path.clone()),
            dst_storage_id: Some(src.storage_id.clone()),
            dst_rel_path: Some(box_abs_str.clone()),
            expected_algo: Some(hash_algo_str.clone()),
            expected_hash: (!hash_hex.is_empty()).then_some(hash_hex.clone()),
            actual_hash: None,
            byte_size: Some(src.byte_size),
            error_message: is_last_copy.then(|| "last_copy_confirmed".to_string()),
        })?;

        match move_file_to_hidden_box(&src_abs, &box_abs, algo, &hash_hex, false) {
            Ok(()) => {
                let rec_id = match mode {
                    ResolveConflictMode::Quarantine => {
                        let qid = db.commit_quarantine_record(&QuarantineRecordInput {
                            file_id: src.file_id,
                            asset_id: src.asset_id,
                            content_id,
                            orig_storage_id: src.storage_id.clone(),
                            orig_rel_path: src.rel_path.clone(),
                            orig_role: src.role.clone(),
                            quarantine_path: box_abs_str,
                            hash_algo: hash_algo_str,
                            hash_hex,
                            byte_size: src.byte_size,
                            reason: format!("conflict:{}", dst.storage_id),
                        })?;
                        db.update_journal_state(jid, "committed", None, None)?;
                        qid
                    }
                    ResolveConflictMode::Trash => db.commit_trash_record(
                        &TrashRecordInput {
                            file_id: src.file_id,
                            asset_id: src.asset_id,
                            content_id,
                            orig_storage_id: src.storage_id.clone(),
                            orig_rel_path: src.rel_path.clone(),
                            orig_role: src.role.clone(),
                            trash_path: box_abs_str,
                            hash_algo: hash_algo_str,
                            hash_hex,
                            byte_size: src.byte_size,
                            reason: format!("conflict:{}", dst.storage_id),
                            is_last_copy,
                            expires_at: expires_at.clone(),
                        },
                        Some(jid),
                    )?,
                    _ => unreachable!(),
                };
                report.succeeded += 1;
                report.total_bytes += sz;
                report.items.push(ConflictRemoveSrcItem {
                    src_storage_id: src.storage_id,
                    dst_storage_id: dst.storage_id,
                    rel_path: src.rel_path,
                    byte_size: sz,
                    is_last_copy,
                    status: format!("{mode_label}d"),
                    record_id: Some(rec_id),
                    detail: None,
                });
            }
            Err(err) => {
                let msg = format!("{err}");
                let _ = db.update_journal_state(jid, "failed", None, Some(&msg));
                report.errors += 1;
                report.items.push(ConflictRemoveSrcItem {
                    src_storage_id: src.storage_id,
                    dst_storage_id: dst.storage_id,
                    rel_path: src.rel_path,
                    byte_size: sz,
                    is_last_copy,
                    status: "error".into(),
                    record_id: None,
                    detail: Some(msg),
                });
            }
        }
    }

    if report.succeeded > 0 {
        refresh_summaries_with_spinner(&db, quiet);
    }

    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&report)?),
        OutputFormat::Jsonl => {
            for item in &report.items {
                println!("{}", serde_json::to_string(item)?);
            }
        }
        OutputFormat::Text => {
            let prefix = if report.dry_run { "[dry-run] " } else { "" };
            println!(
                "{prefix}Conflict Resolve ({}): matched={} succeeded={} would_apply={} bytes={} last_copy={} skipped={} errors={}",
                report.mode,
                report.matched,
                report.succeeded,
                report.would_apply,
                human_bytes(report.total_bytes),
                report.last_copy_count,
                report.skipped,
                report.errors
            );
            for item in &report.items {
                let rid = item
                    .record_id
                    .map(|id| format!(" #{id}"))
                    .unwrap_or_default();
                let warn = if item.is_last_copy { " [LAST COPY!]" } else { "" };
                let detail = item
                    .detail
                    .as_deref()
                    .map(|d| format!(" — {d}"))
                    .unwrap_or_default();
                println!(
                    "  - [{:<17}]{} {} ({}){}{}",
                    item.status,
                    rid,
                    fmt_vault_path(&item.src_storage_id, &item.rel_path),
                    human_bytes(item.byte_size),
                    warn,
                    detail
                );
            }
        }
    }

    Ok(())
}

fn cmd_resolve_conflict(
    config_path: &Path,
    args: &ResolveConflictArgs,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let path_is_wildcard = args
        .path
        .as_deref()
        .map(|p| {
            let norm = p.replace('\\', "/");
            norm.ends_with('*') || norm.ends_with('/')
        })
        .unwrap_or(false);
    if args.all || args.path_prefix.is_some() || path_is_wildcard {
        return cmd_resolve_conflict_batch(config_path, args, quiet, format);
    }

    let cfg = load_config_or_default(config_path)?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }

    let mut db = if args.dry_run {
        Database::open_read_only(&cfg.general.db_path)?
    } else {
        Database::open(&cfg.general.db_path)?
    };

    // 1. Resolve target (src_storage, src_rel_path, dst_storage, dst_rel_path, failed_journal_id)
    let (src_storage_id, src_rel_path, dst_storage_id, dst_rel_path, failed_journal_id) =
        if let Some(jid) = args.journal_id {
            let row = db
                .get_journal_entry(jid)?
                .with_context(|| format!("journal entry #{jid} not found"))?;
            let src_st = args
                .storage
                .clone()
                .or(row.src_storage_id.clone())
                .with_context(|| format!("journal entry #{jid} has no src_storage_id"))?;
            let src_rel = args
                .path
                .clone()
                .or(row.src_rel_path.clone())
                .with_context(|| format!("journal entry #{jid} has no src_rel_path"))?;
            let dst_st = args.from.clone().or(row.dst_storage_id.clone());
            let dst_rel = row.dst_rel_path.clone().or_else(|| Some(src_rel.clone()));
            (src_st, src_rel, dst_st, dst_rel, Some(jid))
        } else {
            let src_st = args
                .storage
                .clone()
                .context("either --journal-id or <storage:path> target must be provided")?;
            let src_rel = args
                .path
                .clone()
                .context("either --journal-id or <storage:path> target must be provided")?;
            let dst_st = args.from.clone();
            let dst_rel = Some(src_rel.clone());
            (src_st, src_rel, dst_st, dst_rel, None)
        };

    // 2. Fail Closed: validate managed source storage (NEVER mutate read_only / external / backup)
    let src_storage = cfg
        .storages
        .iter()
        .find(|s| s.id == src_storage_id)
        .with_context(|| format!("source storage '{}' not found in config", src_storage_id))?;
    if !src_storage.allows_mutation()
        || src_storage.tier == StorageTier::Backup
        || src_storage.backup_mode != BackupMode::None
    {
        anyhow::bail!(
            "refusing to modify protected/backup storage '{}' (access_mode={:?}, tier={:?}, backup_mode={:?}); Fail Closed",
            src_storage.id,
            src_storage.access_mode,
            src_storage.tier,
            src_storage.backup_mode
        );
    }
    if !src_storage.root.is_dir() {
        anyhow::bail!(
            "source storage '{}' is offline: {}",
            src_storage.id,
            src_storage.root.display()
        );
    }
    match verify_volume_identity(&src_storage.root, src_storage.volume_id.as_deref()) {
        VolumeCheck::Matched(_) | VolumeCheck::Unconstrained { .. } => {}
        VolumeCheck::MissingMarker { expected } => {
            anyhow::bail!(
                "source storage '{}' missing volume_id marker (expected={}); Fail Closed",
                src_storage.id,
                expected
            );
        }
        VolumeCheck::Mismatch { expected, found } => {
            anyhow::bail!(
                "source storage '{}' volume_id mismatch (expected={}, found={}); Fail Closed",
                src_storage.id,
                expected,
                found
            );
        }
    }

    let src_detail = db
        .get_file_conflict_detail(&src_storage_id, &src_rel_path)?
        .with_context(|| {
            format!("source file '{src_storage_id}:{src_rel_path}' not found in catalog")
        })?;
    if src_detail.presence != "present" {
        anyhow::bail!(
            "source file '{src_storage_id}:{src_rel_path}' is not present in catalog (presence={})",
            src_detail.presence
        );
    }
    let src_abs = safe_join_rel_path(&src_storage.root, &src_rel_path, false)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    if !src_abs.is_file() {
        anyhow::bail!("source file missing on disk: {}", src_abs.display());
    }

    let src_res = format_resolution(src_detail.width, src_detail.height);

    match args.mode {
        ResolveConflictMode::UseBackup => {
            let dst_st_id = match dst_storage_id {
                Some(id) => id,
                None => {
                    let mut candidates: Vec<String> = Vec::new();
                    for s in &cfg.storages {
                        if s.id == src_storage_id
                            || (s.tier != StorageTier::Backup && s.backup_mode == BackupMode::None)
                        {
                            continue;
                        }
                        if let Some(d) = db.get_file_conflict_detail(&s.id, &src_rel_path)? {
                            if d.presence == "present"
                                && d.content_id.is_some()
                                && d.content_id != src_detail.content_id
                            {
                                candidates.push(s.id.clone());
                            }
                        }
                    }
                    candidates.sort();
                    candidates.dedup();
                    match candidates.len() {
                        1 => candidates.remove(0),
                        0 => anyhow::bail!(
                            "--resolve use-backup requires --backup <backup_storage_id> (no conflicting backup copy found for '{src_storage_id}:{src_rel_path}')"
                        ),
                        _ => anyhow::bail!(
                            "multiple conflicting backup storages found for '{src_storage_id}:{src_rel_path}': {}; specify `--backup <backup_storage_id>`",
                            candidates.join(", ")
                        ),
                    }
                }
            };
            if dst_st_id == src_storage_id {
                anyhow::bail!(
                    "--backup storage '{}' must differ from source storage '{}' (Fail Closed)",
                    dst_st_id,
                    src_storage_id
                );
            }
            let dst_rel = dst_rel_path.unwrap_or_else(|| src_rel_path.clone());
            let dst_storage = cfg
                .storages
                .iter()
                .find(|s| s.id == dst_st_id)
                .with_context(|| format!("backup storage '{}' not found in config", dst_st_id))?;
            if !dst_storage.root.is_dir() {
                anyhow::bail!(
                    "backup storage '{}' is offline: {}",
                    dst_storage.id,
                    dst_storage.root.display()
                );
            }
            match verify_volume_identity(&dst_storage.root, dst_storage.volume_id.as_deref()) {
                VolumeCheck::Matched(_) | VolumeCheck::Unconstrained { .. } => {}
                VolumeCheck::MissingMarker { expected } => {
                    anyhow::bail!(
                        "backup storage '{}' missing volume_id marker (expected={}); Fail Closed",
                        dst_storage.id,
                        expected
                    );
                }
                VolumeCheck::Mismatch { expected, found } => {
                    anyhow::bail!(
                        "backup storage '{}' volume_id mismatch (expected={}, found={}); Fail Closed",
                        dst_storage.id,
                        expected,
                        found
                    );
                }
            }
            let dst_detail = db
                .get_file_conflict_detail(&dst_st_id, &dst_rel)?
                .with_context(|| {
                    format!("backup file '{dst_st_id}:{dst_rel}' not found in catalog")
                })?;
            if dst_detail.presence != "present" {
                anyhow::bail!(
                    "backup file '{dst_st_id}:{dst_rel}' is not present in catalog (presence={})",
                    dst_detail.presence
                );
            }
            if src_detail.content_id.is_some() && src_detail.content_id == dst_detail.content_id {
                anyhow::bail!(
                    "source '{src_storage_id}:{src_rel_path}' and backup '{dst_st_id}:{dst_rel}' already have identical content; nothing to resolve"
                );
            }
            let dst_abs = safe_join_rel_path(&dst_storage.root, &dst_rel, false)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if !dst_abs.is_file() {
                anyhow::bail!("backup file missing on disk: {}", dst_abs.display());
            }

            let quarantine_root: Option<PathBuf> = if let Some(dir) = args.quarantine_to.as_ref() {
                Some(dir.clone())
            } else if let Some(qs) = cfg
                .storages
                .iter()
                .find(|s| s.tier == StorageTier::Quarantine && s.allows_mutation())
            {
                Some(qs.root.clone())
            } else {
                Some(src_storage.root.join(QUARANTINE_DIR_NAME))
            };
            let op_group_id = format!("resolve-conflict-{}", chrono::Utc::now().timestamp_millis());
            let q_rel = format!("{op_group_id}/{src_storage_id}/{src_rel_path}");
            let quarantine_abs: Option<PathBuf> = match quarantine_root.as_ref() {
                Some(qr) => Some(
                    safe_join_rel_path(qr, &q_rel, false)
                        .map_err(|e| anyhow::anyhow!("{e}"))?,
                ),
                None => None,
            };
            let dst_res = format_resolution(dst_detail.width, dst_detail.height);

            if args.dry_run {
                let report = ResolveConflictReport {
                    dry_run: true,
                    mode: ResolveConflictMode::UseBackup,
                    src_storage_id: src_storage_id.clone(),
                    src_rel_path: src_rel_path.clone(),
                    src_byte_size: src_detail.byte_size,
                    src_resolution: src_res.clone(),
                    dst_storage_id: Some(dst_st_id.clone()),
                    dst_rel_path: Some(dst_rel.clone()),
                    dst_byte_size: Some(dst_detail.byte_size),
                    dst_resolution: dst_res.clone(),
                    quarantine_path: quarantine_abs
                        .as_ref()
                        .map(|p| p.to_string_lossy().into_owned()),
                    quarantine_record_id: None,
                    renamed_rel_path: None,
                    resolved_journal_id: failed_journal_id,
                };
                print_resolve_conflict_report(&report, format)?;
                return Ok(());
            }
            let quarantine_abs = quarantine_abs.context("quarantine destination missing")?;

            if !args.yes && matches!(format, OutputFormat::Text) {
                println!("=== Resolve Conflict (use-backup) ===");
                println!(
                    "  コピー元 (バックアップ): {} ({}, {})",
                    fmt_vault_path(&dst_st_id, &dst_rel),
                    human_bytes(dst_detail.byte_size.max(0) as u64),
                    dst_res.as_deref().unwrap_or("-")
                );
                println!(
                    "  置換対象 (上書き先)    : {} ({}, {})",
                    fmt_vault_path(&src_storage_id, &src_rel_path),
                    human_bytes(src_detail.byte_size.max(0) as u64),
                    src_res.as_deref().unwrap_or("-")
                );
                println!("  旧ファイル退避先       : {}", quarantine_abs.display());
                print!("\n旧ファイルを隔離退避し、バックアップ原本で差し替えますか？ [y/N]: ");
                io::stdout().flush()?;
                let mut line = String::new();
                io::stdin().read_line(&mut line)?;
                let ans = line.trim().to_ascii_lowercase();
                if ans != "y" && ans != "yes" {
                    println!("キャンセルしました。変更は行っていません。");
                    return Ok(());
                }
            }

            let src_algo = hash_algo_from_str(src_detail.hash_algo.as_deref(), cfg.hash.algorithm);
            let dst_algo = hash_algo_from_str(dst_detail.hash_algo.as_deref(), cfg.hash.algorithm);

            let sp = start_spinner(quiet, "元ファイルとバックアップ原本のハッシュを検証中...");
            let src_disk_hash = hash_file(&src_abs, src_algo, false)?.hash_hex;
            if let Some(ref expected) = src_detail.hash_hex {
                if !expected.eq_ignore_ascii_case(&src_disk_hash) {
                    sp.finish_and_clear();
                    anyhow::bail!(
                        "source file hash mismatch on disk vs catalog ({} != {}); run `wingpv scan {}` first (Fail Closed)",
                        src_disk_hash,
                        expected,
                        src_storage_id
                    );
                }
            }
            let dst_disk_hash = hash_file(&dst_abs, dst_algo, false)?.hash_hex;
            if let Some(ref expected) = dst_detail.hash_hex {
                if !expected.eq_ignore_ascii_case(&dst_disk_hash) {
                    sp.finish_and_clear();
                    anyhow::bail!(
                        "backup file hash mismatch on disk vs catalog ({} != {}); refusing replacement (Fail Closed)",
                        dst_disk_hash,
                        expected
                    );
                }
            }

            let journal_id = db.insert_journal_entry(&JournalEntryInput {
                op_group_id: op_group_id.clone(),
                op_type: "resolve_conflict".to_string(),
                state: "planned".to_string(),
                host_id: Some(cfg.host.id.clone()),
                asset_id: dst_detail.asset_id,
                file_id: Some(src_detail.file_id),
                src_storage_id: Some(dst_st_id.clone()),
                src_rel_path: Some(dst_rel.clone()),
                dst_storage_id: Some(src_storage_id.clone()),
                dst_rel_path: Some(src_rel_path.clone()),
                expected_algo: Some(dst_algo.as_str().to_string()),
                expected_hash: Some(dst_disk_hash.clone()),
                actual_hash: None,
                byte_size: Some(dst_detail.byte_size),
                error_message: None,
            })?;

            // Step A: Hash-verified copy of old src -> quarantine
            sp.set_message("元ファイルを隔離フォルダへコピー＆ハッシュ検証中...");
            let q_copy = verified_copy_file(
                &src_abs,
                &quarantine_abs,
                src_algo,
                Some(&src_disk_hash),
                false,
            );
            if !matches!(q_copy.status, CopyStatus::Copied | CopyStatus::SkippedIdentical) {
                sp.finish_and_clear();
                let msg = format!(
                    "quarantine copy failed (status={:?}): {}",
                    q_copy.status,
                    q_copy.detail.as_deref().unwrap_or("")
                );
                let _ = db.update_journal_state(
                    journal_id,
                    "failed",
                    q_copy.hash_hex.as_deref(),
                    Some(&msg),
                );
                anyhow::bail!("{msg}");
            }

            // Step B: Remove old src ONLY after quarantine copy is verified on disk
            std::fs::remove_file(&src_abs).with_context(|| {
                format!(
                    "failed to remove old source file after quarantine (safe copy at {})",
                    quarantine_abs.display()
                )
            })?;

            // Step C: Hash-verified copy of backup original -> src
            sp.set_message("バックアップ原本を元パスへコピー＆ハッシュ検証中...");
            let restore_copy = verified_copy_file(
                &dst_abs,
                &src_abs,
                dst_algo,
                Some(&dst_disk_hash),
                false,
            );
            if restore_copy.status != CopyStatus::Copied {
                sp.finish_and_clear();
                let _ = verified_copy_file(
                    &quarantine_abs,
                    &src_abs,
                    src_algo,
                    Some(&src_disk_hash),
                    false,
                );
                let msg = format!(
                    "backup copy verification failed (status={:?}): {}",
                    restore_copy.status,
                    restore_copy.detail.as_deref().unwrap_or("")
                );
                let _ = db.update_journal_state(
                    journal_id,
                    "failed",
                    restore_copy.hash_hex.as_deref(),
                    Some(&msg),
                );
                anyhow::bail!(
                    "{msg}; old source preserved in quarantine: {}",
                    quarantine_abs.display()
                );
            }

            let new_meta = std::fs::metadata(&src_abs)?;
            let new_byte_size = new_meta.len() as i64;
            let new_mtime_ns = new_meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos() as i64)
                .unwrap_or(dst_detail.mtime_ns);
            let src_content_id = src_detail
                .content_id
                .context("source file has no content_id in catalog")?;

            sp.set_message("カタログ DB とジャーナルを更新中...");
            let qrec_id = db.commit_conflict_replace_from_backup(
                &QuarantineRecordInput {
                    file_id: src_detail.file_id,
                    asset_id: src_detail.asset_id,
                    content_id: src_content_id,
                    orig_storage_id: src_storage_id.clone(),
                    orig_rel_path: src_rel_path.clone(),
                    orig_role: src_detail.role.clone(),
                    quarantine_path: quarantine_abs.to_string_lossy().into_owned(),
                    hash_algo: src_algo.as_str().to_string(),
                    hash_hex: src_disk_hash,
                    byte_size: src_detail.byte_size,
                    reason: format!(
                        "resolve-conflict: replaced from {}",
                        fmt_vault_path(&dst_st_id, &dst_rel)
                    ),
                },
                src_detail.file_id,
                dst_detail.content_id,
                dst_detail.asset_id,
                new_byte_size,
                new_mtime_ns,
                journal_id,
                restore_copy.hash_hex.as_deref().unwrap_or(&dst_disk_hash),
                failed_journal_id,
            )?;
            sp.finish_and_clear();
            refresh_summaries_with_spinner(&db, quiet);

            let report = ResolveConflictReport {
                dry_run: false,
                mode: ResolveConflictMode::UseBackup,
                src_storage_id,
                src_rel_path,
                src_byte_size: src_detail.byte_size,
                src_resolution: src_res,
                dst_storage_id: Some(dst_st_id),
                dst_rel_path: Some(dst_rel),
                dst_byte_size: Some(dst_detail.byte_size),
                dst_resolution: dst_res,
                quarantine_path: Some(quarantine_abs.to_string_lossy().into_owned()),
                quarantine_record_id: Some(qrec_id),
                renamed_rel_path: None,
                resolved_journal_id: failed_journal_id,
            };
            print_resolve_conflict_report(&report, format)?;
        }
        ResolveConflictMode::Rename => {
            let (new_rel_path, new_file_name, new_file_stem) =
                build_renamed_rel_path(&src_rel_path, &args.suffix)?;
            let new_abs = safe_join_rel_path(&src_storage.root, &new_rel_path, false)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if new_abs.exists() {
                anyhow::bail!(
                    "refusing to rename: destination already exists on disk: {} (Safety Invariant #2)",
                    new_abs.display()
                );
            }
            if db.get_file_conflict_detail(&src_storage_id, &new_rel_path)?.is_some() {
                anyhow::bail!(
                    "refusing to rename: destination already exists in catalog: {}:{}",
                    src_storage_id,
                    new_rel_path
                );
            }

            if args.dry_run {
                let report = ResolveConflictReport {
                    dry_run: true,
                    mode: ResolveConflictMode::Rename,
                    src_storage_id,
                    src_rel_path,
                    src_byte_size: src_detail.byte_size,
                    src_resolution: src_res,
                    dst_storage_id,
                    dst_rel_path,
                    dst_byte_size: None,
                    dst_resolution: None,
                    quarantine_path: None,
                    quarantine_record_id: None,
                    renamed_rel_path: Some(new_rel_path),
                    resolved_journal_id: failed_journal_id,
                };
                print_resolve_conflict_report(&report, format)?;
                return Ok(());
            }

            if !args.yes && matches!(format, OutputFormat::Text) {
                println!("=== Resolve Conflict (rename) ===");
                println!("  リネーム元: {}", fmt_vault_path(&src_storage_id, &src_rel_path));
                println!("  リネーム先: {}", fmt_vault_path(&src_storage_id, &new_rel_path));
                print!("\n元ファイルをリネームして DB を更新しますか？ [y/N]: ");
                io::stdout().flush()?;
                let mut line = String::new();
                io::stdin().read_line(&mut line)?;
                let ans = line.trim().to_ascii_lowercase();
                if ans != "y" && ans != "yes" {
                    println!("キャンセルしました。変更は行っていません。");
                    return Ok(());
                }
            }

            let op_group_id = format!("resolve-conflict-{}", chrono::Utc::now().timestamp_millis());
            let journal_id = db.insert_journal_entry(&JournalEntryInput {
                op_group_id,
                op_type: "resolve_conflict".to_string(),
                state: "planned".to_string(),
                host_id: Some(cfg.host.id.clone()),
                asset_id: src_detail.asset_id,
                file_id: Some(src_detail.file_id),
                src_storage_id: Some(src_storage_id.clone()),
                src_rel_path: Some(src_rel_path.clone()),
                dst_storage_id: Some(src_storage_id.clone()),
                dst_rel_path: Some(new_rel_path.clone()),
                expected_algo: src_detail.hash_algo.clone(),
                expected_hash: src_detail.hash_hex.clone(),
                actual_hash: src_detail.hash_hex.clone(),
                byte_size: Some(src_detail.byte_size),
                error_message: None,
            })?;

            if new_abs.exists() {
                let _ = db.update_journal_state(
                    journal_id,
                    "failed",
                    None,
                    Some("destination appeared before rename"),
                );
                anyhow::bail!("destination appeared before rename: {}", new_abs.display());
            }
            std::fs::rename(&src_abs, &new_abs).with_context(|| {
                format!(
                    "failed to rename {} -> {}",
                    src_abs.display(),
                    new_abs.display()
                )
            })?;

            db.commit_conflict_rename_src(
                src_detail.file_id,
                &src_storage_id,
                &new_rel_path,
                &new_file_name,
                &new_file_stem,
                journal_id,
                failed_journal_id,
            )?;
            refresh_summaries_with_spinner(&db, quiet);

            let report = ResolveConflictReport {
                dry_run: false,
                mode: ResolveConflictMode::Rename,
                src_storage_id,
                src_rel_path,
                src_byte_size: src_detail.byte_size,
                src_resolution: src_res,
                dst_storage_id,
                dst_rel_path,
                dst_byte_size: None,
                dst_resolution: None,
                quarantine_path: None,
                quarantine_record_id: None,
                renamed_rel_path: Some(new_rel_path),
                resolved_journal_id: failed_journal_id,
            };
            print_resolve_conflict_report(&report, format)?;
        }
        ResolveConflictMode::Quarantine | ResolveConflictMode::Trash => {
            unreachable!("handled by cmd_conflict_remove_src");
        }
    }

    Ok(())
}

fn print_resolve_conflict_report(
    report: &ResolveConflictReport,
    format: OutputFormat,
) -> Result<()> {
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(report)?),
        OutputFormat::Jsonl => println!("{}", serde_json::to_string(report)?),
        OutputFormat::Text => {
            let prefix = if report.dry_run { "[dry-run] " } else { "" };
            match report.mode {
                ResolveConflictMode::UseBackup => {
                    println!("{prefix}Resolve conflict (use-backup):");
                    if let (Some(dst_st), Some(dst_rel)) =
                        (&report.dst_storage_id, &report.dst_rel_path)
                    {
                        println!(
                            "  from (backup)  : {} ({}, {})",
                            fmt_vault_path(dst_st, dst_rel),
                            human_bytes(report.dst_byte_size.unwrap_or(0).max(0) as u64),
                            report.dst_resolution.as_deref().unwrap_or("-")
                        );
                    }
                    println!(
                        "  to   (replace) : {} ({}, {})",
                        fmt_vault_path(&report.src_storage_id, &report.src_rel_path),
                        human_bytes(report.src_byte_size.max(0) as u64),
                        report.src_resolution.as_deref().unwrap_or("-")
                    );
                    if let Some(ref qp) = report.quarantine_path {
                        if let Some(qid) = report.quarantine_record_id {
                            println!("  quarantined old: #{qid} -> {qp}");
                        } else {
                            println!("  quarantine plan: {qp}");
                        }
                    }
                    if let Some(jid) = report.resolved_journal_id {
                        if report.dry_run {
                            println!("  journal to resolve : #{jid}");
                        } else {
                            println!("  journal resolved   : #{jid}");
                        }
                    }
                }
                ResolveConflictMode::Rename => {
                    println!("{prefix}Resolve conflict (rename):");
                    println!("  from: {}", fmt_vault_path(&report.src_storage_id, &report.src_rel_path));
                    if let Some(ref new_rel) = report.renamed_rel_path {
                        println!("  to  : {}", fmt_vault_path(&report.src_storage_id, new_rel));
                    }
                    if let Some(jid) = report.resolved_journal_id {
                        if report.dry_run {
                            println!("  journal to resolve : #{jid}");
                        } else {
                            println!("  journal resolved   : #{jid}");
                        }
                    }
                }
                ResolveConflictMode::Quarantine | ResolveConflictMode::Trash => {
                    unreachable!("handled by cmd_conflict_remove_src");
                }
            }
            if report.dry_run {
                if report.mode == ResolveConflictMode::UseBackup && report.quarantine_path.is_none()
                {
                    println!(
                        "\nRun without `--dry-run` and pass `--quarantine-dir <DIR>` (or configure a `tier = \"quarantine\"` storage) to apply."
                    );
                } else {
                    println!("\nRun without `--dry-run` to apply.");
                }
            }
        }
    }
    Ok(())
}

#[derive(Debug, Serialize)]
struct ResolveConflictBatchItem {
    rel_path: String,
    src_byte_size: i64,
    dst_byte_size: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    src_resolution: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dst_resolution: Option<String>,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
}

#[derive(Debug, Serialize)]
struct ResolveConflictBatchReport {
    dry_run: bool,
    mode: ResolveConflictMode,
    src_storage_id: String,
    dst_storage_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    path_prefix: Option<String>,
    total_conflicts: usize,
    eligible: usize,
    resolved: usize,
    skipped_src_not_smaller: usize,
    failed: usize,
    quarantine_bytes: u64,
    restore_bytes: u64,
    items: Vec<ResolveConflictBatchItem>,
}

fn cmd_resolve_conflict_batch(
    config_path: &Path,
    args: &ResolveConflictArgs,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }
    let src_storage_id = args
        .storage
        .clone()
        .context("batch conflict resolution requires `<storage>` target")?;
    let dst_storage_id = args
        .from
        .clone()
        .context("batch conflict resolution requires `--backup <backup_storage_id>`")?;
    if dst_storage_id == src_storage_id {
        anyhow::bail!(
            "--backup storage '{}' must differ from source storage '{}' (Fail Closed)",
            dst_storage_id,
            src_storage_id
        );
    }

    let effective_prefix: Option<String> = if args.all {
        args.path_prefix.clone()
    } else if let Some(ref p) = args.path_prefix {
        Some(p.clone())
    } else {
        args.path.as_deref().map(|p| {
            p.replace('\\', "/").trim_end_matches('*').to_string()
        })
    };

    let src_storage = cfg
        .storages
        .iter()
        .find(|s| s.id == src_storage_id)
        .with_context(|| format!("source storage '{}' not found in config", src_storage_id))?;
    if !src_storage.allows_mutation()
        || src_storage.tier == StorageTier::Backup
        || src_storage.backup_mode != BackupMode::None
    {
        anyhow::bail!(
            "refusing to modify protected/backup storage '{}' (access_mode={:?}, tier={:?}, backup_mode={:?}); Fail Closed",
            src_storage.id,
            src_storage.access_mode,
            src_storage.tier,
            src_storage.backup_mode
        );
    }
    if !src_storage.root.is_dir() {
        anyhow::bail!(
            "source storage '{}' is offline: {}",
            src_storage.id,
            src_storage.root.display()
        );
    }
    match verify_volume_identity(&src_storage.root, src_storage.volume_id.as_deref()) {
        VolumeCheck::Matched(_) | VolumeCheck::Unconstrained { .. } => {}
        VolumeCheck::MissingMarker { expected } => {
            anyhow::bail!(
                "source storage '{}' missing volume_id marker (expected={}); Fail Closed",
                src_storage.id,
                expected
            );
        }
        VolumeCheck::Mismatch { expected, found } => {
            anyhow::bail!(
                "source storage '{}' volume_id mismatch (expected={}, found={}); Fail Closed",
                src_storage.id,
                expected,
                found
            );
        }
    }

    let dst_storage = cfg
        .storages
        .iter()
        .find(|s| s.id == dst_storage_id)
        .with_context(|| format!("backup storage '{}' not found in config", dst_storage_id))?;
    if !dst_storage.root.is_dir() {
        anyhow::bail!(
            "backup storage '{}' is offline: {}",
            dst_storage.id,
            dst_storage.root.display()
        );
    }
    match verify_volume_identity(&dst_storage.root, dst_storage.volume_id.as_deref()) {
        VolumeCheck::Matched(_) | VolumeCheck::Unconstrained { .. } => {}
        VolumeCheck::MissingMarker { expected } => {
            anyhow::bail!(
                "backup storage '{}' missing volume_id marker (expected={}); Fail Closed",
                dst_storage.id,
                expected
            );
        }
        VolumeCheck::Mismatch { expected, found } => {
            anyhow::bail!(
                "backup storage '{}' volume_id mismatch (expected={}, found={}); Fail Closed",
                dst_storage.id,
                expected,
                found
            );
        }
    }

    let quarantine_root: Option<PathBuf> = match args.mode {
        ResolveConflictMode::UseBackup => {
            if let Some(dir) = args.quarantine_to.as_ref() {
                Some(dir.clone())
            } else if let Some(qs) = cfg
                .storages
                .iter()
                .find(|s| s.tier == StorageTier::Quarantine && s.allows_mutation())
            {
                Some(qs.root.clone())
            } else {
                Some(src_storage.root.join(QUARANTINE_DIR_NAME))
            }
        }
        ResolveConflictMode::Rename => None,
        ResolveConflictMode::Quarantine | ResolveConflictMode::Trash => {
            unreachable!("handled by cmd_conflict_remove_src");
        }
    };

    let mut db = if args.dry_run {
        Database::open_read_only(&cfg.general.db_path)?
    } else {
        Database::open(&cfg.general.db_path)?
    };

    let sp = start_spinner(quiet, "同パス内容衝突をカタログから検索中...");
    let pairs = db.list_same_path_conflicts(
        &src_storage_id,
        &dst_storage_id,
        effective_prefix.as_deref(),
    )?;
    sp.finish_and_clear();

    let total_conflicts = pairs.len();
    let mut eligible_pairs = Vec::new();
    let mut skipped_items = Vec::new();

    for (src, dst) in pairs {
        if args.mode == ResolveConflictMode::UseBackup
            && !args.allow_larger_src
            && src.byte_size >= dst.byte_size
        {
            skipped_items.push(ResolveConflictBatchItem {
                rel_path: src.rel_path,
                src_byte_size: src.byte_size,
                dst_byte_size: dst.byte_size,
                src_resolution: format_resolution(src.width, src.height),
                dst_resolution: format_resolution(dst.width, dst.height),
                status: "skipped_src_not_smaller".to_string(),
                detail: Some("src >= dst (pass --allow-larger-src to include)".to_string()),
            });
            continue;
        }
        eligible_pairs.push((src, dst));
    }

    let quarantine_bytes: u64 = if args.mode == ResolveConflictMode::UseBackup {
        eligible_pairs
            .iter()
            .map(|(s, _)| s.byte_size.max(0) as u64)
            .sum()
    } else {
        0
    };
    let restore_bytes: u64 = if args.mode == ResolveConflictMode::UseBackup {
        eligible_pairs
            .iter()
            .map(|(_, d)| d.byte_size.max(0) as u64)
            .sum()
    } else {
        0
    };

    if args.dry_run || eligible_pairs.is_empty() {
        let mut items: Vec<ResolveConflictBatchItem> = eligible_pairs
            .iter()
            .map(|(s, d)| {
                let detail = match args.mode {
                    ResolveConflictMode::UseBackup => None,
                    ResolveConflictMode::Rename => build_renamed_rel_path(&s.rel_path, &args.suffix)
                        .ok()
                        .map(|(nr, _, _)| format!("-> {nr}")),
                    ResolveConflictMode::Quarantine | ResolveConflictMode::Trash => {
                        unreachable!("handled by cmd_conflict_remove_src");
                    }
                };
                ResolveConflictBatchItem {
                    rel_path: s.rel_path.clone(),
                    src_byte_size: s.byte_size,
                    dst_byte_size: d.byte_size,
                    src_resolution: format_resolution(s.width, s.height),
                    dst_resolution: format_resolution(d.width, d.height),
                    status: "would_resolve".to_string(),
                    detail,
                }
            })
            .collect();
        items.extend(skipped_items);

        let report = ResolveConflictBatchReport {
            dry_run: args.dry_run,
            mode: args.mode,
            src_storage_id,
            dst_storage_id,
            path_prefix: effective_prefix,
            total_conflicts,
            eligible: eligible_pairs.len(),
            resolved: 0,
            skipped_src_not_smaller: total_conflicts.saturating_sub(eligible_pairs.len()),
            failed: 0,
            quarantine_bytes,
            restore_bytes,
            items,
        };
        print_resolve_conflict_batch_report(
            &report,
            args.limit,
            quarantine_root.is_some(),
            format,
        )?;
        return Ok(());
    }

    if !args.yes && matches!(format, OutputFormat::Text) {
        println!(
            "=== Batch Resolve Conflict ({:?}) ===",
            args.mode
        );
        println!("  対象ストレージ : {} <- {}", src_storage_id, dst_storage_id);
        if let Some(ref pfx) = effective_prefix {
            println!("  パスプレフィックス: {}", pfx);
        }
        println!(
            "  検出衝突件数   : {} 件（実行対象 {} 件 / src>=dst 安全スキップ {} 件）",
            total_conflicts,
            eligible_pairs.len(),
            skipped_items.len()
        );
        if args.mode == ResolveConflictMode::UseBackup {
            println!(
                "  隔離退避容量   : {}  /  原本復元コピー容量: {}",
                human_bytes(quarantine_bytes),
                human_bytes(restore_bytes)
            );
            if let Some(ref qr) = quarantine_root {
                println!("  隔離フォルダ   : {}", qr.display());
            }
        }
        print!(
            "\n{} 件の衝突を一括解決しますか？ [y/N]: ",
            eligible_pairs.len()
        );
        io::stdout().flush()?;
        let mut line = String::new();
        io::stdin().read_line(&mut line)?;
        let ans = line.trim().to_ascii_lowercase();
        if ans != "y" && ans != "yes" {
            println!("キャンセルしました。変更は行っていません。");
            return Ok(());
        }
    }

    let op_group_id = format!("resolve-conflict-batch-{}", chrono::Utc::now().timestamp_millis());
    let pb = if quiet {
        ProgressBar::hidden()
    } else {
        let p = ProgressBar::with_draw_target(
            Some(eligible_pairs.len() as u64),
            ProgressDrawTarget::stderr(),
        );
        p.set_style(
            ProgressStyle::with_template(
                "[{elapsed_precise}] conflict {pos}/{len} ({percent}%) {msg}",
            )
            .unwrap_or_else(|_| ProgressStyle::default_bar()),
        );
        p
    };

    let mut resolved = 0usize;
    let mut failed = 0usize;
    let mut items: Vec<ResolveConflictBatchItem> = Vec::with_capacity(total_conflicts);

    for (src_detail, dst_detail) in eligible_pairs {
        pb.set_message(src_detail.rel_path.clone());
        let res: Result<Option<String>> = (|| {
            let src_abs = safe_join_rel_path(&src_storage.root, &src_detail.rel_path, false)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if !src_abs.is_file() {
                anyhow::bail!("source file missing on disk: {}", src_abs.display());
            }

            match args.mode {
                ResolveConflictMode::UseBackup => {
                    let dst_abs = safe_join_rel_path(&dst_storage.root, &dst_detail.rel_path, false)
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                    if !dst_abs.is_file() {
                        anyhow::bail!("backup file missing on disk: {}", dst_abs.display());
                    }
                    let q_root = quarantine_root.as_ref().context("quarantine root missing")?;
                    let q_rel = format!("{op_group_id}/{src_storage_id}/{}", src_detail.rel_path);
                    let quarantine_abs = safe_join_rel_path(q_root, &q_rel, false)
                        .map_err(|e| anyhow::anyhow!("{e}"))?;

                    let src_algo =
                        hash_algo_from_str(src_detail.hash_algo.as_deref(), cfg.hash.algorithm);
                    let dst_algo =
                        hash_algo_from_str(dst_detail.hash_algo.as_deref(), cfg.hash.algorithm);
                    let src_disk_hash = hash_file(&src_abs, src_algo, false)?.hash_hex;
                    if let Some(ref expected) = src_detail.hash_hex {
                        if !expected.eq_ignore_ascii_case(&src_disk_hash) {
                            anyhow::bail!("source hash mismatch on disk vs catalog");
                        }
                    }
                    let dst_disk_hash = hash_file(&dst_abs, dst_algo, false)?.hash_hex;
                    if let Some(ref expected) = dst_detail.hash_hex {
                        if !expected.eq_ignore_ascii_case(&dst_disk_hash) {
                            anyhow::bail!("backup hash mismatch on disk vs catalog");
                        }
                    }

                    let journal_id = db.insert_journal_entry(&JournalEntryInput {
                        op_group_id: op_group_id.clone(),
                        op_type: "resolve_conflict".to_string(),
                        state: "planned".to_string(),
                        host_id: Some(cfg.host.id.clone()),
                        asset_id: dst_detail.asset_id,
                        file_id: Some(src_detail.file_id),
                        src_storage_id: Some(dst_storage_id.clone()),
                        src_rel_path: Some(dst_detail.rel_path.clone()),
                        dst_storage_id: Some(src_storage_id.clone()),
                        dst_rel_path: Some(src_detail.rel_path.clone()),
                        expected_algo: Some(dst_algo.as_str().to_string()),
                        expected_hash: Some(dst_disk_hash.clone()),
                        actual_hash: None,
                        byte_size: Some(dst_detail.byte_size),
                        error_message: None,
                    })?;

                    let q_copy = verified_copy_file(
                        &src_abs,
                        &quarantine_abs,
                        src_algo,
                        Some(&src_disk_hash),
                        false,
                    );
                    if !matches!(q_copy.status, CopyStatus::Copied | CopyStatus::SkippedIdentical) {
                        let msg = format!(
                            "quarantine copy failed (status={:?}): {}",
                            q_copy.status,
                            q_copy.detail.as_deref().unwrap_or("")
                        );
                        let _ = db.update_journal_state(
                            journal_id,
                            "failed",
                            q_copy.hash_hex.as_deref(),
                            Some(&msg),
                        );
                        anyhow::bail!("{msg}");
                    }

                    std::fs::remove_file(&src_abs)?;

                    let restore_copy = verified_copy_file(
                        &dst_abs,
                        &src_abs,
                        dst_algo,
                        Some(&dst_disk_hash),
                        false,
                    );
                    if restore_copy.status != CopyStatus::Copied {
                        let _ = verified_copy_file(
                            &quarantine_abs,
                            &src_abs,
                            src_algo,
                            Some(&src_disk_hash),
                            false,
                        );
                        let msg = format!(
                            "backup copy verification failed (status={:?}): {}",
                            restore_copy.status,
                            restore_copy.detail.as_deref().unwrap_or("")
                        );
                        let _ = db.update_journal_state(
                            journal_id,
                            "failed",
                            restore_copy.hash_hex.as_deref(),
                            Some(&msg),
                        );
                        anyhow::bail!("{msg}");
                    }

                    let new_meta = std::fs::metadata(&src_abs)?;
                    let new_byte_size = new_meta.len() as i64;
                    let new_mtime_ns = new_meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_nanos() as i64)
                        .unwrap_or(dst_detail.mtime_ns);
                    let src_content_id = src_detail
                        .content_id
                        .context("source file has no content_id")?;

                    let qrec_id = db.commit_conflict_replace_from_backup(
                        &QuarantineRecordInput {
                            file_id: src_detail.file_id,
                            asset_id: src_detail.asset_id,
                            content_id: src_content_id,
                            orig_storage_id: src_storage_id.clone(),
                            orig_rel_path: src_detail.rel_path.clone(),
                            orig_role: src_detail.role.clone(),
                            quarantine_path: quarantine_abs.to_string_lossy().into_owned(),
                            hash_algo: src_algo.as_str().to_string(),
                            hash_hex: src_disk_hash,
                            byte_size: src_detail.byte_size,
                            reason: format!(
                                "resolve-conflict: replaced from {}",
                                fmt_vault_path(&dst_storage_id, &dst_detail.rel_path)
                            ),
                        },
                        src_detail.file_id,
                        dst_detail.content_id,
                        dst_detail.asset_id,
                        new_byte_size,
                        new_mtime_ns,
                        journal_id,
                        restore_copy.hash_hex.as_deref().unwrap_or(&dst_disk_hash),
                        None,
                    )?;
                    Ok(Some(format!("quarantine #{qrec_id}")))
                }
                ResolveConflictMode::Rename => {
                    let (new_rel_path, new_file_name, new_file_stem) =
                        build_renamed_rel_path(&src_detail.rel_path, &args.suffix)?;
                    let new_abs = safe_join_rel_path(&src_storage.root, &new_rel_path, false)
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                    if new_abs.exists()
                        || db
                            .get_file_conflict_detail(&src_storage_id, &new_rel_path)?
                            .is_some()
                    {
                        anyhow::bail!("destination already exists: {new_rel_path}");
                    }
                    let journal_id = db.insert_journal_entry(&JournalEntryInput {
                        op_group_id: op_group_id.clone(),
                        op_type: "resolve_conflict".to_string(),
                        state: "planned".to_string(),
                        host_id: Some(cfg.host.id.clone()),
                        asset_id: src_detail.asset_id,
                        file_id: Some(src_detail.file_id),
                        src_storage_id: Some(src_storage_id.clone()),
                        src_rel_path: Some(src_detail.rel_path.clone()),
                        dst_storage_id: Some(src_storage_id.clone()),
                        dst_rel_path: Some(new_rel_path.clone()),
                        expected_algo: src_detail.hash_algo.clone(),
                        expected_hash: src_detail.hash_hex.clone(),
                        actual_hash: src_detail.hash_hex.clone(),
                        byte_size: Some(src_detail.byte_size),
                        error_message: None,
                    })?;
                    std::fs::rename(&src_abs, &new_abs)?;
                    db.commit_conflict_rename_src(
                        src_detail.file_id,
                        &src_storage_id,
                        &new_rel_path,
                        &new_file_name,
                        &new_file_stem,
                        journal_id,
                        None,
                    )?;
                    Ok(Some(format!("-> {new_rel_path}")))
                }
                ResolveConflictMode::Quarantine | ResolveConflictMode::Trash => {
                    unreachable!("handled by cmd_conflict_remove_src");
                }
            }
        })();

        match res {
            Ok(detail) => {
                resolved += 1;
                items.push(ResolveConflictBatchItem {
                    rel_path: src_detail.rel_path,
                    src_byte_size: src_detail.byte_size,
                    dst_byte_size: dst_detail.byte_size,
                    src_resolution: format_resolution(src_detail.width, src_detail.height),
                    dst_resolution: format_resolution(dst_detail.width, dst_detail.height),
                    status: "resolved".to_string(),
                    detail,
                });
            }
            Err(err) => {
                failed += 1;
                items.push(ResolveConflictBatchItem {
                    rel_path: src_detail.rel_path,
                    src_byte_size: src_detail.byte_size,
                    dst_byte_size: dst_detail.byte_size,
                    src_resolution: format_resolution(src_detail.width, src_detail.height),
                    dst_resolution: format_resolution(dst_detail.width, dst_detail.height),
                    status: "failed".to_string(),
                    detail: Some(err.to_string()),
                });
            }
        }
        pb.inc(1);
    }
    pb.finish_and_clear();

    if resolved > 0 {
        refresh_summaries_with_spinner(&db, quiet);
    }

    let skipped_cnt = skipped_items.len();
    items.extend(skipped_items);

    let report = ResolveConflictBatchReport {
        dry_run: false,
        mode: args.mode,
        src_storage_id,
        dst_storage_id,
        path_prefix: effective_prefix,
        total_conflicts,
        eligible: resolved + failed,
        resolved,
        skipped_src_not_smaller: skipped_cnt,
        failed,
        quarantine_bytes,
        restore_bytes,
        items,
    };
    print_resolve_conflict_batch_report(&report, args.limit, quarantine_root.is_some(), format)?;
    Ok(())
}

fn print_resolve_conflict_batch_report(
    report: &ResolveConflictBatchReport,
    limit: usize,
    has_quarantine_dest: bool,
    format: OutputFormat,
) -> Result<()> {
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(report)?),
        OutputFormat::Jsonl => {
            for item in &report.items {
                println!("{}", serde_json::to_string(item)?);
            }
        }
        OutputFormat::Text => {
            let prefix = if report.dry_run { "[dry-run] " } else { "" };
            let pfx_note = report
                .path_prefix
                .as_deref()
                .map(|p| format!("  prefix={p}"))
                .unwrap_or_default();
            println!(
                "{prefix}Batch conflict ({:?}): {} <- {}{}",
                report.mode, report.src_storage_id, report.dst_storage_id, pfx_note
            );
            println!(
                "  total_conflicts={}  eligible={}  resolved={}  skipped_src_not_smaller={}  failed={}",
                report.total_conflicts,
                report.eligible,
                report.resolved,
                report.skipped_src_not_smaller,
                report.failed
            );
            if report.mode == ResolveConflictMode::UseBackup && report.eligible > 0 {
                println!(
                    "  quarantine_bytes={}  restore_bytes={}",
                    human_bytes(report.quarantine_bytes),
                    human_bytes(report.restore_bytes)
                );
            }
            if !report.items.is_empty() {
                let show_n = if limit == 0 {
                    report.items.len()
                } else {
                    limit.min(report.items.len())
                };
                println!("\nItems (showing {} of {}):", show_n, report.items.len());
                for it in report.items.iter().take(show_n) {
                    let detail = it
                        .detail
                        .as_deref()
                        .map(|d| format!("  ({d})"))
                        .unwrap_or_default();
                    println!(
                        "  - [{}] {}  target={} ({}) <- backup={} ({}){}",
                        it.status,
                        it.rel_path,
                        human_bytes(it.src_byte_size.max(0) as u64),
                        it.src_resolution.as_deref().unwrap_or("-"),
                        human_bytes(it.dst_byte_size.max(0) as u64),
                        it.dst_resolution.as_deref().unwrap_or("-"),
                        detail
                    );
                }
            }
            if report.dry_run && report.eligible > 0 {
                if report.mode == ResolveConflictMode::UseBackup && !has_quarantine_dest {
                    println!(
                        "\nRun without `--dry-run` and pass `--quarantine-dir <DIR>` (or configure a `tier = \"quarantine\"` storage) to apply."
                    );
                } else {
                    println!("\nRun without `--dry-run` to apply.");
                }
            }
        }
    }
    Ok(())
}

struct DbBackupOpts<'a> {
    output: Option<&'a Path>,
    keep: usize,
    mirror: bool,
    mirror_storage: Option<&'a str>,
    dry_run: bool,
}

#[derive(Debug, Serialize)]
struct DbBackupReport {
    dry_run: bool,
    source_db: String,
    output_path: String,
    snapshot_bytes: u64,
    rotated_out: Vec<String>,
    mirror_storage_id: Option<String>,
    mirror_db_path: Option<String>,
    mirror_config_path: Option<String>,
    mirror_rotated_out: Vec<String>,
}

fn default_db_backup_dir(config_path: &Path, db_path: &Path) -> PathBuf {
    if let Some(app) = default_app_paths() {
        if config_path == app.config_path {
            return app.backup_dir;
        }
    }
    db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join("backups")
}

fn drive_letter_upper(path: &Path) -> Option<u8> {
    let raw = path.to_string_lossy();
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        Some(bytes[0].to_ascii_uppercase())
    } else {
        None
    }
}

fn select_mirror_storage<'a>(
    cfg: &'a Config,
    db_path: &Path,
    explicit_id: Option<&str>,
) -> Result<&'a StorageConfig> {
    if let Some(id) = explicit_id {
        let st = cfg
            .storages
            .iter()
            .find(|s| s.id == id)
            .ok_or_else(|| anyhow::anyhow!("mirror storage '{id}' not found in config"))?;
        if !st.allows_mutation() {
            anyhow::bail!(
                "Fail Closed: mirror storage '{}' is read_only or external backup and cannot be written",
                st.id
            );
        }
        if !st.root.is_dir() {
            anyhow::bail!(
                "mirror storage '{}' is offline/inaccessible: {}",
                st.id,
                st.root.display()
            );
        }
        return Ok(st);
    }

    let db_drive = drive_letter_upper(db_path);
    let mut candidates: Vec<&StorageConfig> = cfg
        .storages
        .iter()
        .filter(|s| {
            s.allows_mutation() && s.tier != StorageTier::Quarantine && s.root.is_dir()
        })
        .collect();

    if candidates.is_empty() {
        anyhow::bail!(
            "no online writable managed storage available for separate-domain metadata mirror"
        );
    }

    candidates.sort_by_key(|s| {
        let is_different_drive = match (db_drive, drive_letter_upper(&s.root)) {
            (Some(d1), Some(d2)) => d1 != d2,
            (Some(_), None) => true, // UNC / network share is a separate failure domain
            _ => s.media == MediaType::Nas,
        };
        let tier_rank = match s.tier {
            StorageTier::Backup => 0,
            StorageTier::Archive => 1,
            StorageTier::Warm => 2,
            StorageTier::Hot => 3,
            _ => 4,
        };
        (!is_different_drive, tier_rank, s.id.clone())
    });

    Ok(candidates[0])
}

fn rotate_db_snapshots(
    dir: &Path,
    keep: usize,
    pending_new_name: Option<&str>,
    dry_run: bool,
) -> Result<Vec<String>> {
    if keep == 0 || !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut names: Vec<(String, PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name.starts_with("wing-photovault-") && name.ends_with(".db") {
            names.push((name, entry.path()));
        }
    }
    if let Some(new_name) = pending_new_name {
        if !names.iter().any(|(n, _)| n == new_name) {
            names.push((new_name.to_string(), dir.join(new_name)));
        }
    }
    // Descending lexicographical order matches newest-first YYYYMMDD-HHMMSS timestamps
    names.sort_by(|a, b| b.0.cmp(&a.0));

    let mut removed = Vec::new();
    for (name, path) in names.into_iter().skip(keep) {
        if pending_new_name == Some(name.as_str()) {
            continue;
        }
        if !dry_run && path.exists() {
            std::fs::remove_file(&path)?;
        }
        removed.push(path.to_string_lossy().into_owned());
    }
    Ok(removed)
}

fn cmd_db_backup(config_path: &Path, opts: DbBackupOpts<'_>, format: OutputFormat) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!(
            "database does not exist: {}",
            cfg.general.db_path.display()
        );
    }

    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let auto_name = format!("wing-photovault-{stamp}.db");
    let (output_path, is_auto_named) = match opts.output {
        Some(p) => (p.to_path_buf(), false),
        None => (
            default_db_backup_dir(config_path, &cfg.general.db_path).join(&auto_name),
            true,
        ),
    };

    let want_mirror = opts.mirror || opts.mirror_storage.is_some();
    let mirror_st = if want_mirror {
        Some(select_mirror_storage(
            &cfg,
            &cfg.general.db_path,
            opts.mirror_storage,
        )?)
    } else {
        None
    };

    let mut report = DbBackupReport {
        dry_run: opts.dry_run,
        source_db: cfg.general.db_path.to_string_lossy().into_owned(),
        output_path: output_path.to_string_lossy().into_owned(),
        snapshot_bytes: 0,
        rotated_out: Vec::new(),
        mirror_storage_id: mirror_st.map(|s| s.id.clone()),
        mirror_db_path: None,
        mirror_config_path: None,
        mirror_rotated_out: Vec::new(),
    };

    if opts.dry_run {
        if is_auto_named {
            if let Some(dir) = output_path.parent() {
                report.rotated_out = rotate_db_snapshots(dir, opts.keep, Some(&auto_name), true)?;
            }
        }
        if let Some(st) = mirror_st {
            let meta_dir = st.root.join(META_BACKUP_DIR_NAME);
            report.mirror_db_path = Some(meta_dir.join(&auto_name).to_string_lossy().into_owned());
            if config_path.is_file() {
                report.mirror_config_path = Some(
                    meta_dir
                        .join("wing-photovault.toml")
                        .to_string_lossy()
                        .into_owned(),
                );
            }
            report.mirror_rotated_out =
                rotate_db_snapshots(&meta_dir, opts.keep, Some(&auto_name), true)?;
        }
    } else {
        let db = Database::open(&cfg.general.db_path)?;
        report.snapshot_bytes = db.backup_to_snapshot(&output_path)?;
        if is_auto_named {
            if let Some(dir) = output_path.parent() {
                report.rotated_out = rotate_db_snapshots(dir, opts.keep, None, false)?;
            }
        }
        if let Some(st) = mirror_st {
            let meta_dir = st.root.join(META_BACKUP_DIR_NAME);
            std::fs::create_dir_all(&meta_dir)?;
            let mirror_db = meta_dir.join(&auto_name);
            let snap_hash = hash_file(&output_path, HashAlgorithm::Blake3, false)?.hash_hex;
            let copy_res = verified_copy_file(
                &output_path,
                &mirror_db,
                HashAlgorithm::Blake3,
                Some(&snap_hash),
                false,
            );
            if !matches!(
                copy_res.status,
                CopyStatus::Copied | CopyStatus::SkippedIdentical
            ) {
                anyhow::bail!(
                    "failed to mirror DB snapshot to {}: {:?}",
                    mirror_db.display(),
                    copy_res.detail
                );
            }
            report.mirror_db_path = Some(mirror_db.to_string_lossy().into_owned());

            if config_path.is_file() {
                let mirror_cfg = meta_dir.join("wing-photovault.toml");
                let cfg_bytes = std::fs::read(config_path)?;
                let tmp_cfg = meta_dir.join(format!(".config-{}.tmp", std::process::id()));
                std::fs::write(&tmp_cfg, &cfg_bytes)?;
                if mirror_cfg.exists() {
                    std::fs::remove_file(&mirror_cfg)?;
                }
                std::fs::rename(&tmp_cfg, &mirror_cfg)?;
                report.mirror_config_path = Some(mirror_cfg.to_string_lossy().into_owned());
            }

            report.mirror_rotated_out = rotate_db_snapshots(&meta_dir, opts.keep, None, false)?;
        }
    }

    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&report)?),
        OutputFormat::Jsonl => println!("{}", serde_json::to_string(&report)?),
        OutputFormat::Text => {
            if report.dry_run {
                println!("=== DB Backup Dry-Run (no files created or removed) ===");
            } else {
                println!("=== DB Backup Completed (VACUUM INTO + integrity_check OK) ===");
            }
            println!("Source DB   : {}", report.source_db);
            println!(
                "Snapshot    : {}{}",
                report.output_path,
                if report.snapshot_bytes > 0 {
                    format!(" ({})", human_bytes(report.snapshot_bytes))
                } else {
                    String::new()
                }
            );
            if !report.rotated_out.is_empty() {
                println!(
                    "Rotated old : {} file(s) (keep={})",
                    report.rotated_out.len(),
                    opts.keep
                );
            }
            if let Some(mid) = &report.mirror_storage_id {
                println!("Mirror dest : {mid}");
                if let Some(mp) = &report.mirror_db_path {
                    println!("  DB mirror : {mp}");
                }
                if let Some(mc) = &report.mirror_config_path {
                    println!("  Config    : {mc}");
                }
                if !report.mirror_rotated_out.is_empty() {
                    println!(
                        "  Rotated   : {} file(s)",
                        report.mirror_rotated_out.len()
                    );
                }
            }
        }
    }
    Ok(())
}

struct DbRestoreOpts<'a> {
    backup_db: &'a Path,
    to_db: Option<&'a Path>,
    config_from: Option<&'a Path>,
    dry_run: bool,
}

#[derive(Debug, Serialize)]
struct DbRestoreReport {
    dry_run: bool,
    source_snapshot: String,
    target_db: String,
    previous_db_backup: Option<String>,
    restored_bytes: u64,
    config_restored_to: Option<String>,
    previous_config_backup: Option<String>,
}

fn cmd_db_restore(
    config_path: &Path,
    opts: DbRestoreOpts<'_>,
    format: OutputFormat,
) -> Result<()> {
    if !opts.backup_db.is_file() {
        anyhow::bail!(
            "backup snapshot does not exist: {}",
            opts.backup_db.display()
        );
    }

    // Fail Closed: verify snapshot integrity BEFORE touching any destination file.
    {
        let snap = Database::open_read_only(opts.backup_db)
            .with_context(|| format!("failed to open snapshot DB: {}", opts.backup_db.display()))?;
        let issues = snap.integrity_check()?;
        if !issues.is_empty() {
            anyhow::bail!(
                "Fail Closed: snapshot DB failed integrity_check: {}",
                issues.join("; ")
            );
        }
    }

    if let Some(cfg_src) = opts.config_from {
        if !cfg_src.is_file() {
            anyhow::bail!("config backup does not exist: {}", cfg_src.display());
        }
        Config::load(cfg_src)
            .with_context(|| format!("Fail Closed: config backup failed validation: {}", cfg_src.display()))?;
    }

    let target_db = match opts.to_db {
        Some(p) => p.to_path_buf(),
        None => {
            let cfg_src = opts.config_from.unwrap_or(config_path);
            load_config_or_default(cfg_src)?.general.db_path
        }
    };

    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let prev_db_bak = if target_db.exists() {
        let mut s = target_db.as_os_str().to_os_string();
        s.push(format!(".pre-restore-{stamp}.bak"));
        Some(PathBuf::from(s))
    } else {
        None
    };

    let mut report = DbRestoreReport {
        dry_run: opts.dry_run,
        source_snapshot: opts.backup_db.to_string_lossy().into_owned(),
        target_db: target_db.to_string_lossy().into_owned(),
        previous_db_backup: prev_db_bak
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned()),
        restored_bytes: std::fs::metadata(opts.backup_db)?.len(),
        config_restored_to: opts
            .config_from
            .map(|_| config_path.to_string_lossy().into_owned()),
        previous_config_backup: None,
    };

    if !opts.dry_run {
        if let Some(parent) = target_db.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        if let Some(bak) = &prev_db_bak {
            std::fs::copy(&target_db, bak)?;
        }

        // Copy snapshot via temp file + BLAKE3 hash verification before atomic replace.
        let src_hash = hash_file(opts.backup_db, HashAlgorithm::Blake3, false)?.hash_hex;
        let tmp_dst = target_db
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .join(format!(".wingpv-restore-{}.tmp", std::process::id()));
        if tmp_dst.exists() {
            let _ = std::fs::remove_file(&tmp_dst);
        }
        let copy_res = verified_copy_file(
            opts.backup_db,
            &tmp_dst,
            HashAlgorithm::Blake3,
            Some(&src_hash),
            false,
        );
        if copy_res.status != CopyStatus::Copied {
            let _ = std::fs::remove_file(&tmp_dst);
            anyhow::bail!("verified restore copy failed: {:?}", copy_res.detail);
        }

        // Remove stale WAL/SHM sidecar files before swapping in the clean snapshot.
        for suffix in ["-wal", "-shm"] {
            let mut side = target_db.as_os_str().to_os_string();
            side.push(suffix);
            let p = PathBuf::from(side);
            if p.exists() {
                let _ = std::fs::remove_file(p);
            }
        }
        if target_db.exists() {
            std::fs::remove_file(&target_db)?;
        }
        std::fs::rename(&tmp_dst, &target_db)?;

        // Final integrity check on restored DB
        let restored_db = Database::open_read_only(&target_db)?;
        let issues = restored_db.integrity_check()?;
        if !issues.is_empty() {
            anyhow::bail!(
                "restored DB failed post-restore integrity_check: {}",
                issues.join("; ")
            );
        }

        if let Some(cfg_src) = opts.config_from {
            if let Some(parent) = config_path.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            if config_path.exists() {
                let mut bak = config_path.as_os_str().to_os_string();
                bak.push(format!(".pre-restore-{stamp}.bak"));
                let bak_path = PathBuf::from(bak);
                std::fs::copy(config_path, &bak_path)?;
                report.previous_config_backup = Some(bak_path.to_string_lossy().into_owned());
            }
            std::fs::copy(cfg_src, config_path)?;
        }
    }

    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&report)?),
        OutputFormat::Jsonl => println!("{}", serde_json::to_string(&report)?),
        OutputFormat::Text => {
            if report.dry_run {
                println!("=== DB Restore Dry-Run (snapshot integrity_check OK, no files changed) ===");
            } else {
                println!("=== DB Restore Completed (verified & integrity_check OK) ===");
            }
            println!(
                "Snapshot  : {} ({})",
                report.source_snapshot,
                human_bytes(report.restored_bytes)
            );
            println!("Target DB : {}", report.target_db);
            if let Some(bak) = &report.previous_db_backup {
                println!("Prev DB   : backed up to {bak}");
            }
            if let Some(cfg_dst) = &report.config_restored_to {
                println!("Config    : restored to {cfg_dst}");
            }
        }
    }
    Ok(())
}

fn parse_size_bytes(raw: &str) -> Result<u64> {
    let s = raw.trim();
    if s.is_empty() {
        anyhow::bail!("size value cannot be empty");
    }
    let idx = s
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(s.len());
    let num_str = s[..idx].trim();
    let unit_str = s[idx..].trim().to_ascii_lowercase();
    let num: f64 = num_str
        .parse()
        .with_context(|| format!("invalid size number in '{raw}' (expected e.g. `1TB`, `500GB`, `200GiB`)"))?;
    if !num.is_finite() || num <= 0.0 {
        anyhow::bail!("size must be a positive number (got '{raw}')");
    }
    let mult: f64 = match unit_str.as_str() {
        "" | "g" | "gb" => 1_000_000_000.0,
        "gib" => 1_073_741_824.0,
        "t" | "tb" => 1_000_000_000_000.0,
        "tib" => 1_099_511_627_776.0,
        "m" | "mb" => 1_000_000.0,
        "mib" => 1_048_576.0,
        "k" | "kb" => 1_000.0,
        "kib" => 1_024.0,
        "b" => 1.0,
        _ => anyhow::bail!("unknown size unit '{unit_str}' in '{raw}' (use B, KB, MB, GB, TB, KiB, MiB, GiB, TiB)"),
    };
    let bytes = num * mult;
    if !bytes.is_finite() || bytes > u64::MAX as f64 {
        anyhow::bail!("size value overflows u64: '{raw}'");
    }
    Ok(bytes.ceil() as u64)
}

#[derive(Debug, Clone, Serialize)]
struct CascadeMoveStep {
    stage: String,
    from_storage_id: String,
    to_storage_id: String,
    folder: String,
    files: u64,
    bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
struct CascadeArchiveEviction {
    storage_id: String,
    folder: String,
    files: u64,
    bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
struct CascadeSpaceDelta {
    storage_id: String,
    tier: String,
    usable_free_before: u64,
    usable_free_after: u64,
}

#[derive(Debug, Clone, Serialize)]
struct CascadeMovePlan {
    src_storage_id: String,
    target_free_bytes: u64,
    planned_free_bytes: u64,
    archive_evictions: Vec<CascadeArchiveEviction>,
    /// Execution order: downstream (`WARM -> ARCHIVE`) first, then upstream (`HOT -> WARM` / `HOT -> ARCHIVE`).
    steps: Vec<CascadeMoveStep>,
    /// Non-zero when `ARCHIVE` cannot fit the cascade even after evicting all backed-up oldest archive folders.
    archive_shortfall_bytes: u64,
    space_simulation: Vec<CascadeSpaceDelta>,
}

/// Pure, deterministic cascade planner (`HOT -> WARM -> ARCHIVE`) with `ARCHIVE` overflow detection.
/// Takes `usable_free_map` explicitly so unit tests can simulate tight/full drives deterministically.
fn plan_cascade_move(
    cfg: &Config,
    db: &Database,
    src_storage: &StorageConfig,
    target_free_bytes: u64,
    usable_free_map: &std::collections::HashMap<String, u64>,
    allow_unbacked: bool,
    include_pinned: bool,
) -> Result<CascadeMovePlan> {
    if !matches!(src_storage.tier, StorageTier::Hot | StorageTier::Warm) {
        anyhow::bail!(
            "--cascade requires a Hot or Warm source storage (got '{}' with tier={})",
            src_storage.id,
            src_storage.tier
        );
    }

    let mut sim_free = usable_free_map.clone();

    let pick_eligible_folders = |st: &StorageConfig, require_backed_up: bool| -> Result<Vec<wing_photovault_db::MoveFolderSummary>> {
        let cands = db.select_move_candidates_range(&st.id, None, None, None, None)?;
        let protect_pinned = st.tier == StorageTier::Hot && !include_pinned;
        let filtered: Vec<wing_photovault_db::MoveCandidateRow> = cands
            .into_iter()
            .filter(|c| {
                if protect_pinned && c.is_hot_pinned {
                    return false;
                }
                if require_backed_up && !c.is_backed_up {
                    return false;
                }
                true
            })
            .collect();
        Ok(wing_photovault_db::summarize_move_folders(&filtered))
    };

    // 1. Select oldest eligible folders on `src_storage` until `acc >= target_free_bytes`.
    let src_folders = pick_eligible_folders(src_storage, !allow_unbacked)?;
    let mut picked_src = Vec::new();
    let mut planned_free_bytes = 0u64;
    for f in src_folders {
        if planned_free_bytes >= target_free_bytes {
            break;
        }
        planned_free_bytes = planned_free_bytes.saturating_add(f.bytes);
        picked_src.push(f);
    }

    if picked_src.is_empty() {
        return Ok(CascadeMovePlan {
            src_storage_id: src_storage.id.clone(),
            target_free_bytes,
            planned_free_bytes: 0,
            archive_evictions: Vec::new(),
            steps: Vec::new(),
            archive_shortfall_bytes: 0,
            space_simulation: Vec::new(),
        });
    }

    let sorted_tier_storages = |tier: StorageTier, exclude: Option<&str>| -> Vec<&StorageConfig> {
        let mut v: Vec<&StorageConfig> = cfg
            .storages
            .iter()
            .filter(|s| {
                s.tier == tier
                    && s.allows_mutation()
                    && !s.sealed
                    && exclude != Some(s.id.as_str())
                    && sim_free.contains_key(&s.id)
            })
            .collect();
        v.sort_by(|a, b| {
            b.effective_priority()
                .cmp(&a.effective_priority())
                .then_with(|| {
                    sim_free
                        .get(&b.id)
                        .copied()
                        .unwrap_or(0)
                        .cmp(&sim_free.get(&a.id).copied().unwrap_or(0))
                })
                .then_with(|| a.id.cmp(&b.id))
        });
        v
    };

    let warm_storages = if src_storage.tier == StorageTier::Hot {
        sorted_tier_storages(StorageTier::Warm, Some(&src_storage.id))
    } else {
        Vec::new()
    };
    let archive_storages = sorted_tier_storages(StorageTier::Archive, Some(&src_storage.id));

    let next_tier = if src_storage.tier == StorageTier::Hot && !warm_storages.is_empty() {
        StorageTier::Warm
    } else {
        StorageTier::Archive
    };

    let mut downstream_steps: Vec<CascadeMoveStep> = Vec::new();
    let mut upstream_steps: Vec<CascadeMoveStep> = Vec::new();
    let mut archive_evictions: Vec<CascadeArchiveEviction> = Vec::new();
    let mut archive_shortfall_bytes = 0u64;

    // 2. If `HOT -> WARM` overflows total `WARM` usable free space, plan `WARM -> ARCHIVE` push-down first.
    let mut need_archive_bytes = 0u64;
    let mut warm_push_folders: Vec<(&StorageConfig, wing_photovault_db::MoveFolderSummary)> =
        Vec::new();

    if next_tier == StorageTier::Warm {
        let warm_avail: u64 = warm_storages
            .iter()
            .map(|s| sim_free.get(&s.id).copied().unwrap_or(0))
            .sum();
        if warm_avail < planned_free_bytes {
            let mut shortfall = planned_free_bytes - warm_avail;
            // Gather oldest eligible folders across all Warm storages (oldest captured_at first)
            let mut warm_pool: Vec<(&StorageConfig, wing_photovault_db::MoveFolderSummary)> =
                Vec::new();
            for ws in &warm_storages {
                for f in pick_eligible_folders(ws, !allow_unbacked)? {
                    warm_pool.push((*ws, f));
                }
            }
            warm_pool.sort_by(|(_, a), (_, b)| {
                a.oldest_captured_at
                    .as_deref()
                    .unwrap_or("9999")
                    .cmp(b.oldest_captured_at.as_deref().unwrap_or("9999"))
                    .then_with(|| a.folder.cmp(&b.folder))
            });
            for (ws, f) in warm_pool {
                if shortfall == 0 {
                    break;
                }
                need_archive_bytes = need_archive_bytes.saturating_add(f.bytes);
                shortfall = shortfall.saturating_sub(f.bytes);
                warm_push_folders.push((ws, f));
            }
        }
    } else {
        // Direct `HOT -> ARCHIVE` or `WARM -> ARCHIVE`
        need_archive_bytes = planned_free_bytes;
    }

    // 3. Check `ARCHIVE` capacity; if overflowing, find strictly backed-up oldest `ARCHIVE` folders to evict.
    if need_archive_bytes > 0 {
        let archive_avail: u64 = archive_storages
            .iter()
            .map(|s| sim_free.get(&s.id).copied().unwrap_or(0))
            .sum();
        if archive_avail < need_archive_bytes {
            let mut shortfall = need_archive_bytes - archive_avail;
            // Always require `is_backed_up == true` for ARCHIVE eviction (NEVER evict unbacked data!)
            let mut arch_pool: Vec<(&StorageConfig, wing_photovault_db::MoveFolderSummary)> =
                Vec::new();
            for a_st in &archive_storages {
                for f in pick_eligible_folders(a_st, true)? {
                    arch_pool.push((*a_st, f));
                }
            }
            arch_pool.sort_by(|(_, a), (_, b)| {
                a.oldest_captured_at
                    .as_deref()
                    .unwrap_or("9999")
                    .cmp(b.oldest_captured_at.as_deref().unwrap_or("9999"))
                    .then_with(|| a.folder.cmp(&b.folder))
            });
            for (a_st, f) in arch_pool {
                if shortfall == 0 {
                    break;
                }
                if let Some(slot) = sim_free.get_mut(&a_st.id) {
                    *slot = slot.saturating_add(f.bytes);
                }
                shortfall = shortfall.saturating_sub(f.bytes);
                archive_evictions.push(CascadeArchiveEviction {
                    storage_id: a_st.id.clone(),
                    folder: f.folder,
                    files: f.files,
                    bytes: f.bytes,
                });
            }
            archive_shortfall_bytes = shortfall;
        }
    }

    // Helper to assign a folder to the highest-priority destination storage with enough simulated free bytes.
    let assign_to_tier = |tier_storages: &[&StorageConfig],
                          sim_free: &mut std::collections::HashMap<String, u64>,
                          bytes: u64|
     -> Option<String> {
        let chosen = tier_storages
            .iter()
            .find(|s| sim_free.get(&s.id).copied().unwrap_or(0) >= bytes)
            .or_else(|| {
                tier_storages
                    .iter()
                    .max_by_key(|s| sim_free.get(&s.id).copied().unwrap_or(0))
            })?;
        if let Some(slot) = sim_free.get_mut(&chosen.id) {
            *slot = slot.saturating_sub(bytes);
        }
        Some(chosen.id.clone())
    };

    // 4. Assign downstream `WARM -> ARCHIVE` steps first (freeing space on `WARM`).
    for (ws, f) in warm_push_folders {
        if let Some(dst_id) = assign_to_tier(&archive_storages, &mut sim_free, f.bytes) {
            if let Some(slot) = sim_free.get_mut(&ws.id) {
                *slot = slot.saturating_add(f.bytes);
            }
            downstream_steps.push(CascadeMoveStep {
                stage: "WARM->ARCHIVE".to_string(),
                from_storage_id: ws.id.clone(),
                to_storage_id: dst_id,
                folder: f.folder,
                files: f.files,
                bytes: f.bytes,
            });
        }
    }

    // 5. Assign upstream `src -> next_tier` steps.
    let next_targets = if next_tier == StorageTier::Warm {
        &warm_storages
    } else {
        &archive_storages
    };
    let stage_label = format!(
        "{}->{}",
        src_storage.tier.to_string().to_ascii_uppercase(),
        next_tier.to_string().to_ascii_uppercase()
    );
    for f in picked_src {
        if let Some(dst_id) = assign_to_tier(next_targets, &mut sim_free, f.bytes) {
            if let Some(slot) = sim_free.get_mut(&src_storage.id) {
                *slot = slot.saturating_add(f.bytes);
            }
            upstream_steps.push(CascadeMoveStep {
                stage: stage_label.clone(),
                from_storage_id: src_storage.id.clone(),
                to_storage_id: dst_id,
                folder: f.folder,
                files: f.files,
                bytes: f.bytes,
            });
        } else if archive_shortfall_bytes == 0 {
            archive_shortfall_bytes = archive_shortfall_bytes.saturating_add(f.bytes);
        }
    }

    let mut steps = downstream_steps;
    steps.extend(upstream_steps);

    let mut involved: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    involved.insert(&src_storage.id);
    for e in &archive_evictions {
        involved.insert(&e.storage_id);
    }
    for st in &steps {
        involved.insert(&st.from_storage_id);
        involved.insert(&st.to_storage_id);
    }
    let mut space_simulation: Vec<CascadeSpaceDelta> = involved
        .into_iter()
        .filter_map(|id| {
            let st = cfg.storages.iter().find(|s| s.id == id)?;
            Some(CascadeSpaceDelta {
                storage_id: id.to_string(),
                tier: st.tier.to_string(),
                usable_free_before: usable_free_map.get(id).copied().unwrap_or(0),
                usable_free_after: sim_free.get(id).copied().unwrap_or(0),
            })
        })
        .collect();
    space_simulation.sort_by(|a, b| {
        let ra = parse_tier_keyword(&a.tier).map(tier_sort_rank).unwrap_or(9);
        let rb = parse_tier_keyword(&b.tier).map(tier_sort_rank).unwrap_or(9);
        ra.cmp(&rb).then_with(|| a.storage_id.cmp(&b.storage_id))
    });

    Ok(CascadeMovePlan {
        src_storage_id: src_storage.id.clone(),
        target_free_bytes,
        planned_free_bytes,
        archive_evictions,
        steps,
        archive_shortfall_bytes,
        space_simulation,
    })
}

fn evict_backed_archive_folder(
    cfg: &Config,
    storage: &StorageConfig,
    folder: &str,
) -> Result<(usize, u64)> {
    if storage.tier != StorageTier::Archive || !storage.allows_mutation() || !storage.root.is_dir() {
        anyhow::bail!(
            "refusing archive eviction on storage '{}' (tier={}, access_mode={}); Fail Closed",
            storage.id,
            storage.tier,
            storage.access_mode
        );
    }
    let mut db = Database::open(&cfg.general.db_path)?;
    let expected_vid = storage
        .volume_id
        .clone()
        .or_else(|| db.get_storage_volume_id(&storage.id).ok().flatten());
    if !verify_volume_identity(&storage.root, expected_vid.as_deref()).is_ok() {
        anyhow::bail!(
            "archive storage '{}' failed .wing-volume-id check (Fail Closed)",
            storage.id
        );
    }
    let cands = db.select_move_candidates_range(&storage.id, Some(folder), None, None, None)?;
    let op_group_id = format!("cascade-evict-{}", chrono::Utc::now().timestamp_millis());
    let mut removed = 0usize;
    let mut freed_bytes = 0u64;
    for c in cands {
        if !c.is_backed_up {
            anyhow::bail!(
                "refusing to evict unbacked archive file '{}:{}' (Fail Closed)",
                storage.id,
                c.rel_path
            );
        }
        let abs = safe_join_rel_path(&storage.root, &c.rel_path, false)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let jid = db.insert_journal_entry(&JournalEntryInput {
            op_group_id: op_group_id.clone(),
            op_type: "archive_evict".to_string(),
            state: "planned".to_string(),
            host_id: Some(cfg.host.id.clone()),
            asset_id: c.asset_id,
            file_id: Some(c.file_id),
            src_storage_id: Some(storage.id.clone()),
            src_rel_path: Some(c.rel_path.clone()),
            dst_storage_id: None,
            dst_rel_path: None,
            expected_algo: Some(c.hash_algo.clone()),
            expected_hash: c.hash_hex.clone(),
            actual_hash: None,
            byte_size: Some(c.byte_size),
            error_message: None,
        })?;
        if abs.is_file() {
            std::fs::remove_file(&abs)
                .with_context(|| format!("failed to remove evicted archive file {}", abs.display()))?;
            prune_empty_parent_dirs(&abs, &storage.root);
        }
        db.commit_deleted_file(c.file_id, jid)?;
        removed += 1;
        freed_bytes = freed_bytes.saturating_add(c.byte_size.max(0) as u64);
    }
    Ok((removed, freed_bytes))
}

fn cmd_move_cascade(
    config_path: &Path,
    cfg: &Config,
    args: &MoveArgs,
    target_free_bytes: u64,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let raw_src = args.src_target.as_deref().ok_or_else(|| {
        anyhow::anyhow!("--cascade requires a source storage (e.g. `wingpv move ssd_hot_i --free 1TB -n`)")
    })?;
    let src_storage = cfg
        .storages
        .iter()
        .find(|s| s.id == raw_src)
        .or_else(|| {
            parse_tier_keyword(raw_src).and_then(|t| {
                cfg.storages
                    .iter()
                    .filter(|s| s.tier == t && s.allows_mutation() && s.root.is_dir())
                    .max_by_key(|s| s.effective_priority())
            })
        })
        .with_context(|| format!("source storage or tier '{raw_src}' not found / offline"))?;

    let mut usable_free_map = std::collections::HashMap::new();
    for s in &cfg.storages {
        if matches!(s.tier, StorageTier::Hot | StorageTier::Warm | StorageTier::Archive)
            && s.allows_mutation()
            && !s.sealed
            && s.root.is_dir()
        {
            let avail = available_disk_bytes(&s.root).unwrap_or(0);
            let reserve = s.min_free_gb.unwrap_or(0).saturating_mul(1_000_000_000);
            usable_free_map.insert(s.id.clone(), avail.saturating_sub(reserve));
        }
    }

    let plan = {
        let db = Database::open_read_only(&cfg.general.db_path)?;
        plan_cascade_move(
            cfg,
            &db,
            src_storage,
            target_free_bytes,
            &usable_free_map,
            args.allow_unbacked,
            args.include_pinned,
        )?
    };

    if matches!(format, OutputFormat::Text) {
        let prefix = if args.dry_run { "[dry-run] " } else { "" };
        println!(
            "{prefix}Cascade Move Plan: free {} on [{}] (planned={})",
            human_bytes(plan.target_free_bytes),
            plan.src_storage_id,
            human_bytes(plan.planned_free_bytes)
        );
        if plan.steps.is_empty() && plan.archive_evictions.is_empty() {
            println!("  No eligible folders found to move.");
            return Ok(());
        }
        if !plan.archive_evictions.is_empty() {
            let ev_bytes: u64 = plan.archive_evictions.iter().map(|e| e.bytes).sum();
            println!(
                "\n[ARCHIVE Overflow] Backed-up oldest folders eligible for local release ({} folders, {}):",
                plan.archive_evictions.len(),
                human_bytes(ev_bytes)
            );
            for e in &plan.archive_evictions {
                println!(
                    "  - [EVICT-BACKED] {}  ({} files, {}, backup verified)",
                    fmt_vault_path(&e.storage_id, &e.folder),
                    e.files,
                    human_bytes(e.bytes)
                );
            }
        }
        println!("\nMove Steps (executed downstream -> upstream):");
        for (i, st) in plan.steps.iter().enumerate() {
            println!(
                "  {}. [{}] {} -> {}  {}  ({} files, {})",
                i + 1,
                st.stage,
                st.from_storage_id,
                st.to_storage_id,
                st.folder,
                st.files,
                human_bytes(st.bytes)
            );
        }
        if !plan.space_simulation.is_empty() {
            println!("\nUsable Free Space Simulation:");
            for d in &plan.space_simulation {
                println!(
                    "  - {:<18} ({:<7}): {} -> {}",
                    d.storage_id,
                    d.tier,
                    human_bytes(d.usable_free_before),
                    human_bytes(d.usable_free_after)
                );
            }
        }
    } else if args.dry_run {
        println!("{}", serde_json::to_string_pretty(&plan)?);
    }

    if plan.archive_shortfall_bytes > 0 {
        anyhow::bail!(
            "ARCHIVE capacity shortfall of {} even after checking backed-up archive folders; add a new ARCHIVE storage or attach/run `wingpv backup` first (Fail Closed)",
            human_bytes(plan.archive_shortfall_bytes)
        );
    }

    if args.dry_run || plan.steps.is_empty() {
        return Ok(());
    }

    // Confirm ARCHIVE eviction explicitly (NEVER silently delete local archive files).
    if !plan.archive_evictions.is_empty() {
        if args.yes && !args.evict_backed_archive {
            anyhow::bail!(
                "ARCHIVE is full and requires releasing {} backed-up archive folder(s); pass `--evict-backed-archive` to authorize local release (Fail Closed)",
                plan.archive_evictions.len()
            );
        }
        if !args.yes && matches!(format, OutputFormat::Text) {
            let ev_bytes: u64 = plan.archive_evictions.iter().map(|e| e.bytes).sum();
            if !ux::confirm_yes_no(&format!(
                "ARCHIVE の空き容量が不足しています。バックアップ済みの古い ARCHIVE {} フォルダ（{}）をローカルから削除して空きを作りますか？（バックアップは保持されます）",
                plan.archive_evictions.len(),
                human_bytes(ev_bytes)
            ))? {
                println!("キャンセルしました。変更は行っていません。");
                return Ok(());
            }
        }
    }

    if !args.yes
        && matches!(format, OutputFormat::Text)
        && !ux::confirm_yes_no(&format!(
            "上記 {} ステップのカスケード移動を実行しますか？",
            plan.steps.len()
        ))?
    {
        println!("キャンセルしました。変更は行っていません。");
        return Ok(());
    }

    // Step 0: Evict approved backed-up oldest archive folders first to free space on ARCHIVE.
    for ev in &plan.archive_evictions {
        let st = cfg
            .storages
            .iter()
            .find(|s| s.id == ev.storage_id)
            .with_context(|| format!("archive storage '{}' not found", ev.storage_id))?;
        let (cnt, freed) = evict_backed_archive_folder(cfg, st, &ev.folder)?;
        if matches!(format, OutputFormat::Text) {
            println!(
                "Released backed-up archive folder {} ({} files, {} freed)",
                fmt_vault_path(&ev.storage_id, &ev.folder),
                cnt,
                human_bytes(freed)
            );
        }
    }

    // Step 1..N: Execute move steps strictly downstream -> upstream.
    for st in &plan.steps {
        cmd_move(
            config_path,
            MoveOpts {
                from_storage_id: &st.from_storage_id,
                to_storage_id: Some(&st.to_storage_id),
                list_folders: false,
                path_prefix: Some(&st.folder),
                year: None,
                from_date: None,
                to_date: None,
                older_than_days: None,
                free_gb: None,
                allow_unbacked: args.allow_unbacked,
                include_pinned: args.include_pinned,
                workers_override: args.workers,
                yes: true,
                dry_run: false,
                quiet,
            },
            format,
        )?;
    }

    Ok(())
}

fn parse_tier_keyword(raw: &str) -> Option<StorageTier> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "hot" => Some(StorageTier::Hot),
        "warm" => Some(StorageTier::Warm),
        "archive" => Some(StorageTier::Archive),
        _ => None,
    }
}

fn tier_sort_rank(tier: StorageTier) -> u8 {
    match tier {
        StorageTier::Hot => 0,
        StorageTier::Warm => 1,
        StorageTier::Archive => 2,
        StorageTier::Backup => 3,
        StorageTier::Quarantine => 4,
        StorageTier::Inbox => 5,
    }
}

fn demote_target_tier(src: StorageTier, steps: u8) -> Option<StorageTier> {
    match (src, steps) {
        (StorageTier::Hot, 1) => Some(StorageTier::Warm),
        (StorageTier::Hot, 2) => Some(StorageTier::Archive),
        (StorageTier::Warm, 1) => Some(StorageTier::Archive),
        _ => None,
    }
}

/// Return online, unsealed, writable storages in `target_tier` sorted by
/// `(effective_priority DESC, usable_free_bytes DESC, id ASC)`.
fn select_writable_storages_for_tier<'a>(
    cfg: &'a Config,
    target_tier: StorageTier,
    exclude_id: Option<&str>,
) -> Vec<(&'a StorageConfig, u64)> {
    let mut cands: Vec<(&StorageConfig, u64)> = cfg
        .storages
        .iter()
        .filter(|s| {
            s.tier == target_tier
                && s.allows_mutation()
                && !s.sealed
                && s.root.is_dir()
                && exclude_id != Some(s.id.as_str())
        })
        .map(|s| {
            let avail = available_disk_bytes(&s.root).unwrap_or(0);
            let reserve = s.min_free_gb.unwrap_or(0).saturating_mul(1_000_000_000);
            (s, avail.saturating_sub(reserve))
        })
        .collect();
    cands.sort_by(|(a, a_free), (b, b_free)| {
        b.effective_priority()
            .cmp(&a.effective_priority())
            .then_with(|| b_free.cmp(a_free))
            .then_with(|| a.id.cmp(&b.id))
    });
    cands
}

#[derive(Debug, Serialize)]
struct TierListStorageSummary {
    storage_id: String,
    tier: String,
    online: bool,
    sealed: bool,
    priority: i32,
    usable_free_bytes: Option<u64>,
    files: u64,
    bytes: u64,
    folders: Vec<wing_photovault_db::MoveFolderSummary>,
}

#[derive(Debug, Serialize)]
struct TierListTierSummary {
    tier: String,
    storages: usize,
    files: u64,
    bytes: u64,
}

#[derive(Debug, Serialize)]
struct TierListReport {
    tiers: Vec<TierListTierSummary>,
    storages: Vec<TierListStorageSummary>,
}

fn cmd_move_dispatch(
    config_path: &Path,
    args: &MoveArgs,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }

    let from_date = args
        .since
        .as_deref()
        .or(args.date.as_deref())
        .map(normalize_cli_date_from);
    let to_date = args
        .until
        .as_deref()
        .or(args.date.as_deref())
        .map(normalize_cli_date_to);

    if let Some(steps) = args.demote {
        if steps != 1 && steps != 2 {
            anyhow::bail!("--demote must be 1 or 2 (got {steps})");
        }
    }

    let raw_dst = args.to.as_deref().or(args.dst_storage.as_deref());
    if raw_dst.is_some() && args.demote.is_some() {
        anyhow::bail!("cannot combine `--to` / `<DST_STORAGE>` with `--demote`");
    }

    let free_target_bytes: Option<u64> = match (&args.free, args.free_gb) {
        (Some(raw), _) => Some(parse_size_bytes(raw)?),
        (None, Some(gb)) => {
            if !gb.is_finite() || gb <= 0.0 {
                anyhow::bail!("--free-gb must be a positive number");
            }
            Some((gb * 1_000_000_000.0).ceil() as u64)
        }
        (None, None) => None,
    };

    // Auto-route to cascade planner when `--cascade` is set, OR when `--free`/`--free-gb` is given
    // without an explicit destination (`wingpv move ssd_hot_i --free 1TB -n`).
    if !args.list_folders
        && (args.cascade || (free_target_bytes.is_some() && raw_dst.is_none() && args.demote.is_none()))
    {
        let target_bytes = free_target_bytes.ok_or_else(|| {
            anyhow::anyhow!("--cascade requires `--free <SIZE>` (e.g. `--free 1TB`) or `--free-gb <GB>`")
        })?;
        return cmd_move_cascade(config_path, &cfg, args, target_bytes, quiet, format);
    }

    let effective_free_gb = free_target_bytes.map(|b| b as f64 / 1_000_000_000.0);

    // Fail-Closed helpful check: if source explicitly names a backup storage, point to `backup --restore`.
    if let Some(ref raw_src) = args.src_target {
        let maybe_id = raw_src.split(':').next().unwrap_or(raw_src);
        if let Some(st) = cfg.storages.iter().find(|s| s.id == maybe_id) {
            if st.tier == StorageTier::Backup {
                anyhow::bail!(
                    "refusing to move from backup storage '{}' (backups are immutable); for non-destructive copy restore to Hot/Warm/Archive, use `wingpv backup --restore {} --to hot -n`",
                    st.id,
                    raw_src
                );
            }
        }
    }

    // 1. List mode (`-l` / `--list-folders`): supports omitted source (all local tiers), tier name, or `<storage[:path]>`.
    if args.list_folders {
        let src_tier_opt = args.src_target.as_deref().and_then(|raw| {
            if cfg.storages.iter().any(|s| s.id == raw) {
                None
            } else {
                parse_tier_keyword(raw)
            }
        });
        if args.src_target.is_none() || src_tier_opt.is_some() {
            let db = Database::open_read_only(&cfg.general.db_path)?;
            let mut target_storages: Vec<&StorageConfig> = cfg
                .storages
                .iter()
                .filter(|s| {
                    matches!(s.tier, StorageTier::Hot | StorageTier::Warm | StorageTier::Archive)
                        && src_tier_opt.map(|t| s.tier == t).unwrap_or(true)
                })
                .collect();
            target_storages.sort_by(|a, b| {
                tier_sort_rank(a.tier)
                    .cmp(&tier_sort_rank(b.tier))
                    .then_with(|| b.effective_priority().cmp(&a.effective_priority()))
                    .then_with(|| a.id.cmp(&b.id))
            });

            let mut storage_rows = Vec::new();
            let mut tier_totals: std::collections::BTreeMap<u8, (String, usize, u64, u64)> =
                std::collections::BTreeMap::new();

            for st in target_storages {
                let cands = db.select_move_candidates_range(
                    &st.id,
                    None,
                    args.year.as_deref(),
                    from_date.as_deref(),
                    to_date.as_deref(),
                )?;
                let folders = wing_photovault_db::summarize_move_folders(&cands);
                let files: u64 = folders.iter().map(|f| f.files).sum();
                let bytes: u64 = folders.iter().map(|f| f.bytes).sum();
                let online = st.root.is_dir();
                let usable_free_bytes = if online {
                    available_disk_bytes(&st.root).map(|av| {
                        av.saturating_sub(st.min_free_gb.unwrap_or(0).saturating_mul(1_000_000_000))
                    })
                } else {
                    None
                };
                let rank = tier_sort_rank(st.tier);
                let entry = tier_totals
                    .entry(rank)
                    .or_insert_with(|| (st.tier.to_string(), 0, 0, 0));
                entry.1 += 1;
                entry.2 += files;
                entry.3 += bytes;

                storage_rows.push(TierListStorageSummary {
                    storage_id: st.id.clone(),
                    tier: st.tier.to_string(),
                    online,
                    sealed: st.sealed,
                    priority: st.effective_priority(),
                    usable_free_bytes,
                    files,
                    bytes,
                    folders,
                });
            }

            let tiers: Vec<TierListTierSummary> = tier_totals
                .into_values()
                .map(|(tier, storages, files, bytes)| TierListTierSummary {
                    tier,
                    storages,
                    files,
                    bytes,
                })
                .collect();

            let report = TierListReport {
                tiers,
                storages: storage_rows,
            };

            match format {
                OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&report)?),
                OutputFormat::Jsonl => {
                    for s in &report.storages {
                        println!("{}", serde_json::to_string(s)?);
                    }
                }
                OutputFormat::Text => {
                    println!("Tier Distribution (Hot / Warm / Archive):");
                    for t in &report.tiers {
                        println!(
                            "  - {:<7} ({} storages): {:>7} files  {:>10}",
                            t.tier.to_ascii_uppercase(),
                            t.storages,
                            t.files,
                            human_bytes(t.bytes)
                        );
                    }
                    for s in &report.storages {
                        let status_tag = if !s.online {
                            " [OFFLINE]".to_string()
                        } else if s.sealed {
                            " [SEALED]".to_string()
                        } else if let Some(free) = s.usable_free_bytes {
                            format!(" [free={}]", human_bytes(free))
                        } else {
                            String::new()
                        };
                        println!(
                            "\n[{}] tier={} prio={}{}  ({} folders, {} files, {}):",
                            s.storage_id,
                            s.tier,
                            s.priority,
                            status_tag,
                            s.folders.len(),
                            s.files,
                            human_bytes(s.bytes)
                        );
                        for f in &s.folders {
                            let b_pct = if f.files == 0 {
                                100.0
                            } else {
                                (f.backed_up_files as f64 / f.files as f64) * 100.0
                            };
                            let oldest = f
                                .oldest_captured_at
                                .as_deref()
                                .map(|ts| &ts[..10.min(ts.len())])
                                .unwrap_or("-");
                            let pin_tag = if f.pinned_files > 0 {
                                format!("  pinned={}", f.pinned_files)
                            } else {
                                String::new()
                            };
                            println!(
                                "  - {:<28} {:>6} files {:>10}  backed={:>5.1}%  oldest={}{}",
                                f.folder,
                                f.files,
                                human_bytes(f.bytes),
                                b_pct,
                                oldest,
                                pin_tag
                            );
                        }
                    }
                }
            }
            return Ok(());
        }

        // Single storage list
        let (resolved_from, resolved_prefix) = resolve_storage_and_path_target(
            config_path,
            args.src_target.as_deref(),
            None,
            None,
        )?;
        let from_storage_id = resolved_from.context(
            "move requires a source storage or tier (or omit with `-l` for cross-tier summary)",
        )?;
        return cmd_move(
            config_path,
            MoveOpts {
                from_storage_id: &from_storage_id,
                to_storage_id: None,
                list_folders: true,
                path_prefix: resolved_prefix.as_deref(),
                year: args.year.as_deref(),
                from_date: from_date.as_deref(),
                to_date: to_date.as_deref(),
                older_than_days: args.older_than_days,
                free_gb: args.free_gb,
                allow_unbacked: args.allow_unbacked,
                include_pinned: args.include_pinned,
                workers_override: args.workers,
                yes: args.yes,
                dry_run: args.dry_run,
                quiet,
            },
            format,
        );
    }

    // 2. Determine destination mode: explicit storage ID, target tier keyword, or `--demote N`.
    let dst_explicit_storage: Option<&StorageConfig> =
        raw_dst.and_then(|d| cfg.storages.iter().find(|s| s.id == d));
    let dst_tier_opt: Option<StorageTier> = if dst_explicit_storage.is_some() {
        None
    } else {
        raw_dst.and_then(parse_tier_keyword)
    };
    if let Some(d) = raw_dst {
        if dst_explicit_storage.is_none() && dst_tier_opt.is_none() {
            anyhow::bail!(
                "destination '{d}' is neither a configured storage ID nor a tier (`hot`, `warm`, `archive`)"
            );
        }
    }
    if raw_dst.is_none() && args.demote.is_none() {
        anyhow::bail!(
            "specify destination (`--to <STORAGE|hot|warm|archive>`, positional `<DST_STORAGE>`, or `--demote [1|2]`), or pass `-l` to list"
        );
    }

    // 3. Resolve source storage(s) + optional path prefix.
    let mut source_entries: Vec<(&StorageConfig, Option<String>)> = Vec::new();
    let src_was_omitted_or_tier: bool;
    if let Some(ref raw_src) = args.src_target {
        if let Some(st) = cfg.storages.iter().find(|s| s.id == *raw_src) {
            source_entries.push((st, None));
            src_was_omitted_or_tier = false;
        } else if let Some(src_tier) = parse_tier_keyword(raw_src) {
            src_was_omitted_or_tier = true;
            for st in &cfg.storages {
                if st.tier == src_tier && st.allows_mutation() && st.root.is_dir() {
                    source_entries.push((st, None));
                }
            }
            if source_entries.is_empty() {
                anyhow::bail!("no online writable storages found in tier '{src_tier}'");
            }
        } else {
            let (resolved_from, resolved_prefix) = resolve_storage_and_path_target(
                config_path,
                Some(raw_src.as_str()),
                None,
                None,
            )?;
            let from_id = resolved_from.with_context(|| {
                format!("could not resolve source storage from '{raw_src}'")
            })?;
            let st = cfg
                .storages
                .iter()
                .find(|s| s.id == from_id)
                .with_context(|| format!("source storage '{from_id}' is not configured"))?;
            source_entries.push((st, resolved_prefix));
            src_was_omitted_or_tier = false;
        }
    } else {
        // Omitted source: requires a date/year/age filter to prevent accidental whole-tier evacuation.
        if args.year.is_none()
            && from_date.is_none()
            && to_date.is_none()
            && args.older_than_days.is_none()
        {
            anyhow::bail!(
                "omitting source storage requires a filter (`--year`, `--date`, `--since`/`--until`, or `--older-than-days`), or pass `-l` to list"
            );
        }
        src_was_omitted_or_tier = true;
        for st in &cfg.storages {
            if !matches!(st.tier, StorageTier::Hot | StorageTier::Warm | StorageTier::Archive)
                || !st.allows_mutation()
                || !st.root.is_dir()
            {
                continue;
            }
            if let Some(dst_tier) = dst_tier_opt {
                if st.tier == dst_tier {
                    continue;
                }
            }
            if let Some(dst_st) = dst_explicit_storage {
                if st.id == dst_st.id {
                    continue;
                }
            }
            if let Some(steps) = args.demote {
                if demote_target_tier(st.tier, steps).is_none() {
                    continue;
                }
            }
            source_entries.push((st, None));
        }
        source_entries.sort_by(|(a, _), (b, _)| {
            tier_sort_rank(a.tier)
                .cmp(&tier_sort_rank(b.tier))
                .then_with(|| b.effective_priority().cmp(&a.effective_priority()))
                .then_with(|| a.id.cmp(&b.id))
        });
    }

    if source_entries.is_empty() {
        anyhow::bail!("no eligible online writable source storages matched");
    }

    // 4. Execute per source storage, resolving tier destinations to highest-priority drives with free space.
    let mut executed_any = false;
    for (src_st, path_prefix) in source_entries {
        let resolved_dst_tier: Option<StorageTier> = if let Some(steps) = args.demote {
            match demote_target_tier(src_st.tier, steps) {
                Some(t) => Some(t),
                None => {
                    if src_was_omitted_or_tier {
                        continue;
                    }
                    anyhow::bail!(
                        "cannot demote storage '{}' (tier={}) by {} step(s)",
                        src_st.id,
                        src_st.tier,
                        steps
                    );
                }
            }
        } else {
            dst_tier_opt
        };

        // Probe matching candidates (read-only DB dropped immediately before writable `cmd_move`).
        let probe_bytes: Option<u64> = if src_was_omitted_or_tier || resolved_dst_tier.is_some() {
            let db_ro = Database::open_read_only(&cfg.general.db_path)?;
            let probe = db_ro.select_move_candidates_range(
                &src_st.id,
                path_prefix.as_deref(),
                args.year.as_deref(),
                from_date.as_deref(),
                to_date.as_deref(),
            )?;
            if src_was_omitted_or_tier && probe.is_empty() {
                continue;
            }
            Some(probe.iter().map(|c| c.byte_size.max(0) as u64).sum())
        } else {
            None
        };

        if let Some(dst_tier) = resolved_dst_tier {
            let dst_cands = select_writable_storages_for_tier(&cfg, dst_tier, Some(&src_st.id));
            if dst_cands.is_empty() {
                anyhow::bail!(
                    "no online, unsealed, writable destination storage available in tier '{}' (Fail Closed)",
                    dst_tier
                );
            }
            let needed_bytes = probe_bytes.unwrap_or(0);
            let chosen_dst = dst_cands
                .iter()
                .find(|(_, free)| *free >= needed_bytes)
                .or_else(|| dst_cands.iter().max_by_key(|(_, free)| *free))
                .map(|(st, _)| *st)
                .unwrap();

            executed_any = true;
            cmd_move(
                config_path,
                MoveOpts {
                    from_storage_id: &src_st.id,
                    to_storage_id: Some(&chosen_dst.id),
                    list_folders: false,
                    path_prefix: path_prefix.as_deref(),
                    year: args.year.as_deref(),
                    from_date: from_date.as_deref(),
                    to_date: to_date.as_deref(),
                    older_than_days: args.older_than_days,
                    free_gb: effective_free_gb,
                    allow_unbacked: args.allow_unbacked,
                    include_pinned: args.include_pinned,
                    workers_override: args.workers,
                    yes: args.yes,
                    dry_run: args.dry_run,
                    quiet,
                },
                format,
            )?;
        } else {
            let dst_st = dst_explicit_storage.unwrap();
            executed_any = true;
            cmd_move(
                config_path,
                MoveOpts {
                    from_storage_id: &src_st.id,
                    to_storage_id: Some(&dst_st.id),
                    list_folders: false,
                    path_prefix: path_prefix.as_deref(),
                    year: args.year.as_deref(),
                    from_date: from_date.as_deref(),
                    to_date: to_date.as_deref(),
                    older_than_days: args.older_than_days,
                    free_gb: effective_free_gb,
                    allow_unbacked: args.allow_unbacked,
                    include_pinned: args.include_pinned,
                    workers_override: args.workers,
                    yes: args.yes,
                    dry_run: args.dry_run,
                    quiet,
                },
                format,
            )?;
        }
    }

    if !executed_any && matches!(format, OutputFormat::Text) {
        println!("No matching files found to move.");
    }
    Ok(())
}

struct MoveOpts<'a> {
    from_storage_id: &'a str,
    to_storage_id: Option<&'a str>,
    list_folders: bool,
    path_prefix: Option<&'a str>,
    year: Option<&'a str>,
    from_date: Option<&'a str>,
    to_date: Option<&'a str>,
    older_than_days: Option<u64>,
    free_gb: Option<f64>,
    allow_unbacked: bool,
    include_pinned: bool,
    workers_override: Option<usize>,
    yes: bool,
    dry_run: bool,
    quiet: bool,
}

#[derive(Debug, Clone, Serialize)]
struct MoveItemResult {
    file_id: i64,
    asset_id: Option<i64>,
    rel_path: String,
    byte_size: u64,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct MoveReport {
    dry_run: bool,
    from_storage_id: String,
    to_storage_id: String,
    selected_folders: Vec<wing_photovault_db::MoveFolderSummary>,
    actionable_files: usize,
    actionable_bytes: u64,
    moved: usize,
    moved_bytes: u64,
    skipped_unbacked: usize,
    skipped_pinned: usize,
    conflicts: usize,
    errors: usize,
    elapsed_ms: u128,
    items: Vec<MoveItemResult>,
}

fn prune_empty_parent_dirs(start_file: &Path, stop_root: &Path) {
    let mut cur = start_file.parent();
    while let Some(dir) = cur {
        if dir == stop_root || !dir.starts_with(stop_root) {
            break;
        }
        match std::fs::remove_dir(dir) {
            Ok(()) => cur = dir.parent(),
            Err(_) => break,
        }
    }
}

fn cmd_move(config_path: &Path, opts: MoveOpts<'_>, format: OutputFormat) -> Result<()> {
    let started = Instant::now();
    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }

    let Some(src_storage) = cfg.storages.iter().find(|s| s.id == opts.from_storage_id) else {
        anyhow::bail!(
            "source storage '{}' is not configured in {}",
            opts.from_storage_id,
            config_path.display()
        );
    };

    if opts.list_folders {
        let db = Database::open_read_only(&cfg.general.db_path)?;
        let cands = db.select_move_candidates_range(
            &src_storage.id,
            opts.path_prefix,
            opts.year,
            opts.from_date,
            opts.to_date,
        )?;
        let folders = wing_photovault_db::summarize_move_folders(&cands);
        match format {
            OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&folders)?),
            OutputFormat::Jsonl => {
                for f in &folders {
                    println!("{}", serde_json::to_string(f)?);
                }
            }
            OutputFormat::Text => {
                let total_bytes: u64 = folders.iter().map(|f| f.bytes).sum();
                let total_files: u64 = folders.iter().map(|f| f.files).sum();
                println!(
                    "Folders on [{}] ({} folders, {} files, {}, oldest-first):",
                    src_storage.id,
                    folders.len(),
                    total_files,
                    human_bytes(total_bytes)
                );
                for f in &folders {
                    let b_pct = if f.files == 0 {
                        100.0
                    } else {
                        (f.backed_up_files as f64 / f.files as f64) * 100.0
                    };
                    let oldest = f
                        .oldest_captured_at
                        .as_deref()
                        .map(|s| &s[..10.min(s.len())])
                        .unwrap_or("-");
                    let pin_tag = if f.pinned_files > 0 {
                        format!("  pinned={}", f.pinned_files)
                    } else {
                        String::new()
                    };
                    println!(
                        "  - {:<28} {:>6} files {:>10}  backed={:>5.1}%  oldest={}{}",
                        f.folder,
                        f.files,
                        human_bytes(f.bytes),
                        b_pct,
                        oldest,
                        pin_tag
                    );
                }
            }
        }
        return Ok(());
    }

    let Some(dst_id) = opts.to_storage_id else {
        anyhow::bail!("--to <DEST_STORAGE_ID> is required unless --list-folders is specified");
    };
    if dst_id == opts.from_storage_id {
        anyhow::bail!("source and destination storages must be different");
    }
    let Some(dst_storage) = cfg.storages.iter().find(|s| s.id == dst_id) else {
        anyhow::bail!(
            "destination storage '{dst_id}' is not configured in {}",
            config_path.display()
        );
    };

    // Fail Closed: never move from or to read_only / external / backup / quarantine storages.
    for (label, st) in [("source", src_storage), ("destination", dst_storage)] {
        if !st.allows_mutation()
            || st.tier == StorageTier::Backup
            || st.tier == StorageTier::Quarantine
        {
            anyhow::bail!(
                "refusing tier move: {label} storage '{}' is not a writable Hot/Warm/Archive storage (tier={}, access_mode={}, backup_mode={})",
                st.id,
                st.tier,
                st.access_mode,
                st.backup_mode
            );
        }
        if !st.root.is_dir() {
            anyhow::bail!(
                "{label} storage '{}' root is offline/inaccessible: {}",
                st.id,
                st.root.display()
            );
        }
    }

    if opts.path_prefix.is_none()
        && opts.year.is_none()
        && opts.from_date.is_none()
        && opts.to_date.is_none()
        && opts.older_than_days.is_none()
        && opts.free_gb.is_none()
    {
        anyhow::bail!(
            "specify at least one selection filter: `<storage:path>`, `--year`, `--date`, `--since`/`--until`, `--older-than-days`, or `--free-gb` (or use `-l` to inspect)"
        );
    }
    if let Some(gb) = opts.free_gb {
        if !gb.is_finite() || gb <= 0.0 {
            anyhow::bail!("--free-gb must be a positive number");
        }
    }
    if let Some(0) = opts.workers_override {
        anyhow::bail!("--workers must be >= 1");
    }

    let mut db = if opts.dry_run {
        Database::open_read_only(&cfg.general.db_path)?
    } else {
        let db = Database::open(&cfg.general.db_path)?;
        db.upsert_host(&cfg.host.id, &cfg.host.name, current_host_os())?;
        db.upsert_storage(src_storage, &cfg.host.id, StorageStatus::Online)?;
        db.upsert_storage(dst_storage, &cfg.host.id, StorageStatus::Online)?;
        db
    };

    // Enforce volume_id identity on BOTH source and destination storages (Fail Closed)
    for (label, st) in [("source", src_storage), ("destination", dst_storage)] {
        let expected_vid = st
            .volume_id
            .clone()
            .or_else(|| db.get_storage_volume_id(&st.id).ok().flatten());
        match verify_volume_identity(&st.root, expected_vid.as_deref()) {
            VolumeCheck::Matched(_) | VolumeCheck::Unconstrained { .. } => {}
            VolumeCheck::MissingMarker { expected } => {
                anyhow::bail!(
                    "{label} storage '{}' is missing .wing-volume-id marker (expected '{}'); refusing move (Fail Closed)",
                    st.id,
                    expected
                );
            }
            VolumeCheck::Mismatch { expected, found } => {
                anyhow::bail!(
                    "{label} storage '{}' has wrong volume mounted (expected '{}', found '{}'); refusing move (Fail Closed)",
                    st.id,
                    expected,
                    found
                );
            }
        }
    }

    let all_cands = db.select_move_candidates_range(
        &src_storage.id,
        opts.path_prefix,
        opts.year,
        opts.from_date,
        opts.to_date,
    )?;
    let cutoff_date = opts.older_than_days.map(|days| {
        (chrono::Utc::now() - chrono::Duration::days(days as i64))
            .format("%Y-%m-%d")
            .to_string()
    });

    let protect_pinned = src_storage.tier == StorageTier::Hot && !opts.include_pinned;
    let mut skipped_unbacked = 0usize;
    let mut skipped_pinned = 0usize;
    let mut eligible: Vec<wing_photovault_db::MoveCandidateRow> = Vec::new();
    for c in all_cands {
        if protect_pinned && c.is_hot_pinned {
            skipped_pinned += 1;
            continue;
        }
        if !opts.allow_unbacked && !c.is_backed_up {
            skipped_unbacked += 1;
            continue;
        }
        eligible.push(c);
    }

    let mut folder_summaries = wing_photovault_db::summarize_move_folders(&eligible);
    if let Some(ref cutoff) = cutoff_date {
        folder_summaries.retain(|f| {
            f.newest_captured_at
                .as_deref()
                .map(|ts| &ts[..10.min(ts.len())] <= cutoff.as_str())
                .unwrap_or(false)
        });
    }

    if let Some(gb) = opts.free_gb {
        let target_bytes = (gb * 1_000_000_000.0) as u64;
        let mut acc = 0u64;
        let mut picked = Vec::new();
        for f in folder_summaries {
            if acc >= target_bytes {
                break;
            }
            acc = acc.saturating_add(f.bytes);
            picked.push(f);
        }
        folder_summaries = picked;
    }

    let chosen_folders: std::collections::HashSet<&str> = folder_summaries
        .iter()
        .map(|f| f.folder.as_str())
        .collect();
    let actionable: Vec<wing_photovault_db::MoveCandidateRow> = eligible
        .into_iter()
        .filter(|c| chosen_folders.contains(c.folder.as_str()))
        .collect();
    let actionable_bytes: u64 = actionable.iter().map(|c| c.byte_size.max(0) as u64).sum();

    let mut report = MoveReport {
        dry_run: opts.dry_run,
        from_storage_id: src_storage.id.clone(),
        to_storage_id: dst_storage.id.clone(),
        selected_folders: folder_summaries,
        actionable_files: actionable.len(),
        actionable_bytes,
        moved: 0,
        moved_bytes: 0,
        skipped_unbacked,
        skipped_pinned,
        conflicts: 0,
        errors: 0,
        elapsed_ms: 0,
        items: Vec::new(),
    };

    if opts.dry_run || actionable.is_empty() {
        for c in &actionable {
            report.items.push(MoveItemResult {
                file_id: c.file_id,
                asset_id: c.asset_id,
                rel_path: c.rel_path.clone(),
                byte_size: c.byte_size.max(0) as u64,
                status: "would_move".into(),
                detail: None,
            });
        }
        report.elapsed_ms = started.elapsed().as_millis();
        print_move_report(&report, format)?;
        return Ok(());
    }

    if !opts.yes
        && !ux::confirm_yes_no(&format!(
            "[{}] -> [{}] へ {} フォルダ / {} ファイル（{}）を移動しますか？（コピー検証後に元ファイルを削除します）",
            src_storage.id,
            dst_storage.id,
            report.selected_folders.len(),
            actionable.len(),
            human_bytes(actionable_bytes)
        ))?
    {
        println!("移動をキャンセルしました。");
        return Ok(());
    }

    let default_workers = cfg
        .performance
        .workers_for_storage(src_storage)
        .min(cfg.performance.workers_for_storage(dst_storage))
        .max(1);
    let workers = opts
        .workers_override
        .map(|n| n.clamp(1, 64))
        .unwrap_or(default_workers);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()
        .context("failed to build move worker pool")?;

    let op_group_id = format!("move-{}", chrono::Utc::now().timestamp_millis());
    let total = actionable.len() as u64;
    let pb = if opts.quiet || total == 0 {
        ProgressBar::hidden()
    } else {
        let p = ProgressBar::with_draw_target(Some(total), ProgressDrawTarget::stderr());
        p.set_style(
            ProgressStyle::with_template(
                "[{elapsed_precise}] move {pos}/{len} ({percent}%) {msg} ETA {eta}",
            )
            .unwrap_or_else(|_| ProgressStyle::default_bar()),
        );
        p
    };

    let bytes_moved_atomic = AtomicU64::new(0);
    let moved_count_atomic = AtomicU64::new(0);

    struct MoveJob {
        cand: wing_photovault_db::MoveCandidateRow,
        journal_id: i64,
        src_abs: PathBuf,
        dst_abs: PathBuf,
        algo: HashAlgorithm,
    }

    let mut jobs: Vec<MoveJob> = Vec::with_capacity(actionable.len());
    for cand in actionable {
        let src_abs = match safe_join_rel_path(&src_storage.root, &cand.rel_path, false) {
            Ok(p) => p,
            Err(err) => {
                report.errors += 1;
                report.items.push(MoveItemResult {
                    file_id: cand.file_id,
                    asset_id: cand.asset_id,
                    rel_path: cand.rel_path,
                    byte_size: cand.byte_size.max(0) as u64,
                    status: "error".into(),
                    detail: Some(err),
                });
                continue;
            }
        };
        let dst_abs = match safe_join_rel_path(&dst_storage.root, &cand.rel_path, false) {
            Ok(p) => p,
            Err(err) => {
                report.errors += 1;
                report.items.push(MoveItemResult {
                    file_id: cand.file_id,
                    asset_id: cand.asset_id,
                    rel_path: cand.rel_path,
                    byte_size: cand.byte_size.max(0) as u64,
                    status: "error".into(),
                    detail: Some(err),
                });
                continue;
            }
        };
        let jid = db.insert_journal_entry(&JournalEntryInput {
            op_group_id: op_group_id.clone(),
            op_type: "move".to_string(),
            state: "planned".to_string(),
            host_id: Some(cfg.host.id.clone()),
            asset_id: cand.asset_id,
            file_id: Some(cand.file_id),
            src_storage_id: Some(src_storage.id.clone()),
            src_rel_path: Some(cand.rel_path.clone()),
            dst_storage_id: Some(dst_storage.id.clone()),
            dst_rel_path: Some(cand.rel_path.clone()),
            expected_algo: Some(cand.hash_algo.clone()),
            expected_hash: cand.hash_hex.clone(),
            actual_hash: None,
            byte_size: Some(cand.byte_size),
            error_message: None,
        })?;
        let algo = match cand.hash_algo.as_str() {
            "sha256" => HashAlgorithm::Sha256,
            _ => HashAlgorithm::Blake3,
        };
        jobs.push(MoveJob {
            cand,
            journal_id: jid,
            src_abs,
            dst_abs,
            algo,
        });
    }

    // Process in bounded chunks so DB commits & source removals stay incremental and resumable
    let chunk_size = 64usize;
    let mut job_iter = jobs.into_iter();
    loop {
        let chunk: Vec<MoveJob> = job_iter.by_ref().take(chunk_size).collect();
        if chunk.is_empty() {
            break;
        }
        let copied_chunk: Vec<(MoveJob, VerifiedCopyResult)> = pool.install(|| {
            chunk
                .into_par_iter()
                .map(|job| {
                    let res = verified_copy_file(
                        &job.src_abs,
                        &job.dst_abs,
                        job.algo,
                        job.cand.hash_hex.as_deref(),
                        false,
                    );
                    if matches!(res.status, CopyStatus::Copied | CopyStatus::SkippedIdentical) {
                        moved_count_atomic.fetch_add(1, Ordering::Relaxed);
                        bytes_moved_atomic.fetch_add(res.byte_size, Ordering::Relaxed);
                    }
                    pb.inc(1);
                    let elapsed_s = started.elapsed().as_secs_f64().max(0.001);
                    let b = bytes_moved_atomic.load(Ordering::Relaxed);
                    pb.set_message(format!(
                        "moved={} ({}, {:.1} MB/s)",
                        moved_count_atomic.load(Ordering::Relaxed),
                        human_bytes(b),
                        (b as f64 / 1_000_000.0) / elapsed_s
                    ));
                    (job, res)
                })
                .collect()
        });

        for (job, copy_res) in copied_chunk {
            match copy_res.status {
                CopyStatus::Copied | CopyStatus::SkippedIdentical => {
                    // Destination is written, flushed, and hash-verified; record 'verified' before removing source
                    let actual_hash = copy_res
                        .hash_hex
                        .as_deref()
                        .or(job.cand.hash_hex.as_deref());
                    db.update_journal_state(job.journal_id, "verified", actual_hash, None)?;

                    match std::fs::remove_file(&job.src_abs) {
                        Ok(()) => {
                            prune_empty_parent_dirs(&job.src_abs, &src_storage.root);
                            db.commit_moved_file(
                                job.cand.file_id,
                                &dst_storage.id,
                                &job.cand.rel_path,
                                job.journal_id,
                            )?;
                            let sz = job.cand.byte_size.max(0) as u64;
                            report.moved += 1;
                            report.moved_bytes += sz;
                            report.items.push(MoveItemResult {
                                file_id: job.cand.file_id,
                                asset_id: job.cand.asset_id,
                                rel_path: job.cand.rel_path,
                                byte_size: sz,
                                status: "moved".into(),
                                detail: None,
                            });
                        }
                        Err(err) => {
                            let msg = format!(
                                "destination verified, but failed to remove source {}: {err}",
                                job.src_abs.display()
                            );
                            let _ = db.update_journal_state(
                                job.journal_id,
                                "failed",
                                actual_hash,
                                Some(&msg),
                            );
                            report.errors += 1;
                            report.items.push(MoveItemResult {
                                file_id: job.cand.file_id,
                                asset_id: job.cand.asset_id,
                                rel_path: job.cand.rel_path,
                                byte_size: job.cand.byte_size.max(0) as u64,
                                status: "error".into(),
                                detail: Some(msg),
                            });
                        }
                    }
                }
                CopyStatus::ConflictDifferentContent => {
                    let _ = db.update_journal_state(
                        job.journal_id,
                        "failed",
                        None,
                        copy_res.detail.as_deref(),
                    );
                    report.conflicts += 1;
                    report.items.push(MoveItemResult {
                        file_id: job.cand.file_id,
                        asset_id: job.cand.asset_id,
                        rel_path: job.cand.rel_path,
                        byte_size: job.cand.byte_size.max(0) as u64,
                        status: "conflict".into(),
                        detail: copy_res.detail,
                    });
                }
                _ => {
                    let _ = db.update_journal_state(
                        job.journal_id,
                        "failed",
                        None,
                        copy_res.detail.as_deref(),
                    );
                    report.errors += 1;
                    report.items.push(MoveItemResult {
                        file_id: job.cand.file_id,
                        asset_id: job.cand.asset_id,
                        rel_path: job.cand.rel_path,
                        byte_size: job.cand.byte_size.max(0) as u64,
                        status: "error".into(),
                        detail: copy_res.detail,
                    });
                }
            }
        }
    }
    pb.finish_and_clear();

    if report.moved > 0 {
        refresh_summaries_with_spinner(&db, opts.quiet);
    }

    report.elapsed_ms = started.elapsed().as_millis();
    print_move_report(&report, format)
}

fn print_move_report(report: &MoveReport, format: OutputFormat) -> Result<()> {
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(report)?),
        OutputFormat::Jsonl => {
            for item in &report.items {
                println!("{}", serde_json::to_string(item)?);
            }
        }
        OutputFormat::Text => {
            let prefix = if report.dry_run { "[dry-run] " } else { "" };
            println!(
                "{prefix}Move [{}] -> [{}] ({:.2}s): folders={} actionable={} ({}) moved={} ({}) skipped_unbacked={} skipped_pinned={} conflicts={} errors={}",
                report.from_storage_id,
                report.to_storage_id,
                report.elapsed_ms as f64 / 1000.0,
                report.selected_folders.len(),
                report.actionable_files,
                human_bytes(report.actionable_bytes),
                report.moved,
                human_bytes(report.moved_bytes),
                report.skipped_unbacked,
                report.skipped_pinned,
                report.conflicts,
                report.errors
            );
            for f in &report.selected_folders {
                println!(
                    "  * folder {:<28} {:>6} files {:>10}",
                    f.folder,
                    f.files,
                    human_bytes(f.bytes)
                );
            }
            if report.skipped_unbacked > 0 {
                println!(
                    "  (note: {} unbacked file(s) protected; run `wingpv backup` first or pass `--allow-unbacked`)",
                    report.skipped_unbacked
                );
            }
            if report.skipped_pinned > 0 {
                println!(
                    "  (note: {} hot-pinned file(s) protected; pass `--include-pinned` to override)",
                    report.skipped_pinned
                );
            }
        }
    }
    Ok(())
}

struct IngestOpts<'a> {
    source: &'a Path,
    dst_storage_id: &'a str,
    date_layout_raw: &'a str,
    subdir: Option<&'a str>,
    preserve_camera_dir: bool,
    include_sidecars: bool,
    workers_override: Option<usize>,
    dry_run: bool,
    quiet: bool,
    emit_output: bool,
}

#[derive(Debug, Clone, Serialize)]
struct IngestItemResult {
    src_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    dst_rel_path: Option<String>,
    byte_size: u64,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct IngestReport {
    dry_run: bool,
    source: String,
    dst_storage_id: String,
    discovered: u64,
    copied: u64,
    would_copy: u64,
    skipped_in_catalog: u64,
    skipped_identical: u64,
    conflicts: u64,
    errors: u64,
    bytes_copied: u64,
    raw_jpeg_merged: u64,
    sidecars_linked: u64,
    elapsed_ms: u128,
    items: Vec<IngestItemResult>,
}

fn cmd_ingest(
    config_path: &Path,
    opts: IngestOpts<'_>,
    format: OutputFormat,
) -> Result<IngestReport> {
    let started = Instant::now();
    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;

    let layout = IngestDateLayout::parse(opts.date_layout_raw)
        .map_err(|msg| anyhow::anyhow!(msg))?;
    let subdir_clean = match opts.subdir {
        Some(raw) => {
            let s = sanitize_subdir_suffix(raw).map_err(|msg| anyhow::anyhow!(msg))?;
            if s.is_empty() { None } else { Some(s) }
        }
        None => None,
    };

    if !opts.source.is_dir() {
        anyhow::bail!("import source directory does not exist: {}", opts.source.display());
    }

    let Some(dst_storage) = cfg.storages.iter().find(|s| s.id == opts.dst_storage_id) else {
        anyhow::bail!(
            "destination storage '{}' is not configured in {}",
            opts.dst_storage_id,
            config_path.display()
        );
    };

    // Fail Closed: never ingest into read_only, backup tier, or external backup storages.
    if !dst_storage.allows_mutation() || dst_storage.tier == StorageTier::Backup {
        anyhow::bail!(
            "refusing to import into storage '{}' (tier={}, access_mode={}, backup_mode={}): destination must be a writable non-backup storage",
            dst_storage.id,
            dst_storage.tier,
            dst_storage.access_mode,
            dst_storage.backup_mode
        );
    }
    if !dst_storage.root.is_dir() {
        anyhow::bail!(
            "destination storage '{}' root is offline/inaccessible: {}",
            dst_storage.id,
            dst_storage.root.display()
        );
    }

    let mut db = if opts.dry_run {
        if !cfg.general.db_path.exists() {
            anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
        }
        Database::open_read_only(&cfg.general.db_path)?
    } else {
        let db = Database::open(&cfg.general.db_path)?;
        db.upsert_host(&cfg.host.id, &cfg.host.name, current_host_os())?;
        db
    };

    // Enforce volume_id identity on destination storage if configured/recorded
    let expected_vid = dst_storage
        .volume_id
        .clone()
        .or_else(|| db.get_storage_volume_id(&dst_storage.id).ok().flatten());
    match verify_volume_identity(&dst_storage.root, expected_vid.as_deref()) {
        VolumeCheck::Matched(_) | VolumeCheck::Unconstrained { .. } => {}
        VolumeCheck::MissingMarker { expected } => {
            anyhow::bail!(
                "destination storage '{}' is missing .wing-volume-id marker (expected '{}'); refusing import (Fail Closed)",
                dst_storage.id,
                expected
            );
        }
        VolumeCheck::Mismatch { expected, found } => {
            anyhow::bail!(
                "destination storage '{}' has wrong volume mounted (expected '{}', found '{}'); refusing import (Fail Closed)",
                dst_storage.id,
                expected,
                found
            );
        }
    }

    // Ensure destination storage row exists in DB before inserting journal entries (FK constraint)
    if !opts.dry_run {
        db.upsert_storage(dst_storage, &cfg.host.id, StorageStatus::Online)?;
    }

    // Build read-only ephemeral walker config (NEVER registered in `storages` table!)
    let card_walker_cfg = StorageConfig {
        id: "__ephemeral_ingest_card__".to_string(),
        root: opts.source.to_path_buf(),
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
        exclude_paths: Vec::new(),
    };
    let allowed_exts = cfg.normalized_extensions();
    let discovery = discover_storage_files(&card_walker_cfg, &allowed_exts, false);
    let card_files: Vec<DiscoveredFile> = discovery
        .files
        .into_iter()
        .filter(|f| opts.include_sidecars || !is_sidecar_extension(&f.ext))
        .collect();

    let total = card_files.len() as u64;
    let pb = if opts.quiet || total == 0 {
        ProgressBar::hidden()
    } else {
        let p = ProgressBar::with_draw_target(Some(total), ProgressDrawTarget::stderr());
        p.set_style(
            ProgressStyle::with_template(
                "[{elapsed_precise}] import {pos}/{len} ({percent}%) {msg} ETA {eta}",
            )
            .unwrap_or_else(|_| ProgressStyle::default_bar()),
        );
        p
    };

    let meta_session = MetadataSession::new(cfg.exif.clone());
    let op_group_id = format!("ingest-{}", chrono::Utc::now().timestamp_millis());
    let mut report = IngestReport {
        dry_run: opts.dry_run,
        source: opts.source.to_string_lossy().into_owned(),
        dst_storage_id: dst_storage.id.clone(),
        discovered: total,
        copied: 0,
        would_copy: 0,
        skipped_in_catalog: 0,
        skipped_identical: 0,
        conflicts: 0,
        errors: discovery.errors.len() as u64,
        bytes_copied: 0,
        raw_jpeg_merged: 0,
        sidecars_linked: 0,
        elapsed_ms: 0,
        items: Vec::new(),
    };

    let mut seen_hashes_this_run: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    let mut seen_partials_this_run: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    let mut planned_dsts: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    let mut db_sizes = db.load_present_content_sizes()?;

    // Pre-count file sizes on the card so we only read partial/full hashes when a size
    // collision exists either in the DB (`idx_contents_size`) or within the card itself.
    let mut card_size_counts: std::collections::HashMap<u64, usize> =
        std::collections::HashMap::with_capacity(card_files.len());
    for f in &card_files {
        *card_size_counts.entry(f.byte_size).or_insert(0) += 1;
    }

    let source_root_name = opts.source.file_name().and_then(|s| s.to_str());
    let batch_size = cfg.performance.db_batch_size.clamp(1, 256);
    if let Some(0) = opts.workers_override {
        anyhow::bail!("--workers must be >= 1");
    }
    let workers = opts
        .workers_override
        .map(|n| n.clamp(1, 64))
        .unwrap_or_else(|| cfg.performance.workers_for_storage(dst_storage));
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()
        .context("failed to build ingest worker pool")?;

    let scan_run_id = if !opts.dry_run {
        Some(db.start_scan_run(&dst_storage.id, "ingest")?)
    } else {
        None
    };
    let mut added_total = 0u64;
    let mut updated_total = 0u64;

    let bytes_copied_atomic = AtomicU64::new(0);
    let copied_count_atomic = AtomicU64::new(0);
    let skipped_count_atomic = AtomicU64::new(0);

    let update_pb_msg = || {
        let elapsed_s = started.elapsed().as_secs_f64().max(0.001);
        let bytes = bytes_copied_atomic.load(Ordering::Relaxed);
        let mb_per_s = (bytes as f64 / 1_000_000.0) / elapsed_s;
        pb.set_message(format!(
            "copied={} skipped={} ({}, {:.1} MB/s)",
            copied_count_atomic.load(Ordering::Relaxed),
            skipped_count_atomic.load(Ordering::Relaxed),
            human_bytes(bytes),
            mb_per_s,
        ));
    };

    struct PreScanItem {
        file: DiscoveredFile,
        is_sidecar: bool,
        db_size_hit: bool,
        card_size_hit: bool,
        partial_hash: Option<Result<String, String>>,
        meta: Option<wing_photovault_core::model::ExtractedMetadata>,
    }

    struct CopyJob {
        file: DiscoveredFile,
        src_str: String,
        is_sidecar: bool,
        dst_rel_path: String,
        dst_abs: PathBuf,
        pre_hash: Option<wing_photovault_core::hashing::FileHashResult>,
        pre_partial_hash: Option<String>,
        meta: Option<wing_photovault_core::model::ExtractedMetadata>,
    }

    struct CopyJobDone {
        job: CopyJob,
        copy_res: VerifiedCopyResult,
        final_partial_hash: Option<String>,
    }

    let mut remaining = card_files.into_iter();
    loop {
        let chunk: Vec<DiscoveredFile> = remaining.by_ref().take(batch_size).collect();
        if chunk.is_empty() {
            break;
        }

        // Stage 1 (parallel): compute 128 KiB partial hash only for size-collision candidates,
        // and extract lightweight EXIF headers for destination date-folder layout.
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
                        meta_session.extract(&f.abs_path, &f.ext)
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
        struct Stage2Candidate {
            item: PreScanItem,
            src_str: String,
            pre_partial_hash: Option<String>,
            need_full_pre_hash: bool,
        }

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
                        item.card_size_hit && !seen_partials_this_run.insert(ph.clone());
                    pre_partial_hash = Some(ph.clone());
                    (db_partial_hit || card_partial_hit, None)
                }
                Some(Err(err)) => (false, Some(err.clone())),
                None => (false, None),
            };

            if opts.dry_run {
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

            let need_full_pre_hash = !opts.dry_run && (partial_hit || partial_err.is_some());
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
        let hashed_candidates: Vec<(
            Stage2Candidate,
            Option<Result<wing_photovault_core::hashing::FileHashResult, String>>,
        )> = if any_full_hash_needed {
            pool.install(|| {
                candidates
                    .into_par_iter()
                    .map(|cand| {
                        let hash_res = if cand.need_full_pre_hash {
                            Some(
                                hash_file(
                                    &cand.item.file.abs_path,
                                    cfg.hash.algorithm,
                                    cfg.hash.partial_hash_enabled,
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
                    if already_in_db || !seen_hashes_this_run.insert(h.hash_hex.clone()) {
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
            let camera_subdir = if opts.preserve_camera_dir {
                extract_camera_subdir(&f.rel_path, source_root_name)
            } else {
                None
            };
            let dst_rel_path = build_ingest_rel_path_with_camera_dir(
                layout,
                captured_at,
                f.mtime_ns,
                subdir_clean.as_deref(),
                camera_subdir.as_deref(),
                &f.file_name,
            );
            let dst_abs = match safe_join_rel_path(&dst_storage.root, &dst_rel_path, false) {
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

            if !planned_dsts.insert(dst_abs.clone()) {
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
        update_pb_msg();

        // Stage 3 (parallel): 1-pass streaming copy + flush + post-write hash verify
        // across `workers` threads so CFexpress reads overlap with NVMe flush & verification.
        let done_jobs: Vec<CopyJobDone> = pool.install(|| {
            copy_jobs
                .into_par_iter()
                .map(|job| {
                    let copy_res = verified_copy_file(
                        &job.file.abs_path,
                        &job.dst_abs,
                        cfg.hash.algorithm,
                        job.pre_hash.as_ref().map(|h| h.hash_hex.as_str()),
                        opts.dry_run,
                    );
                    let final_partial_hash = if copy_res.status == CopyStatus::Copied {
                        match job
                            .pre_hash
                            .as_ref()
                            .and_then(|h| h.partial_hash.clone())
                            .or_else(|| job.pre_partial_hash.clone())
                        {
                            Some(ph) => Some(ph),
                            None if cfg.hash.partial_hash_enabled => {
                                partial_hash_file(&job.dst_abs).ok()
                            }
                            None => None,
                        }
                    } else {
                        None
                    };

                    match copy_res.status {
                        CopyStatus::Copied => {
                            copied_count_atomic.fetch_add(1, Ordering::Relaxed);
                            bytes_copied_atomic.fetch_add(copy_res.byte_size, Ordering::Relaxed);
                        }
                        CopyStatus::WouldCopy => {
                            copied_count_atomic.fetch_add(1, Ordering::Relaxed);
                        }
                        CopyStatus::SkippedIdentical => {
                            skipped_count_atomic.fetch_add(1, Ordering::Relaxed);
                        }
                        _ => {}
                    }
                    pb.inc(1);
                    update_pb_msg();

                    CopyJobDone {
                        job,
                        copy_res,
                        final_partial_hash,
                    }
                })
                .collect()
        });

        // Stage 4 (main thread): single batched commit for operation_journal + files/assets/contents
        let mut journal_entries: Vec<JournalEntryInput> = Vec::with_capacity(done_jobs.len());
        let mut batch_inputs: Vec<UpsertFileInput> = Vec::with_capacity(done_jobs.len());

        for done in done_jobs {
            let job = done.job;
            let copy_res = done.copy_res;
            let f = job.file;

            match copy_res.status {
                CopyStatus::WouldCopy => {
                    report.would_copy += 1;
                    report.items.push(IngestItemResult {
                        src_path: job.src_str,
                        dst_rel_path: Some(job.dst_rel_path),
                        byte_size: copy_res.byte_size,
                        status: "would_copy".into(),
                        detail: None,
                    });
                }
                CopyStatus::Copied => {
                    let final_hash_hex = match job
                        .pre_hash
                        .as_ref()
                        .map(|h| h.hash_hex.clone())
                        .or(copy_res.hash_hex)
                    {
                        Some(h) => h,
                        None => {
                            anyhow::bail!(
                                "internal invariant violation: verified_copy_file returned Copied without hash for {}",
                                job.dst_abs.display()
                            );
                        }
                    };
                    seen_hashes_this_run.insert(final_hash_hex.clone());
                    db_sizes.insert(f.byte_size);
                    report.copied += 1;
                    report.bytes_copied += copy_res.byte_size;

                    journal_entries.push(JournalEntryInput {
                        op_group_id: op_group_id.clone(),
                        op_type: "ingest".to_string(),
                        state: "committed".to_string(),
                        host_id: Some(cfg.host.id.clone()),
                        asset_id: None,
                        file_id: None,
                        src_storage_id: None,
                        src_rel_path: Some(job.src_str.clone()),
                        dst_storage_id: Some(dst_storage.id.clone()),
                        dst_rel_path: Some(job.dst_rel_path.clone()),
                        expected_algo: Some(cfg.hash.algorithm.as_str().to_string()),
                        expected_hash: Some(final_hash_hex.clone()),
                        actual_hash: Some(final_hash_hex.clone()),
                        byte_size: Some(f.byte_size as i64),
                        error_message: None,
                    });

                    let file_role = if job.is_sidecar {
                        FileRole::Sidecar
                    } else {
                        dst_storage.tier.default_file_role()
                    };
                    batch_inputs.push(UpsertFileInput {
                        storage_id: dst_storage.id.clone(),
                        rel_path: job.dst_rel_path.clone(),
                        file_name: f.file_name,
                        file_stem: f.file_stem,
                        ext: f.ext,
                        byte_size: f.byte_size,
                        mtime_ns: f.mtime_ns,
                        ctime_ns: f.ctime_ns,
                        media_kind: f.media_kind,
                        format: f.format,
                        role: file_role,
                        hash_algo: cfg.hash.algorithm,
                        hash_hex: final_hash_hex,
                        partial_hash: done.final_partial_hash,
                        metadata: job.meta,
                    });
                    report.items.push(IngestItemResult {
                        src_path: job.src_str,
                        dst_rel_path: Some(job.dst_rel_path),
                        byte_size: copy_res.byte_size,
                        status: "copied".into(),
                        detail: None,
                    });
                }
                CopyStatus::SkippedIdentical => {
                    let identical_hash = job
                        .pre_hash
                        .as_ref()
                        .map(|h| h.hash_hex.clone())
                        .or(copy_res.hash_hex);
                    report.skipped_identical += 1;
                    if !opts.dry_run {
                        journal_entries.push(JournalEntryInput {
                            op_group_id: op_group_id.clone(),
                            op_type: "ingest".to_string(),
                            state: "committed".to_string(),
                            host_id: Some(cfg.host.id.clone()),
                            asset_id: None,
                            file_id: None,
                            src_storage_id: None,
                            src_rel_path: Some(job.src_str.clone()),
                            dst_storage_id: Some(dst_storage.id.clone()),
                            dst_rel_path: Some(job.dst_rel_path.clone()),
                            expected_algo: Some(cfg.hash.algorithm.as_str().to_string()),
                            expected_hash: identical_hash.clone(),
                            actual_hash: identical_hash,
                            byte_size: Some(f.byte_size as i64),
                            error_message: None,
                        });
                    }
                    report.items.push(IngestItemResult {
                        src_path: job.src_str,
                        dst_rel_path: Some(job.dst_rel_path),
                        byte_size: copy_res.byte_size,
                        status: "skipped_identical".into(),
                        detail: copy_res.detail,
                    });
                }
                CopyStatus::ConflictDifferentContent => {
                    report.conflicts += 1;
                    if !opts.dry_run {
                        journal_entries.push(JournalEntryInput {
                            op_group_id: op_group_id.clone(),
                            op_type: "ingest".to_string(),
                            state: "failed".to_string(),
                            host_id: Some(cfg.host.id.clone()),
                            asset_id: None,
                            file_id: None,
                            src_storage_id: None,
                            src_rel_path: Some(job.src_str.clone()),
                            dst_storage_id: Some(dst_storage.id.clone()),
                            dst_rel_path: Some(job.dst_rel_path.clone()),
                            expected_algo: Some(cfg.hash.algorithm.as_str().to_string()),
                            expected_hash: job.pre_hash.as_ref().map(|h| h.hash_hex.clone()),
                            actual_hash: None,
                            byte_size: Some(f.byte_size as i64),
                            error_message: copy_res.detail.clone(),
                        });
                    }
                    report.items.push(IngestItemResult {
                        src_path: job.src_str,
                        dst_rel_path: Some(job.dst_rel_path),
                        byte_size: copy_res.byte_size,
                        status: "conflict".into(),
                        detail: copy_res.detail,
                    });
                }
                CopyStatus::MissingSource | CopyStatus::Failed => {
                    report.errors += 1;
                    if !opts.dry_run {
                        journal_entries.push(JournalEntryInput {
                            op_group_id: op_group_id.clone(),
                            op_type: "ingest".to_string(),
                            state: "failed".to_string(),
                            host_id: Some(cfg.host.id.clone()),
                            asset_id: None,
                            file_id: None,
                            src_storage_id: None,
                            src_rel_path: Some(job.src_str.clone()),
                            dst_storage_id: Some(dst_storage.id.clone()),
                            dst_rel_path: Some(job.dst_rel_path.clone()),
                            expected_algo: Some(cfg.hash.algorithm.as_str().to_string()),
                            expected_hash: job.pre_hash.as_ref().map(|h| h.hash_hex.clone()),
                            actual_hash: None,
                            byte_size: Some(f.byte_size as i64),
                            error_message: copy_res.detail.clone(),
                        });
                    }
                    report.items.push(IngestItemResult {
                        src_path: job.src_str,
                        dst_rel_path: Some(job.dst_rel_path),
                        byte_size: copy_res.byte_size,
                        status: "error".into(),
                        detail: copy_res.detail,
                    });
                }
            }
        }

        if !opts.dry_run {
            db.insert_journal_entries_batch(&journal_entries)?;
            if let Some(sid) = scan_run_id {
                if !batch_inputs.is_empty() {
                    let (a, u) = db.upsert_scanned_batch(&batch_inputs, sid)?;
                    added_total += a;
                    updated_total += u;
                }
            }
        }
    }
    pb.finish_and_clear();

    // All batches were flushed per chunk; run final RAW+JPEG & sidecar pairing sweeps.
    let mut ingested_inputs: Vec<UpsertFileInput> = Vec::new();

    // Flush any remaining ingested files into DB, pair RAW+JPEG, and close scan_run
    if let Some(sid) = scan_run_id {
        if !ingested_inputs.is_empty() {
            let (a, u) = db.upsert_scanned_batch(&ingested_inputs, sid)?;
            added_total += a;
            updated_total += u;
            ingested_inputs.clear();
        }
        if added_total + updated_total > 0 {
            let pr = db.pair_raw_jpeg_assets(&dst_storage.id)?;
            let sr = db.link_sidecar_files(&dst_storage.id)?;
            report.raw_jpeg_merged = pr.pairs_merged;
            report.sidecars_linked = sr.linked;
        }
        db.finish_scan_run(
            &ScanRunSummary {
                scan_run_id: sid,
                storage_id: dst_storage.id.clone(),
                mode: "ingest".to_string(),
                status: "completed".to_string(),
                files_scanned: report.discovered,
                files_added: added_total,
                files_updated: updated_total,
                files_skipped: report.skipped_in_catalog + report.skipped_identical,
                files_missing: 0,
                bytes_hashed: report.bytes_copied,
                error_count: report.errors + report.conflicts,
                raw_jpeg_merged: report.raw_jpeg_merged,
            },
            None,
        )?;
        if added_total + updated_total > 0 {
            refresh_summaries_with_spinner(&db, opts.quiet);
        }
    }

    report.elapsed_ms = started.elapsed().as_millis();

    if opts.emit_output {
        match format {
            OutputFormat::Json => {
                println!("{}", serde_json::to_string_pretty(&report)?);
            }
            OutputFormat::Jsonl => {
                for item in &report.items {
                    println!("{}", serde_json::to_string(item)?);
                }
            }
            OutputFormat::Text => {
                let prefix = if report.dry_run { "[dry-run] " } else { "" };
                println!(
                    "{prefix}Import {} -> [{}] ({:.2}s): discovered={} copied={} would_copy={} skipped_in_catalog={} skipped_identical={} conflicts={} errors={} bytes={} paired={}",
                    report.source,
                    report.dst_storage_id,
                    report.elapsed_ms as f64 / 1000.0,
                    report.discovered,
                    report.copied,
                    report.would_copy,
                    report.skipped_in_catalog,
                    report.skipped_identical,
                    report.conflicts,
                    report.errors,
                    human_bytes(report.bytes_copied),
                    report.raw_jpeg_merged
                );
                for item in report.items.iter().take(30) {
                    let dst = item.dst_rel_path.as_deref().unwrap_or("-");
                    let detail = item
                        .detail
                        .as_deref()
                        .map(|d| format!(" ({d})"))
                        .unwrap_or_default();
                    println!("  - [{:<18}] {} -> {}{}", item.status, item.src_path, dst, detail);
                }
                if report.items.len() > 30 {
                    println!("  ... and {} more item(s)", report.items.len() - 30);
                }
            }
        }
    }

    Ok(report)
}

struct QuarantineOpts<'a> {
    list_only: bool,
    duplicates: bool,
    to_dir: Option<&'a Path>,
    storage_id: Option<String>,
    path_prefix: Option<String>,
    path_contains: Option<String>,
    min_bytes: u64,
    limit: Option<usize>,
    dry_run: bool,
}

#[derive(Debug, Clone, Serialize)]
struct QuarantineItemResult {
    file_id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    quarantine_record_id: Option<i64>,
    storage_id: String,
    rel_path: String,
    quarantine_path: String,
    byte_size: u64,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct QuarantineReport {
    dry_run: bool,
    quarantine_root: String,
    quarantined: u64,
    would_quarantine: u64,
    skipped_unsafe: u64,
    errors: u64,
    bytes_reclaimed: u64,
    items: Vec<QuarantineItemResult>,
}

pub(crate) fn parse_hash_algo_str(raw: &str) -> HashAlgorithm {
    match raw.to_ascii_lowercase().as_str() {
        "sha256" => HashAlgorithm::Sha256,
        _ => HashAlgorithm::Blake3,
    }
}

fn cmd_quarantine(
    config_path: &Path,
    opts: QuarantineOpts<'_>,
    format: OutputFormat,
) -> Result<()> {
    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }

    if opts.list_only {
        let db = Database::open_read_only(&cfg.general.db_path)?;
        let rows = db.list_quarantine_records(true, opts.limit)?;
        match format {
            OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&rows)?),
            OutputFormat::Jsonl => {
                for r in &rows {
                    println!("{}", serde_json::to_string(r)?);
                }
            }
            OutputFormat::Text => {
                if rows.is_empty() {
                    println!("No active quarantined files.");
                } else {
                    println!("Active Quarantined Files ({}):", rows.len());
                    for r in &rows {
                        println!(
                            "  - #{} [{}] {} ({}, asset={:?}) -> {}",
                            r.id,
                            r.reason,
                            fmt_vault_path(&r.orig_storage_id, &r.orig_rel_path),
                            human_bytes(r.byte_size.max(0) as u64),
                            r.asset_id,
                            r.quarantine_path
                        );
                    }
                }
            }
        }
        return Ok(());
    }

    if !opts.duplicates {
        anyhow::bail!("specify either `--duplicates` to quarantine redundant duplicates or `--list` to inspect quarantined files");
    }

    // Resolve quarantine destination root: explicit `--to`, configured `tier = "quarantine"` storage,
    // or `None` to fall back to per-storage hidden `<storage_root>/.wing-photovault-quarantine/` (O(1) rename).
    let explicit_q_root: Option<PathBuf> = if let Some(dir) = opts.to_dir {
        Some(dir.to_path_buf())
    } else {
        cfg.storages
            .iter()
            .find(|s| s.tier == StorageTier::Quarantine && s.allows_mutation())
            .map(|qs| qs.root.clone())
    };
    let report_q_root = explicit_q_root
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| format!("<storage_root>/{QUARANTINE_DIR_NAME}"));

    let mut db = if opts.dry_run {
        Database::open_read_only(&cfg.general.db_path)?
    } else {
        let db = Database::open(&cfg.general.db_path)?;
        db.upsert_host(&cfg.host.id, &cfg.host.name, current_host_os())?;
        db
    };

    let storage_map: std::collections::HashMap<&str, &StorageConfig> = cfg
        .storages
        .iter()
        .map(|s| (s.id.as_str(), s))
        .collect();

    let dup_report = db.find_duplicates(&DuplicateFilter {
        storage_id: opts.storage_id,
        path_prefix: opts.path_prefix.clone(),
        path_contains: opts.path_contains.clone(),
        include_backups: false,
        include_sidecars: false,
        min_bytes: opts.min_bytes,
        limit: opts.limit,
    })?;

    let op_group_id = format!("quarantine-{}", chrono::Utc::now().timestamp_millis());
    let mut report = QuarantineReport {
        dry_run: opts.dry_run,
        quarantine_root: report_q_root,
        quarantined: 0,
        would_quarantine: 0,
        skipped_unsafe: 0,
        errors: 0,
        bytes_reclaimed: 0,
        items: Vec::new(),
    };

    for group in &dup_report.groups {
        if group.actionable_copies < 2 {
            continue;
        }
        let algo = parse_hash_algo_str(&group.hash_algo);

        // Fail Closed: verify that the designated "keep" copy is physically present and matches hash!
        let Some(keep_row) = group.files.iter().find(|f| f.recommendation == "keep") else {
            report.skipped_unsafe += 1;
            continue;
        };
        let keep_verified = storage_map
            .get(keep_row.storage_id.as_str())
            .and_then(|st| {
                if !st.root.is_dir() {
                    return None;
                }
                let expected_vid = st
                    .volume_id
                    .clone()
                    .or_else(|| db.get_storage_volume_id(&st.id).ok().flatten());
                if !verify_volume_identity(&st.root, expected_vid.as_deref()).is_ok() {
                    return None;
                }
                let abs = safe_join_rel_path(&st.root, &keep_row.rel_path, false).ok()?;
                let h = hash_file(&abs, algo, false).ok()?;
                Some(h.hash_hex.eq_ignore_ascii_case(&group.hash_hex))
            })
            .unwrap_or(false);

        if !keep_verified {
            report.skipped_unsafe += group
                .files
                .iter()
                .filter(|f| f.recommendation == "duplicate")
                .count() as u64;
            for f in group.files.iter().filter(|f| f.recommendation == "duplicate") {
                report.items.push(QuarantineItemResult {
                    file_id: f.file_id,
                    quarantine_record_id: None,
                    storage_id: f.storage_id.clone(),
                    rel_path: f.rel_path.clone(),
                    quarantine_path: String::new(),
                    byte_size: group.byte_size.max(0) as u64,
                    status: "skipped_unsafe".into(),
                    detail: Some(format!(
                        "keep copy '{}:{}' could not be verified on disk (Fail Closed)",
                        keep_row.storage_id, keep_row.rel_path
                    )),
                });
            }
            continue;
        }

        for dup in group.files.iter().filter(|f| f.recommendation == "duplicate") {
            if !matches_rel_path_filter(
                &dup.rel_path,
                opts.path_prefix.as_deref(),
                opts.path_contains.as_deref(),
            ) {
                continue;
            }
            let Some(st) = storage_map.get(dup.storage_id.as_str()) else {
                report.skipped_unsafe += 1;
                continue;
            };
            // Double-check core invariant: NEVER quarantine read_only, backup, or external storages
            if !st.allows_duplicate_quarantine() || !st.root.is_dir() {
                report.skipped_unsafe += 1;
                continue;
            }
            let expected_vid = st
                .volume_id
                .clone()
                .or_else(|| db.get_storage_volume_id(&st.id).ok().flatten());
            if !verify_volume_identity(&st.root, expected_vid.as_deref()).is_ok() {
                report.skipped_unsafe += 1;
                continue;
            }

            let src_abs = match safe_join_rel_path(&st.root, &dup.rel_path, false) {
                Ok(p) => p,
                Err(err) => {
                    report.errors += 1;
                    report.items.push(QuarantineItemResult {
                        file_id: dup.file_id,
                        quarantine_record_id: None,
                        storage_id: dup.storage_id.clone(),
                        rel_path: dup.rel_path.clone(),
                        quarantine_path: String::new(),
                        byte_size: group.byte_size.max(0) as u64,
                        status: "error".into(),
                        detail: Some(err),
                    });
                    continue;
                }
            };
            let (item_q_root, q_rel, use_same_volume_rename) = match explicit_q_root.as_ref() {
                Some(qr) => (qr.clone(), format!("{}/{}", dup.storage_id, dup.rel_path), false),
                None => (
                    st.root.join(QUARANTINE_DIR_NAME),
                    dup.rel_path.clone(),
                    true,
                ),
            };
            let q_abs = match safe_join_rel_path(&item_q_root, &q_rel, false) {
                Ok(p) => p,
                Err(err) => {
                    report.errors += 1;
                    report.items.push(QuarantineItemResult {
                        file_id: dup.file_id,
                        quarantine_record_id: None,
                        storage_id: dup.storage_id.clone(),
                        rel_path: dup.rel_path.clone(),
                        quarantine_path: String::new(),
                        byte_size: group.byte_size.max(0) as u64,
                        status: "error".into(),
                        detail: Some(err),
                    });
                    continue;
                }
            };
            let q_abs_str = q_abs.to_string_lossy().into_owned();

            // TOCTOU guard: re-hash source on disk before touching anything
            match hash_file(&src_abs, algo, false) {
                Ok(h) if h.hash_hex.eq_ignore_ascii_case(&group.hash_hex) => {}
                Ok(_) => {
                    report.skipped_unsafe += 1;
                    report.items.push(QuarantineItemResult {
                        file_id: dup.file_id,
                        quarantine_record_id: None,
                        storage_id: dup.storage_id.clone(),
                        rel_path: dup.rel_path.clone(),
                        quarantine_path: q_abs_str,
                        byte_size: group.byte_size.max(0) as u64,
                        status: "skipped_unsafe".into(),
                        detail: Some("source hash changed on disk since last scan (Fail Closed)".into()),
                    });
                    continue;
                }
                Err(err) => {
                    report.errors += 1;
                    report.items.push(QuarantineItemResult {
                        file_id: dup.file_id,
                        quarantine_record_id: None,
                        storage_id: dup.storage_id.clone(),
                        rel_path: dup.rel_path.clone(),
                        quarantine_path: q_abs_str,
                        byte_size: group.byte_size.max(0) as u64,
                        status: "error".into(),
                        detail: Some(err.to_string()),
                    });
                    continue;
                }
            }

            let journal_id = if !opts.dry_run {
                Some(db.insert_journal_entry(&JournalEntryInput {
                    op_group_id: op_group_id.clone(),
                    op_type: "quarantine".to_string(),
                    state: "planned".to_string(),
                    host_id: Some(cfg.host.id.clone()),
                    asset_id: dup.asset_id,
                    file_id: Some(dup.file_id),
                    src_storage_id: Some(dup.storage_id.clone()),
                    src_rel_path: Some(dup.rel_path.clone()),
                    dst_storage_id: None,
                    dst_rel_path: Some(q_abs_str.clone()),
                    expected_algo: Some(group.hash_algo.clone()),
                    expected_hash: Some(group.hash_hex.clone()),
                    actual_hash: None,
                    byte_size: Some(group.byte_size),
                    error_message: None,
                })?)
            } else {
                None
            };

            let move_status = if use_same_volume_rename {
                if opts.dry_run {
                    Ok(CopyStatus::WouldCopy)
                } else {
                    match move_file_to_hidden_box(
                        &src_abs,
                        &q_abs,
                        algo,
                        &group.hash_hex,
                        false,
                    ) {
                        Ok(()) => Ok(CopyStatus::Copied),
                        Err(err) => Err(err.to_string()),
                    }
                }
            } else {
                let copy_res = verified_copy_file(
                    &src_abs,
                    &q_abs,
                    algo,
                    Some(&group.hash_hex),
                    opts.dry_run,
                );
                match copy_res.status {
                    CopyStatus::WouldCopy => Ok(CopyStatus::WouldCopy),
                    CopyStatus::Copied | CopyStatus::SkippedIdentical => Ok(copy_res.status),
                    CopyStatus::ConflictDifferentContent
                    | CopyStatus::MissingSource
                    | CopyStatus::Failed => Err(copy_res
                        .detail
                        .unwrap_or_else(|| "quarantine copy failed".to_string())),
                }
            };

            match move_status {
                Ok(CopyStatus::WouldCopy) => {
                    report.would_quarantine += 1;
                    report.bytes_reclaimed += group.byte_size.max(0) as u64;
                    report.items.push(QuarantineItemResult {
                        file_id: dup.file_id,
                        quarantine_record_id: None,
                        storage_id: dup.storage_id.clone(),
                        rel_path: dup.rel_path.clone(),
                        quarantine_path: q_abs_str,
                        byte_size: group.byte_size.max(0) as u64,
                        status: "would_quarantine".into(),
                        detail: None,
                    });
                }
                Ok(CopyStatus::Copied | CopyStatus::SkippedIdentical) => {
                    if let Some(jid) = journal_id {
                        db.update_journal_state(jid, "verified", Some(&group.hash_hex), None)?;
                    }
                    let qrec_id = db.commit_quarantine_record(&QuarantineRecordInput {
                        file_id: dup.file_id,
                        asset_id: dup.asset_id,
                        content_id: group.content_id,
                        orig_storage_id: dup.storage_id.clone(),
                        orig_rel_path: dup.rel_path.clone(),
                        orig_role: dup.role.clone(),
                        quarantine_path: q_abs_str.clone(),
                        hash_algo: group.hash_algo.clone(),
                        hash_hex: group.hash_hex.clone(),
                        byte_size: group.byte_size,
                        reason: "duplicate".to_string(),
                    })?;
                    // When we copied across volumes, remove source ONLY AFTER destination is written, flushed, verified, and DB-recorded.
                    if !use_same_volume_rename {
                        if let Err(err) = std::fs::remove_file(&src_abs) {
                            if let Some(jid) = journal_id {
                                db.update_journal_state(
                                    jid,
                                    "failed",
                                    Some(&group.hash_hex),
                                    Some(&format!("quarantine copy succeeded but remove_file failed: {err}")),
                                )?;
                            }
                            report.errors += 1;
                            report.items.push(QuarantineItemResult {
                                file_id: dup.file_id,
                                quarantine_record_id: Some(qrec_id),
                                storage_id: dup.storage_id.clone(),
                                rel_path: dup.rel_path.clone(),
                                quarantine_path: q_abs_str,
                                byte_size: group.byte_size.max(0) as u64,
                                status: "error".into(),
                                detail: Some(format!("remove_file failed: {err}")),
                            });
                            continue;
                        }
                    }
                    if let Some(jid) = journal_id {
                        db.update_journal_state(jid, "committed", Some(&group.hash_hex), None)?;
                    }
                    report.quarantined += 1;
                    report.bytes_reclaimed += group.byte_size.max(0) as u64;
                    report.items.push(QuarantineItemResult {
                        file_id: dup.file_id,
                        quarantine_record_id: Some(qrec_id),
                        storage_id: dup.storage_id.clone(),
                        rel_path: dup.rel_path.clone(),
                        quarantine_path: q_abs_str,
                        byte_size: group.byte_size.max(0) as u64,
                        status: "quarantined".into(),
                        detail: None,
                    });
                }
                Ok(_) | Err(_) => {
                    let detail = move_status.err();
                    if let Some(jid) = journal_id {
                        db.update_journal_state(jid, "failed", None, detail.as_deref())?;
                    }
                    report.errors += 1;
                    report.items.push(QuarantineItemResult {
                        file_id: dup.file_id,
                        quarantine_record_id: None,
                        storage_id: dup.storage_id.clone(),
                        rel_path: dup.rel_path.clone(),
                        quarantine_path: q_abs_str,
                        byte_size: group.byte_size.max(0) as u64,
                        status: "error".into(),
                        detail,
                    });
                }
            }
        }
    }

    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&report)?),
        OutputFormat::Jsonl => {
            for item in &report.items {
                println!("{}", serde_json::to_string(item)?);
            }
        }
        OutputFormat::Text => {
            let prefix = if report.dry_run { "[dry-run] " } else { "" };
            println!(
                "{prefix}Quarantine -> {}: quarantined={} would_quarantine={} skipped_unsafe={} errors={} reclaimable={}",
                report.quarantine_root,
                report.quarantined,
                report.would_quarantine,
                report.skipped_unsafe,
                report.errors,
                human_bytes(report.bytes_reclaimed)
            );
            for item in &report.items {
                let qid = item
                    .quarantine_record_id
                    .map(|i| format!(" (q#{i})"))
                    .unwrap_or_default();
                let detail = item
                    .detail
                    .as_deref()
                    .map(|d| format!(" — {d}"))
                    .unwrap_or_default();
                println!(
                    "  - [{:<16}] {} -> {}{}{}",
                    item.status,
                    fmt_vault_path(&item.storage_id, &item.rel_path),
                    item.quarantine_path,
                    qid,
                    detail
                );
            }
        }
    }

    Ok(())
}

#[derive(Debug, Clone, Serialize)]
struct RestoreItemResult {
    quarantine_record_id: i64,
    file_id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    asset_id: Option<i64>,
    orig_storage_id: String,
    orig_rel_path: String,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct RestoreReport {
    dry_run: bool,
    restored: u64,
    would_restore: u64,
    errors: u64,
    items: Vec<RestoreItemResult>,
}

fn cmd_restore(
    config_path: &Path,
    spec: Option<&str>,
    all: bool,
    dry_run: bool,
    yes: bool,
    format: OutputFormat,
) -> Result<()> {
    if spec.is_none() && !all {
        anyhow::bail!("specify quarantine record ID(s) (`--restore <SPEC>`, e.g. `12` or `1-5,10`) or `--restore-all`");
    }
    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }

    let mut db = if dry_run {
        Database::open_read_only(&cfg.general.db_path)?
    } else {
        let db = Database::open(&cfg.general.db_path)?;
        db.upsert_host(&cfg.host.id, &cfg.host.name, current_host_os())?;
        db
    };

    let targets = if all {
        db.list_quarantine_records(true, None)?
    } else {
        let ids = parse_id_spec(spec.unwrap())?;
        let mut selected = Vec::with_capacity(ids.len());
        for rid in ids {
            match db.get_quarantine_record(rid)? {
                Some(r) if r.status == "quarantined" => selected.push(r),
                Some(r) => anyhow::bail!("quarantine record #{rid} is already '{}'", r.status),
                None => anyhow::bail!("quarantine record #{rid} not found"),
            }
        }
        selected
    };

    if !dry_run && !yes && !targets.is_empty() && matches!(format, OutputFormat::Text) {
        let total_bytes: u64 = targets.iter().map(|r| r.byte_size.max(0) as u64).sum();
        if !ux::confirm_yes_no(&format!(
            "隔離中のファイル {} 件（{}）を元の場所へ復元しますか？",
            targets.len(),
            human_bytes(total_bytes)
        ))? {
            println!("復元をキャンセルしました。");
            return Ok(());
        }
    }

    let storage_map: std::collections::HashMap<&str, &StorageConfig> = cfg
        .storages
        .iter()
        .map(|s| (s.id.as_str(), s))
        .collect();
    let op_group_id = format!("restore-{}", chrono::Utc::now().timestamp_millis());
    let mut report = RestoreReport {
        dry_run,
        restored: 0,
        would_restore: 0,
        errors: 0,
        items: Vec::new(),
    };

    for rec in targets {
        let Some(st) = storage_map.get(rec.orig_storage_id.as_str()) else {
            report.errors += 1;
            report.items.push(RestoreItemResult {
                quarantine_record_id: rec.id,
                file_id: rec.file_id,
                asset_id: rec.asset_id,
                orig_storage_id: rec.orig_storage_id,
                orig_rel_path: rec.orig_rel_path,
                status: "error".into(),
                detail: Some("original storage not configured".into()),
            });
            continue;
        };
        if !st.allows_mutation() || !st.root.is_dir() {
            report.errors += 1;
            report.items.push(RestoreItemResult {
                quarantine_record_id: rec.id,
                file_id: rec.file_id,
                asset_id: rec.asset_id,
                orig_storage_id: rec.orig_storage_id,
                orig_rel_path: rec.orig_rel_path,
                status: "error".into(),
                detail: Some("original storage is offline or read-only (Fail Closed)".into()),
            });
            continue;
        }
        let expected_vid = st
            .volume_id
            .clone()
            .or_else(|| db.get_storage_volume_id(&st.id).ok().flatten());
        if !verify_volume_identity(&st.root, expected_vid.as_deref()).is_ok() {
            report.errors += 1;
            report.items.push(RestoreItemResult {
                quarantine_record_id: rec.id,
                file_id: rec.file_id,
                asset_id: rec.asset_id,
                orig_storage_id: rec.orig_storage_id,
                orig_rel_path: rec.orig_rel_path,
                status: "error".into(),
                detail: Some("original storage volume_id check failed (Fail Closed)".into()),
            });
            continue;
        }

        let dst_abs = match safe_join_rel_path(&st.root, &rec.orig_rel_path, false) {
            Ok(p) => p,
            Err(err) => {
                report.errors += 1;
                report.items.push(RestoreItemResult {
                    quarantine_record_id: rec.id,
                    file_id: rec.file_id,
                    asset_id: rec.asset_id,
                    orig_storage_id: rec.orig_storage_id,
                    orig_rel_path: rec.orig_rel_path,
                    status: "error".into(),
                    detail: Some(err),
                });
                continue;
            }
        };
        let q_path = PathBuf::from(&rec.quarantine_path);
        let algo = parse_hash_algo_str(&rec.hash_algo);

        let journal_id = if !dry_run {
            Some(db.insert_journal_entry(&JournalEntryInput {
                op_group_id: op_group_id.clone(),
                op_type: "restore".to_string(),
                state: "planned".to_string(),
                host_id: Some(cfg.host.id.clone()),
                asset_id: rec.asset_id,
                file_id: Some(rec.file_id),
                src_storage_id: None,
                src_rel_path: Some(rec.quarantine_path.clone()),
                dst_storage_id: Some(rec.orig_storage_id.clone()),
                dst_rel_path: Some(rec.orig_rel_path.clone()),
                expected_algo: Some(rec.hash_algo.clone()),
                expected_hash: Some(rec.hash_hex.clone()),
                actual_hash: None,
                byte_size: Some(rec.byte_size),
                error_message: None,
            })?)
        } else {
            None
        };

        let copy_res = verified_copy_file(&q_path, &dst_abs, algo, Some(&rec.hash_hex), dry_run);
        match copy_res.status {
            CopyStatus::WouldCopy => {
                report.would_restore += 1;
                report.items.push(RestoreItemResult {
                    quarantine_record_id: rec.id,
                    file_id: rec.file_id,
                    asset_id: rec.asset_id,
                    orig_storage_id: rec.orig_storage_id,
                    orig_rel_path: rec.orig_rel_path,
                    status: "would_restore".into(),
                    detail: None,
                });
            }
            CopyStatus::Copied | CopyStatus::SkippedIdentical => {
                if let Some(jid) = journal_id {
                    db.update_journal_state(jid, "verified", Some(&rec.hash_hex), None)?;
                }
                db.commit_quarantine_restore(rec.id)?;
                let _ = std::fs::remove_file(&q_path);
                if let Some(jid) = journal_id {
                    db.update_journal_state(jid, "committed", Some(&rec.hash_hex), None)?;
                }
                report.restored += 1;
                report.items.push(RestoreItemResult {
                    quarantine_record_id: rec.id,
                    file_id: rec.file_id,
                    asset_id: rec.asset_id,
                    orig_storage_id: rec.orig_storage_id,
                    orig_rel_path: rec.orig_rel_path,
                    status: "restored".into(),
                    detail: None,
                });
            }
            CopyStatus::ConflictDifferentContent | CopyStatus::MissingSource | CopyStatus::Failed => {
                if let Some(jid) = journal_id {
                    db.update_journal_state(jid, "failed", None, copy_res.detail.as_deref())?;
                }
                report.errors += 1;
                report.items.push(RestoreItemResult {
                    quarantine_record_id: rec.id,
                    file_id: rec.file_id,
                    asset_id: rec.asset_id,
                    orig_storage_id: rec.orig_storage_id,
                    orig_rel_path: rec.orig_rel_path,
                    status: "error".into(),
                    detail: copy_res.detail,
                });
            }
        }
    }

    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&report)?),
        OutputFormat::Jsonl => {
            for item in &report.items {
                println!("{}", serde_json::to_string(item)?);
            }
        }
        OutputFormat::Text => {
            let prefix = if report.dry_run { "[dry-run] " } else { "" };
            println!(
                "{prefix}Restore: restored={} would_restore={} errors={}",
                report.restored, report.would_restore, report.errors
            );
            for item in &report.items {
                let detail = item
                    .detail
                    .as_deref()
                    .map(|d| format!(" — {d}"))
                    .unwrap_or_default();
                println!(
                    "  - [{:<13}] q#{} -> {} (asset={:?}){}",
                    item.status,
                    item.quarantine_record_id,
                    fmt_vault_path(&item.orig_storage_id, &item.orig_rel_path),
                    item.asset_id,
                    detail
                );
            }
        }
    }

    Ok(())
}

struct SyncBackupOpts<'a> {
    dst_storage_id: &'a str,
    from_storage_id: Option<&'a str>,
    from_path_prefix: Option<&'a str>,
    include_sidecars: bool,
    skip_exported: bool,
    limit: Option<usize>,
    cooldown_every: usize,
    cooldown_secs: u64,
    dry_run: bool,
    quiet: bool,
    emit_output: bool,
}

#[derive(Debug, Clone, Serialize)]
struct SyncBackupItemResult {
    src_storage_id: String,
    rel_path: String,
    byte_size: u64,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct SyncBackupReport {
    dry_run: bool,
    dst_storage_id: String,
    dst_failure_domain: String,
    candidates: u64,
    copied: u64,
    would_copy: u64,
    skipped_identical: u64,
    skipped_source_offline: u64,
    conflicts: u64,
    errors: u64,
    bytes_copied: u64,
    #[serde(default)]
    stopped_min_free_gb: bool,
    #[serde(default)]
    skipped_min_free_gb: u64,
    elapsed_ms: u128,
    items: Vec<SyncBackupItemResult>,
}

fn cmd_sync_backup(
    config_path: &Path,
    opts: SyncBackupOpts<'_>,
    format: OutputFormat,
) -> Result<SyncBackupReport> {
    let started = Instant::now();
    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }

    let Some(dst_storage) = cfg.storages.iter().find(|s| s.id == opts.dst_storage_id) else {
        anyhow::bail!(
            "destination storage '{}' is not configured in {}",
            opts.dst_storage_id,
            config_path.display()
        );
    };

    // Core Safety Invariant (Fail Closed):
    // Only allow `backup` into a writable, non-sealed Managed Backup storage (NEVER external/read_only/sealed!).
    if dst_storage.tier != StorageTier::Backup
        || dst_storage.backup_mode != BackupMode::Managed
        || !dst_storage.allows_backup_write()
    {
        if dst_storage.sealed {
            anyhow::bail!(
                "refusing to backup into sealed storage '{}': `sealed = true` freezes new writes (keep for coverage & `--restore`)",
                dst_storage.id
            );
        }
        anyhow::bail!(
            "refusing to backup into '{}' (tier={}, backup_mode={}, access_mode={}): destination must be a Managed Backup (tier='backup', backup_mode='managed', access_mode='managed')",
            dst_storage.id,
            dst_storage.tier,
            dst_storage.backup_mode,
            dst_storage.access_mode
        );
    }
    if !dst_storage.root.is_dir() {
        anyhow::bail!(
            "destination backup storage '{}' root is offline/inaccessible: {}",
            dst_storage.id,
            dst_storage.root.display()
        );
    }

    let mut db = if opts.dry_run {
        Database::open_read_only(&cfg.general.db_path)?
    } else {
        let db = Database::open(&cfg.general.db_path)?;
        db.upsert_host(&cfg.host.id, &cfg.host.name, current_host_os())?;
        db
    };

    let expected_vid = dst_storage
        .volume_id
        .clone()
        .or_else(|| db.get_storage_volume_id(&dst_storage.id).ok().flatten());
    if !verify_volume_identity(&dst_storage.root, expected_vid.as_deref()).is_ok() {
        anyhow::bail!(
            "destination backup storage '{}' failed .wing-volume-id check (Fail Closed)",
            dst_storage.id
        );
    }

    if !opts.dry_run {
        db.upsert_storage(dst_storage, &cfg.host.id, StorageStatus::Online)?;
    }

    let dst_domain = dst_storage.effective_backup_domain().to_string();

    let candidates = db.select_sync_backup_candidates(
        &dst_storage.id,
        &dst_domain,
        opts.from_storage_id,
        opts.from_path_prefix,
        opts.include_sidecars,
        opts.skip_exported,
        opts.limit,
    )?;

    // Enforce `min_free_gb` guard (Fail Closed if free space cannot be queried when configured).
    let free_budget_bytes: Option<u64> = if let Some(min_gb) = dst_storage.min_free_gb {
        let min_bytes = min_gb.saturating_mul(1024 * 1024 * 1024);
        let avail = available_disk_bytes(&dst_storage.root).ok_or_else(|| {
            anyhow::anyhow!(
                "unable to determine available free space on '{}' ({}) to enforce min_free_gb={} GB (Fail Closed)",
                dst_storage.id,
                dst_storage.root.display(),
                min_gb
            )
        })?;
        Some(avail.saturating_sub(min_bytes))
    } else {
        None
    };

    let storage_map: std::collections::HashMap<&str, &StorageConfig> = cfg
        .storages
        .iter()
        .map(|s| (s.id.as_str(), s))
        .collect();

    let total = candidates.len() as u64;
    let pb = if opts.quiet || total == 0 {
        ProgressBar::hidden()
    } else {
        let p = ProgressBar::with_draw_target(Some(total), ProgressDrawTarget::stderr());
        p.set_style(
            ProgressStyle::with_template(
                "[{elapsed_precise}] backup {pos}/{len} ({percent}%) {msg} ETA {eta}",
            )
            .unwrap_or_else(|_| ProgressStyle::default_bar()),
        );
        p
    };

    let op_group_id = format!("backup-{}", chrono::Utc::now().timestamp_millis());
    let mut report = SyncBackupReport {
        dry_run: opts.dry_run,
        dst_storage_id: dst_storage.id.clone(),
        dst_failure_domain: dst_domain,
        candidates: total,
        copied: 0,
        would_copy: 0,
        skipped_identical: 0,
        skipped_source_offline: 0,
        conflicts: 0,
        errors: 0,
        bytes_copied: 0,
        stopped_min_free_gb: false,
        skipped_min_free_gb: 0,
        elapsed_ms: 0,
        items: Vec::new(),
    };

    struct SyncTask {
        cand: wing_photovault_db::SyncBackupCandidateRow,
        src_abs: PathBuf,
        dst_abs: PathBuf,
    }

    let mut tasks: Vec<SyncTask> = Vec::with_capacity(candidates.len());
    let mut planned_new_bytes: u64 = 0;
    for cand in candidates {
        let Some(src_st) = storage_map.get(cand.src_storage_id.as_str()) else {
            report.skipped_source_offline += 1;
            pb.inc(1);
            continue;
        };
        if !src_st.root.is_dir() {
            report.skipped_source_offline += 1;
            pb.inc(1);
            continue;
        }
        let src_abs = match safe_join_rel_path(&src_st.root, &cand.rel_path, false) {
            Ok(p) => p,
            Err(err) => {
                report.errors += 1;
                report.items.push(SyncBackupItemResult {
                    src_storage_id: cand.src_storage_id,
                    rel_path: cand.rel_path,
                    byte_size: cand.byte_size,
                    status: "error".into(),
                    detail: Some(err),
                });
                pb.inc(1);
                continue;
            }
        };
        let dst_abs = match safe_join_rel_path(&dst_storage.root, &cand.rel_path, false) {
            Ok(p) => p,
            Err(err) => {
                report.errors += 1;
                report.items.push(SyncBackupItemResult {
                    src_storage_id: cand.src_storage_id,
                    rel_path: cand.rel_path,
                    byte_size: cand.byte_size,
                    status: "error".into(),
                    detail: Some(err),
                });
                pb.inc(1);
                continue;
            }
        };
        if let Some(budget) = free_budget_bytes {
            if !dst_abs.exists() && planned_new_bytes.saturating_add(cand.byte_size) > budget {
                report.stopped_min_free_gb = true;
                report.skipped_min_free_gb += 1;
                pb.inc(1);
                continue;
            }
            if !dst_abs.exists() {
                planned_new_bytes = planned_new_bytes.saturating_add(cand.byte_size);
            }
        }
        tasks.push(SyncTask {
            cand,
            src_abs,
            dst_abs,
        });
    }

    let workers = if opts.dry_run || (opts.cooldown_every > 0 && opts.cooldown_secs > 0) {
        1
    } else {
        cfg.performance.workers_for_storage(dst_storage).max(1)
    };
    let flush_batch_size = cfg.performance.db_batch_size.clamp(1, 100);
    let scan_run_id = if !opts.dry_run && !tasks.is_empty() {
        Some(db.start_scan_run(&dst_storage.id, "sync-backup")?)
    } else {
        None
    };

    let mut pending_db_inputs: Vec<UpsertFileInput> = Vec::with_capacity(flush_batch_size);
    let mut pending_journals: Vec<JournalEntryInput> = Vec::with_capacity(flush_batch_size);
    let mut total_db_added: u64 = 0;
    let mut total_db_updated: u64 = 0;
    let mut since_cooldown = 0usize;
    let copy_started = Instant::now();

    let flush_batches = |db: &mut Database,
                         scan_run_id: Option<i64>,
                         pending_journals: &mut Vec<JournalEntryInput>,
                         pending_db_inputs: &mut Vec<UpsertFileInput>,
                         total_db_added: &mut u64,
                         total_db_updated: &mut u64|
     -> Result<()> {
        if !pending_journals.is_empty() {
            db.insert_journal_entries_batch(pending_journals)?;
            pending_journals.clear();
        }
        if let Some(rid) = scan_run_id {
            if !pending_db_inputs.is_empty() {
                let (a, u) = db.upsert_scanned_batch(pending_db_inputs, rid)?;
                *total_db_added += a;
                *total_db_updated += u;
                pending_db_inputs.clear();
            }
        }
        Ok(())
    };

    let (tx, rx) = mpsc::sync_channel::<(SyncTask, VerifiedCopyResult)>(workers * 4);
    let task_queue = Mutex::new(std::collections::VecDeque::from(tasks));
    let dry_run_flag = opts.dry_run;

    let scope_res: Result<()> = thread::scope(|s| {
        for _ in 0..workers {
            let tx_w = tx.clone();
            let q_ref = &task_queue;
            s.spawn(move || loop {
                let next_task = {
                    let mut guard = q_ref.lock().unwrap();
                    guard.pop_front()
                };
                let Some(task) = next_task else {
                    break;
                };
                let copy_res = verified_copy_file(
                    &task.src_abs,
                    &task.dst_abs,
                    task.cand.hash_algo,
                    Some(&task.cand.hash_hex),
                    dry_run_flag,
                );
                if tx_w.send((task, copy_res)).is_err() {
                    break;
                }
            });
        }
        drop(tx);

        for (task, copy_res) in rx {
            let cand = task.cand;
            pb.inc(1);
            match copy_res.status {
                CopyStatus::WouldCopy => {
                    report.would_copy += 1;
                    report.items.push(SyncBackupItemResult {
                        src_storage_id: cand.src_storage_id,
                        rel_path: cand.rel_path,
                        byte_size: cand.byte_size,
                        status: "would_copy".into(),
                        detail: None,
                    });
                }
                CopyStatus::Copied | CopyStatus::SkippedIdentical => {
                    let is_copied = copy_res.status == CopyStatus::Copied;
                    if is_copied {
                        report.copied += 1;
                        report.bytes_copied += copy_res.byte_size;
                    } else {
                        report.skipped_identical += 1;
                    }
                    if !opts.dry_run {
                        pending_journals.push(JournalEntryInput {
                            op_group_id: op_group_id.clone(),
                            op_type: "backup".to_string(),
                            state: "committed".to_string(),
                            host_id: Some(cfg.host.id.clone()),
                            asset_id: cand.asset_id,
                            file_id: Some(cand.file_id),
                            src_storage_id: Some(cand.src_storage_id.clone()),
                            src_rel_path: Some(cand.rel_path.clone()),
                            dst_storage_id: Some(dst_storage.id.clone()),
                            dst_rel_path: Some(cand.rel_path.clone()),
                            expected_algo: Some(cand.hash_algo.as_str().to_string()),
                            expected_hash: Some(cand.hash_hex.clone()),
                            actual_hash: Some(cand.hash_hex.clone()),
                            byte_size: Some(cand.byte_size as i64),
                            error_message: None,
                        });
                        let dst_role = if cand.role == "sidecar" {
                            FileRole::Sidecar
                        } else {
                            FileRole::Backup
                        };
                        pending_db_inputs.push(UpsertFileInput {
                            storage_id: dst_storage.id.clone(),
                            rel_path: cand.rel_path.clone(),
                            file_name: cand.file_name,
                            file_stem: cand.file_stem,
                            ext: cand.ext,
                            byte_size: cand.byte_size,
                            mtime_ns: cand.mtime_ns,
                            ctime_ns: cand.ctime_ns,
                            media_kind: cand.media_kind,
                            format: cand.format,
                            role: dst_role,
                            hash_algo: cand.hash_algo,
                            hash_hex: cand.hash_hex,
                            partial_hash: cand.partial_hash,
                            metadata: None,
                        });
                    }
                    report.items.push(SyncBackupItemResult {
                        src_storage_id: cand.src_storage_id,
                        rel_path: cand.rel_path,
                        byte_size: cand.byte_size,
                        status: if is_copied {
                            "copied".into()
                        } else {
                            "skipped_identical".into()
                        },
                        detail: copy_res.detail,
                    });
                }
                CopyStatus::ConflictDifferentContent => {
                    report.conflicts += 1;
                    if !opts.dry_run {
                        pending_journals.push(JournalEntryInput {
                            op_group_id: op_group_id.clone(),
                            op_type: "backup".to_string(),
                            state: "failed".to_string(),
                            host_id: Some(cfg.host.id.clone()),
                            asset_id: cand.asset_id,
                            file_id: Some(cand.file_id),
                            src_storage_id: Some(cand.src_storage_id.clone()),
                            src_rel_path: Some(cand.rel_path.clone()),
                            dst_storage_id: Some(dst_storage.id.clone()),
                            dst_rel_path: Some(cand.rel_path.clone()),
                            expected_algo: Some(cand.hash_algo.as_str().to_string()),
                            expected_hash: Some(cand.hash_hex.clone()),
                            actual_hash: None,
                            byte_size: Some(cand.byte_size as i64),
                            error_message: copy_res.detail.clone(),
                        });
                    }
                    report.items.push(SyncBackupItemResult {
                        src_storage_id: cand.src_storage_id,
                        rel_path: cand.rel_path,
                        byte_size: cand.byte_size,
                        status: "conflict".into(),
                        detail: copy_res.detail,
                    });
                }
                CopyStatus::MissingSource | CopyStatus::Failed => {
                    report.errors += 1;
                    if !opts.dry_run {
                        pending_journals.push(JournalEntryInput {
                            op_group_id: op_group_id.clone(),
                            op_type: "backup".to_string(),
                            state: "failed".to_string(),
                            host_id: Some(cfg.host.id.clone()),
                            asset_id: cand.asset_id,
                            file_id: Some(cand.file_id),
                            src_storage_id: Some(cand.src_storage_id.clone()),
                            src_rel_path: Some(cand.rel_path.clone()),
                            dst_storage_id: Some(dst_storage.id.clone()),
                            dst_rel_path: Some(cand.rel_path.clone()),
                            expected_algo: Some(cand.hash_algo.as_str().to_string()),
                            expected_hash: Some(cand.hash_hex.clone()),
                            actual_hash: None,
                            byte_size: Some(cand.byte_size as i64),
                            error_message: copy_res.detail.clone(),
                        });
                    }
                    report.items.push(SyncBackupItemResult {
                        src_storage_id: cand.src_storage_id,
                        rel_path: cand.rel_path,
                        byte_size: cand.byte_size,
                        status: "error".into(),
                        detail: copy_res.detail,
                    });
                }
            }

            if pending_db_inputs.len() >= flush_batch_size
                || pending_journals.len() >= flush_batch_size
            {
                flush_batches(
                    &mut db,
                    scan_run_id,
                    &mut pending_journals,
                    &mut pending_db_inputs,
                    &mut total_db_added,
                    &mut total_db_updated,
                )?;
            }

            let elapsed_s = copy_started.elapsed().as_secs_f64();
            let mbps = if elapsed_s > 0.05 && report.bytes_copied > 0 {
                (report.bytes_copied as f64 / (1024.0 * 1024.0)) / elapsed_s
            } else {
                0.0
            };
            pb.set_message(format!(
                "copied={} ({}, {:.1} MB/s)",
                report.copied + report.would_copy,
                human_bytes(report.bytes_copied),
                mbps
            ));

            since_cooldown += 1;
            if opts.cooldown_every > 0
                && opts.cooldown_secs > 0
                && since_cooldown >= opts.cooldown_every
            {
                thread::sleep(Duration::from_secs(opts.cooldown_secs));
                since_cooldown = 0;
            }
        }
        Ok(())
    });
    pb.finish_and_clear();
    scope_res?;

    if !opts.dry_run {
        flush_batches(
            &mut db,
            scan_run_id,
            &mut pending_journals,
            &mut pending_db_inputs,
            &mut total_db_added,
            &mut total_db_updated,
        )?;
        if let Some(rid) = scan_run_id {
            let _ = db.link_sidecar_files(&dst_storage.id)?;
            db.finish_scan_run(
                &ScanRunSummary {
                    scan_run_id: rid,
                    storage_id: dst_storage.id.clone(),
                    mode: "sync-backup".to_string(),
                    status: "completed".to_string(),
                    files_scanned: report.candidates,
                    files_added: total_db_added,
                    files_updated: total_db_updated,
                    files_skipped: report.skipped_identical + report.skipped_source_offline,
                    files_missing: 0,
                    bytes_hashed: report.bytes_copied,
                    error_count: report.errors + report.conflicts,
                    raw_jpeg_merged: 0,
                },
                None,
            )?;
            if total_db_added + total_db_updated > 0 {
                refresh_summaries_with_spinner(&db, opts.quiet);
            }
        }
    }

    report.elapsed_ms = started.elapsed().as_millis();

    if opts.emit_output {
        match format {
            OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&report)?),
            OutputFormat::Jsonl => {
                for item in &report.items {
                    println!("{}", serde_json::to_string(item)?);
                }
            }
            OutputFormat::Text => {
                let prefix = if report.dry_run { "[dry-run] " } else { "" };
                let secs = (report.elapsed_ms as f64 / 1000.0).max(0.001);
                let avg_mbps = (report.bytes_copied as f64 / (1024.0 * 1024.0)) / secs;
                println!(
                    "{prefix}Backup -> [{}] (domain={}, {:.2}s, {:.1} MB/s): candidates={} copied={} would_copy={} skipped_identical={} src_offline={} conflicts={} errors={} bytes={}",
                    report.dst_storage_id,
                    report.dst_failure_domain,
                    report.elapsed_ms as f64 / 1000.0,
                    avg_mbps,
                    report.candidates,
                    report.copied,
                    report.would_copy,
                    report.skipped_identical,
                    report.skipped_source_offline,
                    report.conflicts,
                    report.errors,
                    human_bytes(report.bytes_copied)
                );
                let issues: Vec<&SyncBackupItemResult> = report
                    .items
                    .iter()
                    .filter(|i| i.status == "conflict" || i.status == "error")
                    .collect();
                if !issues.is_empty() {
                    println!("Conflicts / Errors ({}):", issues.len());
                    for item in &issues {
                        println!(
                            "  - [{}] {} -> {}",
                            item.status,
                            fmt_vault_path(&item.src_storage_id, &item.rel_path),
                            report.dst_storage_id
                        );
                        if let Some(d) = item.detail.as_deref() {
                            if let Some((reason, diff)) = d.split_once(" | ") {
                                println!("      reason: {reason}");
                                if let Some((src_info, dst_info)) = diff.split_once(" vs ") {
                                    println!("      src   : {}", src_info.trim_start_matches("src="));
                                    println!("      dst   : {}", dst_info.trim_start_matches("dst="));
                                } else {
                                    println!("      detail: {diff}");
                                }
                            } else {
                                println!("      detail: {d}");
                            }
                        }
                    }
                }
                let others: Vec<&SyncBackupItemResult> = report
                    .items
                    .iter()
                    .filter(|i| i.status != "conflict" && i.status != "error")
                    .collect();
                for item in others.iter().take(30) {
                    let detail = item
                        .detail
                        .as_deref()
                        .map(|d| format!(" ({d})"))
                        .unwrap_or_default();
                    println!(
                        "  - [{:<17}] {} -> {}{}",
                        item.status,
                        fmt_vault_path(&item.src_storage_id, &item.rel_path),
                        report.dst_storage_id,
                        detail
                    );
                }
                if others.len() > 30 {
                    println!("  ... and {} more item(s)", others.len() - 30);
                }
            }
        }
    }
    Ok(report)
}

#[derive(Debug, Serialize)]
struct BackupCommandReport {
    dry_run: bool,
    targets: Vec<SyncBackupReport>,
}

fn cmd_backup(
    config_path: &Path,
    args: &BackupArgs,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    if let Some(restore_spec) = args.restore.as_deref() {
        return cmd_backup_restore(config_path, restore_spec, args, quiet, format);
    }

    let (resolved_from, resolved_prefix) = resolve_storage_and_path_target(
        config_path,
        args.target.as_deref(),
        None,
        None,
    )?;
    let to_filter = args.to.as_deref();
    let from_filter = resolved_from.as_deref();
    let from_path_prefix = resolved_prefix.as_deref();
    let include_sidecars = !args.no_sidecars;
    let limit = (args.limit > 0).then_some(args.limit);

    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;

    if let Some(t) = to_filter {
        if let Some(st) = cfg.storages.iter().find(|s| s.id == t) {
            if st.sealed {
                anyhow::bail!(
                    "指定されたバックアップ先 '{}' は `sealed = true` で新規書き込み凍結中です（既存データ参照や `--restore` 元としてのみ有効）",
                    st.id
                );
            }
        }
    }

    let managed_backups: Vec<&StorageConfig> = cfg
        .storages
        .iter()
        .filter(|s| {
            s.tier == StorageTier::Backup
                && s.backup_mode == BackupMode::Managed
                && s.allows_backup_write()
                && to_filter.map(|t| s.id == t).unwrap_or(true)
        })
        .collect();

    if managed_backups.is_empty() {
        if let Some(t) = to_filter {
            anyhow::bail!(
                "指定されたバックアップ先 '{}' は書き込み可能な Managed Backup として設定されていません（wingpv setup で確認してください）",
                t
            );
        }
        anyhow::bail!(
            "書き込み可能な（非 sealed）Managed Backup ストレージが設定されていません（wingpv setup でバックアップ先を登録してください）"
        );
    }

    let mut online_targets: Vec<&StorageConfig> = Vec::new();
    for st in managed_backups {
        if st.root.is_dir() {
            online_targets.push(st);
        } else {
            eprintln!(
                "スキップ: バックアップ先 '{}' はオフラインのためスキップします ({})",
                st.id,
                st.root.display()
            );
        }
    }
    if online_targets.is_empty() {
        anyhow::bail!("オンラインの Managed Backup ストレージが見つかりません。NAS や外付け HDD の接続を確認してください。");
    }

    // Group online writable Managed Backups by `backup_domain` (ordered by priority DESC within each domain)
    // so sharded multi-NAS backup lines write to one active shard at a time and automatically spill over
    // to the next shard in the same `backup_domain` when `min_free_gb` is reached.
    let mut domain_order: Vec<String> = Vec::new();
    let mut by_domain: std::collections::HashMap<String, Vec<&StorageConfig>> =
        std::collections::HashMap::new();
    for st in online_targets {
        let dom = st.effective_backup_domain().to_string();
        if !by_domain.contains_key(&dom) {
            domain_order.push(dom.clone());
        }
        by_domain.entry(dom).or_default().push(st);
    }
    for list in by_domain.values_mut() {
        list.sort_by_key(|a| std::cmp::Reverse(a.effective_priority()));
    }

    // Non-destructive append-only backup: run directly (preview only when `-n/--dry-run` is specified)
    let _ = args.yes;
    let emit_per_target = !matches!(format, OutputFormat::Json);
    let mut reports: Vec<SyncBackupReport> = Vec::new();
    for dom in &domain_order {
        let shards = &by_domain[dom];
        for (idx, st) in shards.iter().enumerate() {
            if matches!(format, OutputFormat::Text) {
                if args.dry_run {
                    println!("=== バックアップ予定プレビュー -> [{}] (domain={}) ===", st.id, dom);
                } else {
                    println!("=== バックアップ実行 -> [{}] (domain={}) ===", st.id, dom);
                }
            }
            let rep = cmd_sync_backup(
                config_path,
                SyncBackupOpts {
                    dst_storage_id: &st.id,
                    from_storage_id: from_filter,
                    from_path_prefix,
                    include_sidecars,
                    skip_exported: args.skip_exported,
                    limit,
                    cooldown_every: args.cooldown_every,
                    cooldown_secs: args.cooldown_secs,
                    dry_run: args.dry_run,
                    quiet,
                    emit_output: emit_per_target,
                },
                format,
            )?;
            let hit_min_free = rep.stopped_min_free_gb;
            let remaining_skipped = rep.skipped_min_free_gb;
            reports.push(rep);
            if !hit_min_free {
                break;
            }
            if idx + 1 < shards.len() {
                eprintln!(
                    "通知: '{}' が min_free_gb 下限に到達したため、同一 backup_domain '{}' 内の次ストレージ '{}' へ自動切替します（残り {} 件）",
                    st.id,
                    dom,
                    shards[idx + 1].id,
                    remaining_skipped
                );
            } else {
                eprintln!(
                    "警告: backup_domain '{}' 内の全ストレージが min_free_gb 下限に到達したため安全停止しました（未同期 {} 件）。新しい NAS を追加するか設定を確認してください。",
                    dom,
                    remaining_skipped
                );
            }
        }
    }

    if matches!(format, OutputFormat::Json) {
        let out = BackupCommandReport {
            dry_run: args.dry_run,
            targets: reports,
        };
        println!("{}", serde_json::to_string_pretty(&out)?);
    }

    Ok(())
}

#[derive(Debug, Clone, Serialize)]
struct BackupRestoreItemResult {
    rel_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    asset_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    restored_file_id: Option<i64>,
    byte_size: u64,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct BackupRestoreReport {
    dry_run: bool,
    backup_storage_id: String,
    dst_storage_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    path_prefix: Option<String>,
    candidates: usize,
    restored: usize,
    would_restore: usize,
    skipped_identical: usize,
    conflicts: usize,
    errors: usize,
    bytes_restored: u64,
    items: Vec<BackupRestoreItemResult>,
}

fn cmd_backup_restore(
    config_path: &Path,
    restore_spec: &str,
    args: &BackupArgs,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }

    let from_date = args
        .since
        .as_deref()
        .or(args.date.as_deref())
        .map(normalize_cli_date_from);
    let to_date = args
        .until
        .as_deref()
        .or(args.date.as_deref())
        .map(normalize_cli_date_to);

    let dst_raw = args.to.as_deref().ok_or_else(|| {
        anyhow::anyhow!(
            "`backup --restore` requires `--to <DST_STORAGE|hot|warm|archive>` to specify the destination storage or tier"
        )
    })?;

    let limit = (args.limit > 0).then_some(args.limit);

    // Resolve backup source: explicit `<BACKUP[:path]>` or `"auto"` (selects highest-priority online backup with matches).
    let (backup_st, path_prefix, candidates) = if restore_spec.eq_ignore_ascii_case("auto") {
        if from_date.is_none() && to_date.is_none() {
            anyhow::bail!(
                "`--restore` without `<BACKUP[:path]>` requires `--date`, `--since`, or `--until` (Fail Closed)"
            );
        }
        let mut online_backups: Vec<&StorageConfig> = cfg
            .storages
            .iter()
            .filter(|s| {
                (s.tier == StorageTier::Backup || s.backup_mode != BackupMode::None)
                    && s.root.is_dir()
            })
            .collect();
        online_backups.sort_by(|a, b| {
            let a_managed = usize::from(a.backup_mode == BackupMode::Managed);
            let b_managed = usize::from(b.backup_mode == BackupMode::Managed);
            b.effective_priority()
                .cmp(&a.effective_priority())
                .then_with(|| b_managed.cmp(&a_managed))
                .then_with(|| a.id.cmp(&b.id))
        });
        if online_backups.is_empty() {
            anyhow::bail!("no online backup storage available for `--restore` (Fail Closed)");
        }
        let db_ro = Database::open_read_only(&cfg.general.db_path)?;
        let mut found: Option<(&StorageConfig, Vec<wing_photovault_db::SyncBackupCandidateRow>)> =
            None;
        for b in online_backups {
            let cands = db_ro.select_backup_restore_candidates_range(
                &b.id,
                None,
                from_date.as_deref(),
                to_date.as_deref(),
                !args.no_sidecars,
                limit,
            )?;
            if !cands.is_empty() {
                found = Some((b, cands));
                break;
            }
        }
        let Some((b, cands)) = found else {
            anyhow::bail!("no matching files found on any online backup storage for the given date filter");
        };
        (b, None, cands)
    } else {
        let (backup_id_opt, path_prefix) =
            resolve_storage_and_path_target(config_path, Some(restore_spec), None, None)?;
        let backup_id = backup_id_opt.ok_or_else(|| {
            anyhow::anyhow!(
                "`--restore` requires `<BACKUP_STORAGE>` or `<BACKUP_STORAGE>:<path>` (got `{restore_spec}`)"
            )
        })?;
        let backup_st = cfg
            .storages
            .iter()
            .find(|s| s.id == backup_id)
            .ok_or_else(|| anyhow::anyhow!("backup storage '{backup_id}' is not configured"))?;
        if !backup_st.root.is_dir() {
            anyhow::bail!(
                "backup storage '{}' is offline/inaccessible: {}",
                backup_st.id,
                backup_st.root.display()
            );
        }
        let db_ro = Database::open_read_only(&cfg.general.db_path)?;
        let cands = db_ro.select_backup_restore_candidates_range(
            &backup_st.id,
            path_prefix.as_deref(),
            from_date.as_deref(),
            to_date.as_deref(),
            !args.no_sidecars,
            limit,
        )?;
        (backup_st, path_prefix, cands)
    };

    // Resolve destination: explicit storage ID or tier (`hot` / `warm` / `archive`).
    let dst_st: &StorageConfig = if let Some(st) = cfg.storages.iter().find(|s| s.id == dst_raw) {
        st
    } else if let Some(dst_tier) = parse_tier_keyword(dst_raw) {
        let dst_cands = select_writable_storages_for_tier(&cfg, dst_tier, Some(&backup_st.id));
        if dst_cands.is_empty() {
            anyhow::bail!(
                "no online, unsealed, writable destination storage available in tier '{}' (Fail Closed)",
                dst_tier
            );
        }
        let needed_bytes: u64 = candidates.iter().map(|c| c.byte_size).sum();
        dst_cands
            .iter()
            .find(|(_, free)| *free >= needed_bytes)
            .or_else(|| dst_cands.iter().max_by_key(|(_, free)| *free))
            .map(|(st, _)| *st)
            .unwrap()
    } else {
        anyhow::bail!(
            "destination '{}' is neither a configured storage ID nor a tier (`hot`, `warm`, `archive`)",
            dst_raw
        );
    };

    if backup_st.id == dst_st.id {
        anyhow::bail!("restore source and destination storage cannot be the same (`{}`)", backup_st.id);
    }
    if !dst_st.allows_mutation() || dst_st.tier == StorageTier::Backup {
        anyhow::bail!(
            "refusing to restore into protected/backup storage '{}' (tier={}, access_mode={}, backup_mode={})",
            dst_st.id,
            dst_st.tier,
            dst_st.access_mode,
            dst_st.backup_mode
        );
    }
    if !dst_st.root.is_dir() {
        anyhow::bail!(
            "destination storage '{}' is offline/inaccessible: {}",
            dst_st.id,
            dst_st.root.display()
        );
    }

    let mut db = if args.dry_run {
        Database::open_read_only(&cfg.general.db_path)?
    } else {
        let db = Database::open(&cfg.general.db_path)?;
        db.upsert_host(&cfg.host.id, &cfg.host.name, current_host_os())?;
        db
    };

    for st in [backup_st, dst_st] {
        let expected_vid = st
            .volume_id
            .clone()
            .or_else(|| db.get_storage_volume_id(&st.id).ok().flatten());
        if !verify_volume_identity(&st.root, expected_vid.as_deref()).is_ok() {
            anyhow::bail!(
                "storage '{}' failed .wing-volume-id check (Fail Closed)",
                st.id
            );
        }
    }

    if !args.dry_run && !args.yes && !candidates.is_empty() && matches!(format, OutputFormat::Text) {
        let total_bytes: u64 = candidates.iter().map(|c| c.byte_size).sum();
        if !ux::confirm_yes_no(&format!(
            "バックアップ [{}] から [{}] へ {} 件（{}）をハッシュ検証コピーで復元しますか？（バックアップ側は非破壊）",
            backup_st.id,
            dst_st.id,
            candidates.len(),
            human_bytes(total_bytes)
        ))? {
            println!("復元をキャンセルしました。");
            return Ok(());
        }
    }

    let op_group_id = format!("backup-restore-{}", chrono::Utc::now().timestamp_millis());
    let mut report = BackupRestoreReport {
        dry_run: args.dry_run,
        backup_storage_id: backup_st.id.clone(),
        dst_storage_id: dst_st.id.clone(),
        path_prefix: path_prefix.clone(),
        candidates: candidates.len(),
        restored: 0,
        would_restore: 0,
        skipped_identical: 0,
        conflicts: 0,
        errors: 0,
        bytes_restored: 0,
        items: Vec::with_capacity(candidates.len()),
    };

    for cand in candidates {
        let src_abs = match safe_join_rel_path(&backup_st.root, &cand.rel_path, false) {
            Ok(p) => p,
            Err(err) => {
                report.errors += 1;
                report.items.push(BackupRestoreItemResult {
                    rel_path: cand.rel_path,
                    asset_id: cand.asset_id,
                    restored_file_id: None,
                    byte_size: cand.byte_size,
                    status: "error".into(),
                    detail: Some(err),
                });
                continue;
            }
        };
        let dst_abs = match safe_join_rel_path(&dst_st.root, &cand.rel_path, false) {
            Ok(p) => p,
            Err(err) => {
                report.errors += 1;
                report.items.push(BackupRestoreItemResult {
                    rel_path: cand.rel_path,
                    asset_id: cand.asset_id,
                    restored_file_id: None,
                    byte_size: cand.byte_size,
                    status: "error".into(),
                    detail: Some(err),
                });
                continue;
            }
        };

        let journal_id = if !args.dry_run {
            Some(db.insert_journal_entry(&JournalEntryInput {
                op_group_id: op_group_id.clone(),
                op_type: "backup_restore".to_string(),
                state: "planned".to_string(),
                host_id: Some(cfg.host.id.clone()),
                asset_id: cand.asset_id,
                file_id: Some(cand.file_id),
                src_storage_id: Some(backup_st.id.clone()),
                src_rel_path: Some(cand.rel_path.clone()),
                dst_storage_id: Some(dst_st.id.clone()),
                dst_rel_path: Some(cand.rel_path.clone()),
                expected_algo: Some(cand.hash_algo.as_str().to_string()),
                expected_hash: Some(cand.hash_hex.clone()),
                actual_hash: None,
                byte_size: Some(cand.byte_size as i64),
                error_message: None,
            })?)
        } else {
            None
        };

        let copy_res = verified_copy_file(
            &src_abs,
            &dst_abs,
            cand.hash_algo,
            Some(&cand.hash_hex),
            args.dry_run,
        );

        match copy_res.status {
            CopyStatus::WouldCopy => {
                report.would_restore += 1;
                report.bytes_restored += cand.byte_size;
                report.items.push(BackupRestoreItemResult {
                    rel_path: cand.rel_path,
                    asset_id: cand.asset_id,
                    restored_file_id: None,
                    byte_size: cand.byte_size,
                    status: "would_restore".into(),
                    detail: None,
                });
            }
            CopyStatus::Copied | CopyStatus::SkippedIdentical => {
                let is_copied = copy_res.status == CopyStatus::Copied;
                let restored_fid = if !args.dry_run {
                    Some(db.register_restored_backup_file(
                        &dst_st.id,
                        &cand,
                        cand.mtime_ns,
                        journal_id,
                    )?)
                } else {
                    None
                };
                if is_copied {
                    report.restored += 1;
                    report.bytes_restored += cand.byte_size;
                } else {
                    report.skipped_identical += 1;
                }
                report.items.push(BackupRestoreItemResult {
                    rel_path: cand.rel_path,
                    asset_id: cand.asset_id,
                    restored_file_id: restored_fid,
                    byte_size: cand.byte_size,
                    status: if is_copied {
                        "restored".into()
                    } else {
                        "skipped_identical".into()
                    },
                    detail: copy_res.detail,
                });
            }
            CopyStatus::ConflictDifferentContent => {
                if let Some(jid) = journal_id {
                    let _ = db.update_journal_state(
                        jid,
                        "failed",
                        copy_res.hash_hex.as_deref(),
                        copy_res.detail.as_deref(),
                    );
                }
                report.conflicts += 1;
                report.items.push(BackupRestoreItemResult {
                    rel_path: cand.rel_path,
                    asset_id: cand.asset_id,
                    restored_file_id: None,
                    byte_size: cand.byte_size,
                    status: "conflict".into(),
                    detail: copy_res.detail,
                });
            }
            CopyStatus::MissingSource | CopyStatus::Failed => {
                if let Some(jid) = journal_id {
                    let _ = db.update_journal_state(
                        jid,
                        "failed",
                        None,
                        copy_res.detail.as_deref(),
                    );
                }
                report.errors += 1;
                report.items.push(BackupRestoreItemResult {
                    rel_path: cand.rel_path,
                    asset_id: cand.asset_id,
                    restored_file_id: None,
                    byte_size: cand.byte_size,
                    status: "error".into(),
                    detail: copy_res.detail,
                });
            }
        }
    }

    if !args.dry_run && (report.restored > 0 || report.skipped_identical > 0) {
        refresh_summaries_with_spinner(&db, quiet);
    }

    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&report)?),
        OutputFormat::Jsonl => {
            for item in &report.items {
                println!("{}", serde_json::to_string(item)?);
            }
        }
        OutputFormat::Text => {
            let prefix = if report.dry_run { "[dry-run] " } else { "" };
            println!(
                "{prefix}Backup Restore [{}] -> [{}]: candidates={} restored={} would_restore={} skipped_identical={} conflicts={} errors={} bytes={}",
                report.backup_storage_id,
                report.dst_storage_id,
                report.candidates,
                report.restored,
                report.would_restore,
                report.skipped_identical,
                report.conflicts,
                report.errors,
                human_bytes(report.bytes_restored)
            );
            for item in report.items.iter().take(50) {
                let detail = item
                    .detail
                    .as_deref()
                    .map(|d| format!(" — {d}"))
                    .unwrap_or_default();
                println!(
                    "  - [{:<17}] {} ({}, asset={:?}){}",
                    item.status,
                    item.rel_path,
                    human_bytes(item.byte_size),
                    item.asset_id,
                    detail
                );
            }
            if report.items.len() > 50 {
                println!("  ... and {} more", report.items.len() - 50);
            }
        }
    }

    Ok(())
}

fn cmd_import(
    config_path: &Path,
    args: &ImportArgs,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let source = &args.source;
    let to_override = args.to.as_deref();
    let subdir = args.event.as_deref();
    let preserve_camera_dir = !args.no_camera_dir;
    let include_sidecars = !args.no_sidecars;
    let _ = args.yes;

    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;

    let dst_id = if let Some(explicit) = to_override {
        explicit.to_string()
    } else {
        let auto = ux::select_default_import_target(&cfg).ok_or_else(|| {
            anyhow::anyhow!(
                "オンラインの書き込み可能ストレージが見つかりません（--to で明示するか `wingpv setup` で登録してください）"
            )
        })?;
        if matches!(format, OutputFormat::Text) {
            println!(
                "取り込み先を自動選択しました: [{}] ({})",
                auto.id,
                auto.root.display()
            );
        }
        auto.id.clone()
    };

    // Non-destructive append-only import: start immediately (preview only when `-n/--dry-run` is specified)
    if matches!(format, OutputFormat::Text) {
        if args.dry_run {
            println!(
                "=== 取り込みプレビュー: {} -> [{}] ===",
                source.display(),
                dst_id
            );
        } else {
            println!(
                "=== 取り込み実行: {} -> [{}] ===",
                source.display(),
                dst_id
            );
        }
    }
    cmd_ingest(
        config_path,
        IngestOpts {
            source,
            dst_storage_id: &dst_id,
            date_layout_raw: &args.layout,
            subdir,
            preserve_camera_dir,
            include_sidecars,
            workers_override: args.workers,
            dry_run: args.dry_run,
            quiet,
            emit_output: true,
        },
        format,
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_verified_copy_to(
    cfg: &Config,
    db: &Database,
    matched_rows: &[wing_photovault_db::FindRow],
    dest_dir: &Path,
    with_companions: bool,
    flat: bool,
    unique_names: bool,
    name_prefix: Option<&str>,
    dry_run: bool,
    format: OutputFormat,
) -> Result<()> {
    let resolved_prefix = if unique_names {
        match name_prefix {
            Some(raw) => wing_photovault_core::copy::sanitize_work_copy_prefix(raw)
                .map_err(|msg| anyhow::anyhow!(msg))?,
            None => "WPV".to_string(),
        }
    } else {
        "WPV".to_string()
    };
    let storage_roots: std::collections::HashMap<&str, &Path> = cfg
        .storages
        .iter()
        .map(|s| (s.id.as_str(), s.root.as_path()))
        .collect();

    let candidates = db.resolve_copy_candidates(matched_rows, with_companions)?;

    // Deduplicate by content_id (preferring an existing local/higher-tier copy over an offline/NAS one).
    let mut by_content: std::collections::BTreeMap<i64, Vec<&wing_photovault_db::CopyCandidateRow>> =
        std::collections::BTreeMap::new();
    let mut no_content: Vec<&wing_photovault_db::CopyCandidateRow> = Vec::new();
    for c in &candidates {
        if let Some(cid) = c.content_id {
            by_content.entry(cid).or_default().push(c);
        } else {
            no_content.push(c);
        }
    }

    let mut chosen: Vec<&wing_photovault_db::CopyCandidateRow> = Vec::new();
    for (_cid, group) in by_content {
        // Pick first copy whose source root is configured and file exists on disk; otherwise fallback to first.
        let picked = group
            .iter()
            .copied()
            .find(|c| {
                storage_roots
                    .get(c.storage_id.as_str())
                    .and_then(|root| safe_join_rel_path(root, &c.rel_path, false).ok())
                    .is_some_and(|p| p.is_file())
            })
            .unwrap_or(group[0]);
        chosen.push(picked);
    }
    chosen.extend(no_content);

    let mut planned_dsts: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    let mut items: Vec<VerifiedCopyResult> = Vec::new();

    for c in chosen {
        let effective_rel = if unique_names {
            wing_photovault_core::copy::apply_unique_work_copy_rel_path_with_prefix(
                &c.rel_path,
                c.asset_id,
                c.file_id,
                &resolved_prefix,
            )
        } else {
            c.rel_path.clone()
        };
        let dst = match safe_join_rel_path(dest_dir, &effective_rel, flat) {
            Ok(p) => p,
            Err(err) => {
                items.push(VerifiedCopyResult {
                    src_path: fmt_vault_path(&c.storage_id, &c.rel_path),
                    dst_path: dest_dir.to_string_lossy().into_owned(),
                    byte_size: c.byte_size.max(0) as u64,
                    status: CopyStatus::Failed,
                    hash_hex: None,
                    detail: Some(err),
                });
                continue;
            }
        };

        // Guard against two distinct files mapping to the same destination (e.g. under --flat)
        if !planned_dsts.insert(dst.clone()) {
            items.push(VerifiedCopyResult {
                src_path: format!("{}:{}", c.storage_id, c.rel_path),
                dst_path: dst.to_string_lossy().into_owned(),
                byte_size: c.byte_size.max(0) as u64,
                status: CopyStatus::ConflictDifferentContent,
                hash_hex: None,
                detail: Some(
                    "multiple matched files map to the same destination path (refusing overwrite)"
                        .into(),
                ),
            });
            continue;
        }

        let Some(root) = storage_roots.get(c.storage_id.as_str()) else {
            items.push(VerifiedCopyResult {
                src_path: format!("{}:{}", c.storage_id, c.rel_path),
                dst_path: dst.to_string_lossy().into_owned(),
                byte_size: c.byte_size.max(0) as u64,
                status: CopyStatus::MissingSource,
                hash_hex: None,
                detail: Some(format!(
                    "storage '{}' is not configured with a local/UNC root in config",
                    c.storage_id
                )),
            });
            continue;
        };

        let src = match safe_join_rel_path(root, &c.rel_path, false) {
            Ok(p) => p,
            Err(err) => {
                items.push(VerifiedCopyResult {
                    src_path: fmt_vault_path(&c.storage_id, &c.rel_path),
                    dst_path: dst.to_string_lossy().into_owned(),
                    byte_size: c.byte_size.max(0) as u64,
                    status: CopyStatus::Failed,
                    hash_hex: None,
                    detail: Some(err),
                });
                continue;
            }
        };

        let algo = match c.hash_algo.as_str() {
            "sha256" => HashAlgorithm::Sha256,
            _ => HashAlgorithm::Blake3,
        };
        let res = verified_copy_file(&src, &dst, algo, c.hash_hex.as_deref(), dry_run);
        items.push(res);
    }

    #[derive(Serialize)]
    struct CopyToReport {
        dry_run: bool,
        dest_dir: String,
        with_companions: bool,
        flat: bool,
        planned_files: usize,
        copied: usize,
        would_copy: usize,
        skipped_identical: usize,
        conflicts: usize,
        missing_sources: usize,
        failed: usize,
        bytes_copied_or_planned: u64,
        items: Vec<VerifiedCopyResult>,
    }

    let copied = items
        .iter()
        .filter(|i| i.status == CopyStatus::Copied)
        .count();
    let would_copy = items
        .iter()
        .filter(|i| i.status == CopyStatus::WouldCopy)
        .count();
    let skipped_identical = items
        .iter()
        .filter(|i| i.status == CopyStatus::SkippedIdentical)
        .count();
    let conflicts = items
        .iter()
        .filter(|i| i.status == CopyStatus::ConflictDifferentContent)
        .count();
    let missing_sources = items
        .iter()
        .filter(|i| i.status == CopyStatus::MissingSource)
        .count();
    let failed = items
        .iter()
        .filter(|i| i.status == CopyStatus::Failed)
        .count();
    let bytes_copied_or_planned: u64 = items
        .iter()
        .filter(|i| matches!(i.status, CopyStatus::Copied | CopyStatus::WouldCopy))
        .map(|i| i.byte_size)
        .sum();

    let report = CopyToReport {
        dry_run,
        dest_dir: dest_dir.to_string_lossy().into_owned(),
        with_companions,
        flat,
        planned_files: items.len(),
        copied,
        would_copy,
        skipped_identical,
        conflicts,
        missing_sources,
        failed,
        bytes_copied_or_planned,
        items,
    };

    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        OutputFormat::Jsonl => {
            for item in &report.items {
                println!("{}", serde_json::to_string(item)?);
            }
        }
        OutputFormat::Text => {
            let prefix = if report.dry_run { "[dry-run] " } else { "" };
            println!(
                "{prefix}Copy-to {}: planned={} copied={} would_copy={} skipped_identical={} conflicts={} missing={} failed={} ({})",
                report.dest_dir,
                report.planned_files,
                report.copied,
                report.would_copy,
                report.skipped_identical,
                report.conflicts,
                report.missing_sources,
                report.failed,
                human_bytes(report.bytes_copied_or_planned),
            );
            for item in &report.items {
                let tag = match item.status {
                    CopyStatus::WouldCopy => "would-copy",
                    CopyStatus::Copied => "copied",
                    CopyStatus::SkippedIdentical => "skipped",
                    CopyStatus::ConflictDifferentContent => "CONFLICT",
                    CopyStatus::MissingSource => "MISSING",
                    CopyStatus::Failed => "FAILED",
                };
                if let Some(detail) = &item.detail {
                    println!(
                        "  - [{:<10}] {} -> {} ({})",
                        tag, item.src_path, item.dst_path, detail
                    );
                } else {
                    println!("  - [{:<10}] {} -> {}", tag, item.src_path, item.dst_path);
                }
            }
        }
    }

    Ok(())
}

fn cmd_benchmark(
    config_path: &Path,
    target_path: &Path,
    limit: usize,
    with_exiftool: bool,
    format: OutputFormat,
) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    let allowed_exts = cfg.normalized_extensions();

    let tmp_storage = StorageConfig {
        id: "benchmark".into(),
        root: target_path.to_path_buf(),
        media: MediaType::Nvme,
        tier: StorageTier::Hot,
        access_mode: AccessMode::ReadOnly,
        backup_mode: BackupMode::None,
        failure_domain: None,
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: None,
        io_workers: None,
        exclude_paths: Vec::new(),
    };

    let t0 = Instant::now();
    let mut discovery = discover_storage_files(&tmp_storage, &allowed_exts, false);
    let discover_secs = t0.elapsed().as_secs_f64();
    if discovery.files.len() > limit {
        discovery.files.truncate(limit);
    }

    let file_count = discovery.files.len();
    let total_bytes: u64 = discovery.files.iter().map(|f| f.byte_size).sum();

    let t_b3 = Instant::now();
    let b3_ok = discovery
        .files
        .par_iter()
        .filter(|f| hash_file(&f.abs_path, HashAlgorithm::Blake3, true).is_ok())
        .count();
    let b3_secs = t_b3.elapsed().as_secs_f64().max(1e-9);

    let t_s256 = Instant::now();
    let s256_ok = discovery
        .files
        .par_iter()
        .filter(|f| hash_file(&f.abs_path, HashAlgorithm::Sha256, true).is_ok())
        .count();
    let s256_secs = t_s256.elapsed().as_secs_f64().max(1e-9);

    let t_exif = Instant::now();
    let native_exif_ok = discovery
        .files
        .par_iter()
        .filter(|f| extract_native(&f.abs_path, &f.ext).is_some())
        .count();
    let native_exif_secs = t_exif.elapsed().as_secs_f64().max(1e-9);

    let (exiftool_ok, exiftool_secs) = if with_exiftool || cfg.exif.backend == ExifBackend::ExifTool
    {
        let session = MetadataSession::new(cfg.exif.clone());
        let t = Instant::now();
        let ok = discovery
            .files
            .iter()
            .filter(|f| session.extract_via_exiftool(&f.abs_path).is_some())
            .count();
        (Some(ok), Some(t.elapsed().as_secs_f64().max(1e-9)))
    } else {
        (None, None)
    };

    #[derive(Serialize)]
    struct BenchReport {
        path: String,
        files_tested: usize,
        total_bytes: u64,
        discover_secs: f64,
        blake3_secs: f64,
        blake3_mb_per_sec: f64,
        blake3_ok: usize,
        sha256_secs: f64,
        sha256_mb_per_sec: f64,
        sha256_ok: usize,
        native_exif_secs: f64,
        native_exif_files_per_sec: f64,
        native_exif_ok: usize,
        exiftool_secs: Option<f64>,
        exiftool_ok: Option<usize>,
    }

    let mb = total_bytes as f64 / (1000.0 * 1000.0);
    let report = BenchReport {
        path: target_path.to_string_lossy().into_owned(),
        files_tested: file_count,
        total_bytes,
        discover_secs,
        blake3_secs: b3_secs,
        blake3_mb_per_sec: mb / b3_secs,
        blake3_ok: b3_ok,
        sha256_secs: s256_secs,
        sha256_mb_per_sec: mb / s256_secs,
        sha256_ok: s256_ok,
        native_exif_secs,
        native_exif_files_per_sec: file_count as f64 / native_exif_secs,
        native_exif_ok,
        exiftool_secs,
        exiftool_ok,
    };

    match format {
        OutputFormat::Json | OutputFormat::Jsonl => {
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        OutputFormat::Text => {
            println!("Benchmark target : {}", report.path);
            println!(
                "Files tested     : {} ({})",
                report.files_tested,
                human_bytes(report.total_bytes)
            );
            println!("Discovery        : {:.3}s", report.discover_secs);
            println!(
                "BLAKE3           : {:.3}s ({:.1} MB/s, ok={})",
                report.blake3_secs, report.blake3_mb_per_sec, report.blake3_ok
            );
            println!(
                "SHA-256          : {:.3}s ({:.1} MB/s, ok={})",
                report.sha256_secs, report.sha256_mb_per_sec, report.sha256_ok
            );
            println!(
                "Native EXIF      : {:.3}s ({:.1} files/s, parsed={}/{})",
                report.native_exif_secs,
                report.native_exif_files_per_sec,
                report.native_exif_ok,
                report.files_tested
            );
            if let (Some(secs), Some(ok)) = (report.exiftool_secs, report.exiftool_ok) {
                println!(
                    "ExifTool (CLI)   : {:.3}s ({:.1} files/s, parsed={}/{})",
                    secs,
                    report.files_tested as f64 / secs,
                    ok,
                    report.files_tested
                );
            }
        }
    }

    Ok(())
}

fn cmd_benchmark_db_scale(target_files: usize, format: OutputFormat) -> Result<()> {
    if target_files == 0 {
        anyhow::bail!("--db-scale must be at least 1");
    }

    struct TempBenchDir(PathBuf);
    impl Drop for TempBenchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_dir = TempBenchDir(
        std::env::temp_dir().join(format!("wingpv-db-bench-{}-{stamp}", std::process::id())),
    );
    std::fs::create_dir_all(&tmp_dir.0)?;
    let db_path = tmp_dir.0.join("synthetic-bench.db");

    let mut db = Database::open(&db_path)?;

    let t_seed = Instant::now();
    let seeded = db.seed_synthetic_benchmark(target_files)?;
    let seed_secs = t_seed.elapsed().as_secs_f64().max(1e-9);

    let db_size_bytes = ["", "-wal", "-shm"]
        .iter()
        .map(|suffix| {
            let p = PathBuf::from(format!("{}{suffix}", db_path.display()));
            std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
        })
        .sum::<u64>();

    let t_status = Instant::now();
    let st = db.status()?;
    let status_ms = t_status.elapsed().as_secs_f64() * 1000.0;

    let t_stats = Instant::now();
    let _stats = db.stats()?;
    let stats_ms = t_stats.elapsed().as_secs_f64() * 1000.0;

    let t_year = Instant::now();
    let _yearly = db.stats_by_year()?;
    let stats_by_year_ms = t_year.elapsed().as_secs_f64() * 1000.0;

    let t_gh = Instant::now();
    let _gh = db.gear_history()?;
    let gear_history_ms = t_gh.elapsed().as_secs_f64() * 1000.0;

    let t_p1 = Instant::now();
    let page1 = db.find_page(&FindFilter {
        limit: Some(100),
        ..Default::default()
    })?;
    let find_first_page_ms = t_p1.elapsed().as_secs_f64() * 1000.0;

    let (find_next_page_ms, find_next_page_rows) = if let Some(raw_cur) = &page1.next_cursor {
        let cur = FindCursor::decode(raw_cur).map_err(|e| anyhow::anyhow!(e))?;
        let t_p2 = Instant::now();
        let page2 = db.find_page(&FindFilter {
            limit: Some(100),
            cursor: Some(cur),
            ..Default::default()
        })?;
        (t_p2.elapsed().as_secs_f64() * 1000.0, page2.items.len())
    } else {
        (0.0, 0)
    };

    let t_filt = Instant::now();
    let filtered = db.find_page(&FindFilter {
        camera: Some("R5m2".to_string()),
        lens: Some("RF100-500".to_string()),
        limit: Some(100),
        ..Default::default()
    })?;
    let find_filtered_ms = t_filt.elapsed().as_secs_f64() * 1000.0;

    let mut aliases = std::collections::HashMap::new();
    aliases.insert(
        "Unknown 100-400mm".to_string(),
        "EF100-400mm f/4.5-5.6L IS USM".to_string(),
    );
    aliases.insert(
        "Unknown 28-75mm".to_string(),
        "TAMRON SP AF 28-75mm F/2.8 XR Di".to_string(),
    );

    let t_nd = Instant::now();
    let _norm_dry = db.reapply_lens_aliases(&aliases, true)?;
    let normalize_lenses_dry_run_ms = t_nd.elapsed().as_secs_f64() * 1000.0;

    let t_na = Instant::now();
    let norm_apply = db.reapply_lens_aliases(&aliases, false)?;
    let normalize_lenses_apply_ms = t_na.elapsed().as_secs_f64() * 1000.0;

    // Close DB before dropping TempBenchDir (important on Windows file locks)
    drop(db);

    #[derive(Serialize)]
    struct DbScaleBenchReport {
        files_created: u64,
        assets_created: u64,
        contents_created: u64,
        present_files_verified: i64,
        db_size_bytes: u64,
        bytes_per_file: u64,
        seed_secs: f64,
        seed_files_per_sec: f64,
        status_ms: f64,
        stats_ms: f64,
        stats_by_year_ms: f64,
        gear_history_ms: f64,
        find_first_page_ms: f64,
        find_first_page_rows: usize,
        find_next_page_ms: f64,
        find_next_page_rows: usize,
        find_filtered_ms: f64,
        find_filtered_rows: usize,
        normalize_lenses_dry_run_ms: f64,
        normalize_lenses_apply_ms: f64,
        normalize_lenses_applied_assets: u64,
    }

    let report = DbScaleBenchReport {
        files_created: seeded.files_created,
        assets_created: seeded.assets_created,
        contents_created: seeded.contents_created,
        present_files_verified: st.total_present_files,
        db_size_bytes,
        bytes_per_file: db_size_bytes / seeded.files_created.max(1),
        seed_secs,
        seed_files_per_sec: seeded.files_created as f64 / seed_secs,
        status_ms,
        stats_ms,
        stats_by_year_ms,
        gear_history_ms,
        find_first_page_ms,
        find_first_page_rows: page1.items.len(),
        find_next_page_ms,
        find_next_page_rows,
        find_filtered_ms,
        find_filtered_rows: filtered.items.len(),
        normalize_lenses_dry_run_ms,
        normalize_lenses_apply_ms,
        normalize_lenses_applied_assets: norm_apply.assets_updated,
    };

    match format {
        OutputFormat::Json | OutputFormat::Jsonl => {
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        OutputFormat::Text => {
            println!("DB Scale Benchmark (temporary synthetic SQLite WAL DB):");
            println!(
                "  Records            : {} files / {} assets / {} contents",
                report.files_created, report.assets_created, report.contents_created
            );
            println!(
                "  DB size (incl WAL) : {} ({} B/file)",
                human_bytes(report.db_size_bytes),
                report.bytes_per_file
            );
            println!(
                "  Seed throughput    : {:.3}s ({:.0} files/s)",
                report.seed_secs, report.seed_files_per_sec
            );
            println!("  status()           : {:.2} ms", report.status_ms);
            println!("  stats()            : {:.2} ms", report.stats_ms);
            println!("  stats_by_year()    : {:.2} ms", report.stats_by_year_ms);
            println!("  gear_history()     : {:.2} ms", report.gear_history_ms);
            println!(
                "  find page 1 (100)  : {:.2} ms ({} rows)",
                report.find_first_page_ms, report.find_first_page_rows
            );
            println!(
                "  find page 2 cursor : {:.2} ms ({} rows)",
                report.find_next_page_ms, report.find_next_page_rows
            );
            println!(
                "  find filtered      : {:.2} ms ({} rows)",
                report.find_filtered_ms, report.find_filtered_rows
            );
            println!(
                "  normalize dry-run  : {:.2} ms",
                report.normalize_lenses_dry_run_ms
            );
            println!(
                "  normalize apply    : {:.2} ms ({} assets updated)",
                report.normalize_lenses_apply_ms, report.normalize_lenses_applied_assets
            );
        }
    }

    Ok(())
}

pub(crate) fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut val = bytes as f64;
    let mut idx = 0;
    while val >= 1000.0 && idx < UNITS.len() - 1 {
        val /= 1000.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{bytes} B")
    } else {
        format!("{val:.2} {}", UNITS[idx])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    use wing_photovault_core::model::{ExtractedMetadata, MediaKind};

    #[test]
    fn import_manifest_applies_lens_aliases_and_normalize_lenses_respects_dry_run() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let cfg_path = dir.path().join("wing-photovault.toml");
        let manifest_path = dir.path().join("nas.jsonl");

        let db_path_toml = db_path.to_string_lossy().replace('\\', "\\\\");
        let root_toml = dir.path().to_string_lossy().replace('\\', "\\\\");

        let write_cfg = |extra_aliases: &str| {
            let content = format!(
                r#"
[host]
id = "test-pc"
name = "Test PC"

[general]
db_path = "{db_path_toml}"

[exif.lens_aliases]
"Unknown 90mm" = "TAMRON SP AF90mm F/2.8 Di MACRO 1:1"
{extra_aliases}

[[storages]]
id = "nas_backup_eagle"
root = "{root_toml}"
media = "nas"
tier = "backup"
access_mode = "read_only"
backup_mode = "external"
"#
            );
            std::fs::write(&cfg_path, content).unwrap();
        };

        write_cfg("");

        // 1. Dry-run before DB exists must fail closed and NOT create a DB file
        assert!(cmd_normalize_lenses(&cfg_path, true, OutputFormat::Json).is_err());
        assert!(!db_path.exists());

        // 2. Write manifest with two raw lens names (one aliased now, one aliased later)
        let rec1 = ScanManifestRecord {
            storage_id: "nas_backup_eagle".into(),
            rel_path: "2007/IMG_0001.CR2".into(),
            file_name: "IMG_0001.CR2".into(),
            file_stem: "IMG_0001".into(),
            ext: ".cr2".into(),
            byte_size: 1024,
            mtime_ns: 1000,
            ctime_ns: None,
            media_kind: MediaKind::Raw,
            format: "cr2".into(),
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: "0123456789abcdef0123456789abcdef".into(),
            partial_hash: None,
            metadata: Some(ExtractedMetadata {
                extractor: "exiftool-stay-open".into(),
                captured_at: Some("2007-05-01T10:00:00".into()),
                camera_model: Some("Canon EOS 20D".into()),
                lens_model_raw: Some("Unknown 90mm".into()),
                lens_model: Some("Unknown 90mm".into()),
                ..Default::default()
            }),
        };
        let rec2 = ScanManifestRecord {
            storage_id: "nas_backup_eagle".into(),
            rel_path: "2014/IMG_0002.CR2".into(),
            file_name: "IMG_0002.CR2".into(),
            file_stem: "IMG_0002".into(),
            ext: ".cr2".into(),
            byte_size: 2048,
            mtime_ns: 2000,
            ctime_ns: None,
            media_kind: MediaKind::Raw,
            format: "cr2".into(),
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: "fedcba9876543210fedcba9876543210".into(),
            partial_hash: None,
            metadata: Some(ExtractedMetadata {
                extractor: "native".into(),
                captured_at: Some("2014-06-01T10:00:00".into()),
                camera_model: Some("Canon EOS 6D".into()),
                lens_model_raw: Some("15-30mm".into()),
                lens_model: Some("15-30mm".into()),
                ..Default::default()
            }),
        };
        let manifest_body = format!(
            "{}\n{}\n",
            serde_json::to_string(&rec1).unwrap(),
            serde_json::to_string(&rec2).unwrap()
        );
        std::fs::write(&manifest_path, manifest_body).unwrap();

        cmd_import_manifest(&cfg_path, &manifest_path, None, true, OutputFormat::Json).unwrap();

        {
            let db = Database::open_read_only(&db_path).unwrap();
            let rows = db
                .find(&FindFilter {
                    lens: Some("TAMRON SP AF90mm".into()),
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(
                rows[0].lens_model.as_deref(),
                Some("TAMRON SP AF90mm F/2.8 Di MACRO 1:1")
            );
        }

        // 3. Add a new alias to config, run dry-run first (must not mutate DB), then real apply
        write_cfg(r#""15-30mm" = "SIGMA 15-30mm F3.5-4.5 EX DG ASPHERICAL""#);

        cmd_normalize_lenses(&cfg_path, true, OutputFormat::Json).unwrap();
        {
            let db = Database::open_read_only(&db_path).unwrap();
            let rows = db
                .find(&FindFilter {
                    lens: Some("SIGMA 15-30mm".into()),
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(rows.len(), 0);
        }

        cmd_normalize_lenses(&cfg_path, false, OutputFormat::Json).unwrap();
        {
            let db = Database::open_read_only(&db_path).unwrap();
            let rows = db
                .find(&FindFilter {
                    lens: Some("SIGMA 15-30mm".into()),
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(
                rows[0].lens_model.as_deref(),
                Some("SIGMA 15-30mm F3.5-4.5 EX DG ASPHERICAL")
            );
        }
    }

    #[test]
    fn stats_text_formatting_toggles_percentages_cleanly_and_handles_zero_totals() {
        use wing_photovault_db::repo::BucketCount;
        use wing_photovault_db::StatsReport;

        let report = StatsReport {
            total_assets: 100,
            total_contents: 200,
            total_present_files: 200,
            total_present_bytes: 1_000_000,
            backed_up_contents: 150,
            backed_up_2plus_domains: 0,
            by_backup_domain: vec![],
            by_format: vec![
                BucketCount {
                    label: "cr3".into(),
                    count: 100,
                    total_bytes: 800_000,
                },
                BucketCount {
                    label: "jpeg".into(),
                    count: 100,
                    total_bytes: 200_000,
                },
            ],
            by_camera: vec![BucketCount {
                label: "Canon EOS R5m2".into(),
                count: 75,
                total_bytes: 0,
            }],
            by_lens: vec![BucketCount {
                label: "RF100-500mm F4.5-7.1 L IS USM".into(),
                count: 50,
                total_bytes: 0,
            }],
            by_storage: vec![],
        };

        let mut stats_cfg = StatsConfig::default();
        stats_cfg
            .camera_prices
            .insert("Canon EOS R5m2".into(), 600_000.0);
        stats_cfg
            .lens_prices
            .insert("RF100-500mm F4.5-7.1 L IS USM".into(), 360_000.0);

        let plain = format_stats_text(&report, None, None, None, &stats_cfg, &StatsOpts::default());
        assert!(plain.contains("Backed-up Contents: 150 / 200 (unbacked: 50)\n"));
        assert!(!plain.contains('%'));
        assert!(!plain.contains("JPY/shot"));

        let yearly = vec![wing_photovault_db::YearStatsRow {
            year: "2025".into(),
            assets: 75,
            active_days: 12,
            top_camera: Some("Canon EOS R5m2".into()),
            top_lens: Some("RF100-500mm F4.5-7.1 L IS USM".into()),
        }];
        let gh = wing_photovault_db::GearHistoryReport {
            cameras: vec![wing_photovault_db::GearTimelineRow {
                name: "Canon EOS R5m2".into(),
                assets: 75,
                active_days: 12,
                first_captured: Some("2025-01-05".into()),
                last_captured: Some("2025-11-20".into()),
                top_partner: Some("RF100-500mm F4.5-7.1 L IS USM".into()),
            }],
            lenses: vec![wing_photovault_db::GearTimelineRow {
                name: "RF100-500mm F4.5-7.1 L IS USM".into(),
                assets: 50,
                active_days: 10,
                first_captured: Some("2025-01-05".into()),
                last_captured: Some("2025-11-20".into()),
                top_partner: Some("Canon EOS R5m2".into()),
            }],
        };
        let fd = FocalDistributionReport {
            total_with_focal: 50,
            min_mm: Some(100.0),
            max_mm: Some(500.0),
            avg_mm: Some(420.0),
            buckets: vec![wing_photovault_db::FocalBucketRow {
                label: "401-500mm".into(),
                count: 40,
            }],
            top_exact_mm: vec![wing_photovault_db::FocalExactRow {
                focal_mm: 500,
                count: 35,
            }],
            equiv_35mm: Some(wing_photovault_db::Focal35DistributionReport {
                resolved_count: 50,
                converted_non_ff_count: 10,
                exif_35mm_count: 0,
                crop_calculated_count: 50,
                unresolved_count: 0,
                unresolved_cameras: vec![],
                applied_crop_factors: vec![wing_photovault_db::CameraCropSummary {
                    camera: "Canon EOS R7".into(),
                    crop_factor: 1.6,
                    source: "builtin".into(),
                    count: 10,
                }],
                min_mm: Some(100.0),
                max_mm: Some(800.0),
                avg_mm: Some(480.0),
                buckets: vec![wing_photovault_db::FocalBucketRow {
                    label: "601-800mm".into(),
                    count: 10,
                }],
                top_exact_mm: vec![wing_photovault_db::FocalExactRow {
                    focal_mm: 800,
                    count: 10,
                }],
            }),
        };

        // Default (no breakdown flags) prints only the concise summary
        let concise = format_stats_text(&report, None, None, None, &stats_cfg, &StatsOpts::default());
        assert!(concise.contains("Logical Assets    : 100"));
        assert!(concise.contains("Unique Contents   : 200"));
        assert!(!concise.contains("By Format:"));
        assert!(!concise.contains("By Camera (Assets):"));
        assert!(!concise.contains("By Lens (Assets)"));
        assert!(!concise.contains("By Backup Domain"));

        let with_pct = format_stats_text(
            &report,
            Some(&yearly),
            Some(&gh),
            Some(&fd),
            &stats_cfg,
            &StatsOpts {
                show_percent: true,
                show_all: true,
                show_by_year: true,
                show_gear_history: true,
                show_cost_per_shot: true,
                split_extenders: true,
                show_focal_dist: true,
                year: Some("2025".into()),
                ..Default::default()
            },
        );
        assert!(with_pct.contains("Filter            : year=2025"));
        assert!(with_pct.contains("Backed-up Contents: 150 / 200 (75.00%, unbacked: 50)"));
        assert!((calc_backup_percent(400_959, 400_960) - 99.99).abs() < 1e-9);
        assert!((calc_backup_percent(400_960, 400_960) - 100.0).abs() < 1e-9);
        assert!(with_pct.contains("50.00%"));
        assert!(with_pct.contains("80.00%"));
        assert!(with_pct.contains("75.00%)"));
        assert!(with_pct.contains("By Lens (Assets, split extenders):"));
        assert!(with_pct.contains("By Year (Assets):"));
        assert!(with_pct.contains("2025"));
        assert!(with_pct.contains("Camera Timeline (by first capture):"));
        assert!(with_pct.contains("2025-01-05 .. 2025-11-20"));
        assert!(with_pct.contains("Lens Timeline (by first capture, split extenders):"));
        assert!(with_pct.contains("[8000 JPY/shot]"));
        assert!(with_pct.contains("[7200 JPY/shot]"));
        assert!(with_pct.contains("Cost Per Shot Summary (JPY):"));
        assert!(with_pct.contains("Focal Length Distribution"));
        assert!(with_pct.contains("500mm"));
        assert!(with_pct.contains("Focal Length Distribution (35mm Equivalent"));
        assert!(with_pct.contains("800mm eq"));
        assert!(with_pct.contains("Canon EOS R7"));

        // Zero-division guard on empty DB
        let empty = StatsReport {
            total_assets: 0,
            total_contents: 0,
            total_present_files: 0,
            total_present_bytes: 0,
            backed_up_contents: 0,
            backed_up_2plus_domains: 0,
            by_backup_domain: vec![],
            by_format: vec![],
            by_camera: vec![],
            by_lens: vec![],
            by_storage: vec![],
        };
        let empty_pct = format_stats_text(
            &empty,
            None,
            None,
            None,
            &stats_cfg,
            &StatsOpts {
                show_percent: true,
                show_cost_per_shot: true,
                ..Default::default()
            },
        );
        assert!(empty_pct.contains("Backed-up Contents: 0 / 0 (0.00%)"));
    }

    #[test]
    fn check_report_and_default_import_target_work() {
        let dir = tempfile::tempdir().unwrap();
        let hot_root = dir.path().join("hot_j");
        let warm_root = dir.path().join("warm_d");
        let bak_root = dir.path().join("nas_eagle");
        std::fs::create_dir_all(&hot_root).unwrap();
        std::fs::create_dir_all(&warm_root).unwrap();
        std::fs::create_dir_all(&bak_root).unwrap();

        let db_path = dir.path().join("check_test.db");
        let cfg = Config {
            host: wing_photovault_core::config::HostConfig {
                id: "ikaros".into(),
                name: "Ikaros".into(),
            },
            general: wing_photovault_core::config::GeneralConfig {
                db_path: db_path.clone(),
                ..Default::default()
            },
            scan: Default::default(),
            hash: Default::default(),
            performance: Default::default(),
            exif: Default::default(),
            stats: Default::default(),
            trash: Default::default(),
            storages: vec![
                StorageConfig {
                    id: "ssd_warm_d".into(),
                    root: warm_root.clone(),
                    media: MediaType::Ssd,
                    tier: StorageTier::Warm,
                    access_mode: AccessMode::Managed,
                    backup_mode: BackupMode::None,
                    failure_domain: Some("ikaros-sata-d".into()),
                    backup_domain: None,
                    sealed: false,
                    min_free_gb: None,
                    volume_id: None,
                    priority: Some(65),
                    io_workers: None,
                    exclude_paths: vec![],
                },
                StorageConfig {
                    id: "ssd_hot_j".into(),
                    root: hot_root.clone(),
                    media: MediaType::Nvme,
                    tier: StorageTier::Hot,
                    access_mode: AccessMode::Managed,
                    backup_mode: BackupMode::None,
                    failure_domain: Some("ikaros-nvme-j".into()),
                    backup_domain: None,
                    sealed: false,
                    min_free_gb: None,
                    volume_id: None,
                    priority: Some(110),
                    io_workers: None,
                    exclude_paths: vec![],
                },
                StorageConfig {
                    id: "nas_backup_eagle".into(),
                    root: bak_root.clone(),
                    media: MediaType::Nas,
                    tier: StorageTier::Backup,
                    access_mode: AccessMode::Managed,
                    backup_mode: BackupMode::Managed,
                    failure_domain: Some("nas-eagle".into()),
                    backup_domain: None,
                    sealed: false,
                    min_free_gb: None,
                    volume_id: None,
                    priority: Some(20),
                    io_workers: Some(4),
                    exclude_paths: vec![],
                },
            ],
        };

        // Highest-priority online hot storage should be auto-selected for `wingpv import`
        let chosen = ux::select_default_import_target(&cfg).unwrap();
        assert_eq!(chosen.id, "ssd_hot_j");

        // Populate 1 unbacked file in DB and verify `build_check_report`
        let mut db = Database::open(&db_path).unwrap();
        db.upsert_host("ikaros", "Ikaros", "windows").unwrap();
        for s in &cfg.storages {
            db.upsert_storage(s, "ikaros", StorageStatus::Online).unwrap();
        }
        let run_id = db.start_scan_run("ssd_hot_j", "full").unwrap();
        db.upsert_scanned_batch(
            &[UpsertFileInput {
                storage_id: "ssd_hot_j".into(),
                rel_path: "2026/IMG_0001.JPG".into(),
                file_name: "IMG_0001.JPG".into(),
                file_stem: "IMG_0001".into(),
                ext: ".jpg".into(),
                byte_size: 8192,
                mtime_ns: 100,
                ctime_ns: None,
                media_kind: wing_photovault_core::model::MediaKind::Image,
                format: "jpeg".into(),
                role: FileRole::Original,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: "abc123".into(),
                partial_hash: None,
                metadata: None,
            }],
            run_id,
        )
        .unwrap();

        let report = ux::build_check_report(&cfg, &db).unwrap();
        assert_eq!(report.unbacked_contents, 1);
        assert_eq!(report.unbacked_bytes, 8192);
        assert_eq!(report.unbacked_by_storage.len(), 1);
        assert_eq!(report.unbacked_by_storage[0].storage_id, "ssd_hot_j");
        assert!(report
            .recommendations
            .iter()
            .any(|r| r.command == "wingpv backup"));
    }

    #[test]
    fn all_subcommands_and_options_have_japanese_translations() {
        let cmd = ux::localize_cli_command(
            Cli::command(),
            wing_photovault_core::config::UiLang::Ja,
            true,
        );
        let has_non_ascii = |s: &str| !s.is_ascii();

        for arg in cmd.get_arguments() {
            let h = arg.get_help().map(|s| s.to_string()).unwrap_or_default();
            assert!(
                has_non_ascii(&h),
                "root option '{}' is missing Japanese help: {:?}",
                arg.get_id(),
                h
            );
        }

        for sub in cmd.get_subcommands() {
            let about = sub.get_about().map(|s| s.to_string()).unwrap_or_default();
            assert!(
                has_non_ascii(&about),
                "subcommand '{}' is missing Japanese about: {:?}",
                sub.get_name(),
                about
            );
            for arg in sub.get_arguments() {
                let h = arg.get_help().map(|s| s.to_string()).unwrap_or_default();
                assert!(
                    has_non_ascii(&h),
                    "subcommand '{}' option '{}' is missing Japanese help: {:?}",
                    sub.get_name(),
                    arg.get_id(),
                    h
                );
            }
            for nested in sub.get_subcommands() {
                let n_about = nested.get_about().map(|s| s.to_string()).unwrap_or_default();
                assert!(
                    has_non_ascii(&n_about),
                    "nested subcommand '{} {}' is missing Japanese about: {:?}",
                    sub.get_name(),
                    nested.get_name(),
                    n_about
                );
                for arg in nested.get_arguments() {
                    let h = arg.get_help().map(|s| s.to_string()).unwrap_or_default();
                    assert!(
                        has_non_ascii(&h),
                        "nested subcommand '{} {}' option '{}' is missing Japanese help: {:?}",
                        sub.get_name(),
                        nested.get_name(),
                        arg.get_id(),
                        h
                    );
                }
            }
        }
    }

    #[test]
    fn recover_reconciles_incomplete_journal_and_protects_read_only_tmp() {
        let dir = tempfile::tempdir().unwrap();
        let hot_root = dir.path().join("hot");
        let ro_root = dir.path().join("ro_nas");
        std::fs::create_dir_all(&hot_root).unwrap();
        std::fs::create_dir_all(&ro_root).unwrap();

        let db_path = dir.path().join("test.db");
        let cfg_path = dir.path().join("wing-photovault.toml");
        let cfg = Config {
            host: wing_photovault_core::config::HostConfig {
                id: "test-host".into(),
                name: "Test Host".into(),
            },
            general: wing_photovault_core::config::GeneralConfig {
                db_path: db_path.clone(),
                ..Default::default()
            },
            storages: vec![
                StorageConfig {
                    id: "ssd_hot".into(),
                    root: hot_root.clone(),
                    media: wing_photovault_core::model::MediaType::Nvme,
                    tier: StorageTier::Hot,
                    access_mode: AccessMode::Managed,
                    backup_mode: BackupMode::None,
                    failure_domain: Some("dom-hot".into()),
                    backup_domain: None,
                    sealed: false,
                    min_free_gb: None,
                    volume_id: None,
                    priority: None,
                    io_workers: None,
                    exclude_paths: vec![],
                },
                StorageConfig {
                    id: "nas_ro".into(),
                    root: ro_root.clone(),
                    media: wing_photovault_core::model::MediaType::Nas,
                    tier: StorageTier::Backup,
                    access_mode: AccessMode::ReadOnly,
                    backup_mode: BackupMode::External,
                    failure_domain: Some("dom-nas".into()),
                    backup_domain: None,
                    sealed: false,
                    min_free_gb: None,
                    volume_id: None,
                    priority: None,
                    io_workers: None,
                    exclude_paths: vec![],
                },
            ],
            ..Default::default()
        };
        wing_photovault_core::config_edit::save_config_safely(&cfg_path, None, &cfg).unwrap();

        let mut db = Database::open(&db_path).unwrap();
        db.upsert_host("test-host", "Test Host", "windows").unwrap();
        for s in &cfg.storages {
            db.upsert_storage(s, "test-host", StorageStatus::Online)
                .unwrap();
        }
        let run_id = db.start_scan_run("ssd_hot", "full").unwrap();
        db.upsert_scanned_batch(
            &[UpsertFileInput {
                storage_id: "ssd_hot".into(),
                rel_path: "2026/IMG_0001.JPG".into(),
                file_name: "IMG_0001.JPG".into(),
                file_stem: "IMG_0001".into(),
                ext: ".jpg".into(),
                byte_size: 1024,
                mtime_ns: 100,
                ctime_ns: None,
                media_kind: wing_photovault_core::model::MediaKind::Image,
                format: "jpeg".into(),
                role: FileRole::Original,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: "hash001".into(),
                partial_hash: None,
                metadata: None,
            }],
            run_id,
        )
        .unwrap();

        // Insert 2 incomplete journal rows: one superseded (dst present), one interrupted
        db.insert_journal_entry(&JournalEntryInput {
            op_group_id: "g1".into(),
            op_type: "ingest".into(),
            state: "planned".into(),
            host_id: Some("test-host".into()),
            asset_id: None,
            file_id: None,
            src_storage_id: None,
            src_rel_path: Some("L:\\DCIM\\IMG_0001.JPG".into()),
            dst_storage_id: Some("ssd_hot".into()),
            dst_rel_path: Some("2026/IMG_0001.JPG".into()),
            expected_algo: Some("blake3".into()),
            expected_hash: Some("hash001".into()),
            actual_hash: None,
            byte_size: Some(1024),
            error_message: None,
        })
        .unwrap();
        db.insert_journal_entry(&JournalEntryInput {
            op_group_id: "g2".into(),
            op_type: "backup".into(),
            state: "planned".into(),
            host_id: Some("test-host".into()),
            asset_id: None,
            file_id: None,
            src_storage_id: Some("ssd_hot".into()),
            src_rel_path: Some("2026/IMG_0002.JPG".into()),
            dst_storage_id: Some("nas_ro".into()),
            dst_rel_path: Some("2026/IMG_0002.JPG".into()),
            expected_algo: None,
            expected_hash: None,
            actual_hash: None,
            byte_size: Some(2048),
            error_message: None,
        })
        .unwrap();
        drop(db);

        let hot_photo = hot_root.join("IMG_0001.JPG");
        let hot_tmp = hot_root.join(".wingpv-copy-999999-1.tmp");
        let ro_tmp = ro_root.join(".wingpv-copy-999999-2.tmp");
        std::fs::write(&hot_photo, b"real-photo").unwrap();
        std::fs::write(&hot_tmp, b"partial-tmp").unwrap();
        std::fs::write(&ro_tmp, b"ro-tmp").unwrap();

        // 1. Dry-run must leave DB and files completely untouched
        cmd_recover(
            &cfg_path,
            RecoverOpts {
                reconcile_incomplete: true,
                cleanup_tmp: true,
                storage_filter: None,
                min_age_mins: 0,
                limit: None,
                resolve_failed: false,
                ack_ids: &[],
                ignore_ids: &[],
                reason: None,
                dry_run: true,
            },
            true,
            OutputFormat::Json,
        )
        .unwrap();
        let db = Database::open_read_only(&db_path).unwrap();
        assert_eq!(
            db.list_journal_entries(&JournalFilter {
                op_type: None,
                state: None,
                incomplete_only: true,
                limit: None,
            })
            .unwrap()
            .len(),
            2
        );
        drop(db);
        assert!(hot_tmp.exists());
        assert!(ro_tmp.exists());

        // 2. Apply recovery: reconciles both journal entries, removes managed tmp, preserves real photo & read_only tmp
        cmd_recover(
            &cfg_path,
            RecoverOpts {
                reconcile_incomplete: true,
                cleanup_tmp: true,
                storage_filter: None,
                min_age_mins: 0,
                limit: None,
                resolve_failed: false,
                ack_ids: &[],
                ignore_ids: &[],
                reason: None,
                dry_run: false,
            },
            true,
            OutputFormat::Json,
        )
        .unwrap();
        let db = Database::open_read_only(&db_path).unwrap();
        assert!(db
            .list_journal_entries(&JournalFilter {
                op_type: None,
                state: None,
                incomplete_only: true,
                limit: None,
            })
            .unwrap()
            .is_empty());
        let rolled = db
            .list_journal_entries(&JournalFilter {
                op_type: None,
                state: Some("rolled_back".into()),
                incomplete_only: false,
                limit: None,
            })
            .unwrap();
        assert_eq!(rolled.len(), 2);
        assert!(hot_photo.exists());
        assert!(!hot_tmp.exists());
        assert!(ro_tmp.exists()); // read_only / external backup MUST stay untouched
        drop(db);

        // 3. Failed journal resolution: --resolve-failed auto-resolves removed source, --ack closes conflict
        let db = Database::open(&db_path).unwrap();
        let failed_removed_src_id = db
            .insert_journal_entry(&JournalEntryInput {
                op_group_id: "g-fail".into(),
                op_type: "backup".into(),
                state: "failed".into(),
                host_id: Some("test-host".into()),
                asset_id: None,
                file_id: None,
                src_storage_id: Some("ssd_hot".into()),
                src_rel_path: Some("2026/GONE.JPG".into()),
                dst_storage_id: Some("nas_ro".into()),
                dst_rel_path: Some("2026/GONE.JPG".into()),
                expected_algo: Some("blake3".into()),
                expected_hash: Some("deadbeef".into()),
                actual_hash: None,
                byte_size: Some(512),
                error_message: Some("destination offline".into()),
            })
            .unwrap();
        let failed_conflict_id = db
            .insert_journal_entry(&JournalEntryInput {
                op_group_id: "g-fail".into(),
                op_type: "ingest".into(),
                state: "failed".into(),
                host_id: Some("test-host".into()),
                asset_id: None,
                file_id: None,
                src_storage_id: None,
                src_rel_path: Some("L:\\DCIM\\IMG_0009.JPG".into()),
                dst_storage_id: Some("ssd_hot".into()),
                dst_rel_path: Some("2026/IMG_0009.JPG".into()),
                expected_algo: Some("blake3".into()),
                expected_hash: Some("cafebabe".into()),
                actual_hash: None,
                byte_size: Some(1024),
                error_message: Some(
                    "destination exists with different size/content (refusing overwrite)".into(),
                ),
            })
            .unwrap();
        drop(db);

        // Auto-resolve removed source only (conflict stays failed)
        cmd_recover(
            &cfg_path,
            RecoverOpts {
                reconcile_incomplete: false,
                cleanup_tmp: false,
                storage_filter: None,
                min_age_mins: 30,
                limit: None,
                resolve_failed: true,
                ack_ids: &[],
                ignore_ids: &[],
                reason: None,
                dry_run: false,
            },
            true,
            OutputFormat::Json,
        )
        .unwrap();
        let db = Database::open_read_only(&db_path).unwrap();
        assert_eq!(
            db.get_journal_entry(failed_removed_src_id)
                .unwrap()
                .unwrap()
                .state,
            "resolved"
        );
        assert_eq!(
            db.get_journal_entry(failed_conflict_id)
                .unwrap()
                .unwrap()
                .state,
            "failed"
        );
        drop(db);

        // Manual --ignore with group:<op_group_id> closes the remaining conflict as 'ignored' with audit reason
        cmd_recover(
            &cfg_path,
            RecoverOpts {
                reconcile_incomplete: false,
                cleanup_tmp: false,
                storage_filter: None,
                min_age_mins: 30,
                limit: None,
                resolve_failed: false,
                ack_ids: &[],
                ignore_ids: &["group:g-fail".to_string()],
                reason: Some("intentional test conflict"),
                dry_run: false,
            },
            true,
            OutputFormat::Json,
        )
        .unwrap();
        let db = Database::open_read_only(&db_path).unwrap();
        let ignored_row = db.get_journal_entry(failed_conflict_id).unwrap().unwrap();
        assert_eq!(ignored_row.state, "ignored");
        assert!(ignored_row
            .error_message
            .as_deref()
            .unwrap_or("")
            .contains("intentional test conflict"));
        // Verify range & comma target parsing
        let parsed = parse_journal_target_specs(
            &db,
            &["#1,3-5".to_string(), "4".to_string()],
        )
        .unwrap();
        assert_eq!(parsed, vec![(1, true), (3, false), (4, false), (5, false)]);
        assert!(db
            .list_journal_entries(&JournalFilter {
                op_type: None,
                state: None,
                incomplete_only: true,
                limit: None,
            })
            .unwrap()
            .is_empty());
    }

    #[test]
    fn db_backup_mirror_and_restore_work_with_read_only_protection() {
        let dir = tempfile::tempdir().unwrap();
        let managed_root = dir.path().join("managed_nas");
        let ro_root = dir.path().join("external_ro");
        std::fs::create_dir_all(&managed_root).unwrap();
        std::fs::create_dir_all(&ro_root).unwrap();

        let db_path = dir.path().join("prod.db");
        let cfg_path = dir.path().join("wing-photovault.toml");
        let cfg = Config {
            host: wing_photovault_core::config::HostConfig {
                id: "ikaros".into(),
                name: "Ikaros".into(),
            },
            general: wing_photovault_core::config::GeneralConfig {
                db_path: db_path.clone(),
                ..Default::default()
            },
            storages: vec![
                StorageConfig {
                    id: "nas_managed".into(),
                    root: managed_root.clone(),
                    media: MediaType::Nas,
                    tier: StorageTier::Backup,
                    access_mode: AccessMode::Managed,
                    backup_mode: BackupMode::Managed,
                    failure_domain: Some("nas-eagle".into()),
                    backup_domain: None,
                    sealed: false,
                    min_free_gb: None,
                    volume_id: None,
                    priority: None,
                    io_workers: None,
                    exclude_paths: vec![],
                },
                StorageConfig {
                    id: "nas_external".into(),
                    root: ro_root.clone(),
                    media: MediaType::Nas,
                    tier: StorageTier::Backup,
                    access_mode: AccessMode::ReadOnly,
                    backup_mode: BackupMode::External,
                    failure_domain: Some("nas-saturn".into()),
                    backup_domain: None,
                    sealed: false,
                    min_free_gb: None,
                    volume_id: None,
                    priority: None,
                    io_workers: None,
                    exclude_paths: vec![],
                },
            ],
            ..Default::default()
        };
        wing_photovault_core::config_edit::save_config_safely(&cfg_path, None, &cfg).unwrap();

        let mut db = Database::open(&db_path).unwrap();
        db.upsert_host("ikaros", "Ikaros", "windows").unwrap();
        for s in &cfg.storages {
            db.upsert_storage(s, "ikaros", StorageStatus::Online)
                .unwrap();
        }
        let run_id = db.start_scan_run("nas_managed", "full").unwrap();
        db.upsert_scanned_batch(
            &[UpsertFileInput {
                storage_id: "nas_managed".into(),
                rel_path: "2026/IMG_9999.CR3".into(),
                file_name: "IMG_9999.CR3".into(),
                file_stem: "IMG_9999".into(),
                ext: ".cr3".into(),
                byte_size: 4096,
                mtime_ns: 100,
                ctime_ns: None,
                media_kind: wing_photovault_core::model::MediaKind::Raw,
                format: "cr3".into(),
                role: FileRole::Backup,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: "snap_hash_9999".into(),
                partial_hash: None,
                metadata: None,
            }],
            run_id,
        )
        .unwrap();
        drop(db);

        // 1. Explicit read_only/external mirror target MUST fail closed
        let err = cmd_db_backup(
            &cfg_path,
            DbBackupOpts {
                output: None,
                keep: 5,
                mirror: true,
                mirror_storage: Some("nas_external"),
                dry_run: false,
            },
            OutputFormat::Json,
        );
        assert!(err.is_err());
        assert!(!ro_root.join(META_BACKUP_DIR_NAME).exists());

        // 2. Dry-run must not write anything
        let snap_out = dir.path().join("snap.db");
        cmd_db_backup(
            &cfg_path,
            DbBackupOpts {
                output: Some(&snap_out),
                keep: 5,
                mirror: true,
                mirror_storage: None,
                dry_run: true,
            },
            OutputFormat::Json,
        )
        .unwrap();
        assert!(!snap_out.exists());
        assert!(!managed_root.join(META_BACKUP_DIR_NAME).exists());

        // 3. Real db-backup with separate-domain mirror succeeds
        cmd_db_backup(
            &cfg_path,
            DbBackupOpts {
                output: Some(&snap_out),
                keep: 5,
                mirror: true,
                mirror_storage: None,
                dry_run: false,
            },
            OutputFormat::Json,
        )
        .unwrap();
        assert!(snap_out.is_file());
        let meta_dir = managed_root.join(META_BACKUP_DIR_NAME);
        assert!(meta_dir.join("wing-photovault.toml").is_file());

        // 4. Corrupt snapshot MUST fail closed on db-restore
        let bad_snap = dir.path().join("corrupt.db");
        std::fs::write(&bad_snap, b"not-a-sqlite-database").unwrap();
        assert!(cmd_db_restore(
            &cfg_path,
            DbRestoreOpts {
                backup_db: &bad_snap,
                to_db: Some(&dir.path().join("restored_bad.db")),
                config_from: None,
                dry_run: false,
            },
            OutputFormat::Json,
        )
        .is_err());

        // 5. Valid db-restore recovers full catalog cleanly
        let restored_path = dir.path().join("restored.db");
        cmd_db_restore(
            &cfg_path,
            DbRestoreOpts {
                backup_db: &snap_out,
                to_db: Some(&restored_path),
                config_from: None,
                dry_run: false,
            },
            OutputFormat::Json,
        )
        .unwrap();
        let restored_db = Database::open_read_only(&restored_path).unwrap();
        assert_eq!(restored_db.status().unwrap().total_assets, 1);
    }

    #[test]
    fn delete_protects_backups_enforces_last_copy_guard_and_cleans_orphans() {
        let dir = tempfile::tempdir().unwrap();
        let hot_root = dir.path().join("hot");
        let bak_root = dir.path().join("bak");
        std::fs::create_dir_all(&hot_root).unwrap();
        std::fs::create_dir_all(&bak_root).unwrap();
        let db_path = dir.path().join("test.db");
        let cfg_path = dir.path().join("wing-photovault.toml");

        let toml = format!(
            r#"[host]
id = "test-host"
name = "Test Host"

[general]
db_path = "{}"

[[storages]]
id = "ssd_hot"
root = "{}"
media = "nvme"
tier = "hot"
access_mode = "managed"

[[storages]]
id = "nas_bak"
root = "{}"
media = "nas"
tier = "backup"
access_mode = "managed"
backup_mode = "managed"
"#,
            db_path.to_string_lossy().replace('\\', "/"),
            hot_root.to_string_lossy().replace('\\', "/"),
            bak_root.to_string_lossy().replace('\\', "/"),
        );
        std::fs::write(&cfg_path, toml).unwrap();

        let p_only = hot_root.join("bad_shot.jpg");
        let p_hot_dup = hot_root.join("backed.jpg");
        let p_bak_dup = bak_root.join("backed.jpg");
        std::fs::write(&p_only, b"only-copy-bytes").unwrap();
        std::fs::write(&p_hot_dup, b"backed-up-bytes").unwrap();
        std::fs::write(&p_bak_dup, b"backed-up-bytes").unwrap();

        let cfg = Config::load(&cfg_path).unwrap();
        let mut db = Database::open(&db_path).unwrap();
        db.upsert_host("test-host", "Test Host", "windows").unwrap();
        for st in &cfg.storages {
            db.upsert_storage(st, "test-host", StorageStatus::Online).unwrap();
        }
        let r1 = db.start_scan_run("ssd_hot", "full").unwrap();
        let r2 = db.start_scan_run("nas_bak", "full").unwrap();
        db.upsert_scanned_batch(
            &[
                UpsertFileInput {
                    storage_id: "ssd_hot".into(),
                    rel_path: "bad_shot.jpg".into(),
                    file_name: "bad_shot.jpg".into(),
                    file_stem: "bad_shot".into(),
                    ext: "jpg".into(),
                    byte_size: 15,
                    mtime_ns: 1,
                    ctime_ns: None,
                    media_kind: MediaKind::Image,
                    format: "jpeg".into(),
                    role: FileRole::Original,
                    hash_algo: HashAlgorithm::Blake3,
                    hash_hex: "h_only".into(),
                    partial_hash: None,
                    metadata: None,
                },
                UpsertFileInput {
                    storage_id: "ssd_hot".into(),
                    rel_path: "backed.jpg".into(),
                    file_name: "backed.jpg".into(),
                    file_stem: "backed".into(),
                    ext: "jpg".into(),
                    byte_size: 15,
                    mtime_ns: 2,
                    ctime_ns: None,
                    media_kind: MediaKind::Image,
                    format: "jpeg".into(),
                    role: FileRole::Original,
                    hash_algo: HashAlgorithm::Blake3,
                    hash_hex: "h_backed".into(),
                    partial_hash: None,
                    metadata: None,
                },
            ],
            r1,
        )
        .unwrap();
        db.upsert_scanned_batch(
            &[UpsertFileInput {
                storage_id: "nas_bak".into(),
                rel_path: "backed.jpg".into(),
                file_name: "backed.jpg".into(),
                file_stem: "backed".into(),
                ext: "jpg".into(),
                byte_size: 15,
                mtime_ns: 2,
                ctime_ns: None,
                media_kind: MediaKind::Image,
                format: "jpeg".into(),
                role: FileRole::Backup,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: "h_backed".into(),
                partial_hash: None,
                metadata: None,
            }],
            r2,
        )
        .unwrap();
        drop(db);

        // 1. Refuses explicit trash --put on backup storage (Fail Closed)
        let mk_put = |target: &str, allow_last_copy: bool, yes: bool, dry_run: bool| TrashArgs {
            target: Some(target.into()),
            list: false,
            put: true,
            restore: None,
            restore_all: false,
            delete: None,
            clean: false,
            expired: false,
            file_ids: vec![],
            asset_ids: vec![],
            allow_last_copy,
            limit: 50,
            yes,
            dry_run,
        };
        assert!(cmd_trash(
            &cfg_path,
            &mk_put("nas_bak:backed.jpg", true, true, false),
            true,
            OutputFormat::Json,
        )
        .is_err());
        assert!(p_bak_dup.exists());

        // 2. Dry-run leaves last-copy file untouched
        cmd_trash(
            &cfg_path,
            &mk_put("ssd_hot:bad_shot.jpg", false, true, true),
            true,
            OutputFormat::Json,
        )
        .unwrap();
        assert!(p_only.exists());

        // 3. Refuses last-copy trash --put without --allow-last-copy even with --yes
        assert!(cmd_trash(
            &cfg_path,
            &mk_put("ssd_hot:bad_shot.jpg", false, true, false),
            true,
            OutputFormat::Json,
        )
        .is_err());
        assert!(p_only.exists());

        // 4. Succeeds on last copy with --allow-last-copy --yes (O(1) rename into .wing-photovault-trash/)
        cmd_trash(
            &cfg_path,
            &mk_put("ssd_hot:bad_shot.jpg", true, true, false),
            true,
            OutputFormat::Json,
        )
        .unwrap();
        assert!(!p_only.exists());

        // 4b. Restore brings it back with preserved Asset ID, then re-trash it
        let restore_args = TrashArgs {
            target: None,
            list: false,
            put: false,
            restore: Some("1".into()),
            restore_all: false,
            delete: None,
            clean: false,
            expired: false,
            file_ids: vec![],
            asset_ids: vec![],
            allow_last_copy: false,
            limit: 50,
            yes: true,
            dry_run: false,
        };
        cmd_trash(&cfg_path, &restore_args, true, OutputFormat::Json).unwrap();
        assert!(p_only.exists());

        cmd_trash(
            &cfg_path,
            &mk_put("ssd_hot:bad_shot.jpg", true, true, false),
            true,
            OutputFormat::Json,
        )
        .unwrap();
        assert!(!p_only.exists());

        // 5. Non-last copy trashes with --yes without needing --allow-last-copy, keeping backup copy intact
        cmd_trash(
            &cfg_path,
            &mk_put("ssd_hot:backed.jpg", false, true, false),
            true,
            OutputFormat::Json,
        )
        .unwrap();
        assert!(!p_hot_dup.exists());
        assert!(p_bak_dup.exists());

        // 6. Clean permanently deletes both trashed items (including LAST COPY without zombie-blocking) & cleans orphans
        let clean_args = TrashArgs {
            target: None,
            list: false,
            put: false,
            restore: None,
            restore_all: false,
            delete: None,
            clean: true,
            expired: false,
            file_ids: vec![],
            asset_ids: vec![],
            allow_last_copy: false,
            limit: 50,
            yes: true,
            dry_run: false,
        };
        cmd_trash(&cfg_path, &clean_args, true, OutputFormat::Json).unwrap();
        assert!(p_bak_dup.exists());

        let db = Database::open_read_only(&db_path).unwrap();
        let st = db.status().unwrap();
        assert_eq!(st.total_present_files, 1);
        assert_eq!(st.total_assets, 1);
        assert_eq!(st.total_contents, 1);
        let j_put = db
            .list_journal_entries(&JournalFilter {
                op_type: Some("trash_put".into()),
                state: Some("committed".into()),
                incomplete_only: false,
                limit: None,
            })
            .unwrap();
        assert_eq!(j_put.len(), 3);
        let j_del = db
            .list_journal_entries(&JournalFilter {
                op_type: Some("trash_delete".into()),
                state: Some("committed".into()),
                incomplete_only: false,
                limit: None,
            })
            .unwrap();
        assert_eq!(j_del.len(), 2);

        // Verify parse_id_spec supports single, range, and comma-separated lists and rejects invalid specs
        assert_eq!(parse_id_spec("12").unwrap(), vec![12]);
        assert_eq!(parse_id_spec("1-3,7,2-4").unwrap(), vec![1, 2, 3, 4, 7]);
        assert!(parse_id_spec("5-2").is_err());
        assert!(parse_id_spec("0").is_err());
        assert!(parse_id_spec("").is_err());
    }

    #[test]
    fn move_preserves_asset_id_protects_unbacked_and_pinned_and_supports_free_gb() {
        let dir = tempfile::tempdir().unwrap();
        let hot_root = dir.path().join("hot");
        let warm_root = dir.path().join("warm");
        let bak_root = dir.path().join("bak");
        std::fs::create_dir_all(hot_root.join("2024/2024_01_01")).unwrap();
        std::fs::create_dir_all(hot_root.join("2025/2025_06_01")).unwrap();
        std::fs::create_dir_all(&warm_root).unwrap();
        std::fs::create_dir_all(&bak_root).unwrap();
        let db_path = dir.path().join("test.db");
        let cfg_path = dir.path().join("wing-photovault.toml");

        let toml = format!(
            r#"[host]
id = "test-host"
name = "Test Host"

[general]
db_path = "{}"

[[storages]]
id = "ssd_hot"
root = "{}"
media = "nvme"
tier = "hot"
access_mode = "managed"

[[storages]]
id = "ssd_warm"
root = "{}"
media = "ssd"
tier = "warm"
access_mode = "managed"

[[storages]]
id = "nas_bak"
root = "{}"
media = "nas"
tier = "backup"
access_mode = "managed"
backup_mode = "managed"
"#,
            db_path.to_string_lossy().replace('\\', "/"),
            hot_root.to_string_lossy().replace('\\', "/"),
            warm_root.to_string_lossy().replace('\\', "/"),
            bak_root.to_string_lossy().replace('\\', "/"),
        );
        std::fs::write(&cfg_path, toml).unwrap();

        let p_old_backed = hot_root.join("2024/2024_01_01/old.jpg");
        let p_old_pinned = hot_root.join("2024/2024_01_01/pinned.jpg");
        let p_new_unbacked = hot_root.join("2025/2025_06_01/unbacked.jpg");
        std::fs::write(&p_old_backed, b"old-backed-photo").unwrap();
        std::fs::write(&p_old_pinned, b"old-pinned-photo").unwrap();
        std::fs::write(&p_new_unbacked, b"new-unbacked-pic").unwrap();

        let h_old = wing_photovault_core::hashing::hash_file(
            &p_old_backed,
            HashAlgorithm::Blake3,
            false,
        )
        .unwrap()
        .hash_hex;
        let h_pin = wing_photovault_core::hashing::hash_file(
            &p_old_pinned,
            HashAlgorithm::Blake3,
            false,
        )
        .unwrap()
        .hash_hex;
        let h_unb = wing_photovault_core::hashing::hash_file(
            &p_new_unbacked,
            HashAlgorithm::Blake3,
            false,
        )
        .unwrap()
        .hash_hex;

        let cfg = Config::load(&cfg_path).unwrap();
        let mut db = Database::open(&db_path).unwrap();
        db.upsert_host("test-host", "Test Host", "windows").unwrap();
        for st in &cfg.storages {
            db.upsert_storage(st, "test-host", StorageStatus::Online).unwrap();
        }
        let r_hot = db.start_scan_run("ssd_hot", "full").unwrap();
        let r_bak = db.start_scan_run("nas_bak", "full").unwrap();
        let mk_meta = |ts: &str| {
            Some(wing_photovault_core::model::ExtractedMetadata {
                extractor: "native".into(),
                captured_at: Some(ts.into()),
                ..Default::default()
            })
        };
        db.upsert_scanned_batch(
            &[
                UpsertFileInput {
                    storage_id: "ssd_hot".into(),
                    rel_path: "2024/2024_01_01/old.jpg".into(),
                    file_name: "old.jpg".into(),
                    file_stem: "old".into(),
                    ext: "jpg".into(),
                    byte_size: 16,
                    mtime_ns: 1,
                    ctime_ns: None,
                    media_kind: MediaKind::Image,
                    format: "jpeg".into(),
                    role: FileRole::Original,
                    hash_algo: HashAlgorithm::Blake3,
                    hash_hex: h_old.clone(),
                    partial_hash: None,
                    metadata: mk_meta("2024-01-01T10:00:00"),
                },
                UpsertFileInput {
                    storage_id: "ssd_hot".into(),
                    rel_path: "2024/2024_01_01/pinned.jpg".into(),
                    file_name: "pinned.jpg".into(),
                    file_stem: "pinned".into(),
                    ext: "jpg".into(),
                    byte_size: 16,
                    mtime_ns: 2,
                    ctime_ns: None,
                    media_kind: MediaKind::Image,
                    format: "jpeg".into(),
                    role: FileRole::Original,
                    hash_algo: HashAlgorithm::Blake3,
                    hash_hex: h_pin.clone(),
                    partial_hash: None,
                    metadata: mk_meta("2024-01-01T10:01:00"),
                },
                UpsertFileInput {
                    storage_id: "ssd_hot".into(),
                    rel_path: "2025/2025_06_01/unbacked.jpg".into(),
                    file_name: "unbacked.jpg".into(),
                    file_stem: "unbacked".into(),
                    ext: "jpg".into(),
                    byte_size: 16,
                    mtime_ns: 3,
                    ctime_ns: None,
                    media_kind: MediaKind::Image,
                    format: "jpeg".into(),
                    role: FileRole::Original,
                    hash_algo: HashAlgorithm::Blake3,
                    hash_hex: h_unb,
                    partial_hash: None,
                    metadata: mk_meta("2025-06-01T10:00:00"),
                },
            ],
            r_hot,
        )
        .unwrap();
        // Back up old.jpg and pinned.jpg on nas_bak (unbacked.jpg has NO backup)
        db.upsert_scanned_batch(
            &[
                UpsertFileInput {
                    storage_id: "nas_bak".into(),
                    rel_path: "2024/2024_01_01/old.jpg".into(),
                    file_name: "old.jpg".into(),
                    file_stem: "old".into(),
                    ext: "jpg".into(),
                    byte_size: 16,
                    mtime_ns: 1,
                    ctime_ns: None,
                    media_kind: MediaKind::Image,
                    format: "jpeg".into(),
                    role: FileRole::Backup,
                    hash_algo: HashAlgorithm::Blake3,
                    hash_hex: h_old,
                    partial_hash: None,
                    metadata: mk_meta("2024-01-01T10:00:00"),
                },
                UpsertFileInput {
                    storage_id: "nas_bak".into(),
                    rel_path: "2024/2024_01_01/pinned.jpg".into(),
                    file_name: "pinned.jpg".into(),
                    file_stem: "pinned".into(),
                    ext: "jpg".into(),
                    byte_size: 16,
                    mtime_ns: 2,
                    ctime_ns: None,
                    media_kind: MediaKind::Image,
                    format: "jpeg".into(),
                    role: FileRole::Backup,
                    hash_algo: HashAlgorithm::Blake3,
                    hash_hex: h_pin,
                    partial_hash: None,
                    metadata: mk_meta("2024-01-01T10:01:00"),
                },
            ],
            r_bak,
        )
        .unwrap();

        // Record original Asset ID of old.jpg and pin pinned.jpg
        let old_rows = db
            .find(&FindFilter {
                storage_id: Some("ssd_hot".into()),
                path_contains: Some("old.jpg".into()),
                ..Default::default()
            })
            .unwrap();
        let orig_old_asset_id = old_rows[0].asset_id.unwrap();
        let pin_rows = db
            .find(&FindFilter {
                storage_id: Some("ssd_hot".into()),
                path_contains: Some("pinned.jpg".into()),
                ..Default::default()
            })
            .unwrap();
        db.set_asset_hot_pinned(&[pin_rows[0].asset_id.unwrap()], true)
            .unwrap();
        drop(db);

        // 1. Refuse moving to/from backup tier
        assert!(cmd_move(
            &cfg_path,
            MoveOpts {
                from_storage_id: "ssd_hot",
                to_storage_id: Some("nas_bak"),
                list_folders: false,
                path_prefix: Some("2024/2024_01_01"),
                year: None,
                from_date: None,
                to_date: None,
                older_than_days: None,
                free_gb: None,
                allow_unbacked: false,
                include_pinned: false,
                workers_override: Some(2),
                yes: true,
                dry_run: false,
                quiet: true,
            },
            OutputFormat::Json,
        )
        .is_err());

        // 2. Move with --free-gb 0.000001 (oldest-first): moves ONLY old.jpg; protects pinned.jpg and unbacked.jpg!
        cmd_move(
            &cfg_path,
            MoveOpts {
                from_storage_id: "ssd_hot",
                to_storage_id: Some("ssd_warm"),
                list_folders: false,
                path_prefix: None,
                year: None,
                from_date: None,
                to_date: None,
                older_than_days: None,
                free_gb: Some(0.000_001),
                allow_unbacked: false,
                include_pinned: false,
                workers_override: Some(2),
                yes: true,
                dry_run: false,
                quiet: true,
            },
            OutputFormat::Json,
        )
        .unwrap();

        assert!(!p_old_backed.exists());
        assert!(warm_root.join("2024/2024_01_01/old.jpg").exists());
        assert!(p_old_pinned.exists()); // hot_pinned protected!
        assert!(p_new_unbacked.exists()); // unbacked protected!

        // Verify Asset ID was strictly preserved on ssd_warm and journal committed
        let db = Database::open_read_only(&db_path).unwrap();
        let moved_rows = db
            .find(&FindFilter {
                storage_id: Some("ssd_warm".into()),
                path_contains: Some("old.jpg".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(moved_rows.len(), 1);
        assert_eq!(moved_rows[0].asset_id, Some(orig_old_asset_id));
        let j = db
            .list_journal_entries(&JournalFilter {
                op_type: Some("move".into()),
                state: Some("committed".into()),
                incomplete_only: false,
                limit: None,
            })
            .unwrap();
        assert_eq!(j.len(), 1);
    }

    #[test]
    fn resolve_conflict_use_backup_and_rename_src_preserve_invariants() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("vault.db");
        let cfg_path = tmp.path().join("wing-photovault.toml");
        let hot_root = tmp.path().join("hot");
        let bak_root = tmp.path().join("bak");
        let q_root = tmp.path().join("quarantine");
        std::fs::create_dir_all(hot_root.join("2017/2017_12_24")).unwrap();
        std::fs::create_dir_all(bak_root.join("2017/2017_12_24")).unwrap();

        let p_hot_cr2 = hot_root.join("2017/2017_12_24/IMG_1044.CR2");
        let p_bak_cr2 = bak_root.join("2017/2017_12_24/IMG_1044.CR2");
        let p_hot_jpg = hot_root.join("2017/2017_12_24/IMG_1047.JPG");
        let p_bak_jpg = bak_root.join("2017/2017_12_24/IMG_1047.JPG");

        std::fs::write(&p_hot_cr2, b"picasa-small-cr2").unwrap();
        std::fs::write(&p_bak_cr2, b"full-original-29mb-cr2-content").unwrap();
        std::fs::write(&p_hot_jpg, b"picasa-small-jpg").unwrap();
        std::fs::write(&p_bak_jpg, b"full-original-9mb-jpg-content").unwrap();

        let cfg_text = format!(
            r#"[general]
db_path = "{}"

[host]
id = "h1"
name = "TestHost"

[[storages]]
id = "hdd_archive"
root = "{}"
media = "hdd"
tier = "archive"
access_mode = "managed"
backup_mode = "none"
failure_domain = "local"

[[storages]]
id = "nas_bak"
root = "{}"
media = "nas"
tier = "backup"
access_mode = "read_only"
backup_mode = "external"
failure_domain = "nas"

[[storages]]
id = "q_local"
root = "{}"
media = "ssd"
tier = "quarantine"
access_mode = "managed"
backup_mode = "none"
failure_domain = "local"
"#,
            db_path.display().to_string().replace('\\', "\\\\"),
            hot_root.display().to_string().replace('\\', "\\\\"),
            bak_root.display().to_string().replace('\\', "\\\\"),
            q_root.display().to_string().replace('\\', "\\\\"),
        );
        std::fs::write(&cfg_path, cfg_text).unwrap();
        std::fs::create_dir_all(&q_root).unwrap();

        cmd_init(&cfg_path, false, OutputFormat::Json).unwrap();
        cmd_scan(
            &cfg_path,
            ScanOpts {
                storage_filter: None,
                full: true,
                export_jsonl: false,
                cooldown_every: 0,
                cooldown_secs: 0,
                max_files: None,
                quiet: true,
                format: OutputFormat::Json,
            },
        )
        .unwrap();

        // Insert a failed conflict journal entry for IMG_1044.CR2 and IMG_1047.JPG
        let db = Database::open(&db_path).unwrap();
        let bak_cr2_detail = db
            .get_file_conflict_detail("nas_bak", "2017/2017_12_24/IMG_1044.CR2")
            .unwrap()
            .unwrap();
        let hot_jpg_detail = db
            .get_file_conflict_detail("hdd_archive", "2017/2017_12_24/IMG_1047.JPG")
            .unwrap()
            .unwrap();
        let jid_cr2 = db
            .insert_journal_entry(&JournalEntryInput {
                op_group_id: "g-conf".into(),
                op_type: "backup".into(),
                state: "failed".into(),
                host_id: Some("h1".into()),
                asset_id: None,
                file_id: None,
                src_storage_id: Some("hdd_archive".into()),
                src_rel_path: Some("2017/2017_12_24/IMG_1044.CR2".into()),
                dst_storage_id: Some("nas_bak".into()),
                dst_rel_path: Some("2017/2017_12_24/IMG_1044.CR2".into()),
                expected_algo: Some("blake3".into()),
                expected_hash: None,
                actual_hash: None,
                byte_size: Some(16),
                error_message: Some("destination exists with different size/content".into()),
            })
            .unwrap();
        let jid_jpg = db
            .insert_journal_entry(&JournalEntryInput {
                op_group_id: "g-conf".into(),
                op_type: "backup".into(),
                state: "failed".into(),
                host_id: Some("h1".into()),
                asset_id: None,
                file_id: None,
                src_storage_id: Some("hdd_archive".into()),
                src_rel_path: Some("2017/2017_12_24/IMG_1047.JPG".into()),
                dst_storage_id: Some("nas_bak".into()),
                dst_rel_path: Some("2017/2017_12_24/IMG_1047.JPG".into()),
                expected_algo: Some("blake3".into()),
                expected_hash: None,
                actual_hash: None,
                byte_size: Some(16),
                error_message: Some("destination exists with different size/content".into()),
            })
            .unwrap();
        drop(db);

        // 1. Fail Closed: refusing to mutate read_only backup storage as --storage
        let ro_err = cmd_resolve_conflict(
            &cfg_path,
            &ResolveConflictArgs {
                journal_id: None,
                storage: Some("nas_bak".into()),
                path: Some("2017/2017_12_24/IMG_1044.CR2".into()),
                path_prefix: None,
                all: false,
                from: Some("hdd_archive".into()),
                mode: ResolveConflictMode::UseBackup,
                suffix: "_conflict".into(),
                quarantine_to: None,
                allow_larger_src: false,
                limit: 30,
                dry_run: false,
                yes: true,
            },
            true,
            OutputFormat::Json,
        );
        assert!(ro_err.is_err());

        // 2. Dry-run use-backup must NOT mutate disk or DB
        cmd_resolve_conflict(
            &cfg_path,
            &ResolveConflictArgs {
                journal_id: Some(jid_cr2),
                storage: None,
                path: None,
                path_prefix: None,
                all: false,
                from: None,
                mode: ResolveConflictMode::UseBackup,
                suffix: "_conflict".into(),
                quarantine_to: None,
                allow_larger_src: false,
                limit: 30,
                dry_run: true,
                yes: true,
            },
            true,
            OutputFormat::Json,
        )
        .unwrap();
        assert_eq!(std::fs::read(&p_hot_cr2).unwrap(), b"picasa-small-cr2");

        // 3. Apply use-backup: old src is quarantined, src is replaced with backup original, journal resolved
        cmd_resolve_conflict(
            &cfg_path,
            &ResolveConflictArgs {
                journal_id: Some(jid_cr2),
                storage: None,
                path: None,
                path_prefix: None,
                all: false,
                from: None,
                mode: ResolveConflictMode::UseBackup,
                suffix: "_conflict".into(),
                quarantine_to: None,
                allow_larger_src: false,
                limit: 30,
                dry_run: false,
                yes: true,
            },
            true,
            OutputFormat::Json,
        )
        .unwrap();
        assert_eq!(
            std::fs::read(&p_hot_cr2).unwrap(),
            b"full-original-29mb-cr2-content"
        );
        assert_eq!(
            std::fs::read(&p_bak_cr2).unwrap(),
            b"full-original-29mb-cr2-content"
        );
        let db = Database::open_read_only(&db_path).unwrap();
        let replaced = db
            .get_file_conflict_detail("hdd_archive", "2017/2017_12_24/IMG_1044.CR2")
            .unwrap()
            .unwrap();
        assert_eq!(replaced.content_id, bak_cr2_detail.content_id);
        assert_eq!(replaced.asset_id, bak_cr2_detail.asset_id);
        assert_eq!(
            db.get_journal_entry(jid_cr2).unwrap().unwrap().state,
            "resolved"
        );
        let qrecs = db.list_quarantine_records(true, None).unwrap();
        assert_eq!(qrecs.len(), 1);
        assert_eq!(
            std::fs::read(&qrecs[0].quarantine_path).unwrap(),
            b"picasa-small-cr2"
        );
        let qid_str = qrecs[0].id.to_string();
        drop(db);

        // 3b. Regression guard: moving the replaced quarantined file to trash and cleaning trash
        //     must succeed without `--allow-last-copy` AND MUST NOT delete or corrupt the healthy
        //     restored `files` row at `hdd_archive:/2017/2017_12_24/IMG_1044.CR2`!
        cmd_quarantine_to_trash(
            &cfg_path,
            Some(&qid_str),
            false,
            false,
            false,
            true,
            true,
            OutputFormat::Json,
        )
        .unwrap();
        cmd_trash(
            &cfg_path,
            &TrashArgs {
                target: None,
                list: false,
                put: false,
                restore: None,
                restore_all: false,
                delete: None,
                clean: true,
                expired: false,
                file_ids: vec![],
                asset_ids: vec![],
                allow_last_copy: false,
                limit: 100,
                yes: true,
                dry_run: false,
            },
            true,
            OutputFormat::Json,
        )
        .unwrap();
        assert_eq!(
            std::fs::read(&p_hot_cr2).unwrap(),
            b"full-original-29mb-cr2-content"
        );
        let db = Database::open_read_only(&db_path).unwrap();
        let still_present = db
            .get_file_conflict_detail("hdd_archive", "2017/2017_12_24/IMG_1044.CR2")
            .unwrap()
            .expect("restored healthy files row must remain in DB after trash --clean");
        assert_eq!(still_present.presence, "present");
        assert_eq!(still_present.role, "original");
        assert_eq!(still_present.content_id, bak_cr2_detail.content_id);
        drop(db);

        // 4. Apply rename-src: IMG_1047.JPG -> IMG_1047_picasa.JPG on disk + DB (preserving file_id & asset_id)
        cmd_resolve_conflict(
            &cfg_path,
            &ResolveConflictArgs {
                journal_id: Some(jid_jpg),
                storage: None,
                path: None,
                path_prefix: None,
                all: false,
                from: None,
                mode: ResolveConflictMode::Rename,
                suffix: "_picasa".into(),
                quarantine_to: None,
                allow_larger_src: false,
                limit: 30,
                dry_run: false,
                yes: true,
            },
            true,
            OutputFormat::Json,
        )
        .unwrap();
        assert!(!p_hot_jpg.exists());
        let p_hot_jpg_renamed = hot_root.join("2017/2017_12_24/IMG_1047_picasa.JPG");
        assert_eq!(std::fs::read(&p_hot_jpg_renamed).unwrap(), b"picasa-small-jpg");
        let db = Database::open_read_only(&db_path).unwrap();
        let renamed = db
            .get_file_conflict_detail("hdd_archive", "2017/2017_12_24/IMG_1047_picasa.JPG")
            .unwrap()
            .unwrap();
        assert_eq!(renamed.file_id, hot_jpg_detail.file_id);
        assert_eq!(renamed.asset_id, hot_jpg_detail.asset_id);
        assert_eq!(
            db.get_journal_entry(jid_jpg).unwrap().unwrap().state,
            "resolved"
        );
        drop(db);

        // 5. Batch mode with `--path "2018/*"`: replaces src < dst, skips src >= dst (Fail Closed)
        std::fs::create_dir_all(hot_root.join("2018/2018_01_01")).unwrap();
        std::fs::create_dir_all(bak_root.join("2018/2018_01_01")).unwrap();
        let p_hot_small = hot_root.join("2018/2018_01_01/A.JPG");
        let p_bak_big = bak_root.join("2018/2018_01_01/A.JPG");
        let p_hot_bigger = hot_root.join("2018/2018_01_01/B.JPG");
        let p_bak_smaller = bak_root.join("2018/2018_01_01/B.JPG");
        std::fs::write(&p_hot_small, b"small").unwrap();
        std::fs::write(&p_bak_big, b"much-larger-original-A").unwrap();
        std::fs::write(&p_hot_bigger, b"larger-src-B-must-not-be-overwritten").unwrap();
        std::fs::write(&p_bak_smaller, b"tiny-bak").unwrap();

        cmd_scan(
            &cfg_path,
            ScanOpts {
                storage_filter: None,
                full: true,
                export_jsonl: false,
                cooldown_every: 0,
                cooldown_secs: 0,
                max_files: None,
                quiet: true,
                format: OutputFormat::Json,
            },
        )
        .unwrap();

        cmd_resolve_conflict(
            &cfg_path,
            &ResolveConflictArgs {
                journal_id: None,
                storage: Some("hdd_archive".into()),
                path: Some("2018/*".into()),
                path_prefix: None,
                all: false,
                from: Some("nas_bak".into()),
                mode: ResolveConflictMode::UseBackup,
                suffix: "_conflict".into(),
                quarantine_to: None,
                allow_larger_src: false,
                limit: 30,
                dry_run: false,
                yes: true,
            },
            true,
            OutputFormat::Json,
        )
        .unwrap();

        // A.JPG (src < dst) was replaced with backup original; B.JPG (src > dst) was protected!
        assert_eq!(std::fs::read(&p_hot_small).unwrap(), b"much-larger-original-A");
        assert_eq!(
            std::fs::read(&p_hot_bigger).unwrap(),
            b"larger-src-B-must-not-be-overwritten"
        );
    }

    #[test]
    fn cli_v2_target_parser_and_subcommand_inference_work() {
        let storages = vec![
            StorageConfig {
                id: "hdd_archive_f".into(),
                root: PathBuf::from(r"F:\Photos"),
                media: MediaType::Hdd,
                tier: StorageTier::Archive,
                access_mode: AccessMode::Managed,
                backup_mode: BackupMode::None,
                failure_domain: Some("local".into()),
                backup_domain: None,
                sealed: false,
                min_free_gb: None,
                volume_id: None,
                priority: Some(20),
                io_workers: None,
                exclude_paths: vec![],
            },
            StorageConfig {
                id: "ssd_hot_j".into(),
                root: PathBuf::from(r"J:\Photos"),
                media: MediaType::Ssd,
                tier: StorageTier::Hot,
                access_mode: AccessMode::Managed,
                backup_mode: BackupMode::None,
                failure_domain: Some("local".into()),
                backup_domain: None,
                sealed: false,
                min_free_gb: None,
                volume_id: None,
                priority: Some(10),
                io_workers: None,
                exclude_paths: vec![],
            },
        ];

        assert_eq!(
            parse_storage_target("hdd_archive_f", &storages).unwrap(),
            ("hdd_archive_f".to_string(), None)
        );
        assert_eq!(
            parse_storage_target("hdd_archive_f:2017/2017_12_24/IMG_1044.CR2", &storages).unwrap(),
            (
                "hdd_archive_f".to_string(),
                Some("2017/2017_12_24/IMG_1044.CR2".to_string())
            )
        );
        assert_eq!(
            parse_storage_target(r"hdd_archive_f:/2017\2017_12_24/", &storages).unwrap(),
            (
                "hdd_archive_f".to_string(),
                Some("2017/2017_12_24/".to_string())
            )
        );
        // Windows drive letter must be rejected cleanly (not misread as storage ID 'F')
        assert!(parse_storage_target(r"F:\Photos\2017", &storages).is_err());
        // Unknown storage ID must fail closed
        assert!(parse_storage_target("unknown_st:2017/", &storages).is_err());

        // Subcommand prefix inference + safe short options (`-n`, `-c`, `-q`)
        let parsed = Cli::try_parse_from([
            "wingpv",
            "-q",
            "f",
            "hdd_archive_f:2017/",
            "--since",
            "2017-01-01",
            "--until",
            "2017-12-31",
            "--ext",
            "cr2",
            "-n",
        ])
        .unwrap();
        assert!(parsed.quiet);
        match parsed.command {
            Commands::Find(args) => {
                assert_eq!(args.target.as_deref(), Some("hdd_archive_f:2017/"));
                assert_eq!(args.since.as_deref(), Some("2017-01-01"));
                assert_eq!(args.until.as_deref(), Some("2017-12-31"));
                assert_eq!(args.ext.as_deref(), Some("cr2"));
                assert!(args.dry_run);
            }
            other => panic!("expected Find, got {other:?}"),
        }

        // Ambiguous prefix (`d` -> delete / duplicates / db-backup / db-restore) must fail closed
        assert!(Cli::try_parse_from(["wingpv", "d"]).is_err());

        // `-y` must NOT be accepted on `--yes` (dangerous confirmation bypass stays long-only)
        assert!(Cli::try_parse_from(["wingpv", "trash", "-y"]).is_err());
    }

    #[test]
    fn step_c2_cli_commands_parse_and_abbreviate_cleanly() {
        // conflict (`co`)
        let c = Cli::try_parse_from(["wingpv", "co", "hdd_archive_f:2017/", "--resolve", "use-backup", "-n"])
            .unwrap();
        match c.command {
            Commands::Conflict(args) => {
                assert_eq!(args.target.as_deref(), Some("hdd_archive_f:2017/"));
                assert_eq!(args.resolve, Some(ResolveConflictMode::UseBackup));
                assert!(args.dry_run);
            }
            other => panic!("expected Conflict, got {other:?}"),
        }

        // derivatives (`der`)
        let d = Cli::try_parse_from(["wingpv", "der", "hdd_archive_f:2017/", "--candidates", "--year", "2017"])
            .unwrap();
        match d.command {
            Commands::Derivatives(args) => {
                assert_eq!(args.target.as_deref(), Some("hdd_archive_f:2017/"));
                assert!(args.candidates);
                assert_eq!(args.year, Some(2017));
            }
            other => panic!("expected Derivatives, got {other:?}"),
        }

        // duplicates (`dup`) with `--quarantine -n`
        let dup = Cli::try_parse_from(["wingpv", "dup", "hdd_archive_f", "--quarantine", "-n"]).unwrap();
        match dup.command {
            Commands::Duplicates { target, quarantine, dry_run, .. } => {
                assert_eq!(target.as_deref(), Some("hdd_archive_f"));
                assert!(quarantine);
                assert!(dry_run);
            }
            other => panic!("expected Duplicates, got {other:?}"),
        }

        // quarantine (`q`) with `--restore`
        let q = Cli::try_parse_from(["wingpv", "q", "--restore", "42", "-n"]).unwrap();
        match q.command {
            Commands::Quarantine { restore, dry_run, .. } => {
                assert_eq!(restore.as_deref(), Some("42"));
                assert!(dry_run);
            }
            other => panic!("expected Quarantine, got {other:?}"),
        }

        // quarantine (`q`) with `--trash` range/comma
        let qt = Cli::try_parse_from(["wingpv", "q", "--trash", "1-5,10", "-n"]).unwrap();
        match qt.command {
            Commands::Quarantine { trash, dry_run, .. } => {
                assert_eq!(trash.as_deref(), Some("1-5,10"));
                assert!(dry_run);
            }
            other => panic!("expected Quarantine, got {other:?}"),
        }

        // trash (`tr`) with `--put`, `--delete`, `--clean --expired`
        let tr = Cli::try_parse_from(["wingpv", "tr", "--clean", "--expired", "-n"]).unwrap();
        match tr.command {
            Commands::Trash(args) => {
                assert!(args.clean);
                assert!(args.expired);
                assert!(args.dry_run);
            }
            other => panic!("expected Trash, got {other:?}"),
        }

        // journal (`j`) with `--resolve-failed -n`
        let j = Cli::try_parse_from(["wingpv", "j", "--resolve-failed", "-n"]).unwrap();
        match j.command {
            Commands::Journal { resolve_failed, dry_run, .. } => {
                assert!(resolve_failed);
                assert!(dry_run);
            }
            other => panic!("expected Journal, got {other:?}"),
        }

        // missing (`mi`) with `--prune -n`
        let m = Cli::try_parse_from(["wingpv", "mi", "hdd_archive_f:._", "--prune", "-n"]).unwrap();
        match m.command {
            Commands::Missing { target, prune, dry_run, .. } => {
                assert_eq!(target.as_deref(), Some("hdd_archive_f:._"));
                assert!(prune);
                assert!(dry_run);
            }
            other => panic!("expected Missing, got {other:?}"),
        }

        // Step C-3: import (`im`, unambiguous after Step C-5) & backup (`ba`) with merged options
        let im = Cli::try_parse_from([
            "wingpv",
            "im",
            r"L:\DCIM",
            "--to",
            "ssd_hot_j",
            "--event",
            "Tsuiki",
            "--layout",
            "YYYY-MM-DD",
            "--no-camera-dir",
            "--no-sidecars",
            "--workers",
            "8",
            "-n",
        ])
        .unwrap();
        match im.command {
            Commands::Import(args) => {
                assert_eq!(args.to.as_deref(), Some("ssd_hot_j"));
                assert_eq!(args.event.as_deref(), Some("Tsuiki"));
                assert_eq!(args.layout, "YYYY-MM-DD");
                assert!(args.no_camera_dir);
                assert!(args.no_sidecars);
                assert_eq!(args.workers, Some(8));
                assert!(args.dry_run);
            }
            other => panic!("expected Import, got {other:?}"),
        }

        let ba = Cli::try_parse_from([
            "wingpv",
            "ba",
            "ssd_hot_j:2026/",
            "--to",
            "nas_backup",
            "--skip-exported",
            "--no-sidecars",
            "--limit",
            "100",
            "--cooldown-every",
            "50",
            "--cooldown-secs",
            "5",
            "-n",
        ])
        .unwrap();
        match ba.command {
            Commands::Backup(args) => {
                assert_eq!(args.target.as_deref(), Some("ssd_hot_j:2026/"));
                assert_eq!(args.to.as_deref(), Some("nas_backup"));
                assert!(args.skip_exported);
                assert!(args.no_sidecars);
                assert_eq!(args.limit, 100);
                assert_eq!(args.cooldown_every, 50);
                assert_eq!(args.cooldown_secs, 5);
                assert!(args.dry_run);
            }
            other => panic!("expected Backup, got {other:?}"),
        }

        // Batch A: duplicates supports `<storage>:<path>` + `--path`, and redundant `--storage`/`--from` are removed
        let dup_p = Cli::try_parse_from([
            "wingpv",
            "dup",
            "hdd_archive_f:2017/",
            "--path",
            "2017_05",
            "--quarantine",
            "-n",
        ])
        .unwrap();
        match dup_p.command {
            Commands::Duplicates {
                target,
                path,
                quarantine,
                dry_run,
                ..
            } => {
                assert_eq!(target.as_deref(), Some("hdd_archive_f:2017/"));
                assert_eq!(path.as_deref(), Some("2017_05"));
                assert!(quarantine);
                assert!(dry_run);
            }
            other => panic!("expected Duplicates, got {other:?}"),
        }
        assert!(Cli::try_parse_from(["wingpv", "dup", "--storage", "hdd_archive_f"]).is_err());
        assert!(Cli::try_parse_from(["wingpv", "scan", "--storage", "hdd_archive_f"]).is_err());
        assert!(Cli::try_parse_from(["wingpv", "backup", "--from", "ssd_hot_j"]).is_err());

        // Removed redundant commands must be rejected cleanly
        assert!(Cli::try_parse_from(["wingpv", "ingest", r"L:\DCIM"]).is_err());
        assert!(Cli::try_parse_from(["wingpv", "sync-backup", "--to", "nas"]).is_err());

        // Step C-4: stats nested subcommands (`storage` / `gear` / `photos`) + abbreviations
        let st_summary = Cli::try_parse_from(["wingpv", "stats", "--percent"]).unwrap();
        match st_summary.command {
            Commands::Stats(args) => {
                assert!(args.subcommand.is_none());
                assert!(args.percent);
            }
            other => panic!("expected Stats, got {other:?}"),
        }

        let st_storage = Cli::try_parse_from([
            "wingpv",
            "stats",
            "s",
            "--coverage",
            "--coverage-metric",
            "bytes",
            "--export-svg",
            "cov.svg",
        ])
        .unwrap();
        match st_storage.command {
            Commands::Stats(args) => match args.subcommand {
                Some(StatsSubcommand::Storage {
                    coverage,
                    coverage_metric,
                    export_svg,
                    ..
                }) => {
                    assert!(coverage);
                    assert_eq!(coverage_metric, CoverageMetric::Bytes);
                    assert_eq!(export_svg.as_deref(), Some(Path::new("cov.svg")));
                }
                other => panic!("expected StatsSubcommand::Storage, got {other:?}"),
            },
            other => panic!("expected Stats, got {other:?}"),
        }

        let st_gear = Cli::try_parse_from([
            "wingpv",
            "stats",
            "g",
            "--history",
            "--cost",
            "--split-extenders",
            "--year",
            "2025",
            "--export-svg",
            "gear.svg",
        ])
        .unwrap();
        match st_gear.command {
            Commands::Stats(args) => {
                assert_eq!(args.year.as_deref(), Some("2025"));
                match args.subcommand {
                    Some(StatsSubcommand::Gear {
                        history,
                        cost,
                        split_extenders,
                        export_svg,
                        ..
                    }) => {
                        assert!(history);
                        assert!(cost);
                        assert!(split_extenders);
                        assert_eq!(export_svg.as_deref(), Some(Path::new("gear.svg")));
                    }
                    other => panic!("expected StatsSubcommand::Gear, got {other:?}"),
                }
            }
            other => panic!("expected Stats, got {other:?}"),
        }

        let st_photos = Cli::try_parse_from([
            "wingpv",
            "stats",
            "p",
            "--by-year",
            "--focal",
            "--35mm",
            "--camera",
            "R5",
        ])
        .unwrap();
        match st_photos.command {
            Commands::Stats(args) => {
                assert_eq!(args.camera.as_deref(), Some("R5"));
                match args.subcommand {
                    Some(StatsSubcommand::Photos {
                        by_year,
                        focal,
                        focal_35mm,
                    }) => {
                        assert!(by_year);
                        assert!(focal);
                        assert!(focal_35mm);
                    }
                    other => panic!("expected StatsSubcommand::Photos, got {other:?}"),
                }
            }
            other => panic!("expected Stats, got {other:?}"),
        }

        // Step C-5: db & manifest nested subcommands + abbreviations
        let db_init = Cli::try_parse_from(["wingpv", "db", "i", "--write-config"]).unwrap();
        match db_init.command {
            Commands::Db(args) => match args.subcommand {
                DbSubcommand::Init { write_config } => assert!(write_config),
                other => panic!("expected DbSubcommand::Init, got {other:?}"),
            },
            other => panic!("expected Db, got {other:?}"),
        }

        let db_norm = Cli::try_parse_from(["wingpv", "db", "n", "-n"]).unwrap();
        match db_norm.command {
            Commands::Db(args) => match args.subcommand {
                DbSubcommand::NormalizeLenses { dry_run } => assert!(dry_run),
                other => panic!("expected DbSubcommand::NormalizeLenses, got {other:?}"),
            },
            other => panic!("expected Db, got {other:?}"),
        }

        let man_imp =
            Cli::try_parse_from(["wingpv", "man", "i", "-", "--storage", "nas_backup"]).unwrap();
        match man_imp.command {
            Commands::Manifest(args) => match args.subcommand {
                ManifestSubcommand::Import { input, storage } => {
                    assert_eq!(input, PathBuf::from("-"));
                    assert_eq!(storage.as_deref(), Some("nas_backup"));
                }
                other => panic!("expected ManifestSubcommand::Import, got {other:?}"),
            },
            other => panic!("expected Manifest, got {other:?}"),
        }

        // Old flat maintenance commands must be rejected cleanly
        assert!(Cli::try_parse_from(["wingpv", "init"]).is_err());
        assert!(Cli::try_parse_from(["wingpv", "status"]).is_err());
        assert!(Cli::try_parse_from(["wingpv", "import-manifest", "-"]).is_err());
    }

    #[test]
    fn derivatives_unlink_restores_independent_original_asset() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let root = dir.path().join("hot");
        std::fs::create_dir_all(&root).unwrap();

        let cfg_path = dir.path().join("wing-photovault.toml");
        let toml_text = format!(
            r#"[general]
db_path = "{}"
[host]
id = "host1"
name = "Host 1"
[[storages]]
id = "hot"
root = "{}"
media = "ssd"
tier = "hot"
access_mode = "managed"
backup_mode = "none"
"#,
            db_path.to_string_lossy().replace('\\', "/"),
            root.to_string_lossy().replace('\\', "/")
        );
        std::fs::write(&cfg_path, toml_text).unwrap();

        let p_raw = root.join("IMG_0001.CR3");
        std::fs::write(&p_raw, b"raw-bytes-original").unwrap();

        // Seed RAW with captured_at via manifest import so link_derivative_jpegs sees it
        let manifest1 = dir.path().join("m1.jsonl");
        let rec_raw = ScanManifestRecord {
            storage_id: "hot".into(),
            rel_path: "IMG_0001.CR3".into(),
            file_name: "IMG_0001.CR3".into(),
            file_stem: "IMG_0001".into(),
            ext: ".cr3".into(),
            byte_size: 18,
            mtime_ns: 1_700_000_000,
            ctime_ns: None,
            media_kind: MediaKind::Raw,
            format: "cr3".into(),
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: "a".repeat(64),
            partial_hash: None,
            metadata: Some(ExtractedMetadata {
                extractor: "native-exif".into(),
                captured_at: Some("2025-05-01T10:00:00".into()),
                camera_model: Some("Canon EOS R5".into()),
                ..Default::default()
            }),
        };
        std::fs::write(&manifest1, format!("{}\n", serde_json::to_string(&rec_raw).unwrap()))
            .unwrap();
        cmd_import_manifest(&cfg_path, &manifest1, Some("hot"), true, OutputFormat::Json).unwrap();

        let db = Database::open_read_only(&db_path).unwrap();
        let raw_asset_id = db
            .get_file_conflict_detail("hot", "IMG_0001.CR3")
            .unwrap()
            .unwrap()
            .asset_id
            .unwrap();
        drop(db);

        // Add a WPV_<ASSETID>_ derivative JPEG with matching captured_at and link it
        let jpg_name = format!("WPV_{raw_asset_id:06}_IMG_0001.JPG");
        let jpg_stem = format!("WPV_{raw_asset_id:06}_IMG_0001");
        let p_jpg = root.join(&jpg_name);
        std::fs::write(&p_jpg, b"exported-jpeg-bytes").unwrap();
        let rec_jpg = ScanManifestRecord {
            storage_id: "hot".into(),
            rel_path: jpg_name.clone(),
            file_name: jpg_name.clone(),
            file_stem: jpg_stem,
            ext: ".jpg".into(),
            byte_size: 19,
            mtime_ns: 1_700_000_001,
            ctime_ns: None,
            media_kind: MediaKind::Image,
            format: "jpeg".into(),
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: "b".repeat(64),
            partial_hash: None,
            metadata: Some(ExtractedMetadata {
                extractor: "native-exif".into(),
                captured_at: Some("2025-05-01T10:00:00".into()),
                camera_model: Some("Canon EOS R5".into()),
                ..Default::default()
            }),
        };
        let manifest2 = dir.path().join("m2.jsonl");
        std::fs::write(&manifest2, format!("{}\n", serde_json::to_string(&rec_jpg).unwrap()))
            .unwrap();
        cmd_import_manifest(&cfg_path, &manifest2, Some("hot"), true, OutputFormat::Json).unwrap();

        let mut db = Database::open(&db_path).unwrap();
        let link_rep = db
            .link_derivative_jpegs(&DerivativeLinkOptions {
                dry_run: false,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(link_rep.linked_files, 1);
        let linked = db
            .get_file_conflict_detail("hot", &jpg_name)
            .unwrap()
            .unwrap();
        assert_eq!(linked.role, "exported");
        assert_eq!(linked.asset_id, Some(raw_asset_id));
        drop(db);

        // 1. Dry-run unlink must not mutate DB
        cmd_derivatives_unlink(
            &cfg_path,
            Some("hot"),
            Some(&jpg_name),
            None,
            true,
            true,
            OutputFormat::Json,
        )
        .unwrap();
        let db = Database::open_read_only(&db_path).unwrap();
        let after_dry = db
            .get_file_conflict_detail("hot", &jpg_name)
            .unwrap()
            .unwrap();
        assert_eq!(after_dry.role, "exported");
        assert_eq!(after_dry.asset_id, Some(raw_asset_id));
        drop(db);

        // 2. Apply unlink: role becomes 'original' under a new independent asset_id
        cmd_derivatives_unlink(
            &cfg_path,
            Some("hot"),
            Some(&jpg_name),
            None,
            false,
            true,
            OutputFormat::Json,
        )
        .unwrap();
        let db = Database::open_read_only(&db_path).unwrap();
        let after_unlink = db
            .get_file_conflict_detail("hot", &jpg_name)
            .unwrap()
            .unwrap();
        assert_eq!(after_unlink.role, "original");
        assert!(after_unlink.asset_id.is_some());
        assert_ne!(after_unlink.asset_id, Some(raw_asset_id));
        // Disk files untouched
        assert!(p_raw.is_file());
        assert!(p_jpg.is_file());
    }

    #[test]
    fn codex_review_regressions_prefix_limits_and_journal_isolation() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let hot_root = dir.path().join("hot");
        std::fs::create_dir_all(hot_root.join("2017")).unwrap();
        std::fs::create_dir_all(hot_root.join("old/2017")).unwrap();
        std::fs::create_dir_all(hot_root.join("20170")).unwrap();

        let p_in = hot_root.join("2017/a.jpg");
        let p_nested = hot_root.join("old/2017/b.jpg");
        let p_sibling = hot_root.join("20170/c.jpg");
        std::fs::write(&p_in, b"file-a-2017").unwrap();
        std::fs::write(&p_nested, b"file-b-old-2017").unwrap();
        std::fs::write(&p_sibling, b"file-c-20170").unwrap();

        let cfg_path = dir.path().join("wing-photovault.toml");
        let toml_text = format!(
            r#"[general]
db_path = "{}"
[host]
id = "host1"
name = "Host 1"
[[storages]]
id = "hot_test"
root = "{}"
media = "ssd"
tier = "hot"
access_mode = "managed"
backup_mode = "none"
"#,
            db_path.to_string_lossy().replace('\\', "/"),
            hot_root.to_string_lossy().replace('\\', "/")
        );
        std::fs::write(&cfg_path, toml_text).unwrap();

        cmd_scan(
            &cfg_path,
            ScanOpts {
                storage_filter: None,
                full: true,
                export_jsonl: false,
                cooldown_every: 0,
                cooldown_secs: 0,
                max_files: None,
                quiet: true,
                format: OutputFormat::Json,
            },
        )
        .unwrap();

        // Regression #3: `path_prefix` ("2017/") MUST only match `2017/a.jpg`,
        // NEVER `old/2017/b.jpg` or `20170/c.jpg`.
        let db = Database::open_read_only(&db_path).unwrap();
        let prefix_rows = db
            .find(&FindFilter {
                storage_id: Some("hot_test".into()),
                path_prefix: Some("2017/".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(prefix_rows.len(), 1);
        assert_eq!(prefix_rows[0].rel_path, "2017/a.jpg");

        // Regression #5: `find` with `limit: Some(0)` or `None` returns ALL 3 rows (not 1),
        // and negative `--limit -1` is rejected by clap.
        let all_zero = db
            .find(&FindFilter {
                limit: Some(0),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(all_zero.len(), 3);
        assert!(Cli::try_parse_from(["wingpv", "find", "--limit", "-1"]).is_err());
        drop(db);

        // Regression #4: `missing --prune --limit 1` deletes at most 1 of 3 missing records
        std::fs::remove_file(&p_in).unwrap();
        std::fs::remove_file(&p_nested).unwrap();
        std::fs::remove_file(&p_sibling).unwrap();
        cmd_scan(
            &cfg_path,
            ScanOpts {
                storage_filter: None,
                full: false,
                export_jsonl: false,
                cooldown_every: 0,
                cooldown_secs: 0,
                max_files: None,
                quiet: true,
                format: OutputFormat::Json,
            },
        )
        .unwrap();

        cmd_prune_missing(
            &cfg_path,
            Some("hot_test".into()),
            None,
            None,
            Some(1),
            Some(1),
            false,
            false,
            OutputFormat::Json,
        )
        .unwrap();
        let db = Database::open_read_only(&db_path).unwrap();
        let remaining_missing = db
            .find(&FindFilter {
                presence: Some("missing".into()),
                limit: None,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(remaining_missing.len(), 2);
        drop(db);

        // Regression #1: `journal --ack <ID>` MUST NOT reconcile unrelated `planned` entries
        let db = Database::open(&db_path).unwrap();
        let planned_id = db
            .insert_journal_entry(&JournalEntryInput {
                op_group_id: "g-planned".into(),
                op_type: "backup".into(),
                state: "planned".into(),
                host_id: Some("host1".into()),
                asset_id: None,
                file_id: None,
                src_storage_id: Some("hot_test".into()),
                src_rel_path: Some("2017/a.jpg".into()),
                dst_storage_id: None,
                dst_rel_path: None,
                expected_algo: None,
                expected_hash: None,
                actual_hash: None,
                byte_size: None,
                error_message: None,
            })
            .unwrap();
        let failed_id = db
            .insert_journal_entry(&JournalEntryInput {
                op_group_id: "g-failed".into(),
                op_type: "backup".into(),
                state: "failed".into(),
                host_id: Some("host1".into()),
                asset_id: None,
                file_id: None,
                src_storage_id: Some("hot_test".into()),
                src_rel_path: Some("2017/b.jpg".into()),
                dst_storage_id: None,
                dst_rel_path: None,
                expected_algo: None,
                expected_hash: None,
                actual_hash: None,
                byte_size: None,
                error_message: Some("simulated error".into()),
            })
            .unwrap();
        drop(db);

        cmd_recover(
            &cfg_path,
            RecoverOpts {
                reconcile_incomplete: false,
                cleanup_tmp: false,
                storage_filter: None,
                min_age_mins: 30,
                limit: None,
                resolve_failed: false,
                ack_ids: &[failed_id.to_string()],
                ignore_ids: &[],
                reason: Some("acked only failed_id"),
                dry_run: false,
            },
            true,
            OutputFormat::Json,
        )
        .unwrap();

        let db = Database::open_read_only(&db_path).unwrap();
        assert_eq!(
            db.get_journal_entry(failed_id).unwrap().unwrap().state,
            "resolved"
        );
        // Unrelated `planned` entry MUST remain untouched!
        assert_eq!(
            db.get_journal_entry(planned_id).unwrap().unwrap().state,
            "planned"
        );
    }

    #[test]
    fn sharded_backup_domain_sealed_target_and_restore_work() {
        let dir = tempfile::tempdir().unwrap();
        let hot_root = dir.path().join("hot");
        let dst_restore_root = dir.path().join("restored");
        let nas1_root = dir.path().join("nas1_sealed");
        let nas2_root = dir.path().join("nas2_active");
        std::fs::create_dir_all(hot_root.join("2024")).unwrap();
        std::fs::create_dir_all(hot_root.join("2025/event_a")).unwrap();
        std::fs::create_dir_all(hot_root.join("2025/event_b")).unwrap();
        std::fs::create_dir_all(&dst_restore_root).unwrap();
        std::fs::create_dir_all(nas1_root.join("2024")).unwrap();
        std::fs::create_dir_all(&nas2_root).unwrap();

        let p2024 = hot_root.join("2024/OLD_0001.JPG");
        let p2025a = hot_root.join("2025/event_a/NEW_0001.JPG");
        let p2025b = hot_root.join("2025/event_b/NEW_0002.JPG");
        std::fs::write(&p2024, b"old-2024-photo-bytes").unwrap();
        std::fs::write(&p2025a, b"new-2025-event-a-bytes").unwrap();
        std::fs::write(&p2025b, b"new-2025-event-b-bytes").unwrap();
        // Pre-existing backup on sealed nas1
        std::fs::write(nas1_root.join("2024/OLD_0001.JPG"), b"old-2024-photo-bytes").unwrap();

        let db_path = dir.path().join("shard_test.db");
        let cfg_path = dir.path().join("wing-photovault.toml");
        let toml_text = format!(
            r#"[host]
id = "host1"
name = "Host 1"

[general]
db_path = '{}'
log_dir = '{}'

[[storages]]
id = "ssd_hot"
root = '{}'
media = "nvme"
tier = "hot"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc"

[[storages]]
id = "hdd_restore"
root = '{}'
media = "hdd"
tier = "archive"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc-hdd"

[[storages]]
id = "nas_1"
root = '{}'
media = "nas"
tier = "backup"
access_mode = "managed"
backup_mode = "managed"
failure_domain = "nas-1"
backup_domain = "nas_main"
sealed = true

[[storages]]
id = "nas_2"
root = '{}'
media = "nas"
tier = "backup"
access_mode = "managed"
backup_mode = "managed"
failure_domain = "nas-2"
backup_domain = "nas_main"
sealed = false
"#,
            db_path.display(),
            dir.path().join("logs").display(),
            hot_root.display(),
            dst_restore_root.display(),
            nas1_root.display(),
            nas2_root.display(),
        );
        std::fs::write(&cfg_path, toml_text).unwrap();

        let cfg = Config::load(&cfg_path).unwrap();
        let mut db = Database::open(&db_path).unwrap();
        db.upsert_host("host1", "Host 1", "windows").unwrap();
        for s in &cfg.storages {
            db.upsert_storage(s, "host1", StorageStatus::Online).unwrap();
        }
        let h2024 = hash_file(&p2024, HashAlgorithm::Blake3, false).unwrap().hash_hex;
        let h2025a = hash_file(&p2025a, HashAlgorithm::Blake3, false).unwrap().hash_hex;
        let h2025b = hash_file(&p2025b, HashAlgorithm::Blake3, false).unwrap().hash_hex;

        let mk = |st: &str, rel: &str, h: &str, sz: u64, role: FileRole| UpsertFileInput {
            storage_id: st.into(),
            rel_path: rel.into(),
            file_name: rel.rsplit('/').next().unwrap_or(rel).into(),
            file_stem: "IMG".into(),
            ext: "jpg".into(),
            byte_size: sz,
            mtime_ns: 100,
            ctime_ns: None,
            media_kind: MediaKind::Image,
            format: "jpeg".into(),
            role,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: h.into(),
            partial_hash: None,
            metadata: None,
        };
        let r1 = db.start_scan_run("ssd_hot", "full").unwrap();
        db.upsert_scanned_batch(
            &[
                mk("ssd_hot", "2024/OLD_0001.JPG", &h2024, 20, FileRole::Original),
                mk("ssd_hot", "2025/event_a/NEW_0001.JPG", &h2025a, 22, FileRole::Original),
                mk("ssd_hot", "2025/event_b/NEW_0002.JPG", &h2025b, 22, FileRole::Original),
            ],
            r1,
        )
        .unwrap();
        let r2 = db.start_scan_run("nas_1", "full").unwrap();
        db.upsert_scanned_batch(
            &[mk("nas_1", "2024/OLD_0001.JPG", &h2024, 20, FileRole::Backup)],
            r2,
        )
        .unwrap();
        let orig_asset_id = db
            .find(&FindFilter {
                storage_id: Some("ssd_hot".into()),
                path_contains: Some("OLD_0001".into()),
                ..Default::default()
            })
            .unwrap()[0]
            .asset_id;
        drop(db);

        // 1. Explicit `--to nas_1` (sealed = true) MUST fail closed!
        let sealed_args = BackupArgs {
            target: None,
            to: Some("nas_1".into()),
            restore: None,
            date: None,
            since: None,
            until: None,
            skip_exported: false,
            no_sidecars: false,
            limit: 0,
            cooldown_every: 0,
            cooldown_secs: 0,
            yes: true,
            dry_run: false,
        };
        assert!(cmd_backup(&cfg_path, &sealed_args, true, OutputFormat::Json).is_err());

        // 2. Folder-targeted priority backup `ssd_hot:2025/event_a` copies ONLY event_a to nas_2
        //    and NEVER re-copies 2024/OLD_0001.JPG (already in backup_domain = "nas_main" via nas_1)!
        let target_args = BackupArgs {
            target: Some("ssd_hot:2025/event_a".into()),
            to: None,
            restore: None,
            date: None,
            since: None,
            until: None,
            skip_exported: false,
            no_sidecars: false,
            limit: 0,
            cooldown_every: 0,
            cooldown_secs: 0,
            yes: true,
            dry_run: false,
        };
        cmd_backup(&cfg_path, &target_args, true, OutputFormat::Json).unwrap();
        assert!(nas2_root.join("2025/event_a/NEW_0001.JPG").is_file());
        assert!(!nas2_root.join("2025/event_b/NEW_0002.JPG").exists());
        assert!(!nas2_root.join("2024/OLD_0001.JPG").exists());

        // 3. Full backup copies remaining 2025/event_b to nas_2, still skipping 2024/OLD_0001.JPG!
        let full_args = BackupArgs {
            target: None,
            to: None,
            restore: None,
            date: None,
            since: None,
            until: None,
            skip_exported: false,
            no_sidecars: false,
            limit: 0,
            cooldown_every: 0,
            cooldown_secs: 0,
            yes: true,
            dry_run: false,
        };
        cmd_backup(&cfg_path, &full_args, true, OutputFormat::Json).unwrap();
        assert!(nas2_root.join("2025/event_b/NEW_0002.JPG").is_file());
        assert!(!nas2_root.join("2024/OLD_0001.JPG").exists());

        // 4. Stats count nas_1 + nas_2 as ONE logical backup_domain ("nas_main") covering all 3 contents!
        let db = Database::open_read_only(&db_path).unwrap();
        let st = db.stats().unwrap();
        assert_eq!(st.backed_up_contents, 3);
        assert_eq!(st.backed_up_2plus_domains, 0);
        assert_eq!(st.by_backup_domain.len(), 1);
        assert_eq!(st.by_backup_domain[0].label, "nas_main");
        assert_eq!(st.by_backup_domain[0].count, 3);
        drop(db);

        // 5. `backup --restore nas_1:2024/ --to hdd_restore` restores from sealed nas_1 preserving Asset ID!
        let restore_args = BackupArgs {
            target: None,
            to: Some("hdd_restore".into()),
            restore: Some("nas_1:2024/".into()),
            date: None,
            since: None,
            until: None,
            skip_exported: false,
            no_sidecars: false,
            limit: 0,
            cooldown_every: 0,
            cooldown_secs: 0,
            yes: true,
            dry_run: false,
        };
        cmd_backup(&cfg_path, &restore_args, true, OutputFormat::Json).unwrap();
        assert!(dst_restore_root.join("2024/OLD_0001.JPG").is_file());
        assert!(nas1_root.join("2024/OLD_0001.JPG").is_file());

        let db = Database::open_read_only(&db_path).unwrap();
        let restored_rows = db
            .find(&FindFilter {
                storage_id: Some("hdd_restore".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(restored_rows.len(), 1);
        assert_eq!(restored_rows[0].rel_path, "2024/OLD_0001.JPG");
        assert_eq!(restored_rows[0].asset_id, orig_asset_id);
        assert_eq!(restored_rows[0].role, "original");
    }

    #[test]
    fn conflict_diagnose_and_resolve_quarantine_trash_work() {
        let dir = tempdir().unwrap();
        let hot_root = dir.path().join("ssd_hot");
        let nas_root = dir.path().join("nas_bak");
        std::fs::create_dir_all(hot_root.join("2011/09")).unwrap();
        std::fs::create_dir_all(nas_root.join("2011/09")).unwrap();

        // 1) Corrupt (all-zero) CR2 on ssd_hot vs valid CR2 header on nas_bak (same byte size!)
        let corrupt_cr2 = vec![0u8; 256];
        let mut valid_cr2 = vec![0x42u8; 256];
        valid_cr2[..12].copy_from_slice(b"II*\0\x10\0\0\0CR\x02\0");
        let p_hot_cr2 = hot_root.join("2011/09/_MG_3822.CR2");
        let p_nas_cr2 = nas_root.join("2011/09/_MG_3822.CR2");
        std::fs::write(&p_hot_cr2, &corrupt_cr2).unwrap();
        std::fs::write(&p_nas_cr2, &valid_cr2).unwrap();

        // 2) Two valid but differing JPEGs on ssd_hot vs nas_bak
        let mut jpg_a = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        jpg_a.extend_from_slice(&[0x11u8; 64]);
        jpg_a.extend_from_slice(&[0xFF, 0xD9]);
        let mut jpg_b = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        jpg_b.extend_from_slice(&[0x22u8; 64]);
        jpg_b.extend_from_slice(&[0xFF, 0xD9]);
        let p_hot_jpg = hot_root.join("2011/09/IMG_0001.JPG");
        let p_nas_jpg = nas_root.join("2011/09/IMG_0001.JPG");
        std::fs::write(&p_hot_jpg, &jpg_a).unwrap();
        std::fs::write(&p_nas_jpg, &jpg_b).unwrap();

        let db_path = dir.path().join("vault.sqlite");
        let cfg_path = dir.path().join("wing-photovault.toml");
        let toml_text = format!(
            r#"[host]
id = "host1"
name = "Host 1"

[general]
db_path = '{}'
log_dir = '{}'

[[storages]]
id = "ssd_hot"
root = '{}'
media = "nvme"
tier = "hot"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc"

[[storages]]
id = "nas_bak"
root = '{}'
media = "nas"
tier = "backup"
access_mode = "managed"
backup_mode = "managed"
failure_domain = "nas-1"
"#,
            db_path.display(),
            dir.path().join("logs").display(),
            hot_root.display(),
            nas_root.display(),
        );
        std::fs::write(&cfg_path, toml_text).unwrap();

        let cfg = Config::load(&cfg_path).unwrap();
        let mut db = Database::open(&db_path).unwrap();
        db.upsert_host("host1", "Host 1", "windows").unwrap();
        for s in &cfg.storages {
            db.upsert_storage(s, "host1", StorageStatus::Online).unwrap();
        }
        let upsert_one = |db: &mut Database, storage_id: &str, rel_path: &str, path: &Path, ext: &str, fmt: &str| {
            let h = hash_file(path, HashAlgorithm::Blake3, false).unwrap().hash_hex;
            let meta = std::fs::metadata(path).unwrap();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
            let rec = UpsertFileInput {
                storage_id: storage_id.into(),
                rel_path: rel_path.into(),
                file_name: name,
                file_stem: stem,
                ext: ext.into(),
                byte_size: meta.len(),
                mtime_ns: 1_700_000_000_000_000_000,
                ctime_ns: None,
                media_kind: MediaKind::Image,
                format: fmt.into(),
                role: FileRole::Original,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: h,
                partial_hash: None,
                metadata: None,
            };
            let run_id = db.start_scan_run(storage_id, "full").unwrap();
            db.upsert_scanned_batch(&[rec], run_id).unwrap();
        };
        upsert_one(&mut db, "ssd_hot", "2011/09/_MG_3822.CR2", &p_hot_cr2, "cr2", "cr2");
        upsert_one(&mut db, "nas_bak", "2011/09/_MG_3822.CR2", &p_nas_cr2, "cr2", "cr2");
        upsert_one(&mut db, "ssd_hot", "2011/09/IMG_0001.JPG", &p_hot_jpg, "jpg", "jpeg");
        upsert_one(&mut db, "nas_bak", "2011/09/IMG_0001.JPG", &p_nas_jpg, "jpg", "jpeg");

        // 1. Diagnose verifies CR2 is SRC CORRUPT with first_diff_offset == Some(0),
        //    and JPG is BOTH VALID (DIFF).
        let pairs = db.list_same_path_conflicts("ssd_hot", "nas_bak", None).unwrap();
        assert_eq!(pairs.len(), 2);
        let cr2_pair = pairs.iter().find(|(s, _)| s.rel_path.ends_with(".CR2")).unwrap();
        let cr2_diag = diagnose_conflict_pair(&cfg, &cr2_pair.0, &cr2_pair.1);
        assert_eq!(cr2_diag.verdict, "SRC CORRUPT");
        assert_eq!(cr2_diag.first_diff_offset, Some(0));

        let jpg_pair = pairs.iter().find(|(s, _)| s.rel_path.ends_with(".JPG")).unwrap();
        let jpg_diag = diagnose_conflict_pair(&cfg, &jpg_pair.0, &jpg_pair.1);
        assert_eq!(jpg_diag.verdict, "BOTH VALID (DIFF)");
        drop(db);

        // 1b. `--resolve use-backup` rejects same storage (`--backup ssd_hot`) Fail Closed,
        //     and auto-infers unique conflicting backup (`nas_bak`) when `--backup` is omitted.
        let same_storage_use_backup = ConflictArgs {
            target: Some("ssd_hot:2011/09/_MG_3822.CR2".into()),
            list: false,
            backup: Some("ssd_hot".into()),
            diagnose: false,
            only_corrupt: false,
            allow_last_copy: false,
            resolve: Some(ResolveConflictMode::UseBackup),
            journal_id: None,
            quarantine_dir: None,
            allow_larger_src: false,
            suffix: "local".into(),
            yes: true,
            dry_run: true,
            limit: 100,
        };
        assert!(cmd_conflict(&cfg_path, &same_storage_use_backup, true, OutputFormat::Json).is_err());

        let auto_backup_dry_run = ConflictArgs {
            backup: None,
            ..same_storage_use_backup
        };
        cmd_conflict(&cfg_path, &auto_backup_dry_run, true, OutputFormat::Json).unwrap();

        // 2. `--resolve trash --only-corrupt` fails closed without `--allow-last-copy`
        let trash_no_flag = ConflictArgs {
            target: Some("ssd_hot:2011/09".into()),
            list: false,
            backup: Some("nas_bak".into()),
            diagnose: false,
            only_corrupt: true,
            allow_last_copy: false,
            resolve: Some(ResolveConflictMode::Trash),
            journal_id: None,
            quarantine_dir: None,
            allow_larger_src: false,
            suffix: "local".into(),
            yes: true,
            dry_run: false,
            limit: 100,
        };
        assert!(cmd_conflict(&cfg_path, &trash_no_flag, true, OutputFormat::Json).is_err());
        assert!(p_hot_cr2.is_file());

        // 3. With `--allow-last-copy --yes`, ONLY corrupt CR2 is moved to `.wing-photovault-trash/`!
        let mut trash_ok = trash_no_flag;
        trash_ok.allow_last_copy = true;
        cmd_conflict(&cfg_path, &trash_ok, true, OutputFormat::Json).unwrap();
        assert!(!p_hot_cr2.exists());
        assert!(p_nas_cr2.is_file());
        assert!(p_hot_jpg.is_file());
        assert!(hot_root.join(TRASH_DIR_NAME).is_dir());

        // 4. `--resolve quarantine --allow-last-copy --yes` moves remaining JPG to `.wing-photovault-quarantine/`
        let quarantine_args = ConflictArgs {
            target: Some("ssd_hot:2011/09/IMG_0001.JPG".into()),
            list: false,
            backup: Some("nas_bak".into()),
            diagnose: false,
            only_corrupt: false,
            allow_last_copy: true,
            resolve: Some(ResolveConflictMode::Quarantine),
            journal_id: None,
            quarantine_dir: None,
            allow_larger_src: false,
            suffix: "local".into(),
            yes: true,
            dry_run: false,
            limit: 100,
        };
        cmd_conflict(&cfg_path, &quarantine_args, true, OutputFormat::Json).unwrap();
        assert!(!p_hot_jpg.exists());
        assert!(p_nas_jpg.is_file());
        assert!(hot_root.join(QUARANTINE_DIR_NAME).is_dir());

        let db = Database::open_read_only(&db_path).unwrap();
        assert_eq!(
            db.list_trash_records(true, false, "2026-01-01T00:00:00Z", Some(100))
                .unwrap()
                .len(),
            1
        );
        assert_eq!(db.list_quarantine_records(true, Some(100)).unwrap().len(), 1);
    }

    #[test]
    fn tier_based_move_demote_promote_and_backup_restore_work() {
        let dir = tempdir().unwrap();
        let hot_root = dir.path().join("ssd_hot");
        let warm_root = dir.path().join("ssd_warm");
        let arch_root = dir.path().join("hdd_archive");
        let nas_root = dir.path().join("nas_bak");
        std::fs::create_dir_all(hot_root.join("2024/2024_06_15")).unwrap();
        std::fs::create_dir_all(hot_root.join("2025/2025_03_01")).unwrap();
        std::fs::create_dir_all(&warm_root).unwrap();
        std::fs::create_dir_all(&arch_root).unwrap();
        std::fs::create_dir_all(nas_root.join("2024/2024_06_15")).unwrap();
        std::fs::create_dir_all(nas_root.join("2025/2025_03_01")).unwrap();

        let p2024_hot = hot_root.join("2024/2024_06_15/IMG_2024.JPG");
        let p2024_nas = nas_root.join("2024/2024_06_15/IMG_2024.JPG");
        let p2025_hot = hot_root.join("2025/2025_03_01/IMG_2025.JPG");
        let p2025_nas = nas_root.join("2025/2025_03_01/IMG_2025.JPG");
        std::fs::write(&p2024_hot, b"photo-2024-06-15-payload").unwrap();
        std::fs::write(&p2024_nas, b"photo-2024-06-15-payload").unwrap();
        std::fs::write(&p2025_hot, b"photo-2025-03-01-payload").unwrap();
        std::fs::write(&p2025_nas, b"photo-2025-03-01-payload").unwrap();

        let db_path = dir.path().join("vault.sqlite");
        let cfg_path = dir.path().join("wing-photovault.toml");
        let toml_text = format!(
            r#"[host]
id = "host1"
name = "Host 1"

[general]
db_path = '{}'
log_dir = '{}'

[[storages]]
id = "ssd_hot"
root = '{}'
media = "nvme"
tier = "hot"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc"
priority = 100

[[storages]]
id = "ssd_warm"
root = '{}'
media = "ssd"
tier = "warm"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc"
priority = 70

[[storages]]
id = "hdd_archive"
root = '{}'
media = "hdd"
tier = "archive"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc-hdd"
priority = 30

[[storages]]
id = "nas_bak"
root = '{}'
media = "nas"
tier = "backup"
access_mode = "managed"
backup_mode = "managed"
failure_domain = "nas-1"
"#,
            db_path.display(),
            dir.path().join("logs").display(),
            hot_root.display(),
            warm_root.display(),
            arch_root.display(),
            nas_root.display(),
        );
        std::fs::write(&cfg_path, toml_text).unwrap();

        let cfg = Config::load(&cfg_path).unwrap();
        let mut db = Database::open(&db_path).unwrap();
        db.upsert_host("host1", "Host 1", "windows").unwrap();
        for s in &cfg.storages {
            db.upsert_storage(s, "host1", StorageStatus::Online).unwrap();
        }
        let add = |db: &mut Database, st: &str, rel: &str, p: &Path, cap: &str| {
            let h = hash_file(p, HashAlgorithm::Blake3, false).unwrap().hash_hex;
            let meta = std::fs::metadata(p).unwrap();
            let rec = UpsertFileInput {
                storage_id: st.into(),
                rel_path: rel.into(),
                file_name: p.file_name().unwrap().to_string_lossy().into_owned(),
                file_stem: p.file_stem().unwrap().to_string_lossy().into_owned(),
                ext: "jpg".into(),
                byte_size: meta.len(),
                mtime_ns: 1_700_000_000_000_000_000,
                ctime_ns: None,
                media_kind: MediaKind::Image,
                format: "jpeg".into(),
                role: if st == "nas_bak" { FileRole::Backup } else { FileRole::Original },
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: h,
                partial_hash: None,
                metadata: Some(ExtractedMetadata {
                    captured_at: Some(cap.into()),
                    ..Default::default()
                }),
            };
            let r = db.start_scan_run(st, "full").unwrap();
            db.upsert_scanned_batch(&[rec], r).unwrap();
        };
        add(&mut db, "ssd_hot", "2024/2024_06_15/IMG_2024.JPG", &p2024_hot, "2024-06-15T10:00:00");
        add(&mut db, "nas_bak", "2024/2024_06_15/IMG_2024.JPG", &p2024_nas, "2024-06-15T10:00:00");
        add(&mut db, "ssd_hot", "2025/2025_03_01/IMG_2025.JPG", &p2025_hot, "2025-03-01T12:00:00");
        add(&mut db, "nas_bak", "2025/2025_03_01/IMG_2025.JPG", &p2025_nas, "2025-03-01T12:00:00");
        let asset_2024 = db
            .find(&FindFilter {
                storage_id: Some("ssd_hot".into()),
                path_contains: Some("IMG_2024".into()),
                ..Default::default()
            })
            .unwrap()[0]
            .asset_id;
        drop(db);

        // 1. Cross-tier list (`move -l --date 2024-06-15`) works without specifying a storage
        let list_args = MoveArgs {
            src_target: None,
            dst_storage: None,
            to: None,
            demote: None,
            list_folders: true,
            year: None,
            date: Some("2024-06-15".into()),
            since: None,
            until: None,
            older_than_days: None,
            free: None,
            free_gb: None,
            cascade: false,
            evict_backed_archive: false,
            allow_unbacked: false,
            include_pinned: false,
            workers: Some(1),
            yes: true,
            dry_run: false,
        };
        cmd_move_dispatch(&cfg_path, &list_args, true, OutputFormat::Json).unwrap();

        // 2. Date-only tier move (`move --date 2024-06-15 --to archive`) moves IMG_2024 from ssd_hot -> hdd_archive
        let to_archive_args = MoveArgs {
            to: Some("archive".into()),
            list_folders: false,
            ..list_args
        };
        cmd_move_dispatch(&cfg_path, &to_archive_args, true, OutputFormat::Json).unwrap();
        assert!(!p2024_hot.exists());
        assert!(arch_root.join("2024/2024_06_15/IMG_2024.JPG").is_file());
        assert!(p2025_hot.is_file());

        // 3. `--demote 1` on `hot` for `--year 2025` moves IMG_2025 from ssd_hot -> ssd_warm
        let demote_args = MoveArgs {
            src_target: Some("hot".into()),
            dst_storage: None,
            to: None,
            demote: Some(1),
            list_folders: false,
            year: Some("2025".into()),
            date: None,
            since: None,
            until: None,
            older_than_days: None,
            free: None,
            free_gb: None,
            cascade: false,
            evict_backed_archive: false,
            allow_unbacked: false,
            include_pinned: false,
            workers: Some(1),
            yes: true,
            dry_run: false,
        };
        cmd_move_dispatch(&cfg_path, &demote_args, true, OutputFormat::Json).unwrap();
        assert!(!p2025_hot.exists());
        assert!(warm_root.join("2025/2025_03_01/IMG_2025.JPG").is_file());

        // 4. Promote back (`move archive --date 2024-06-15 --to hot`) moves IMG_2024 -> ssd_hot preserving Asset ID!
        let promote_args = MoveArgs {
            src_target: Some("archive".into()),
            dst_storage: None,
            to: Some("hot".into()),
            demote: None,
            list_folders: false,
            year: None,
            date: Some("2024-06-15".into()),
            since: None,
            until: None,
            older_than_days: None,
            free: None,
            free_gb: None,
            cascade: false,
            evict_backed_archive: false,
            allow_unbacked: false,
            include_pinned: false,
            workers: Some(1),
            yes: true,
            dry_run: false,
        };
        cmd_move_dispatch(&cfg_path, &promote_args, true, OutputFormat::Json).unwrap();
        assert!(p2024_hot.is_file());
        assert!(!arch_root.join("2024/2024_06_15/IMG_2024.JPG").exists());

        // 5. Moving from backup storage MUST fail closed!
        let bad_backup_move = MoveArgs {
            src_target: Some("nas_bak".into()),
            ..promote_args
        };
        assert!(cmd_move_dispatch(&cfg_path, &bad_backup_move, true, OutputFormat::Json).is_err());

        // 6. `backup --restore --date 2025-03-01 --to hot` auto-picks nas_bak + ssd_hot and copies non-destructively!
        let auto_restore = BackupArgs {
            target: None,
            to: Some("hot".into()),
            restore: Some("auto".into()),
            date: Some("2025-03-01".into()),
            since: None,
            until: None,
            skip_exported: false,
            no_sidecars: false,
            limit: 0,
            cooldown_every: 0,
            cooldown_secs: 0,
            yes: true,
            dry_run: false,
        };
        cmd_backup(&cfg_path, &auto_restore, true, OutputFormat::Json).unwrap();
        assert!(p2025_hot.is_file());
        assert!(p2025_nas.is_file());

        let db = Database::open_read_only(&db_path).unwrap();
        let rows = db
            .find(&FindFilter {
                storage_id: Some("ssd_hot".into()),
                path_contains: Some("IMG_2024".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].asset_id, asset_2024);
    }

    #[test]
    fn cascade_move_plans_downstream_first_and_handles_archive_overflow() {
        assert_eq!(parse_size_bytes("1TB").unwrap(), 1_000_000_000_000);
        assert_eq!(parse_size_bytes("500GB").unwrap(), 500_000_000_000);
        assert_eq!(parse_size_bytes("2GiB").unwrap(), 2 * 1_073_741_824);
        assert!(parse_size_bytes("10XB").is_err());

        let dir = tempdir().unwrap();
        let hot_root = dir.path().join("ssd_hot");
        let warm_root = dir.path().join("ssd_warm");
        let arch_root = dir.path().join("hdd_archive");
        let nas_root = dir.path().join("nas_bak");
        std::fs::create_dir_all(hot_root.join("2025/2025_05_01")).unwrap();
        std::fs::create_dir_all(warm_root.join("2024/2024_04_01")).unwrap();
        std::fs::create_dir_all(arch_root.join("2020/2020_01_01")).unwrap();
        std::fs::create_dir_all(arch_root.join("2021/2021_01_01")).unwrap();
        std::fs::create_dir_all(nas_root.join("2025/2025_05_01")).unwrap();
        std::fs::create_dir_all(nas_root.join("2024/2024_04_01")).unwrap();
        std::fs::create_dir_all(nas_root.join("2020/2020_01_01")).unwrap();

        let p_hot = hot_root.join("2025/2025_05_01/HOT.JPG");
        let p_hot_bak = nas_root.join("2025/2025_05_01/HOT.JPG");
        let p_warm = warm_root.join("2024/2024_04_01/WARM.JPG");
        let p_warm_bak = nas_root.join("2024/2024_04_01/WARM.JPG");
        let p_arch_backed = arch_root.join("2020/2020_01_01/OLD_BACKED.JPG");
        let p_arch_backed_nas = nas_root.join("2020/2020_01_01/OLD_BACKED.JPG");
        let p_arch_unbacked = arch_root.join("2021/2021_01_01/UNBACKED.JPG");

        let payload_hot = vec![b'H'; 1000];
        let payload_warm = vec![b'W'; 1000];
        let payload_arch_b = vec![b'A'; 1000];
        let payload_arch_u = vec![b'U'; 1000];
        std::fs::write(&p_hot, &payload_hot).unwrap();
        std::fs::write(&p_hot_bak, &payload_hot).unwrap();
        std::fs::write(&p_warm, &payload_warm).unwrap();
        std::fs::write(&p_warm_bak, &payload_warm).unwrap();
        std::fs::write(&p_arch_backed, &payload_arch_b).unwrap();
        std::fs::write(&p_arch_backed_nas, &payload_arch_b).unwrap();
        std::fs::write(&p_arch_unbacked, &payload_arch_u).unwrap();

        let db_path = dir.path().join("vault.sqlite");
        let cfg_path = dir.path().join("wing-photovault.toml");
        let toml_text = format!(
            r#"[host]
id = "host1"
name = "Host 1"

[general]
db_path = '{}'
log_dir = '{}'

[[storages]]
id = "ssd_hot"
root = '{}'
media = "nvme"
tier = "hot"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc"
priority = 100

[[storages]]
id = "ssd_warm"
root = '{}'
media = "ssd"
tier = "warm"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc"
priority = 70

[[storages]]
id = "hdd_archive"
root = '{}'
media = "hdd"
tier = "archive"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc-hdd"
priority = 30

[[storages]]
id = "nas_bak"
root = '{}'
media = "nas"
tier = "backup"
access_mode = "managed"
backup_mode = "managed"
failure_domain = "nas-1"
"#,
            db_path.display(),
            dir.path().join("logs").display(),
            hot_root.display(),
            warm_root.display(),
            arch_root.display(),
            nas_root.display(),
        );
        std::fs::write(&cfg_path, toml_text).unwrap();
        let cfg = Config::load(&cfg_path).unwrap();
        let mut db = Database::open(&db_path).unwrap();
        db.upsert_host("host1", "Host 1", "windows").unwrap();
        for s in &cfg.storages {
            db.upsert_storage(s, "host1", StorageStatus::Online).unwrap();
        }
        let add = |db: &mut Database, st: &str, rel: &str, p: &Path, cap: &str| {
            let h = hash_file(p, HashAlgorithm::Blake3, false).unwrap().hash_hex;
            let meta = std::fs::metadata(p).unwrap();
            let rec = UpsertFileInput {
                storage_id: st.into(),
                rel_path: rel.into(),
                file_name: p.file_name().unwrap().to_string_lossy().into_owned(),
                file_stem: p.file_stem().unwrap().to_string_lossy().into_owned(),
                ext: "jpg".into(),
                byte_size: meta.len(),
                mtime_ns: 1_700_000_000_000_000_000,
                ctime_ns: None,
                media_kind: MediaKind::Image,
                format: "jpeg".into(),
                role: if st == "nas_bak" { FileRole::Backup } else { FileRole::Original },
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: h,
                partial_hash: None,
                metadata: Some(ExtractedMetadata {
                    captured_at: Some(cap.into()),
                    ..Default::default()
                }),
            };
            let r = db.start_scan_run(st, "full").unwrap();
            db.upsert_scanned_batch(&[rec], r).unwrap();
        };
        add(&mut db, "ssd_hot", "2025/2025_05_01/HOT.JPG", &p_hot, "2025-05-01T10:00:00");
        add(&mut db, "nas_bak", "2025/2025_05_01/HOT.JPG", &p_hot_bak, "2025-05-01T10:00:00");
        add(&mut db, "ssd_warm", "2024/2024_04_01/WARM.JPG", &p_warm, "2024-04-01T10:00:00");
        add(&mut db, "nas_bak", "2024/2024_04_01/WARM.JPG", &p_warm_bak, "2024-04-01T10:00:00");
        add(&mut db, "hdd_archive", "2020/2020_01_01/OLD_BACKED.JPG", &p_arch_backed, "2020-01-01T10:00:00");
        add(&mut db, "nas_bak", "2020/2020_01_01/OLD_BACKED.JPG", &p_arch_backed_nas, "2020-01-01T10:00:00");
        add(&mut db, "hdd_archive", "2021/2021_01_01/UNBACKED.JPG", &p_arch_unbacked, "2021-01-01T10:00:00");

        let src_hot = cfg.storages.iter().find(|s| s.id == "ssd_hot").unwrap();

        // Case 1: WARM is full (0 free), ARCHIVE has room (5000 free) -> plans WARM->ARCHIVE FIRST, then HOT->WARM!
        let mut free_map = std::collections::HashMap::new();
        free_map.insert("ssd_hot".into(), 100);
        free_map.insert("ssd_warm".into(), 0);
        free_map.insert("hdd_archive".into(), 5000);
        let plan1 = plan_cascade_move(&cfg, &db, src_hot, 1000, &free_map, false, false).unwrap();
        assert_eq!(plan1.archive_shortfall_bytes, 0);
        assert!(plan1.archive_evictions.is_empty());
        assert_eq!(plan1.steps.len(), 2);
        assert_eq!(plan1.steps[0].stage, "WARM->ARCHIVE");
        assert_eq!(plan1.steps[1].stage, "HOT->WARM");

        // Case 2: Both WARM and ARCHIVE are full (0 free) -> proposes evicting ONLY backed-up 2020/2020_01_01 (NEVER unbacked 2021)!
        free_map.insert("hdd_archive".into(), 0);
        let plan2 = plan_cascade_move(&cfg, &db, src_hot, 1000, &free_map, false, false).unwrap();
        assert_eq!(plan2.archive_shortfall_bytes, 0);
        assert_eq!(plan2.archive_evictions.len(), 1);
        assert_eq!(plan2.archive_evictions[0].folder, "2020/2020_01_01");

        // Case 3: Evict backed-up archive folder safely and verify backup remains intact,
        //         then re-plan with full ARCHIVE -> Fail Closed shortfall (will NOT evict unbacked 2021)!
        drop(db);
        let arch_st = cfg.storages.iter().find(|s| s.id == "hdd_archive").unwrap();
        let (cnt, freed) = evict_backed_archive_folder(&cfg, arch_st, "2020/2020_01_01").unwrap();
        assert_eq!(cnt, 1);
        assert_eq!(freed, 1000);
        assert!(!p_arch_backed.exists());
        assert!(p_arch_backed_nas.is_file());
        assert!(p_arch_unbacked.is_file());

        let db = Database::open_read_only(&db_path).unwrap();
        let plan3 = plan_cascade_move(&cfg, &db, src_hot, 1000, &free_map, false, false).unwrap();
        assert!(plan3.archive_evictions.is_empty());
        assert_eq!(plan3.archive_shortfall_bytes, 1000);
    }
}
