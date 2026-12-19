-- The empty destination allows reuse of internal keys within this subset.
-- Identity, mounts, verification, scan history and write authorization stay local.
INSERT INTO main.contents(id,hash_algo,hash_hex,byte_size,partial_hash,media_kind,format,created_at)
SELECT id,hash_algo,hash_hex,byte_size,partial_hash,media_kind,format,unixepoch()*1000000000
FROM old.contents WHERE id IN (SELECT content_id FROM plan WHERE reason IS NULL);

INSERT INTO main.assets(id,public_id,created_at,updated_at,
 rating,pick_status,is_favorite,hot_pinned,
 captured_at,captured_subsec,camera_make,camera_model,camera_serial,lens_model_raw,lens_model,
 focal_length_mm,focal_length_35mm,f_number,shutter_speed_s,shutter_speed_str,iso,exposure_bias,
 width,height,orientation,gps_lat,gps_lon,duration_ms,fps)
SELECT id,lower(hex(randomblob(16))),unixepoch()*1000000000,unixepoch()*1000000000,
 rating,pick_status,is_favorite,hot_pinned,
 captured_at,captured_subsec,camera_make,camera_model,camera_serial,lens_model_raw,lens_model,
 focal_length_mm,focal_length_35mm,f_number,shutter_speed_s,shutter_speed_str,iso,exposure_bias,
 width,height,orientation,gps_lat,gps_lon,duration_ms,fps
FROM old.assets WHERE id IN (SELECT asset_id FROM plan WHERE reason IS NULL);

INSERT INTO main.asset_contents(asset_id,content_id)
SELECT DISTINCT asset_id,content_id FROM plan WHERE reason IS NULL;

INSERT INTO main.content_metadata(content_id,extractor,captured_at,captured_subsec,
 camera_make,camera_model,camera_serial,lens_model_raw,lens_model,
 focal_length_mm,focal_length_35mm,f_number,shutter_speed_s,shutter_speed_str,iso,exposure_bias,
 width,height,orientation,gps_lat,gps_lon,duration_ms,fps,raw_json,extracted_at)
SELECT content_id,extractor,captured_at,captured_subsec,
 camera_make,camera_model,camera_serial,lens_model_raw,lens_model,
 focal_length_mm,focal_length_35mm,f_number,shutter_speed_s,shutter_speed_str,iso,exposure_bias,
 width,height,orientation,gps_lat,gps_lon,duration_ms,fps,raw_json,unixepoch()*1000000000
FROM old.content_metadata WHERE content_id IN (SELECT id FROM main.contents);

INSERT INTO main.chosen(asset_id,content_id)
SELECT ac.asset_id,min(ac.content_id) FROM main.asset_contents ac
JOIN main.content_metadata m ON m.content_id=ac.content_id
GROUP BY ac.asset_id HAVING count(*)=1;

INSERT INTO main.files(storage_key,rel_path,file_name,file_stem,ext,byte_size,mtime_ns,ctime_ns,
 content_id,asset_id,role,presence,created_at,updated_at)
SELECT p.storage_key,p.rel_path,f.file_name,f.file_stem,f.ext,f.byte_size,f.mtime_ns,f.ctime_ns,
 p.content_id,p.asset_id,f.role,'unconfirmed',unixepoch()*1000000000,unixepoch()*1000000000
FROM plan p JOIN old.files f ON f.id=p.id WHERE p.reason IS NULL;

UPDATE main.catalog_meta SET value=CAST(value AS INTEGER)+1,updated_at=datetime('now')
WHERE key='catalog_generation' AND EXISTS (SELECT 1 FROM main.files);
