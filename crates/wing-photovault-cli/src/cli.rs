use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::Serialize;
use wing_photovault_db::DerivativeConfidence;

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
pub(crate) struct Cli {
    /// Mini UI passes this marker to prevent an older CLI from accepting the request.
    #[arg(long = "mini-ui-protocol", value_parser = ["1", "2"], hide = true, global = true)]
    pub(crate) mini_ui_protocol: Option<String>,

    /// Internal worker flag: adopt an existing `queued` job in jobs.db instead of creating a new row
    #[arg(long = "job-id", hide = true, global = true)]
    pub(crate) adopt_job_id: Option<String>,

    /// Path to TOML configuration file (default: WINGPV_CONFIG -> ./wing-photovault.toml -> OS standard app dir)
    #[arg(short = 'c', long, global = true)]
    pub(crate) config: Option<PathBuf>,

    /// Output format
    #[arg(long, global = true, value_enum, default_value_t = OutputFormat::Text)]
    pub(crate) format: OutputFormat,

    /// Display language override (auto, en, ja / jp)
    #[arg(long, global = true)]
    pub(crate) lang: Option<String>,

    /// Show help including all expert & scripting subcommands
    #[arg(long = "help-expert", global = true)]
    pub(crate) help_expert: bool,

    /// Enable verbose logging on stderr
    #[arg(long, global = true)]
    pub(crate) verbose: bool,

    /// Suppress informational logs on stderr
    #[arg(short = 'q', long, global = true)]
    pub(crate) quiet: bool,

    /// Disable interactive pager for long text output (automatically disabled for pipes/JSON)
    #[arg(long = "no-pager", global = true)]
    pub(crate) no_pager: bool,

    /// Disable ANSI color output (also respects NO_COLOR env var and disables automatically for pipes/JSON)
    #[arg(long = "no-color", global = true)]
    pub(crate) no_color: bool,

    /// Submit eligible worker command to run in the background (returns job_id; incompatible with --dry-run)
    #[arg(short = 'b', long, global = true, conflicts_with = "foreground")]
    pub(crate) background: bool,

    /// Force foreground execution even when [jobs].default_background is true
    #[arg(short = 'f', long, global = true, conflicts_with = "background")]
    pub(crate) foreground: bool,

    #[command(subcommand)]
    pub(crate) command: Commands,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum CliDerivativeConfidence {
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
pub(crate) enum Commands {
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

        /// Stop scanning cleanly after this time budget (e.g. `30s`, `15m`, `1h30m`; skips missing marking)
        #[arg(long = "max-duration", value_name = "DURATION")]
        max_duration: Option<String>,

        /// Require AC power (Fail Closed on battery or unknown power state)
        #[arg(long = "ac-power-only")]
        ac_power_only: bool,
    },

    /// Inspect, preview, link, or unlink exported/enhanced derivatives (JPEG / Enhanced DNG) against their original logical Assets
    Derivatives(Box<DerivativesArgs>),

    /// Show asset, content, format, camera, lens, focal-length, and backup statistics
    Stats(Box<StatsArgs>),

    /// Detect exact duplicate files (read-only by default; use `--quarantine` to safely move redundant copies)
    Duplicates {
        /// Optional target in `<storage>` or `<storage>:<rel_path_prefix>` format (e.g. `hdd_archive_f:2017/`)
        #[arg(value_name = "TARGET")]
        target: Option<String>,

        /// Case-insensitive substring or wildcard (`*`, `?`) filter against relative path (leading `/` anchors to root, e.g. `/2017/*.jpg`)
        #[arg(long = "path", alias = "path-contains")]
        path: Option<String>,

        /// Case-insensitive regex filter against relative path (override case with `(?-i)`)
        #[arg(long = "path-regex", alias = "path-rx")]
        path_regex: Option<String>,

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

        /// Stop verifying cleanly after this time budget (e.g. `30s`, `15m`, `1h30m`)
        #[arg(long = "max-duration", value_name = "DURATION")]
        max_duration: Option<String>,

        /// Require AC power (Fail Closed on battery or unknown power state)
        #[arg(long = "ac-power-only")]
        ac_power_only: bool,

        /// Compute and check hashes without updating DB timestamps, presence, or operation journal
        #[arg(short = 'n', long)]
        dry_run: bool,
    },

    /// Inspect the operation journal, reconcile incomplete/failed entries, or clean stale `.wingpv-copy-*.tmp` files
    #[command(alias = "j")]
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

        /// Restore to an alternate directory or renamed path (`storage:rel_path` inside Vault, or a local path outside Vault; use with `--restore` / `--restore-all`)
        #[arg(long, value_name = "DEST", conflicts_with_all = ["trash", "trash_all"])]
        to: Option<String>,

        /// Automatically append `_restored` / `_restored_2` ... when a file already exists at the restore destination
        #[arg(long, conflicts_with_all = ["trash", "trash_all"])]
        rename_on_conflict: bool,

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

        /// Case-insensitive substring or wildcard (`*`, `?`) filter against relative path (leading `/` anchors to root, e.g. `._*`)
        #[arg(long = "path", alias = "path-contains")]
        path_contains: Option<String>,

        /// Case-insensitive regex filter against relative path (override case with `(?-i)`)
        #[arg(long = "path-regex", alias = "path-rx")]
        path_regex: Option<String>,

        /// List `presence = 'missing'` catalog rows without modifying the database (default behavior)
        #[arg(short = 'l', long)]
        list: bool,

        /// Remove confirmed-unwanted `presence = 'missing'` rows from the SQLite catalog (never touches disk)
        #[arg(long)]
        prune: bool,

        /// Also prune records without a recently observed copy (never bypass retention or pending operations)
        #[arg(long, requires = "prune")]
        include_unverified: bool,

        /// Match any of known, unverified, lost, eligible, protected (comma-separated or repeated)
        #[arg(long, value_delimiter = ',', value_name = "STATUS")]
        status: Vec<wing_photovault_db::MissingStatus>,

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

    /// Inspect, monitor, and control background/foreground jobs recorded in jobs.db
    Jobs(Box<JobsArgs>),

    /// Resident job manager with single-instance guard and Local IPC (`run`, `status`, `stop`, `watch`)
    Daemon(Box<DaemonArgs>),

    /// Inspect and trigger periodic scheduled tasks defined in `[schedule]` (`status`, `tick`, `reset`)
    Schedule(Box<ScheduleArgs>),
}

#[derive(Debug, Args)]
#[command(infer_subcommands = true)]
pub(crate) struct ScheduleArgs {
    #[command(subcommand)]
    pub(crate) subcommand: ScheduleSubcommand,
}

#[derive(Debug, Subcommand)]
pub(crate) enum ScheduleSubcommand {
    /// Show configured periodic tasks and their persisted run state (read-only)
    Status,

    /// Evaluate due periodic tasks and enqueue at most one job per task
    Tick {
        /// Preview which tasks would be enqueued without mutating jobs.db
        #[arg(short = 'n', long)]
        dry_run: bool,

        /// Enqueue due tasks without waking the daemon or spawning a standalone dispatcher
        #[arg(long = "no-dispatch")]
        no_dispatch: bool,
    },

    /// Reset consecutive failure count for a scheduled task so auto-triggering can resume
    Reset {
        /// Task ID defined in `[[schedule.tasks]].id`
        #[arg(value_name = "TASK_ID")]
        task_id: String,
    },
}

#[derive(Debug, Args)]
#[command(infer_subcommands = true)]
pub(crate) struct DaemonArgs {
    #[command(subcommand)]
    pub(crate) subcommand: DaemonSubcommand,
}

#[derive(Debug, Subcommand)]
pub(crate) enum DaemonSubcommand {
    /// Run the resident job manager loop with single-instance lock and Local IPC
    Run {
        /// Polling interval in milliseconds while active (50..5000)
        #[arg(long = "interval-ms", default_value_t = 250)]
        interval_ms: u64,

        /// Polling interval in milliseconds while idle (100..30000)
        #[arg(long = "idle-interval-ms", default_value_t = 1500)]
        idle_interval_ms: u64,

        /// Automatically exit after N idle seconds with no subscribers (0 = stay resident)
        #[arg(long = "idle-exit-secs", default_value_t = 0)]
        idle_exit_secs: u64,

        /// Detect and safely recover/re-queue eligible interrupted jobs before starting dispatch
        #[arg(long = "resume-interrupted")]
        resume_interrupted: bool,
    },

    /// Query the running daemon status over Local IPC
    Status,

    /// Request graceful shutdown of the running daemon over Local IPC
    Stop {
        /// Maximum time to wait for daemon shutdown in milliseconds
        #[arg(long = "timeout-ms", default_value_t = 5000)]
        timeout_ms: u64,
    },

    /// Subscribe to daemon snapshot and live delta job events over Local IPC
    Watch,

    /// Manage per-user OS logon autostart for `wingpv daemon run`
    Autostart(DaemonAutostartArgs),
}

#[derive(Debug, Args)]
#[command(infer_subcommands = true)]
pub(crate) struct DaemonAutostartArgs {
    #[command(subcommand)]
    pub(crate) action: DaemonAutostartAction,
}

#[derive(Debug, Subcommand)]
pub(crate) enum DaemonAutostartAction {
    /// Show whether OS logon autostart is installed for this config
    Status {
        /// Check a specific autostart entry ID even if the config file was removed
        #[arg(long = "entry-id")]
        entry_id: Option<String>,
    },

    /// Register per-user OS logon autostart (`wingpv daemon run --resume-interrupted`)
    Install {
        /// Preview the autostart entry without modifying OS settings
        #[arg(short = 'n', long = "dry-run")]
        dry_run: bool,

        /// Do not pass `--resume-interrupted` to `daemon run` on logon
        #[arg(long = "no-resume-interrupted")]
        no_resume_interrupted: bool,
    },

    /// Remove per-user OS logon autostart for this config
    Uninstall {
        /// Preview removal without modifying OS settings
        #[arg(short = 'n', long = "dry-run")]
        dry_run: bool,

        /// Remove a specific autostart entry ID even if the config file was removed or corrupted
        #[arg(long = "entry-id")]
        entry_id: Option<String>,
    },
}

#[derive(Debug, Args)]
#[command(infer_subcommands = true)]
pub(crate) struct JobsArgs {
    #[command(subcommand)]
    pub(crate) subcommand: Option<JobsSubcommand>,

    /// Include terminal jobs (`completed`, `cancelled`, `failed`) when listing
    #[arg(long)]
    pub(crate) all: bool,

    /// Show jobs across all catalogs stored in the same jobs.db (default: current catalog only)
    #[arg(long = "all-catalogs")]
    pub(crate) all_catalogs: bool,

    /// Filter by job state (comma-separated or repeatable, e.g. `running,paused`)
    #[arg(long)]
    pub(crate) state: Vec<String>,

    /// Maximum number of jobs to display (0 = unlimited)
    #[arg(long, default_value_t = 50)]
    pub(crate) limit: usize,

    /// Probe attempt OS locks for this catalog/host and mark crashed live jobs as `interrupted` before listing
    #[arg(long = "detect-interrupted")]
    pub(crate) detect_interrupted: bool,

    /// Safely recover `op_group_id`-scoped pending journals and re-queue eligible interrupted jobs
    #[arg(long = "resume-interrupted")]
    pub(crate) resume_interrupted: bool,

    /// Preview `--resume-interrupted` decisions without modifying jobs.db or catalog DB
    #[arg(short = 'n', long)]
    pub(crate) dry_run: bool,

    /// With `--resume-interrupted`, re-queue eligible jobs without waking or spawning a dispatcher
    #[arg(long = "no-dispatch")]
    pub(crate) no_dispatch: bool,
}

#[derive(Debug, Subcommand)]
pub(crate) enum JobsSubcommand {
    /// Show detailed status, resources, and attempt history for a job
    Show {
        /// Target job ID
        job_id: String,
    },

    /// Follow a job's state and progress updates until it pauses, blocks, or finishes
    Follow {
        /// Target job ID
        job_id: String,

        /// Polling interval in milliseconds (50..10000)
        #[arg(long = "interval-ms", default_value_t = 500)]
        interval_ms: u64,
    },

    /// Request a cooperative pause at the next safe batch boundary
    Pause {
        /// Target job ID
        job_id: String,
    },

    /// Re-queue a `paused` or `blocked` job so it can be resumed
    Resume {
        /// Target job ID
        job_id: String,
    },

    /// Request cancellation of a queued, running, pausing, paused, or blocked job
    Cancel {
        /// Target job ID
        job_id: String,
    },

    /// Purge old `completed` / `cancelled` job records (never purges `failed` or `blocked`)
    Purge {
        /// Delete finished jobs older than N days (default: `[jobs].retention_days`)
        #[arg(long = "older-than-days")]
        older_than_days: Option<u32>,

        /// Always retain at least N most recently finished jobs (default: `[jobs].keep_recent`)
        #[arg(long)]
        keep: Option<usize>,

        /// Purge finished jobs across all catalogs in jobs.db (default: current catalog only)
        #[arg(long = "all-catalogs")]
        all_catalogs: bool,

        /// Preview how many finished jobs would be purged without modifying jobs.db
        #[arg(short = 'n', long)]
        dry_run: bool,
    },

    /// Dispatch queued jobs according to priority, concurrency, and device/io_group rules
    Run {
        /// Execute a single scheduling tick instead of draining the queue
        #[arg(long)]
        once: bool,

        /// Polling interval in milliseconds while waiting for active workers (50..5000)
        #[arg(long = "interval-ms", default_value_t = 200)]
        interval_ms: u64,
    },
}

#[derive(Debug, Args)]
#[command(infer_subcommands = true)]
pub(crate) struct DbArgs {
    #[command(subcommand)]
    pub(crate) subcommand: DbSubcommand,
}

#[derive(Debug, Subcommand)]
pub(crate) enum DbSubcommand {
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
pub(crate) struct ManifestArgs {
    #[command(subcommand)]
    pub(crate) subcommand: ManifestSubcommand,
}

#[derive(Debug, Subcommand)]
pub(crate) enum ManifestSubcommand {
    /// Export a storage's indexed files (hashes + EXIF) as a portable JSONL manifest
    Export {
        /// Storage ID to export (positional form: `manifest export <STORAGE_ID> [OUT_JSONL]`)
        #[arg(value_name = "STORAGE_ID", conflicts_with = "storage")]
        storage_pos: Option<String>,

        /// Output JSONL file path (positional form; prints to stdout if omitted)
        #[arg(value_name = "OUT_JSONL", conflicts_with = "output")]
        output_pos: Option<PathBuf>,

        /// Storage ID to export (flag form; compatible alias for `<STORAGE_ID>`)
        #[arg(long)]
        storage: Option<String>,

        /// Output JSONL file path (flag form; prints to stdout if omitted)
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

        /// Hash algorithm override (`blake3` or `sha256`; defaults to config `hash.algorithm`)
        #[arg(long, value_name = "blake3|sha256")]
        hash: Option<String>,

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

        /// Exclude relative path prefix or directory name (repeatable, e.g. `--exclude Export`)
        #[arg(long = "exclude", value_name = "PATH")]
        exclude: Vec<String>,

        /// Emit EOF sentinel and wait for `"ACK\n"` on stdin before saving `--state-cache`
        #[arg(long)]
        wait_cache_ack: bool,
    },

    /// Import a JSONL manifest generated by a remote/NAS local scan (or `-` for stdin) into this host's DB
    Import {
        /// Path to the JSONL manifest file (or `-` to read from stdin)
        input: PathBuf,

        /// Override storage_id in the manifest with a configured storage ID
        #[arg(long)]
        storage: Option<String>,
    },

    /// Kick off a local manifest scan on a remote NAS over hardened SSH and stream records into this host's DB
    RemoteScan {
        /// Configured storage ID with `[[storages]].remote_scan` settings
        #[arg(value_name = "STORAGE_ID")]
        storage: String,

        /// Preview the hardened SSH command without opening the DB or connecting
        #[arg(short = 'n', long)]
        dry_run: bool,

        /// Override `--max-files` on the remote scanner
        #[arg(long)]
        max_files: Option<usize>,

        /// Override `--changed-since` on the remote scanner (e.g. `24h`, `7d`, `2026-12-01`)
        #[arg(long)]
        changed_since: Option<String>,

        /// Override `--cooldown-every` on the remote scanner
        #[arg(long)]
        cooldown_every: Option<usize>,

        /// Override `--cooldown-secs` on the remote scanner
        #[arg(long)]
        cooldown_secs: Option<u64>,
    },
}

#[derive(Debug, Args)]
pub(crate) struct DbBackupArgs {
    /// Output snapshot .db path (defaults to `<backup_dir>/wing-photovault-<YYYYMMDD-HHMMSS>.db`)
    pub(crate) output: Option<PathBuf>,

    /// Number of recent auto-named snapshots to retain in the destination directory (0 = keep all)
    #[arg(long, default_value_t = 5)]
    pub(crate) keep: usize,

    /// Also mirror the DB snapshot and wing-photovault.toml into `<root>/.wing-photovault-meta/` on a separate-failure-domain writable managed storage
    #[arg(long)]
    pub(crate) mirror: bool,

    /// Explicitly select the writable managed storage ID for mirroring (refuses read_only/external backups)
    #[arg(long)]
    pub(crate) mirror_storage: Option<String>,

    /// Preview snapshot output, mirror target, and rotation plan without writing or deleting files
    #[arg(short = 'n', long)]
    pub(crate) dry_run: bool,
}

#[derive(Debug, Args)]
pub(crate) struct DbRestoreArgs {
    /// Source SQLite snapshot .db file to restore from
    pub(crate) backup_db: PathBuf,

    /// Destination DB path (defaults to general.db_path from config)
    #[arg(long)]
    pub(crate) to: Option<PathBuf>,

    /// Optional wing-photovault.toml backup file to restore alongside the database
    #[arg(long)]
    pub(crate) config_from: Option<PathBuf>,

    /// Verify snapshot integrity and preview restore plan without modifying existing DB or config
    #[arg(short = 'n', long)]
    pub(crate) dry_run: bool,
}

#[derive(Debug, Args)]
pub(crate) struct TrashArgs {
    /// Target file in `storage:rel_path` format for `--put` (e.g. `ssd_hot_j:2026/2026_12_01/IMG_0099.CR3`)
    #[arg(value_name = "TARGET")]
    pub(crate) target: Option<String>,

    /// List files currently in trash (default read-only behavior)
    #[arg(short = 'l', long)]
    pub(crate) list: bool,

    /// Move specified managed file(s)/asset(s) into `<storage_root>/.wing-photovault-trash/` via O(1) rename
    #[arg(long, conflicts_with_all = ["restore", "restore_all", "quarantine", "quarantine_all", "delete", "clean"])]
    pub(crate) put: bool,

    /// Restore trashed record ID(s) back to their original path and Asset ID (e.g. `5`, `1-3,7`)
    #[arg(long, value_name = "SPEC", conflicts_with_all = ["put", "restore_all", "quarantine", "quarantine_all", "delete", "clean"])]
    pub(crate) restore: Option<String>,

    /// Restore all active trashed files back to their original paths
    #[arg(long, conflicts_with_all = ["put", "restore", "quarantine", "quarantine_all", "delete", "clean"])]
    pub(crate) restore_all: bool,

    /// Move trashed record ID(s) back to quarantine (e.g. `5`, `1-3,7`)
    #[arg(long, value_name = "SPEC", conflicts_with_all = ["put", "restore", "restore_all", "quarantine_all", "delete", "clean", "to", "rename_on_conflict"])]
    pub(crate) quarantine: Option<String>,

    /// Move all active trashed files back to quarantine
    #[arg(long, conflicts_with_all = ["put", "restore", "restore_all", "quarantine", "delete", "clean", "to", "rename_on_conflict"])]
    pub(crate) quarantine_all: bool,

    /// Restore to an alternate directory or renamed path (`storage:rel_path` inside Vault, or a local path outside Vault; use with `--restore` / `--restore-all`)
    #[arg(long, value_name = "DEST", conflicts_with_all = ["put", "quarantine", "quarantine_all", "delete", "clean"])]
    pub(crate) to: Option<String>,

    /// Automatically append `_restored` / `_restored_2` ... when a file already exists at the restore destination
    #[arg(long, conflicts_with_all = ["put", "quarantine", "quarantine_all", "delete", "clean"])]
    pub(crate) rename_on_conflict: bool,

    /// Permanently delete specified trashed record ID(s) from disk and DB (e.g. `1-3,7`)
    #[arg(long, value_name = "SPEC", conflicts_with_all = ["put", "restore", "restore_all", "quarantine", "quarantine_all", "clean"])]
    pub(crate) delete: Option<String>,

    /// Empty trash permanently (combine with `--expired` to delete only expired items)
    #[arg(long, conflicts_with_all = ["put", "restore", "restore_all", "quarantine", "quarantine_all", "delete"])]
    pub(crate) clean: bool,

    /// Restrict `--list` or `--clean` to items past `[trash].retention_days`
    #[arg(long)]
    pub(crate) expired: bool,

    /// Target file ID(s) for `--put` (repeatable)
    #[arg(long = "file-id")]
    pub(crate) file_ids: Vec<i64>,

    /// Target Asset ID(s) for `--put` (selects present files on writable non-backup storages; repeatable)
    #[arg(long = "asset-id")]
    pub(crate) asset_ids: Vec<i64>,

    /// Allow moving the LAST remaining copy of a content into trash (with warning)
    #[arg(long)]
    pub(crate) allow_last_copy: bool,

    /// Maximum number of trashed records to list (0 = unlimited)
    #[arg(long, default_value_t = 50)]
    pub(crate) limit: usize,

    /// Skip interactive y/N confirmation prompt
    #[arg(long)]
    pub(crate) yes: bool,

    /// Preview trash action without moving/deleting files or modifying the database
    #[arg(short = 'n', long)]
    pub(crate) dry_run: bool,
}

#[derive(Debug, Args)]
pub(crate) struct MoveArgs {
    /// Source target: `<storage[:path]>` or tier name (`hot` / `warm` / `archive`; optional with `-l` or date + `--to`/`--demote`)
    #[arg(value_name = "SRC_TARGET")]
    pub(crate) src_target: Option<String>,

    /// Destination writable storage ID or tier name (`hot` / `warm` / `archive`; omit with `-l` or `--to`/`--demote`)
    #[arg(value_name = "DST_STORAGE")]
    pub(crate) dst_storage: Option<String>,

    /// Destination writable storage ID or tier name (`hot` / `warm` / `archive`; auto-selects highest-priority drive with free space)
    #[arg(long, value_name = "TIER_OR_STORAGE")]
    pub(crate) to: Option<String>,

    /// Demote by 1 or 2 tiers (`1`: hot->warm / warm->archive, `2`: hot->archive)
    #[arg(long, value_name = "STEPS", num_args = 0..=1, default_missing_value = "1")]
    pub(crate) demote: Option<u8>,

    /// List tier distribution and event/date folders sorted oldest-first (cross-tier when source is omitted)
    #[arg(short = 'l', long = "list", alias = "list-folders")]
    pub(crate) list_folders: bool,

    /// Restrict move/list to a specific 4-digit capture year (e.g. 2025)
    #[arg(long)]
    pub(crate) year: Option<String>,

    /// Restrict move/list to a specific capture date (`YYYY`, `YYYY-MM`, or `YYYY-MM-DD`)
    #[arg(long, value_name = "DATE")]
    pub(crate) date: Option<String>,

    /// Capture date lower bound (`YYYY`, `YYYY-MM`, `YYYY-MM-DD`, or ISO timestamp)
    #[arg(long, value_name = "DATE")]
    pub(crate) since: Option<String>,

    /// Capture date upper bound (`YYYY`, `YYYY-MM`, `YYYY-MM-DD`, or ISO timestamp)
    #[arg(long, value_name = "DATE")]
    pub(crate) until: Option<String>,

    /// Select folders whose newest capture date is older than N days
    #[arg(long)]
    pub(crate) older_than_days: Option<u64>,

    /// Auto-select oldest eligible folders until at least this amount of space is freed (e.g. `1TB`, `500GB`, `200GiB`)
    #[arg(long, value_name = "SIZE")]
    pub(crate) free: Option<String>,

    /// Auto-select oldest eligible folders until at least this many GB are freed from source
    #[arg(long)]
    pub(crate) free_gb: Option<f64>,

    /// Cascade oldest folders down tiers (`HOT -> WARM -> ARCHIVE`) to make room for `--free` / `--free-gb`
    #[arg(long)]
    pub(crate) cascade: bool,

    /// With `--cascade`, allow deleting backed-up oldest folders from `ARCHIVE` when `ARCHIVE` is full (requires backup copy)
    #[arg(long)]
    pub(crate) evict_backed_archive: bool,

    /// Allow moving files that do not yet have a backup copy (default: skip unbacked files)
    #[arg(long)]
    pub(crate) allow_unbacked: bool,

    /// Also move assets marked `hot_pinned` (default: protect pinned assets on Hot storages)
    #[arg(long)]
    pub(crate) include_pinned: bool,

    /// Override parallel I/O worker count for copy/verify
    #[arg(long)]
    pub(crate) workers: Option<usize>,

    /// Skip interactive confirmation prompt
    #[arg(long)]
    pub(crate) yes: bool,

    /// Preview folders, file counts, and space simulation without moving files or modifying DB
    #[arg(short = 'n', long)]
    pub(crate) dry_run: bool,
}

#[derive(Debug, Args)]
pub(crate) struct DerivativesArgs {
    /// Optional target in `<storage>` or `<storage>:<rel_path_prefix>` format (e.g. `hdd_archive_f:2017/`)
    #[arg(value_name = "TARGET")]
    pub(crate) target: Option<String>,

    /// Case-insensitive substring or wildcard (`*`, `?`) filter against relative path (leading `/` anchors to root, e.g. `/2025/*.dng`)
    #[arg(long = "path", alias = "path-contains")]
    pub(crate) path_contains: Option<String>,

    /// Case-insensitive regex filter against relative path (override case with `(?-i)`)
    #[arg(long = "path-regex", alias = "path-rx")]
    pub(crate) path_regex: Option<String>,

    /// List currently linked exported derivatives (default read-only behavior)
    #[arg(short = 'l', long)]
    pub(crate) list: bool,

    /// Preview unlinked derivative (JPEG / Enhanced DNG / Video) candidates without modifying the database
    #[arg(long)]
    pub(crate) candidates: bool,

    /// Link candidate derivatives (JPEG / Enhanced DNG / Video) to their original logical Assets (use `-n/--dry-run` to preview)
    #[arg(long)]
    pub(crate) link: bool,

    /// Unlink a linked derivative (`role=exported`) back into an independent original Asset (DB-only; requires `<storage>:<rel_path>` or `--file-id`)
    #[arg(long)]
    pub(crate) unlink: bool,

    /// Specific file ID to unlink (alternative to positional `<storage>:<rel_path>` with `--unlink`)
    #[arg(long)]
    pub(crate) file_id: Option<i64>,

    /// With `--unlink`, unlink all copies sharing the same content across storages in one transaction (required when multiple copies exist)
    #[arg(long)]
    pub(crate) all_copies: bool,

    /// Only link/preview RAW-backed original Assets (skip JPEG-only -> JPEG-only and Video -> Video derivatives)
    #[arg(long)]
    pub(crate) raw_only: bool,

    /// Minimum confidence level to include/apply (high = serial/WPV ID/ts+subsec+model+stem, medium = ts+model etc., low = all)
    #[arg(long, value_enum, default_value_t = CliDerivativeConfidence::Low)]
    pub(crate) min_confidence: CliDerivativeConfidence,

    /// Restrict candidates/linking to a single exact confidence level (e.g. `--candidates --confidence low`)
    #[arg(long, value_enum)]
    pub(crate) confidence: Option<CliDerivativeConfidence>,

    /// Case-insensitive substring filter against match evidence (e.g. "j2j:", "v2v:", "ts+model+stem+exposure", "no-serial")
    #[arg(long)]
    pub(crate) evidence: Option<String>,

    /// Filter by capture year (e.g. 2006; shorthand for `--since YYYY --until YYYY`)
    #[arg(long)]
    pub(crate) year: Option<u16>,

    /// Capture date lower bound (`YYYY`, `YYYY-MM`, `YYYY-MM-DD`, or ISO timestamp)
    #[arg(long)]
    pub(crate) since: Option<String>,

    /// Capture date upper bound (`YYYY`, `YYYY-MM`, `YYYY-MM-DD`, or ISO timestamp)
    #[arg(long)]
    pub(crate) until: Option<String>,

    /// Maximum number of rows/samples to display (0 = all)
    #[arg(long, default_value_t = 30)]
    pub(crate) limit: usize,

    /// Preview linking/unlinking without modifying the database
    #[arg(short = 'n', long)]
    pub(crate) dry_run: bool,
}

#[derive(Debug, Args)]
pub(crate) struct ImportArgs {
    /// 取り込み元のカードまたはフォルダ（例: L:\DCIM）
    pub(crate) source: PathBuf,

    /// 取り込み先ストレージ ID（省略時はオンラインの最も優先度が高い hot ストレージを自動選択）
    #[arg(long)]
    pub(crate) to: Option<String>,

    /// 日付フォルダ末尾に付けるイベント名（例: vacation -> 2026_08_15_vacation）
    #[arg(long = "event", alias = "subdir")]
    pub(crate) event: Option<String>,

    /// 日付フォルダ構成（YYYY/YYYY_MM_DD [既定], YYYY/MM/YYYY_MM_DD, YYYY-MM-DD, flat）
    #[arg(long = "layout", alias = "date-layout", default_value = "YYYY/YYYY_MM_DD")]
    pub(crate) layout: String,

    /// カメラ側サブフォルダ（100EOSR5 等）を維持せず日付フォルダ直下へ配置（既定: 維持して連番衝突を防止）
    #[arg(long)]
    pub(crate) no_camera_dir: bool,

    /// カード内のサイドカーファイル（.xmp, .thm）を除外（既定: 同梱）
    #[arg(long)]
    pub(crate) no_sidecars: bool,

    /// 並列処理ワーカー数を上書き（例: CFexpress なら 8、SD なら 2〜4）
    #[arg(long)]
    pub(crate) workers: Option<usize>,

    /// スクリプト互換用のノーオペオプション（import は非破壊のため確認なしで即実行）
    #[arg(long, hide = true)]
    pub(crate) yes: bool,

    /// プレビューのみ表示して終了（ファイル・DB 非変更）
    #[arg(short = 'n', long)]
    pub(crate) dry_run: bool,
}

#[derive(Debug, Args)]
pub(crate) struct BackupArgs {
    /// 優先バックアップ対象（`<storage>` または `<storage>:<パス/パターン>`、ワイルドカード `*`/`?` 可。例: `ssd_hot_j:2026/*Tsuiki*`）
    #[arg(value_name = "TARGET")]
    pub(crate) target: Option<String>,

    /// 相対パスに対する部分一致またはワイルドカード（`*`, `?`）絞り込み（先頭 `/` でルート固定、例: `Tsuiki`, `/2026/*.CR3`）
    #[arg(long = "path", alias = "path-contains", value_name = "PATTERN")]
    pub(crate) path_contains: Option<String>,

    /// 相対パスに対する正規表現絞り込み（大文字小文字無視、`(?-i)` で区別）
    #[arg(long = "path-regex", alias = "path-rx", value_name = "REGEX")]
    pub(crate) path_regex: Option<String>,

    /// 同期先 Managed Backup（または `--restore` 時の復元先管理ストレージ／ティア `hot`/`warm`/`archive`）を指定
    #[arg(long)]
    pub(crate) to: Option<String>,

    /// 媒体故障・誤削除・作業用呼び戻し時にバックアップから `--to <DST|hot|warm|archive>` へ元パス・Asset ID 維持で非破壊コピー復元（`<BACKUP[:path]>`、日付指定時は省略可）
    #[arg(
        long,
        value_name = "BACKUP_TARGET",
        num_args = 0..=1,
        default_missing_value = "auto",
        conflicts_with_all = ["target", "skip_exported"]
    )]
    pub(crate) restore: Option<String>,

    /// `--restore` 時の撮影日絞り込み（`YYYY`, `YYYY-MM`, `YYYY-MM-DD`）
    #[arg(long, value_name = "DATE")]
    pub(crate) date: Option<String>,

    /// `--restore` 時の撮影日下限（`YYYY`, `YYYY-MM`, `YYYY-MM-DD`）
    #[arg(long, value_name = "DATE")]
    pub(crate) since: Option<String>,

    /// `--restore` 時の撮影日上限（`YYYY`, `YYYY-MM`, `YYYY-MM-DD`）
    #[arg(long, value_name = "DATE")]
    pub(crate) until: Option<String>,

    /// 親 Asset のオリジナルがバックアップ済みの派生 JPEG（role=exported）を除外
    #[arg(long)]
    pub(crate) skip_exported: bool,

    /// サイドカーファイル（.xmp, .thm）を同期対象から除外（既定: 同梱）
    #[arg(long)]
    pub(crate) no_sidecars: bool,

    /// 今回の実行で同期するユニークコンテンツの最大件数（0 = 無制限）
    #[arg(long, default_value_t = 0)]
    pub(crate) limit: usize,

    /// N 件同期ごとに `--cooldown-secs` 秒休止（HDD 発熱対策）
    #[arg(long, default_value_t = 0)]
    pub(crate) cooldown_every: usize,

    /// クールダウン休止の秒数
    #[arg(long, default_value_t = 0)]
    pub(crate) cooldown_secs: u64,

    /// Require AC power (Fail Closed on battery or unknown power state)
    #[arg(long = "ac-power-only")]
    pub(crate) ac_power_only: bool,

    /// 確認プロンプトを省略して実行（スケジュール実行向け）
    #[arg(long)]
    pub(crate) yes: bool,

    /// プレビューのみ表示して終了（ファイル・DB 非変更）
    #[arg(short = 'n', long)]
    pub(crate) dry_run: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum CoverageMetric {
    Assets,
    Bytes,
}

#[derive(Debug, Subcommand)]
pub(crate) enum StatsSubcommand {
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
pub(crate) struct StatsArgs {
    /// Subcommand (`storage`, `gear`, or `photos`; omit for overall summary)
    #[command(subcommand)]
    pub(crate) subcommand: Option<StatsSubcommand>,

    /// Also show percentage share for backup coverage, formats, cameras, and lenses
    #[arg(long, global = true)]
    pub(crate) percent: bool,

    /// Filter statistics to a specific 4-digit capture year (e.g. 2025)
    #[arg(long, global = true)]
    pub(crate) year: Option<String>,

    /// Filter statistics by camera model substring (case-insensitive)
    #[arg(long, global = true)]
    pub(crate) camera: Option<String>,

    /// Filter statistics by lens model substring (case-insensitive)
    #[arg(long, global = true)]
    pub(crate) lens: Option<String>,

    /// Bypass summary cache and recompute directly from database
    #[arg(long, global = true)]
    pub(crate) no_cache: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum ResolveConflictMode {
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
pub(crate) struct ConflictArgs {
    /// Optional target in `<storage>` or `<storage>:<rel_path>` format (e.g. `hdd_archive_f:2017/` or `hdd_archive_f:2017/2017_12_24/IMG_1044.JPG`)
    #[arg(value_name = "TARGET")]
    pub(crate) target: Option<String>,

    /// List same-path differing-content conflicts across managed storages (default read-only behavior)
    #[arg(short = 'l', long)]
    pub(crate) list: bool,

    /// Inspect conflicting files on disk (zero-fill, container/header structure, EXIF, first diff offset) and classify corruption
    #[arg(long)]
    pub(crate) diagnose: bool,

    /// Restrict `--diagnose` or `--resolve` to conflicts diagnosed on disk as `SRC CORRUPT`
    #[arg(long)]
    pub(crate) only_corrupt: bool,

    /// Resolve matching conflict(s): `use-backup`, `rename`, `quarantine`, or `trash`
    #[arg(long, value_enum)]
    pub(crate) resolve: Option<ResolveConflictMode>,

    /// Operation journal entry ID of a failed conflict (auto-fills target storage, path, and backup storage)
    #[arg(long)]
    pub(crate) journal_id: Option<i64>,

    /// Backup/source-of-truth storage ID holding the original file (auto-inferred when unambiguous)
    #[arg(long)]
    pub(crate) backup: Option<String>,

    /// Filename suffix appended before the extension when using `--resolve rename` (default: `_conflict`)
    #[arg(long, default_value = "_conflict")]
    pub(crate) suffix: String,

    /// Override quarantine directory for `--resolve use-backup` or `--resolve quarantine`
    #[arg(long)]
    pub(crate) quarantine_dir: Option<PathBuf>,

    /// Batch `--resolve use-backup` only: allow replacing even when `src_byte_size >= dst_byte_size` (default: Fail Closed skips non-smaller src)
    #[arg(long)]
    pub(crate) allow_larger_src: bool,

    /// With `--resolve trash`, allow trashing a conflicting source file that has no other copy of its content hash
    #[arg(long)]
    pub(crate) allow_last_copy: bool,

    /// Maximum number of sample rows to print in list or batch output (0 = all)
    #[arg(long, default_value_t = 30)]
    pub(crate) limit: usize,

    /// Preview conflict resolution plan without modifying disk or database
    #[arg(short = 'n', long)]
    pub(crate) dry_run: bool,

    /// Skip interactive confirmation prompt
    #[arg(long)]
    pub(crate) yes: bool,
}

#[derive(Debug)]
pub(crate) struct ResolveConflictArgs {
    pub(crate) journal_id: Option<i64>,
    pub(crate) storage: Option<String>,
    pub(crate) path: Option<String>,
    pub(crate) path_prefix: Option<String>,
    pub(crate) all: bool,
    pub(crate) from: Option<String>,
    pub(crate) mode: ResolveConflictMode,
    pub(crate) suffix: String,
    pub(crate) quarantine_to: Option<PathBuf>,
    pub(crate) allow_larger_src: bool,
    pub(crate) limit: usize,
    pub(crate) dry_run: bool,
    pub(crate) yes: bool,
}

#[derive(Debug, Args)]
pub(crate) struct FindArgs {
    /// Optional target in `<storage>` or `<storage>:<rel_path>` format (e.g. `hdd_archive_f:2017/`)
    #[arg(value_name = "TARGET")]
    pub(crate) target: Option<String>,
    /// File extension / format filter (e.g. cr3, jpeg, mp4)
    #[arg(long = "ext", alias = "ext-format")]
    pub(crate) ext: Option<String>,
    #[arg(long)]
    pub(crate) camera: Option<String>,
    #[arg(long)]
    pub(crate) lens: Option<String>,
    /// Filter by capture year (e.g. 2025; shorthand for `--since YYYY --until YYYY`)
    #[arg(long)]
    pub(crate) year: Option<u16>,
    /// Capture date lower bound (`YYYY`, `YYYY-MM`, `YYYY-MM-DD`, or ISO timestamp)
    #[arg(long)]
    pub(crate) since: Option<String>,
    /// Capture date upper bound (`YYYY`, `YYYY-MM`, `YYYY-MM-DD`, or ISO timestamp)
    #[arg(long)]
    pub(crate) until: Option<String>,
    /// Minimum focal length in mm (e.g. 500)
    #[arg(long)]
    pub(crate) min_focal: Option<f64>,
    /// Maximum focal length in mm
    #[arg(long)]
    pub(crate) max_focal: Option<f64>,
    /// Minimum ISO sensitivity (e.g. 3200)
    #[arg(long)]
    pub(crate) min_iso: Option<i64>,
    /// Maximum ISO sensitivity
    #[arg(long)]
    pub(crate) max_iso: Option<i64>,
    /// Minimum aperture F-number (e.g. 2.8)
    #[arg(long)]
    pub(crate) min_f: Option<f64>,
    /// Maximum aperture F-number (e.g. 2.8)
    #[arg(long)]
    pub(crate) max_f: Option<f64>,
    /// Case-insensitive substring or wildcard (`*`, `?`) match against relative path (leading `/` anchors to root, e.g. `/2025/*.dng`)
    #[arg(long, alias = "path-contains")]
    pub(crate) path: Option<String>,
    /// Case-insensitive regex filter against relative path (override case with `(?-i)`)
    #[arg(long = "path-regex", alias = "path-rx")]
    pub(crate) path_regex: Option<String>,
    /// Exact logical asset_id filter
    #[arg(long)]
    pub(crate) asset_id: Option<i64>,
    /// Exact catalog file_id filter (e.g. from `#12345` shown in `find` output)
    #[arg(long)]
    pub(crate) file_id: Option<i64>,
    /// Filter by file role (original, backup, exported, sidecar)
    #[arg(long)]
    pub(crate) role: Option<String>,
    /// Filter by file presence (present, missing, corrupted, all; default: present)
    #[arg(long, default_value = "present")]
    pub(crate) presence: String,
    /// Only show files whose content is NOT backed up on any backup-tier storage
    #[arg(long)]
    pub(crate) unbacked: bool,
    /// Only show files whose content also exists on this storage (repeatable)
    #[arg(long = "on", value_name = "STORAGE")]
    pub(crate) on_storages: Vec<String>,
    /// Only show files whose content does NOT exist on this storage (repeatable)
    #[arg(long = "not-on", value_name = "STORAGE")]
    pub(crate) not_on_storages: Vec<String>,
    /// Only show files first cataloged at or after this time (e.g. `10m`, `24h`, `7d`, `2026-12-07`)
    #[arg(long, value_name = "DURATION_OR_DATE")]
    pub(crate) added_since: Option<String>,
    /// Only show files whose catalog record was updated at or after this time (e.g. `10m`, `24h`, `7d`, `2026-12-07`)
    #[arg(long, value_name = "DURATION_OR_DATE")]
    pub(crate) updated_since: Option<String>,
    /// Maximum number of results to return (`0` = unlimited)
    #[arg(long, default_value_t = 100)]
    pub(crate) limit: usize,
    /// Keyset pagination cursor returned by a previous page (`v1:<file_id>:<captured_at>`)
    #[arg(long)]
    pub(crate) cursor: Option<String>,
    /// With `--format json`, wrap results in `{ items, has_more, next_cursor }`
    #[arg(long)]
    pub(crate) page_info: bool,
    /// Show rich per-file catalog details (exact bytes, hash, mtime, resolution, and all copies across storages)
    #[arg(long)]
    pub(crate) details: bool,

    /// Inspect matched files on disk (read-only: zero-fill, container/header structure, EXIF, and hash verification)
    #[arg(long)]
    pub(crate) diagnose: bool,

    /// Show native OS full filesystem paths instead of `<storage>:/<rel_path>` in text list output
    #[arg(long)]
    pub(crate) full_path: bool,

    /// Perform hash-verified non-destructive copy of matched files to this destination directory
    #[arg(long)]
    pub(crate) copy_to: Option<PathBuf>,
    /// With `--copy-to`, also copy paired RAW/JPEG and linked .xmp/.thm sidecars of matched assets
    #[arg(long)]
    pub(crate) with_companions: bool,
    /// With `--copy-to`, place copied files directly in `<copy-to>/<filename>` instead of preserving subdirectories
    #[arg(long)]
    pub(crate) flat: bool,
    /// With `--copy-to`, prefix filenames with `<PREFIX>_<ASSETID>_` (default prefix `WPV`) to avoid frame-number collisions while keeping RAW/JPEG/XMP paired
    #[arg(long)]
    pub(crate) unique_names: bool,
    /// Custom filename prefix for `--copy-to --unique-names` (default: `WPV`; specifying this also enables unique naming)
    #[arg(long)]
    pub(crate) name_prefix: Option<String>,
    /// With `--copy-to`, preview the copy plan without creating directories or writing files
    #[arg(short = 'n', long)]
    pub(crate) dry_run: bool,
}
