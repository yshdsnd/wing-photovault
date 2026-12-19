//! The selector is written only by the independent cutover tool.
//! Products consume the committed phase and never infer it from catalog contents.
use crate::database::{sidecar_path, FileIdentity};
use crate::error::{DbError, DbResult};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
};

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone, Copy)]
pub enum Phase {
    Prepared,
    ReadOnly,
    Checked,
    Writable,
    RolledBack,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub phase: Phase,
    pub src: PathBuf,
    pub dst: PathBuf,
    pub evidence: String,
    pub generations: (i64, i64),
    pub merges: Vec<(i64, i64)>,
    pub candidate_identity: String,
}

fn invalid(reason: &str) -> DbError {
    DbError::UnsupportedSchema(format!("cutover: {reason}"))
}

pub fn identity(path: &Path) -> DbResult<String> {
    let id = FileIdentity::from_regular_non_reparse_path(path)?
        .ok_or_else(|| invalid("unknown catalog identity"))?;
    serde_json::to_string(&id).map_err(|_| invalid("invalid identity"))
}

impl Record {
    pub fn read(db: &Connection, src: &Path) -> DbResult<Self> {
        let (data, digest): (String, String) = db.query_row(
            "SELECT data,digest FROM selector WHERE id=1 AND (SELECT count(*) FROM selector)=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if blake3::hash(data.as_bytes()).to_string() != digest {
            return Err(invalid("damaged selector"));
        }
        let record: Self = serde_json::from_str(&data).map_err(|_| invalid("invalid record"))?;
        if record.src != src {
            return Err(invalid("selector belongs to another source"));
        }
        Ok(record)
    }
    pub fn active(&self) -> &Path {
        match self.phase {
            Phase::Prepared | Phase::RolledBack => &self.src,
            _ => &self.dst,
        }
    }
    pub fn writable(&self) -> bool {
        self.phase == Phase::Writable
    }
    pub fn gate(&self) -> PathBuf {
        sidecar_path(&self.dst, ".cutover-gate")
    }
    pub fn verify_gate(&self) -> DbResult<()> {
        if gate_source(&self.dst)?.as_ref() != Some(&self.src)
            || identity(&self.dst)? != self.candidate_identity
        {
            return Err(invalid("changed candidate or gate"));
        }
        Ok(())
    }
}

fn gate_source(candidate: &Path) -> DbResult<Option<PathBuf>> {
    let gate = sidecar_path(candidate, ".cutover-gate");
    match fs::symlink_metadata(&gate) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
        Ok(meta)
            if meta.len() > 256 * 1024
                || super::storage::is_symlink_or_reparse(&meta)
                || !meta.is_file() =>
        {
            return Err(invalid("invalid gate file"))
        }
        _ => (),
    }
    let src: PathBuf =
        serde_json::from_slice(&fs::read(gate)?).map_err(|_| invalid("incomplete gate"))?;
    Ok(Some(src))
}

pub(crate) fn require_write_permission(path: &Path, conn: &Connection) -> DbResult<()> {
    require_permission(path, conn, true).map(drop)
}

/// Returns whether a live connection is allowed. Otherwise use a closed snapshot.
pub(crate) fn require_permission(path: &Path, conn: &Connection, write: bool) -> DbResult<bool> {
    let candidate = fs::canonicalize(path)?;
    let Some(src) = gate_source(&candidate)? else {
        // Conversion always preserves source_migrations. A lost gate must never
        // make a converted candidate look like a native database.
        let converted: bool =
            conn.query_row("SELECT EXISTS(SELECT 1 FROM source_migrations)", [], |r| {
                r.get(0)
            })?;
        if converted {
            return Err(invalid("converted database has no write authorization"));
        }
        return Ok(true);
    };
    let selector = sidecar_path(&src, ".cutover");
    if FileIdentity::from_regular_non_reparse_path(&selector)?.is_none() {
        return Err(invalid("invalid selector"));
    }
    let db = Connection::open_with_flags(selector, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.execute_batch("PRAGMA trusted_schema=OFF")?;
    let record = Record::read(&db, &src)?;
    if record.dst != candidate || record.active() != candidate || (write && !record.writable()) {
        return Err(invalid("writes have not been resumed for this catalog"));
    }
    record.verify_gate()?;
    Ok(record.writable())
}
