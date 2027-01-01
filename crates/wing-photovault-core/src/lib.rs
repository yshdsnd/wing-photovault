#![forbid(unsafe_code)]

pub mod config;
pub mod config_edit;
pub mod copy;
pub mod coverage_svg;
pub mod diagnose;
pub mod error;
pub mod hashing;
pub mod ingest;
pub mod ipc;
pub mod manifest_emit;
pub mod metadata;
pub mod model;
pub mod platform;
pub mod progress;
pub mod remote_scan;
pub mod safety_lock;
pub mod scanner;
pub mod scheduler;
mod svg;
pub mod timeline_svg;
pub mod volume;
