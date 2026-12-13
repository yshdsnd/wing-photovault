-- v10 storage_mounts remains the sole authority on paths.
CREATE TABLE storage_config (
    id TEXT PRIMARY KEY NOT NULL,
    media_type TEXT NOT NULL, tier TEXT NOT NULL, priority INTEGER NOT NULL,
    volume_id TEXT, access_mode TEXT NOT NULL, backup_mode TEXT NOT NULL,
    failure_domain TEXT, backup_domain TEXT,
    retired INTEGER NOT NULL CHECK(retired IN (0,1)),
    created_at TEXT NOT NULL, updated_at TEXT NOT NULL
) WITHOUT ROWID;
INSERT INTO storage_config
SELECT id,media_type,tier,priority,volume_id,access_mode,backup_mode,
       failure_domain,backup_domain,status='retired',created_at,updated_at FROM storages;

-- The last writer's host is unknown, even if the path matches.
CREATE TABLE legacy_location (
    id TEXT PRIMARY KEY REFERENCES storage_config(id),
    root_path TEXT NOT NULL, status TEXT NOT NULL, last_seen_at TEXT
) WITHOUT ROWID;
INSERT INTO legacy_location SELECT id,root_path,status,last_seen_at FROM storages;
CREATE VIEW prior_storages AS
SELECT id,root_path,media_type,tier,volume_id,last_seen_at,created_at,updated_at,
       access_mode,backup_mode,status,failure_domain,priority,backup_domain
FROM storage_config JOIN legacy_location USING(id);

CREATE TABLE mount_probe (
    storage_id TEXT NOT NULL REFERENCES storage_config(id) ON DELETE CASCADE,
    host_id TEXT NOT NULL,
    probe_id TEXT NOT NULL CHECK(length(probe_id)>0),
    checked_at TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('online','offline','failed')),
    detected_id TEXT,
    PRIMARY KEY(storage_id,host_id),
    FOREIGN KEY(storage_id,host_id) REFERENCES storage_mounts(storage_id,host_id) ON DELETE CASCADE
) WITHOUT ROWID;
CREATE TRIGGER invalidate_path AFTER UPDATE OF root_path ON storage_mounts
WHEN OLD.root_path IS NOT NEW.root_path
BEGIN
    DELETE FROM mount_probe WHERE storage_id=OLD.storage_id AND host_id=OLD.host_id;
END;
CREATE TRIGGER invalidate_identity AFTER UPDATE OF volume_id,retired ON storage_config
WHEN OLD.volume_id IS NOT NEW.volume_id OR OLD.retired<>NEW.retired
BEGIN
    DELETE FROM mount_probe WHERE storage_id=OLD.id;
END;

-- Callers must also match host_id and their own fresh probe_id.
CREATE VIEW mount_state AS
SELECT m.storage_id,m.host_id,m.root_path,p.probe_id,p.checked_at,
       CASE WHEN c.retired THEN 'retired'
            WHEN p.state IS NULL THEN 'unknown'
            WHEN p.state<>'online' THEN p.state
            WHEN nullif(trim(c.volume_id),'') IS NULL THEN 'unconstrained'
            WHEN nullif(trim(p.detected_id),'') IS NULL THEN 'missing_marker'
            WHEN p.detected_id<>trim(c.volume_id) THEN 'mismatch'
            ELSE 'verified' END AS identity_state
FROM storage_mounts m JOIN storage_config c ON c.id=m.storage_id
LEFT JOIN mount_probe p USING(storage_id,host_id);
