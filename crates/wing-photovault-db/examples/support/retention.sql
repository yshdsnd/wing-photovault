-- B7: the legacy identifiers below are snapshots, not references to live files.
CREATE TABLE retention_history (
    event_id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL CHECK(kind IN ('trash','quarantine')),
    legacy_id INTEGER NOT NULL,
    source_file INTEGER, source_asset INTEGER, source_content INTEGER,
    storage TEXT NOT NULL, original_path TEXT NOT NULL, original_role TEXT NOT NULL,
    held_path TEXT NOT NULL, hash_algo TEXT NOT NULL, hash_hex TEXT NOT NULL,
    bytes INTEGER NOT NULL, reason TEXT NOT NULL, last_copy INTEGER,
    entered TEXT NOT NULL, expires TEXT, restored TEXT, deleted TEXT,
    outcome TEXT CHECK(outcome IN ('restored','deleted','trashed','quarantined')),
    UNIQUE(kind,legacy_id)
);
INSERT INTO retention_history
SELECT NULL,'trash',id,file_id,asset_id,content_id,orig_storage_id,orig_rel_path,orig_role,
       trash_path,hash_algo,hash_hex,byte_size,reason,is_last_copy,trashed_at,expires_at,
       restored_at,deleted_at,nullif(status,'trashed')
FROM trash_records
UNION ALL
SELECT NULL,'quarantine',id,file_id,asset_id,content_id,orig_storage_id,orig_rel_path,orig_role,
       quarantine_path,hash_algo,hash_hex,byte_size,reason,NULL,quarantined_at,NULL,
       restored_at,NULL,nullif(status,'quarantined')
FROM quarantine_records;

-- Reconstruct the two v10 relations independently of the current files rows.
CREATE VIEW prior_trash AS
SELECT legacy_id,source_file,source_asset,source_content,storage,original_path,original_role,
       held_path,hash_algo,hash_hex,bytes,reason,last_copy,coalesce(outcome,'trashed'),
       entered,expires,restored,deleted
FROM retention_history WHERE kind='trash';
CREATE VIEW prior_quarantine AS
SELECT legacy_id,source_file,source_asset,source_content,storage,original_path,original_role,
       held_path,hash_algo,hash_hex,bytes,reason,coalesce(outcome,'quarantined'),entered,restored
FROM retention_history WHERE kind='quarantine';

CREATE TABLE retained (
    event_id INTEGER PRIMARY KEY REFERENCES retention_history(event_id),
    storage TEXT NOT NULL REFERENCES storages(id),
    held_path TEXT NOT NULL,
    asset_id INTEGER REFERENCES assets(id),
    content_id INTEGER NOT NULL REFERENCES contents(id),
    restore_role TEXT NOT NULL,
    observation TEXT NOT NULL DEFAULT 'unknown'
        CHECK(observation IN ('unknown','present','missing','corrupted')),
    FOREIGN KEY(asset_id,content_id) REFERENCES asset_contents(asset_id,content_id) ON UPDATE CASCADE,
    UNIQUE(storage,held_path)
);
CREATE INDEX retained_content ON retained(content_id);
CREATE INDEX retained_asset ON retained(asset_id);
CREATE TRIGGER verify_entry BEFORE INSERT ON retained
WHEN NOT EXISTS (
    SELECT 1 FROM retention_history h JOIN contents c ON c.id=NEW.content_id
    WHERE h.event_id=NEW.event_id AND h.outcome IS NULL
      AND h.storage=NEW.storage AND h.held_path=NEW.held_path
      AND h.source_content=c.id AND h.hash_algo=c.hash_algo
      AND h.hash_hex=c.hash_hex AND h.bytes=c.byte_size
)
BEGIN SELECT RAISE(ABORT,'retained identity mismatch'); END;
INSERT INTO retained(event_id,storage,held_path,asset_id,content_id,restore_role)
SELECT event_id,storage,held_path,source_asset,source_content,original_role
FROM retention_history WHERE outcome IS NULL;

-- A DB-only preflight. A free catalog path does not guarantee a free disk path.
CREATE VIEW restore_plan AS
SELECT r.event_id,h.kind,r.asset_id,r.content_id,h.storage,h.original_path,r.restore_role,
       r.observation,
       CASE WHEN f.id IS NULL THEN 'unregistered'
            WHEN f.id=h.source_file AND f.content_id=r.content_id AND f.presence='missing'
             AND f.role=CASE h.kind WHEN 'trash' THEN 'trashed' ELSE 'quarantined' END
            THEN 'placeholder'
            ELSE 'blocked' END AS destination
FROM retained r JOIN retention_history h USING(event_id)
LEFT JOIN files f ON f.storage_id=h.storage AND f.rel_path=h.original_path;

CREATE TRIGGER close_event AFTER UPDATE OF outcome ON retention_history
WHEN OLD.outcome IS NULL AND NEW.outcome IS NOT NULL
BEGIN
    DELETE FROM retained WHERE event_id=NEW.event_id;
    SELECT CASE WHEN changes()<>1 THEN RAISE(ABORT,'missing retained row') END;
END;
