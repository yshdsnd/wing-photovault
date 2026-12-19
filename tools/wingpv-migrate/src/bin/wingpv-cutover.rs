#![forbid(unsafe_code)]
//! Persistent, explicit cutover controller. Conversion by itself grants no write access.
use clap::{Parser, ValueEnum};
use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use wing_photovault_db::repo::cutover::{identity, Phase, Record};
use wing_photovault_migrate::{
    fingerprint_source,
    output::FileIdentity,
    snapshot::{sidecar_path, SQLITE_SIDECARS},
    MigrationStage,
};

#[path = "../cutover/compare.rs"]
mod compare;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Clone, Copy, ValueEnum, Debug, PartialEq)]
enum Action {
    Prepare,
    Retry,
    Switch,
    Check,
    Resume,
    Rollback,
    Status,
}

#[derive(Parser)]
struct Cli {
    action: Action,
    /// Original closed v10 database. Its sibling .cutover file is the authoritative selector.
    src: PathBuf,
    /// Converted standalone v11 database, required for prepare or retry.
    dst: Option<PathBuf>,
    /// Explicitly approved old_id:target_id pairs already applied to the candidate.
    #[arg(long,value_parser=parse_merge)]
    merge: Vec<(i64, i64)>,
}

use wing_photovault_migrate::parse_merge;

trait Controller {
    fn report(&self) -> serde_json::Value;
    fn next(&self, action: Action) -> Result<Phase>;
}
impl Controller for Record {
    fn report(&self) -> serde_json::Value {
        serde_json::json!({"phase":self.phase,"active":self.active(),"writable":self.phase==Phase::Writable,
            "source":self.src,"candidate":self.dst,"verified_generations":self.generations})
    }
    fn next(&self, action: Action) -> Result<Phase> {
        match (self.phase, action) {
            (Phase::Prepared | Phase::RolledBack, Action::Retry) => Ok(Phase::Prepared),
            (Phase::Prepared, Action::Switch) => Ok(Phase::ReadOnly),
            (Phase::ReadOnly, Action::Check) => Ok(Phase::Checked),
            (Phase::Checked, Action::Resume) => Ok(Phase::Writable),
            (Phase::ReadOnly | Phase::Checked, Action::Rollback) => Ok(Phase::RolledBack),
            (Phase::Writable, _) => {
                Err("writes resumed; preserve both databases and compare changes manually".into())
            }
            _ => Err(format!("invalid transition {:?} -> {action:?}", self.phase).into()),
        }
    }
}

fn encode(r: &Record) -> Result<(String, String)> {
    let json = serde_json::to_string(r)?;
    let digest = blake3::hash(json.as_bytes()).to_string();
    Ok((json, digest))
}

fn reserve(r: &Record) -> Result<()> {
    let mut gate = File::create_new(r.gate())?;
    serde_json::to_writer(&mut gate, &r.src)?;
    gate.sync_all()?;
    #[cfg(unix)]
    File::open(r.dst.parent().ok_or("missing parent")?)?.sync_all()?;
    r.verify_gate()?;
    Ok(())
}

fn install(path: &Path, r: &Record) -> Result<()> {
    let tmp = tempfile::NamedTempFile::new_in(path.parent().ok_or("no selector directory")?)?;
    {
        let db = Connection::open(tmp.path())?;
        db.execute_batch("PRAGMA synchronous=FULL; CREATE TABLE attempts(path TEXT PRIMARY KEY, data TEXT NOT NULL, digest TEXT NOT NULL) STRICT;
            CREATE TABLE selector(id INTEGER PRIMARY KEY CHECK(id=1),data TEXT NOT NULL,digest TEXT NOT NULL) STRICT")?;
        db.execute("INSERT INTO selector VALUES(1,?1,?2)", encode(r)?)?;
    }
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(path)?;
    #[cfg(unix)]
    File::open(path.parent().unwrap())?.sync_all()?;
    Ok(())
}

// Keep handles until the selector commit. Windows denies both write and delete sharing.
fn guard(path: &Path) -> Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.share_mode(1);
    }
    let file = opts
        .open(path)
        .map_err(|e| format!("cannot exclude writers on {}: {e}", path.display()))?;
    #[cfg(unix)]
    file.try_lock()?;
    Ok(file)
}

fn evidence(src: &Path, dst: &Path) -> Result<String> {
    let mut evidence = Vec::new();
    for p in [src, dst] {
        let fp = fingerprint_source(p, MigrationStage::PreflightPaths)?;
        if fp.journal.exists || fp.shm.exists || fp.wal.exists {
            return Err(format!(
                "{}: close and checkpoint cleanly before cutover; sidecar present",
                p.display()
            )
            .into());
        }

        evidence.push((
            identity(p)?,
            fp.main_db.blake3_hex.ok_or("no database digest")?,
        ));
    }
    Ok(serde_json::to_string(&evidence)?)
}

fn validate(r: &mut Record, initial: bool) -> Result<(File, File)> {
    let locks = (guard(&r.src)?, guard(&r.dst)?);
    let before = evidence(&r.src, &r.dst)?;
    if !initial && before != r.evidence {
        return Err("source or candidate identity/hash changed".into());
    }
    let gens = compare::verify(&r.src, &r.dst, &r.merges)?;
    if !initial && gens != r.generations {
        return Err("catalog generation changed".into());
    }
    if evidence(&r.src, &r.dst)? != before {
        return Err("catalog changed during verification".into());
    }
    r.evidence = before;
    r.generations = gens;
    Ok(locks)
}

// POSIX record locks are released when any descriptor for that inode closes.
// After taking them, hash the pinned handles without reopening either catalog.
fn final_check(record: &Record, locks: &(File, File)) -> Result<()> {
    record.verify_gate()?;
    let mut observed = Vec::new();
    for (path, mut file) in [(&record.src, &locks.0), (&record.dst, &locks.1)] {
        #[cfg(unix)]
        rustix::fs::fcntl_lock(file, rustix::fs::FlockOperation::NonBlockingLockShared)?;
        let mut hash = blake3::Hasher::new();
        std::io::copy(&mut file, &mut hash)?;
        let pinned = FileIdentity::from_file(file).ok_or("lost handle")?;
        if FileIdentity::from_regular_non_reparse_path(path)? != Some(pinned) {
            return Err("catalog path changed".into());
        }
        for suffix in SQLITE_SIDECARS {
            match fs::symlink_metadata(sidecar_path(path, suffix)) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                _ => return Err(format!("unexpected {suffix} before commit").into()),
            }
        }
        observed.push((identity(path)?, hash.finalize().to_string()));
    }
    if serde_json::to_string(&observed)? != record.evidence {
        return Err("catalog changed before commit".into());
    }
    Ok(())
}

fn run(cli: Cli) -> Result<()> {
    let src = fs::canonicalize(&cli.src)?;
    if cli.src.file_name() != src.file_name() {
        return Err("use canonical source filename".into());
    }
    let selector = sidecar_path(&src, ".cutover");
    if cli.action == Action::Prepare {
        if selector.try_exists()? {
            return Err("selector exists; use status".into());
        }
        for suffix in SQLITE_SIDECARS {
            if sidecar_path(&selector, suffix).try_exists()? {
                return Err("orphan selector sidecar".into());
            }
        }
        let candidate = cli.dst.ok_or("prepare requires candidate")?;
        let dst = fs::canonicalize(&candidate)?;
        if candidate.file_name() != dst.file_name() || src == dst {
            return Err("use independent canonical candidate".into());
        }
        let mut r = Record {
            phase: Phase::Prepared,
            candidate_identity: identity(&dst)?,
            src,
            dst,
            evidence: String::new(),
            generations: (0, 0),
            merges: cli.merge,
        };
        let locks = validate(&mut r, true)?;
        reserve(&r)?;
        checkpoint("before-install");
        final_check(&r, &locks)?;
        install(&selector, &r)?;
        checkpoint("after-install");
        println!("{}", r.report());
        return Ok(());
    }
    if cli.action != Action::Retry && (cli.dst.is_some() || !cli.merge.is_empty()) {
        return Err("candidate and merges are fixed at prepare".into());
    }
    if FileIdentity::from_regular_non_reparse_path(&selector)?.is_none() {
        return Err("invalid selector".into());
    }
    let mut db = Connection::open_with_flags(&selector, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    db.busy_timeout(std::time::Duration::ZERO)?;
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL")?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut record = Record::read(&tx, &src)?;
    if cli.action == Action::Status {
        println!("{}", record.report());
        return Ok(());
    }
    eprintln!("current selector: {}", record.report());
    let next = record.next(cli.action)?;
    let retry = cli.action == Action::Retry;
    if retry {
        let candidate = cli.dst.ok_or("retry requires a fresh candidate path")?;
        let dst = fs::canonicalize(&candidate)?;
        if candidate.file_name() != dst.file_name() || dst == src || dst == record.dst {
            return Err("retry requires a new canonical candidate".into());
        }
        let used: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM attempts WHERE path=?1)",
            [dst.to_str().ok_or("invalid candidate path")?],
            |r| r.get(0),
        )?;
        if used {
            return Err("previous output cannot be reused".into());
        }
        tx.execute(
            "INSERT INTO attempts SELECT ?1,data,digest FROM selector",
            [record.dst.to_str().ok_or("invalid previous path")?],
        )?;
        record.dst = dst;
        record.candidate_identity = identity(&record.dst)?;
        record.merges = cli.merge;
    } else {
        record.verify_gate()?;
    }
    let locks = validate(&mut record, retry)?;
    if retry {
        reserve(&record)?;
    }
    record.phase = next;
    if tx.execute(
        "UPDATE selector SET data=?1,digest=?2 WHERE id=1",
        encode(&record)?,
    )? != 1
    {
        return Err("selector update failed".into());
    }
    checkpoint("before-commit");
    final_check(&record, &locks)?;
    tx.commit()?;
    checkpoint("after-commit");
    println!("{}", record.report());
    Ok(())
}

fn checkpoint(_name: &str) {
    #[cfg(test)]
    if std::env::var("WINGPV_TEST_INTERRUPT").as_deref() == Ok(_name) {
        std::process::exit(77);
    }
}

#[cfg(test)]
#[path = "../cutover/interrupt.rs"]
mod interrupt;

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("cutover stopped: {e}. Preserve both databases. Check status before any write; retry conversion only to a new path.");
            ExitCode::FAILURE
        }
    }
}
