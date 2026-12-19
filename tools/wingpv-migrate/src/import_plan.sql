-- Materialize exclusions once, including journal destinations not yet in files.
CREATE TEMP TABLE pending AS
SELECT * FROM old.operation_journal
WHERE state NOT IN ('committed','rolled_back','resolved','ignored');
CREATE INDEX temp.pending_file ON pending(file_id);
CREATE INDEX temp.pending_asset ON pending(asset_id);
CREATE TEMP TABLE blocked_path AS
SELECT src_storage_id AS storage_id, src_rel_path AS path FROM pending
UNION SELECT dst_storage_id, dst_rel_path FROM pending
UNION SELECT orig_storage_id, orig_rel_path FROM old.trash_records WHERE status='trashed'
UNION SELECT orig_storage_id, orig_rel_path FROM old.quarantine_records WHERE status='quarantined';
CREATE INDEX temp.blocked_location ON blocked_path(storage_id,path);

CREATE TEMP TABLE ambiguous AS
SELECT content_id FROM old.files WHERE presence='present' AND content_id IS NOT NULL AND role NOT IN ('deleted','trashed','quarantined')
GROUP BY content_id HAVING count(DISTINCT asset_id)>1;
CREATE TEMP TABLE conflicting AS
SELECT rel_path FROM old.files WHERE presence='present' AND role NOT IN ('deleted','trashed','quarantined')
GROUP BY rel_path HAVING count(DISTINCT content_id)>1;

CREATE TEMP TABLE plan AS
SELECT f.id, f.storage_id, f.rel_path, f.asset_id, f.content_id, s.storage_key,
CASE
 WHEN os.id IS NULL OR s.storage_key IS NULL OR s.retired OR os.status='retired' OR
      NOT ((os.volume_id IS NOT NULL AND s.volume_id IS NOT NULL AND s.volume_id<>'' AND s.volume_id=os.volume_id)
        OR (s.volume_id IS NULL OR os.volume_id IS NULL) AND EXISTS (
          SELECT 1 FROM main.storage_mounts m WHERE m.storage_key=s.storage_key
            AND (m.root_path=os.root_path OR EXISTS (
              SELECT 1 FROM old.storage_mounts om WHERE om.storage_id=f.storage_id
                AND om.host_id=m.host_id AND om.root_path=m.root_path))))
      THEN 'storage'
 WHEN f.id IN (SELECT file_id FROM old.trash_records WHERE status='trashed')
      OR f.id IN (SELECT file_id FROM old.quarantine_records WHERE status='quarantined')
      OR f.id IN (SELECT file_id FROM pending) OR f.asset_id IN (SELECT asset_id FROM pending)
      OR EXISTS (SELECT 1 FROM blocked_path b WHERE b.storage_id=f.storage_id AND b.path=f.rel_path)
      OR EXISTS (SELECT 1 FROM blocked_path b WHERE b.storage_id=f.storage_id AND b.path IS NULL) THEN 'pending_or_retained'
 WHEN f.rel_path IN (SELECT rel_path FROM conflicting)
      OR f.content_id IN (SELECT content_id FROM ambiguous) THEN 'conflict'
 WHEN f.rel_path='' OR substr(f.rel_path,1,1)='/' OR instr(f.rel_path,'\')
      OR instr(f.rel_path,':') OR instr(f.rel_path,char(0))
      OR instr('/'||f.rel_path||'/','/../') OR instr('/'||f.rel_path||'/','/./')
      OR instr(f.rel_path,'//') OR f.file_name IN ('','.','..')
      OR instr(f.file_name,'/') OR substr('/'||f.rel_path,-length(f.file_name)-1)<>'/'||f.file_name
      THEN 'invalid_path'
 WHEN c.id IS NULL OR a.id IS NULL OR f.byte_size<0 OR f.byte_size<>c.byte_size
      OR c.hash_algo NOT IN ('blake3','sha256') OR length(c.hash_hex)<>64 OR c.hash_hex GLOB '*[^0-9a-f]*'
      OR typeof(f.mtime_ns)<>'integer' OR typeof(f.byte_size)<>'integer' OR f.mtime_ns<=0 OR f.role NOT IN ('original','backup','exported','sidecar')
      THEN 'incomplete'
 ELSE NULL END AS reason
FROM old.files f
LEFT JOIN old.storages os ON os.id=f.storage_id
LEFT JOIN main.storage_config s ON s.id=os.id
LEFT JOIN old.contents c ON c.id=f.content_id
LEFT JOIN old.assets a ON a.id=f.asset_id
WHERE f.presence='present' AND f.role NOT IN ('deleted','trashed','quarantined');
CREATE INDEX temp.plan_accepted ON plan(reason,content_id,asset_id);
