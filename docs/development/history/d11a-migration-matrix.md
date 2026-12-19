# D11a 移行ドメイン棚卸し・変換検証マトリクス (`wingpv-migrate`)

関連: [D11a #73](https://github.com/yshdsnd/wing-photovault/issues/73) · [親 #59](https://github.com/yshdsnd/wing-photovault/issues/59) · [v11 設計契約](../schema-v11.md) · [ADR 0012](../adr/0012-v11-cutover.md)

本ドキュメントは `develop/v11` に統合済みの D2〜D8・D10a の変換規則・合成テスト・検証方法と、未統合（D9・D10b・D11b）の扱いを一覧化する。

## 1. 依存分離の方針

- 変換エンジンと `wingpv-migrate` CLI は独立クレート `crates/wing-photovault-migrate` に配置する。
- v10 スキーマ定義と厳格検証ゲートは `crates/wing-photovault-migrate/src/v10.rs` に隔離し、製品クレート（`wing-photovault-core` / `wing-photovault-db` / `wing-photovault-cli` / `wing-photovault-agent`）から `wing-photovault-migrate` への依存を持たない。
- `wingpv-migrate` は D11a 時点では常に `switch_eligible = false` を返し、D9（#71）・D10b（#72）・D11b（#74）の全件照合と切替ゲートが完了するまで未完成品を切替可能と示さない。

## 2. ドメイン別 変換・検証・未対応一覧

| 工程 / ドメインID | 状態 | v10 入力表・列 | v11 出力表・列 | 変換規則 | 合成ケース (`fixtures.rs` / `d11a_migration_suite.rs`) | 比較・検証方法 | 未対応・後続 (#71/#72/#74) |
|---|---|---|---|---|---|---|---|
| **D2** (`D2_meta`) | 実装済 | `schema_migrations` (`version`, `name`, `applied_at`)、`catalog_meta` (`key`, `value`, `updated_at`) | `source_migrations`、`catalog_meta`、`schema_migrations` (新規1行 `11 / v11_initial`) | `schema_migrations` は原文保存。`catalog_meta.updated_at` は TEXT 維持、`catalog_generation >= 1` 継承。予約キー衝突（`schema_version`, `retention_seq.*`）は停止。 | `catalog_generation='7'`、予約キー衝突拒否 | 全行一致・`V11Database::validate_candidate`・`catalog_generation()` 照合 | なし |
| **D2** (`D2_sequences`) | 実装済 | `sqlite_sequence` (`assets`, `contents`, `scan_runs`, `files`, `operation_journal`) | `sqlite_sequence` (`assets`, `contents`, `scan_runs`, `files`, `journal_history`) | `max(旧 sqlite_sequence, v11 表最大ID)` を設定し削除済 ID の再利用を防止。 | `assets=500`, `files=999`, `operation_journal=777` | `sqlite_sequence.seq >= max(src_seq, dst_max)` | D9 の `retention_seq.trash` / `retention_seq.quarantine` は #71/#74 で追加 |
| **D3a** (`D3a_storage`) | 実装済 | `storages`、`hosts`、`storage_mounts` | `storage_config`、`legacy_location`、`hosts`、`storage_mounts`、`mount_probe` (初期0件) | `storages.id` の `BINARY` 昇順で `storage_key = 1..N` を採番。`status='retired'` のみ `retired=1`。旧 `root_path/status/last_seen_at` は `legacy_location` へ隔離し現ホスト観測に推定適用しない。 | `A_ssd` / `b_nas` / `z_retired`、NULL `volume_id`/`failure_domain`/`backup_domain` | 件数・`storage_key` 順序・`retired`・`mount_probe == 0` | 実機ボリューム識別は E 工程 |
| **D3b** (全ドメイン共通) | 実装済 | 各表の管理日時 `*_at` (`captured_at` と `catalog_meta.updated_at` を除く)、`content_metadata.raw_json` | 各表 `INTEGER` (UTC Unix ナノ秒)、`captured_offset_minutes` (`-1439..=1439` / NULL) | `parse_strict_v10_management_timestamp` で完全可逆な RFC 3339 UTC のみ許可。非正規表記・非UTC・範囲外は表・列・行ID付き停止。時差は `DateTimeOriginal`+`SubSecTimeOriginal` 一致時の `OffsetTimeOriginal` のみ抽出（UTC=0、不明=NULL）。 | ナノ秒精度、UTC `+00:00` vs NULL、負時差 `-05:00`、`Z` / 非正規表記拒否 | `format_utc_ns` 往復一致・`captured_offset_minutes` 照合 | なし |
| **D4** (`D4_assets`) | 実装済 | `contents`、`assets`、`files(asset_id, content_id)` | `contents`、`assets`、`asset_contents`、`asset_redirects` (初期0件) | `assets.public_id` の NULL / 空文字 / 重複は代替発行せず表・列・行ID付き停止。`legacy_protected=1` を付与。`files` の確定ペアから `asset_contents` を重複排除生成し、複数親 `content_id` は推測せず停止。 | NULL/空 `public_id` 拒否、複数親拒否、別コピーが `asset_id=NULL` の維持 | 件数・`legacy_protected=1`・`files.asset_id IS NULL` 件数一致 | 統合元 `asset_redirects` の全件照合は #74 |
| **D5** (`D5_metadata`) | 実装済 | `content_metadata`、`assets` EXIF 20項目 | `content_metadata`、`chosen`、`metadata_overrides(origin='legacy')`、`assets.captured_offset_minutes` | B2/D5 規則で代表 `chosen` を決定。`captured_at` と `captured_subsec` 完全一致時のみ `assets.captured_offset_minutes` を採用。代表と異なる既存値（明示 NULL 含む）は `legacy` 補正として保存し v10 値を維持。 | RAW+JPEG 代表選択、手動レンズ補正、明示 NULL 保護、1秒差（B10-3 Asset 143840 相当） | `V11Database::get_chosen_content` / `list_metadata_overrides` 照合 | 複数 Content 間の時差衝突レポート集約は #74 |
| **D6** (`D6_curation_cache`) | 実装済 | `summary_cache`、`assets` 評価列 (`rating`, `pick_status`, `is_favorite`, `hot_pinned`) | `summary_cache` (空)、`assets` 評価列 | `summary_cache` は全破棄（v11 でオンデマンド再生成）。評価・選別列を 1:1 保全。 | 旧キャッシュ破棄、NULL/0 境界 | `summary_cache == 0`、評価列全行一致、`V11Database::status/stats/storage_coverage_matrix` 実行 | 実 DB コピーでの全条件検索比較は #74 / E |
| **D7・D8** (`D7_D8_scan_files`) | 実装済 | `scan_runs`、`files` | `scan_runs`、`files` | `storage_id` → `storage_key` 変換（`scan_runs.storage_key` の NULL 許容）。`mtime_ns`/`ctime_ns`/`role`/`presence`/`last_seen_at`/`last_verified_at` 維持。`files.asset_id=NULL` を他コピーから補完しない。 | NULL `storage_id` / `finished_at` / `asset_id` / `last_verified_at`、参照欠落拒否 | 件数・NULL 件数・`PRAGMA foreign_key_check == 0` | 全列双方向照合は #74 |
| **D10a** (`D10a_journal`) | 実装済 | `operation_journal` | `journal_history`、`journal_pending` (0件) | 事前検証で終端状態以外（未知状態含む）を拒否。全履歴を `journal_history` へ転記し `src/dst_storage_id` は公開名 TEXT 維持。 | 終端状態保全、`planned`/`copied`/`verified`/`unknown_state` 拒否 | 件数・日時往復一致・`journal_pending == 0` | なし |
| **D9** (`D9_retention`) | **未統合ゲート (#71)** | `trash_records`、`quarantine_records` | `retention_history`、`retained`、`catalog_meta(retention_seq.*)` | `trash_records` / `quarantine_records` または対応 `sqlite_sequence` が 1 件でも存在すれば `UnsupportedDomain` で **Fail Closed 停止**（成功扱いしない）。 | `trash_records` ありで停止確認、`migrate_with_domains` 拡張確認 | 0 件確認（#71 統合後に本実装へ置換） | #71 統合後に `D9RetentionDomain` 実装・照合追加 |
| **D10b** (`D10b_recover`) | **未統合ゲート (#72)** | 未完了操作・中断復旧 | `journal_pending` 解消後の移行 | `ValidateSource` で未完了操作を拒否し、`PendingGate` として報告。 | 未完了操作拒否テスト | `journal_pending == 0` | #72 統合後に recover 連携検証を追加 |
| **D11b** (全件照合・切替) | **対象外 (#74)** | 全表双方向照合・切替・復帰 | 切替ゲート判定 | D11a は常に `switch_eligible = false` を返す。 | `switch_eligible == false` 確認 | — | #74 で全件照合・切替・復帰を製品化 |
