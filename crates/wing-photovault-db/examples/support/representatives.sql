-- B2 scratch schema. Capture time is local wall time; NULL offset is not UTC.
CREATE TABLE capture_offsets (
    content_id INTEGER PRIMARY KEY REFERENCES content_metadata(content_id),
    captured_offset_minutes INTEGER NOT NULL CHECK(captured_offset_minutes BETWEEN -840 AND 840)
);
CREATE TABLE chosen (
    asset_id INTEGER PRIMARY KEY REFERENCES assets(id),
    content_id INTEGER NOT NULL REFERENCES content_metadata(content_id),
    FOREIGN KEY(asset_id,content_id) REFERENCES asset_contents(asset_id,content_id)
);
-- Aggregate roles before ranking. Backup count and online state are not votes.
CREATE TEMP VIEW candidates AS
WITH source_roles AS (
    SELECT content_id,role FROM files
    UNION ALL SELECT content_id,orig_role FROM trash_records WHERE status='trashed'
    UNION ALL SELECT content_id,orig_role FROM quarantine_records WHERE status='quarantined'
), roles AS (
    SELECT content_id, max(role='original') AS original, max(role='exported') AS exported
    FROM source_roles WHERE content_id IS NOT NULL GROUP BY content_id
)
SELECT ac.asset_id, ac.content_id,
       coalesce(r.exported,0) AND NOT coalesce(r.original,0) AS derivative,
       c.media_kind='raw' AS is_raw, c.hash_algo, c.hash_hex,
       valid_capture(m.captured_at) AS dated,
       (m.camera_model IS NOT NULL)+(m.lens_model IS NOT NULL)+
       (m.camera_serial IS NOT NULL)+(m.captured_subsec IS NOT NULL) AS completeness
FROM asset_contents ac JOIN contents c ON c.id=ac.content_id
JOIN content_metadata m ON m.content_id=c.id
LEFT JOIN roles r ON r.content_id=c.id
WHERE c.media_kind IN ('raw','image','video') AND lower(c.format) NOT IN ('thm','xmp');

CREATE VIEW resolved AS
SELECT a.id, p.content_id, m.captured_at,m.captured_subsec,o.captured_offset_minutes,
       m.camera_model,m.lens_model,m.camera_serial,m.width,m.height,m.duration_ms,m.fps
FROM assets a LEFT JOIN chosen p ON p.asset_id=a.id
LEFT JOIN content_metadata m ON m.content_id=p.content_id
LEFT JOIN capture_offsets o ON o.content_id=p.content_id;

CREATE TABLE projected (
    id INTEGER PRIMARY KEY REFERENCES assets(id),
    content_id INTEGER REFERENCES content_metadata(content_id),
    captured_at TEXT, captured_subsec TEXT, captured_offset_minutes INTEGER,
    camera_model TEXT, lens_model TEXT
);
CREATE INDEX projected_time ON projected(captured_at DESC,id);
CREATE INDEX projected_gear ON projected(camera_model,lens_model);
