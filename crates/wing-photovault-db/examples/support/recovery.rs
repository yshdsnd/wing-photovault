//! Offline rehearsal only. No production configuration or live catalog writes.
use super::{gate, Result};
use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use std::{fs, path::Path};

pub fn standalone(path: &Path) -> Result<()> {
    for ext in ["-wal", "-shm", "-journal"] {
        let mut side = path.as_os_str().to_owned();
        side.push(ext);
        if Path::new(&side).try_exists()? {
            return Err("use closed standalone files".into());
        }
    }
    Ok(())
}

pub fn digest(path: &Path) -> Result<String> {
    standalone(path)?;
    let mut h = blake3::Hasher::new();
    h.update_reader(fs::File::open(path)?)?;
    standalone(path)?;
    Ok(h.finalize().to_hex().to_string())
}

pub fn point(name: &str) {
    #[cfg(test)]
    if std::env::var("WING_TEST_CRASH").as_deref() == Ok(name) {
        std::process::exit(73);
    }
    #[cfg(not(test))]
    let _ = name;
}

// Private, closed copies only. Opening a WAL-mode file read-only can itself
// leave -wal and -shm behind; immutable avoids creating either sidecar.
fn read_copy(path: &Path) -> Result<Connection> {
    standalone(path)?;
    let path = path.to_str().ok_or("invalid snapshot path")?;
    #[cfg(windows)]
    let path = path
        .strip_prefix(r"\\?\")
        .unwrap_or(path)
        .replace('\\', "/");
    let escaped = path
        .replace('%', "%25")
        .replace('?', "%3F")
        .replace('#', "%23");
    Ok(Connection::open_with_flags(
        format!("file:{escaped}?immutable=1"),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )?)
}
fn validate(path: &Path, new: bool) -> Result<()> {
    standalone(path)?;
    let db = read_copy(path)?;
    if new {
        if db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? != 1003
            || db
                .prepare(
                    "SELECT 1 FROM journal_pending UNION ALL SELECT 1 FROM pending_source LIMIT 1",
                )?
                .exists([])?
            || db.prepare("PRAGMA foreign_key_check")?.exists([])?
        {
            return Err("candidate not ready".into());
        }
    } else {
        gate(&db)?;
    }
    Ok(())
}

pub fn initialize(selector: &Path, old: &str, new: &str) -> Result<()> {
    fs::File::options()
        .create_new(true)
        .write(true)
        .open(selector)?;
    let db = Connection::open(selector)?;
    db.execute_batch("CREATE TABLE choice(singleton INTEGER PRIMARY KEY CHECK(singleton=1),active INTEGER NOT NULL CHECK(active IN (0,1)),old_hash TEXT NOT NULL,new_hash TEXT NOT NULL)")?;
    db.execute("INSERT INTO choice VALUES(1,0,?,?)", [old, new])?;
    Ok(())
}

// Reopen on each access, including after a simulated process termination.
pub fn active(selector: &Path) -> Result<bool> {
    let db = Connection::open_with_flags(selector, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    Ok(
        db.query_row("SELECT active FROM choice WHERE singleton=1", [], |r| {
            r.get(0)
        })?,
    )
}
pub fn switch(selector: &Path, old: &Path, new: &Path, target: bool) -> Result<()> {
    let mut db = Connection::open_with_flags(selector, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    db.execute_batch("PRAGMA synchronous=FULL")?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (current, old_hash, new_hash): (bool, String, String) = tx.query_row(
        "SELECT active,old_hash,new_hash FROM choice WHERE singleton=1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    if current == target {
        return Err("unexpected active generation".into());
    }
    validate(old, false)?;
    validate(new, true)?;
    if digest(old)? != old_hash || digest(new)? != new_hash {
        return Err("catalog changed since conversion".into());
    }
    tx.execute("UPDATE choice SET active=? WHERE singleton=1", [target])?;
    point("before_commit");
    tx.commit()?;
    point("after_commit");
    Ok(())
}
pub fn run(dir: &Path, old: &Path, new: &Path, old_hash: &str, new_hash: &str) -> Result<()> {
    let selector = dir.join("selector.db");
    initialize(&selector, old_hash, new_hash)?;
    let mut counts = None;
    for target in [true, false] {
        switch(&selector, old, new, target)?;
        let selected = active(&selector)?;
        if selected != target {
            return Err("incorrect generation after reopen".into());
        }
        let path = if selected { new } else { old };
        let db = read_copy(path)?;
        let files: i64 = db.query_row("SELECT count(*) FROM files", [], |r| r.get(0))?;
        let ids: i64 = db.query_row(
            if selected {
                "SELECT count(*) FROM public_asset_lookup"
            } else {
                "SELECT count(public_id) FROM assets"
            },
            [],
            |r| r.get(0),
        )?;
        println!("reopened,new={selected},files={files},public_ids={ids}");
        if counts
            .replace((files, ids))
            .is_some_and(|previous| previous != (files, ids))
        {
            return Err("file or public ID count differs after rollback".into());
        }
    }
    Ok(())
}
