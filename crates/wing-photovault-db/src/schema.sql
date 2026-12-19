-- D1 reference for an empty, isolated SQLite database. Never apply to v10.
PRAGMA foreign_keys = ON;
BEGIN;
PRAGMA user_version = 11;
CREATE TABLE schema_migrations (
    version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at INTEGER NOT NULL
) STRICT;
CREATE TABLE source_migrations (
    version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at TEXT NOT NULL
) STRICT;

CREATE TABLE storage_config (
    storage_key INTEGER PRIMARY KEY,
    id TEXT NOT NULL UNIQUE,
    media_type TEXT NOT NULL,
    tier TEXT NOT NULL,
    volume_id TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    access_mode TEXT NOT NULL DEFAULT 'managed',
    backup_mode TEXT NOT NULL DEFAULT 'none',
    failure_domain TEXT,
    priority INTEGER NOT NULL DEFAULT 0,
    backup_domain TEXT,
    retired INTEGER NOT NULL CHECK(retired IN (0,1))
) STRICT;

CREATE TABLE assets (
    legacy_protected INTEGER NOT NULL DEFAULT 0 CHECK(legacy_protected IN (0,1)),
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    captured_at TEXT,
    captured_subsec TEXT,
    camera_make TEXT,
    camera_model TEXT,
    camera_serial TEXT,
    lens_model_raw TEXT,
    lens_model TEXT,
    focal_length_mm REAL,
    focal_length_35mm REAL,
    f_number REAL,
    shutter_speed_s REAL,
    shutter_speed_str TEXT,
    iso INTEGER,
    exposure_bias REAL,
    width INTEGER,
    height INTEGER,
    orientation INTEGER,
    gps_lat REAL,
    gps_lon REAL,
    duration_ms INTEGER,
    fps REAL,
    rating INTEGER NOT NULL DEFAULT 0,
    pick_status TEXT NOT NULL DEFAULT 'unreviewed',
    is_favorite INTEGER NOT NULL DEFAULT 0,
    hot_pinned INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    public_id TEXT NOT NULL CHECK(length(public_id)>0),
    captured_offset_minutes INTEGER CHECK(captured_offset_minutes BETWEEN -1439 AND 1439)
) STRICT;

CREATE TABLE contents (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    hash_algo TEXT NOT NULL,
    hash_hex TEXT NOT NULL,
    byte_size INTEGER NOT NULL,
    partial_hash TEXT,
    media_kind TEXT NOT NULL,
    format TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    UNIQUE(hash_algo, hash_hex)
) STRICT;

CREATE TABLE content_metadata (
    content_id INTEGER PRIMARY KEY REFERENCES contents(id) ON DELETE CASCADE,
    extractor TEXT NOT NULL,
    captured_at TEXT,
    captured_subsec TEXT,
    camera_make TEXT,
    camera_model TEXT,
    camera_serial TEXT,
    lens_model_raw TEXT,
    lens_model TEXT,
    focal_length_mm REAL,
    focal_length_35mm REAL,
    f_number REAL,
    shutter_speed_s REAL,
    shutter_speed_str TEXT,
    iso INTEGER,
    exposure_bias REAL,
    width INTEGER,
    height INTEGER,
    orientation INTEGER,
    gps_lat REAL,
    gps_lon REAL,
    duration_ms INTEGER,
    fps REAL,
    raw_json TEXT,
    extracted_at INTEGER NOT NULL,
    captured_offset_minutes INTEGER CHECK(captured_offset_minutes BETWEEN -1439 AND 1439)
) STRICT;

CREATE TABLE scan_runs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    storage_key INTEGER REFERENCES storage_config(storage_key),
    started_at INTEGER NOT NULL,
    finished_at INTEGER,
    mode TEXT NOT NULL,
    status TEXT NOT NULL,
    files_scanned INTEGER NOT NULL DEFAULT 0,
    files_added INTEGER NOT NULL DEFAULT 0,
    files_updated INTEGER NOT NULL DEFAULT 0,
    files_skipped INTEGER NOT NULL DEFAULT 0,
    files_missing INTEGER NOT NULL DEFAULT 0,
    bytes_hashed INTEGER NOT NULL DEFAULT 0,
    error_count INTEGER NOT NULL DEFAULT 0,
    message TEXT
) STRICT;

CREATE TABLE files (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    storage_key INTEGER NOT NULL REFERENCES storage_config(storage_key),
    rel_path TEXT NOT NULL,
    file_name TEXT NOT NULL,
    file_stem TEXT NOT NULL,
    ext TEXT NOT NULL,
    byte_size INTEGER NOT NULL,
    mtime_ns INTEGER NOT NULL,
    ctime_ns INTEGER,
    content_id INTEGER REFERENCES contents(id),
    asset_id INTEGER REFERENCES assets(id),
    role TEXT NOT NULL DEFAULT 'original',
    presence TEXT NOT NULL DEFAULT 'present',
    last_seen_scan_id INTEGER REFERENCES scan_runs(id),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    last_seen_at INTEGER,
    last_verified_at INTEGER,
    UNIQUE(storage_key, rel_path),
    FOREIGN KEY(asset_id,content_id) REFERENCES asset_contents(asset_id,content_id) ON UPDATE CASCADE
) STRICT;

CREATE TABLE hosts (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    os TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
) STRICT;

CREATE TABLE storage_mounts (
    storage_key INTEGER NOT NULL REFERENCES storage_config(storage_key) ON DELETE CASCADE,
    host_id TEXT NOT NULL REFERENCES hosts(id) ON DELETE CASCADE,
    root_path TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (storage_key, host_id)
) STRICT;

CREATE TABLE journal_history (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    op_group_id TEXT NOT NULL,
    op_type TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('planned','copied','verified','committed','failed','rolled_back','resolved','ignored')),
    host_id TEXT,
    asset_id INTEGER,
    file_id INTEGER,
    src_storage_id TEXT,
    src_rel_path TEXT,
    dst_storage_id TEXT,
    dst_rel_path TEXT,
    expected_algo TEXT,
    expected_hash TEXT,
    actual_hash TEXT,
    byte_size INTEGER,
    error_message TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
) STRICT;

CREATE TABLE catalog_meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL,
    updated_at TEXT NOT NULL
) STRICT;

CREATE TABLE summary_cache (
    cache_key TEXT PRIMARY KEY,
    generation INTEGER NOT NULL,
    payload_json TEXT NOT NULL,
    computed_at INTEGER NOT NULL
) STRICT;

CREATE TABLE mount_probe (
    storage_key INTEGER NOT NULL REFERENCES storage_config(storage_key) ON DELETE CASCADE,
    host_id TEXT NOT NULL,
    probe_id TEXT NOT NULL CHECK(length(probe_id)>0),
    checked_at INTEGER NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('online','offline','failed')),
    detected_id TEXT,
    PRIMARY KEY(storage_key,host_id),
    FOREIGN KEY(storage_key,host_id) REFERENCES storage_mounts(storage_key,host_id) ON DELETE CASCADE
) STRICT;

CREATE TABLE retention_history (
    event_id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL CHECK(kind IN ('trash','quarantine')),
    legacy_id INTEGER NOT NULL,
    source_file INTEGER, source_asset INTEGER, source_content INTEGER,
    storage TEXT NOT NULL, original_path TEXT NOT NULL, original_role TEXT NOT NULL,
    held_path TEXT NOT NULL, hash_algo TEXT NOT NULL, hash_hex TEXT NOT NULL,
    bytes INTEGER NOT NULL, reason TEXT NOT NULL, last_copy INTEGER,
    entered INTEGER NOT NULL, expires INTEGER, restored INTEGER, deleted INTEGER,
    outcome TEXT CHECK(outcome IN ('restored','deleted','trashed','quarantined')),
    UNIQUE(kind,legacy_id)
) STRICT;

CREATE TABLE retained (
    event_id INTEGER PRIMARY KEY REFERENCES retention_history(event_id),
    storage_key INTEGER NOT NULL REFERENCES storage_config(storage_key),
    held_path TEXT NOT NULL,
    asset_id INTEGER REFERENCES assets(id),
    content_id INTEGER NOT NULL REFERENCES contents(id),
    restore_role TEXT NOT NULL,
    observation TEXT NOT NULL DEFAULT 'unknown'
        CHECK(observation IN ('unknown','present','missing','corrupted')),
    FOREIGN KEY(asset_id,content_id) REFERENCES asset_contents(asset_id,content_id) ON UPDATE CASCADE,
    UNIQUE(storage_key,held_path)
) STRICT;

CREATE INDEX idx_files_storage_presence ON files(storage_key, presence);
CREATE INDEX idx_files_content_id ON files(content_id, asset_id);
CREATE INDEX idx_files_asset_id ON files(asset_id);
CREATE INDEX idx_files_stem_ext ON files(file_stem, ext);
CREATE INDEX idx_contents_size ON contents(byte_size);
CREATE INDEX idx_contents_format ON contents(format);
CREATE INDEX idx_assets_captured_at ON assets(captured_at);
CREATE INDEX idx_assets_camera_lens ON assets(camera_model, lens_model);
CREATE INDEX idx_assets_rating_pick ON assets(rating, pick_status);
CREATE UNIQUE INDEX idx_assets_public_id ON assets(public_id);
CREATE INDEX idx_assets_captured_id ON assets(captured_at DESC, id ASC);
CREATE INDEX idx_files_last_verified ON files(storage_key, last_verified_at);
CREATE INDEX idx_files_storage_presence_stem
    ON files(storage_key, presence, file_stem);
CREATE INDEX idx_op_journal_group ON journal_history(op_group_id);
CREATE INDEX idx_op_journal_state ON journal_history(state, updated_at DESC);
CREATE INDEX idx_op_journal_type_created ON journal_history(op_type, created_at DESC);
CREATE INDEX idx_files_presence_content_storage
    ON files(presence, content_id, storage_key);
CREATE INDEX idx_files_presence_rel_path_storage_content
    ON files(presence, rel_path, storage_key, content_id);

CREATE TABLE legacy_location (
    storage_key INTEGER PRIMARY KEY REFERENCES storage_config(storage_key),
    root_path TEXT NOT NULL, status TEXT NOT NULL, last_seen_at INTEGER
) STRICT;
CREATE TRIGGER invalidate_path AFTER UPDATE OF root_path ON storage_mounts
WHEN OLD.root_path IS NOT NEW.root_path BEGIN
    DELETE FROM mount_probe WHERE storage_key=OLD.storage_key AND host_id=OLD.host_id;
END;
CREATE TRIGGER invalidate_identity AFTER UPDATE OF volume_id,retired ON storage_config
WHEN OLD.volume_id IS NOT NEW.volume_id OR OLD.retired<>NEW.retired BEGIN
    DELETE FROM mount_probe WHERE storage_key=OLD.storage_key;
END;

CREATE TABLE asset_contents (
    asset_id INTEGER NOT NULL REFERENCES assets(id),
    content_id INTEGER NOT NULL UNIQUE REFERENCES contents(id),
    PRIMARY KEY(asset_id,content_id)
) STRICT, WITHOUT ROWID;
CREATE TABLE asset_redirects (
    old_id INTEGER PRIMARY KEY, public_id TEXT NOT NULL UNIQUE CHECK(length(public_id)>0),
    asset_id INTEGER NOT NULL REFERENCES assets(id),
    snapshot_json TEXT NOT NULL, CHECK(old_id<>asset_id)
) STRICT;
CREATE INDEX redirects_target ON asset_redirects(asset_id);
CREATE TRIGGER protect_current BEFORE INSERT ON asset_redirects
WHEN EXISTS(SELECT 1 FROM assets WHERE id=NEW.old_id OR public_id=NEW.public_id)
BEGIN SELECT RAISE(ABORT,'alias conflicts with live asset'); END;
CREATE TRIGGER protect_alias AFTER INSERT ON assets
WHEN EXISTS(SELECT 1 FROM asset_redirects WHERE old_id=NEW.id OR public_id=NEW.public_id)
BEGIN SELECT RAISE(ABORT,'reserved asset identity'); END;
CREATE TRIGGER stable_asset BEFORE UPDATE OF id,public_id ON assets
WHEN NEW.id<>OLD.id OR NEW.public_id<>OLD.public_id
BEGIN SELECT RAISE(ABORT,'immutable asset identity'); END;
CREATE TRIGGER stable_alias BEFORE UPDATE OF old_id,public_id ON asset_redirects
BEGIN SELECT RAISE(ABORT,'immutable alias identity'); END;
CREATE TRIGGER keep_alias BEFORE DELETE ON asset_redirects
BEGIN SELECT RAISE(ABORT,'permanent alias'); END;
CREATE TABLE chosen (
    asset_id INTEGER PRIMARY KEY,
    content_id INTEGER NOT NULL REFERENCES content_metadata(content_id),
    FOREIGN KEY(asset_id,content_id) REFERENCES asset_contents(asset_id,content_id)
) STRICT;
CREATE TABLE metadata_overrides (
    asset_id INTEGER NOT NULL REFERENCES assets(id),
    field TEXT NOT NULL, origin TEXT NOT NULL CHECK(origin IN ('legacy','user')),
    value_json TEXT NOT NULL, updated_at INTEGER NOT NULL,
    PRIMARY KEY(asset_id,field,origin)
) STRICT, WITHOUT ROWID;

CREATE INDEX retention_status ON retention_history(kind,outcome,entered DESC);
CREATE INDEX retention_expiry ON retention_history(expires) WHERE outcome IS NULL;
CREATE INDEX retention_source ON retention_history(source_file);
CREATE INDEX retained_content ON retained(content_id);
CREATE INDEX retained_asset ON retained(asset_id);
CREATE TABLE journal_pending (
    id INTEGER PRIMARY KEY REFERENCES journal_history(id),
    host_id TEXT REFERENCES hosts(id), asset_id INTEGER REFERENCES assets(id),
    file_id INTEGER REFERENCES files(id),
    src_key INTEGER REFERENCES storage_config(storage_key),
    dst_key INTEGER REFERENCES storage_config(storage_key)
) STRICT;
CREATE INDEX journal_open ON journal_history(id DESC)
    WHERE state IN ('planned','copied','verified');

INSERT INTO schema_migrations VALUES(11,'v11_initial',unixepoch()*1000000000);
INSERT INTO catalog_meta VALUES('schema_version','11',datetime('now'));
INSERT INTO catalog_meta VALUES('catalog_generation','1',datetime('now'));
COMMIT;
