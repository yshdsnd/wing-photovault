-- Snapshot backfill only. Restore records are evidence until restore or purge.
CREATE TABLE asset_contents (
    asset_id INTEGER NOT NULL REFERENCES assets(id),
    content_id INTEGER NOT NULL REFERENCES contents(id),
    PRIMARY KEY (asset_id, content_id)
) WITHOUT ROWID;

INSERT INTO asset_contents
SELECT asset_id, content_id FROM files
WHERE asset_id IS NOT NULL AND content_id IS NOT NULL
UNION
SELECT asset_id, content_id FROM quarantine_records
WHERE status='quarantined' AND asset_id IS NOT NULL AND content_id IS NOT NULL
UNION
SELECT asset_id, content_id FROM trash_records
WHERE status='trashed' AND asset_id IS NOT NULL AND content_id IS NOT NULL;

CREATE UNIQUE INDEX idx_asset_contents_content ON asset_contents(content_id);
