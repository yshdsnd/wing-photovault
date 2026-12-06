use std::path::Path;
use std::process::Command;

fn main() {
    let pkg_ver = env!("CARGO_PKG_VERSION");

    // Re-run build script when git HEAD or current branch ref updates.
    let git_dir = Path::new("../../.git");
    let head_path = git_dir.join("HEAD");
    if head_path.is_file() {
        println!("cargo:rerun-if-changed={}", head_path.display());
        if let Ok(head_text) = std::fs::read_to_string(&head_path) {
            if let Some(ref_rel) = head_text.trim().strip_prefix("ref: ") {
                let ref_path = git_dir.join(ref_rel.trim());
                if ref_path.is_file() {
                    println!("cargo:rerun-if-changed={}", ref_path.display());
                }
            }
        }
    }

    let hash = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty());

    let dirty = Command::new("git")
        .args(["status", "--porcelain", "--untracked-files=no"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| !String::from_utf8_lossy(&o.stdout).trim().is_empty())
        .unwrap_or(false);

    let full_version = match hash {
        Some(h) if dirty => format!("{pkg_ver} (dev {h}-dirty)"),
        Some(h) => format!("{pkg_ver} (dev {h})"),
        None => format!("{pkg_ver} (dev unknown)"),
    };

    println!("cargo:rustc-env=WINGPV_BUILD_VERSION={full_version}");
}
