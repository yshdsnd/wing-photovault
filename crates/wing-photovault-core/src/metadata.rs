mod cr3;
mod exiftool;
mod lens;
mod native;

#[cfg(test)]
mod tests;

use std::path::Path;
use std::sync::Mutex;

use crate::config::{ExifBackend, ExifConfig};
use crate::model::ExtractedMetadata;

pub use exiftool::{extract_exiftool, PersistentExifTool};
pub use lens::{
    apply_lens_aliases, infer_camera_crop_factor, is_full_frame_crop, resolve_focal_length_35mm,
    resolve_lens_alias, split_lens_extender, Focal35Resolution, Focal35Source,
};
pub use native::{extract_native, parse_exif_offset_minutes_strict};

#[cfg(test)]
use cr3::{populate_from_cr3_cmt2, CANON_CR3_UUID};
#[cfg(test)]
use exiftool::parse_exiftool_json;
#[cfg(test)]
use native::{format_shutter, normalize_exif_datetime};

/// Thread-safe extraction session that keeps a lazy persistent ExifTool (`-stay_open True`)
/// worker alive for legacy formats (old CR2 missing LensModel, CRW, videos, HEIF) while
/// serving modern JPEG/CR2/CR3 purely via lock-free Rust native parsing.
pub struct MetadataSession {
    cfg: ExifConfig,
    persistent: Mutex<Option<PersistentExifTool>>,
}

impl MetadataSession {
    pub fn new(cfg: ExifConfig) -> Self {
        Self {
            cfg,
            persistent: Mutex::new(None),
        }
    }

    pub fn extract(&self, path: &Path, ext: &str) -> Option<ExtractedMetadata> {
        extract_with_backend(path, ext, &self.cfg, |p| self.extract_via_exiftool(p))
    }

    pub fn extract_via_exiftool(&self, path: &Path) -> Option<ExtractedMetadata> {
        if !self.cfg.persistent_exiftool {
            return extract_exiftool(path, &self.cfg.exiftool_path);
        }
        let mut guard = self.persistent.lock().ok()?;
        if guard.is_none() {
            *guard = PersistentExifTool::spawn(&self.cfg.exiftool_path).ok();
        }
        if let Some(proc) = guard.as_mut() {
            if let Some(meta) = proc.extract(path) {
                return Some(meta);
            }
            // If the persistent process died or errored, reset and fall back once
            *guard = None;
        }
        extract_exiftool(path, &self.cfg.exiftool_path)
    }
}

pub fn extract_metadata(path: &Path, ext: &str, cfg: &ExifConfig) -> Option<ExtractedMetadata> {
    extract_with_backend(path, ext, cfg, |p| extract_exiftool(p, &cfg.exiftool_path))
}

fn extract_with_backend<F>(
    path: &Path,
    ext: &str,
    cfg: &ExifConfig,
    run_exiftool: F,
) -> Option<ExtractedMetadata>
where
    F: FnOnce(&Path) -> Option<ExtractedMetadata>,
{
    let mut meta = match cfg.backend {
        ExifBackend::None => None,
        ExifBackend::Native => extract_native(path, ext),
        ExifBackend::ExifTool => run_exiftool(path),
        ExifBackend::Auto => {
            let native = extract_native(path, ext);
            if needs_exiftool_fallback(ext, native.as_ref()) {
                match run_exiftool(path) {
                    Some(et) => Some(merge_metadata(et, native)),
                    None => native,
                }
            } else {
                native
            }
        }
    };

    if let Some(m) = meta.as_mut() {
        strip_video_only_fields_for_stills(m, ext);
        apply_lens_aliases(m, &cfg.lens_aliases);
    }
    meta
}

fn needs_exiftool_fallback(ext: &str, native: Option<&ExtractedMetadata>) -> bool {
    let Some(m) = native else {
        return true;
    };
    if m.captured_at.is_none() || m.camera_model.is_none() {
        return true;
    }
    // Legacy Canon CR2/CRW (e.g. EOS 10D/20D) and Canon EOS CR3/JPEG with 3rd-party or
    // legacy EF lenses (e.g. EOS 90D + Sigma 17-50mm, EOS 40D JPEG-only) often leave
    // standard Exif 2.3 LensModel (0xA434) empty while storing LensID in Canon MakerNote.
    // Restricting CR3/JPEG fallback to interchangeable-lens Canon EOS avoids needless
    // ExifTool overhead on fixed-lens compact cameras and smartphones.
    if m.lens_model_raw.is_none()
        && (matches!(ext, ".cr2" | ".crw")
            || (matches!(ext, ".cr3" | ".jpg" | ".jpeg")
                && m.camera_model
                    .as_deref()
                    .is_some_and(|c| c.starts_with("Canon EOS"))))
    {
        return true;
    }
    false
}

/// Prefer primary (ExifTool) fields while keeping any non-null fallback (native) fields.
fn merge_metadata(
    mut primary: ExtractedMetadata,
    fallback: Option<ExtractedMetadata>,
) -> ExtractedMetadata {
    let Some(fb) = fallback else {
        return primary;
    };
    if primary.captured_at.is_none() {
        primary.captured_at = fb.captured_at;
        primary.captured_subsec = fb.captured_subsec;
        primary.captured_offset_minutes = fb.captured_offset_minutes;
        primary.capture_time_origin = fb.capture_time_origin;
    } else if primary.captured_at == fb.captured_at
        && primary.capture_time_origin.is_some()
        && primary.capture_time_origin == fb.capture_time_origin
    {
        let subsecs_compatible = primary.captured_subsec.is_none()
            || fb.captured_subsec.is_none()
            || primary.captured_subsec == fb.captured_subsec;
        if primary.captured_subsec.is_none() {
            primary.captured_subsec = fb.captured_subsec;
        }
        if primary.captured_offset_minutes.is_none() && subsecs_compatible {
            primary.captured_offset_minutes = fb.captured_offset_minutes;
        }
    }
    if primary.camera_make.is_none() {
        primary.camera_make = fb.camera_make;
    }
    if primary.camera_model.is_none() {
        primary.camera_model = fb.camera_model;
    }
    if primary.camera_serial.is_none() {
        primary.camera_serial = fb.camera_serial;
    }
    if primary.lens_model_raw.is_none() {
        primary.lens_model_raw = fb.lens_model_raw;
    }
    if primary.focal_length_mm.is_none() {
        primary.focal_length_mm = fb.focal_length_mm;
    }
    if primary.f_number.is_none() {
        primary.f_number = fb.f_number;
    }
    if primary.shutter_speed_s.is_none() {
        primary.shutter_speed_s = fb.shutter_speed_s;
        primary.shutter_speed_str = fb.shutter_speed_str;
    }
    if primary.iso.is_none() {
        primary.iso = fb.iso;
    }
    primary
}

/// Prevent ISOBMFF still-image containers (e.g. Canon CR3, HEIF) from inheriting
/// dummy QuickTime/MP4 track `Duration` (`1.0 s`) or `VideoFrameRate` values from ExifTool.
fn strip_video_only_fields_for_stills(meta: &mut ExtractedMetadata, ext: &str) {
    let lower = ext.to_ascii_lowercase();
    let is_video = matches!(
        lower.as_str(),
        ".mp4" | ".mov" | ".m4v" | ".avi" | ".mts" | ".m2ts" | ".mkv" | ".wmv" | ".3gp"
    );
    if !is_video {
        meta.duration_ms = None;
        meta.fps = None;
    }
}
