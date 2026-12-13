-- Snapshot IDs retain v10 values even if the referenced objects are later removed.
CREATE TABLE journal_history (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    op_group_id TEXT NOT NULL, op_type TEXT NOT NULL, state TEXT NOT NULL,
    host_id TEXT, asset_id INTEGER, file_id INTEGER,
    src_storage_id TEXT, src_rel_path TEXT, dst_storage_id TEXT, dst_rel_path TEXT,
    expected_algo TEXT, expected_hash TEXT, actual_hash TEXT, byte_size INTEGER,
    error_message TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL
);
INSERT INTO journal_history SELECT * FROM operation_journal;
UPDATE sqlite_sequence SET seq=max(seq,coalesce(
    (SELECT seq FROM sqlite_sequence WHERE name='operation_journal'),0))
WHERE name='journal_history';
CREATE INDEX history_group ON journal_history(op_group_id);
CREATE INDEX history_state ON journal_history(state,updated_at DESC);
CREATE INDEX history_type ON journal_history(op_type,created_at DESC);

-- Keep failed entries reviewable without treating them as interrupted writes.
CREATE TABLE journal_pending (
    id INTEGER PRIMARY KEY REFERENCES journal_history(id),
    host_id TEXT REFERENCES hosts(id),
    asset_id INTEGER REFERENCES assets(id),
    file_id INTEGER REFERENCES files(id),
    src_storage_id TEXT REFERENCES storages(id),
    dst_storage_id TEXT REFERENCES storages(id)
);
CREATE VIEW pending_source AS
SELECT id,host_id,asset_id,file_id,src_storage_id,dst_storage_id
FROM journal_history
WHERE state NOT IN ('committed','failed','rolled_back','resolved','ignored');
INSERT INTO journal_pending SELECT * FROM pending_source;
CREATE TRIGGER open_action AFTER INSERT ON journal_history
BEGIN
    INSERT INTO journal_pending SELECT * FROM pending_source WHERE id=NEW.id;
END;
CREATE TRIGGER finish_action AFTER UPDATE OF state ON journal_history
BEGIN
    SELECT CASE WHEN OLD.state IN ('committed','failed','rolled_back','resolved','ignored')
        AND EXISTS(SELECT 1 FROM pending_source WHERE id=NEW.id)
        THEN RAISE(ABORT,'retry requires a new journal id') END;
    DELETE FROM journal_pending WHERE id=NEW.id AND
        NOT EXISTS(SELECT 1 FROM pending_source WHERE id=NEW.id);
END;

-- No filesystem actions. A catalog match only supplies evidence for manual review.
CREATE VIEW journal_review AS
SELECT h.id,h.state,
    CASE WHEN h.state NOT IN ('planned','copied','verified') THEN 'unknown_state'
         WHEN h.dst_storage_id IS NULL OR h.dst_rel_path IS NULL THEN 'no_destination'
         WHEN h.expected_hash IS NULL OR h.expected_algo IS NULL OR h.byte_size IS NULL
              OR h.expected_hash='' OR h.expected_algo='' THEN 'insufficient_identity'
         WHEN f.id IS NULL OR f.presence<>'present' THEN 'not_present'
         WHEN c.hash_algo=h.expected_algo AND c.hash_hex=h.expected_hash
              AND c.byte_size=h.byte_size AND f.byte_size=h.byte_size THEN 'catalog_match'
         ELSE 'conflict' END AS evidence
FROM journal_pending p JOIN journal_history h USING(id)
LEFT JOIN files f ON f.storage_id=p.dst_storage_id AND f.rel_path=h.dst_rel_path
LEFT JOIN contents c ON c.id=f.content_id;
