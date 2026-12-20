# D10b 中断復旧マトリクス・移行引き渡し契約 (`recover_journal`)

関連: [D10b #72](https://github.com/yshdsnd/wing-photovault/issues/72) · [親 #59](https://github.com/yshdsnd/wing-photovault/issues/59) · [D11a #73](https://github.com/yshdsnd/wing-photovault/issues/73) · [D11b #74](https://github.com/yshdsnd/wing-photovault/issues/74) · [v11 設計契約](../../schema-v11.md) · [B9](../../benchmarks/b9-journal.md)

## 1. 操作種別ごとの状態遷移と中断点一覧

| 工程 | `op_type` | 使用する状態 | 主な副作用 | 例外後始末あり（通常エラー経路） | 後始末なし中断（クラッシュ／強制終了） |
|---|---|---|---|---|---|
| **D7** (#69) | `ingest` | `planned` → `copied` → `verified` → `committed` / `failed` | 外部→管理ストレージコピー、一時公開、`files`/`contents`/`assets` 登録 | D7 自身のエラー経路で `failed` へ遷移し一時ファイル清掃 | `planned`/`copied`/`verified` + `journal_pending` が残存。DB 再オープン後に `recover_journal` で判定 |
| **D8** (#70) | `backup` | `planned` → `copied` → `verified` → `committed` / `failed` | `src`→`dst` コピー（`src` 非削除）、一時公開、`files` 登録 | 検証失敗・公開失敗時は `failed` 遷移＋所有確認済み tmp 削除（未削除は `uncleaned_tmp=` 記録） | `dst` 公開前は `RolledBack`、`verified`+`dst` 実測ハッシュ一致時は `FinalizedCommitted` |
| **D8** (#70) | `move` | `planned` → `copied` → `verified` → `committed` / `failed` | `src`→`dst` コピー、一時公開、**`src` 除去**、`files` 移動/統合 | `src` 除去前に失敗すれば `failed` 遷移。**`src` 除去後＋DB 確定失敗時は `verified` + `journal_pending` を意図的に保持** | `src` なし＆`dst` ハッシュ一致＆`verified` → `FinalizedCommitted`（`file_id`/`asset_id` 維持） |
| **D9** (#71) | `trash_put`, `quarantine`, `quarantine_to_trash`, `trash_restore`, `restore` | `planned` → `copied` → `verified` → `committed` / `failed` | 退避先へのコピー・公開・元除去、`retention_history`/`retained` 更新 | D9 自身の `IMMEDIATE` tx 内でロールバックまたは `verified`+`pending` 保持 | `planned`/`copied` かつ `src` の実体・台帳一致、`dst` に実体・`retained` なし → `RolledBack`。それ以外は **`Held`** |
| **D9** (#71) | `trash_delete` | `planned` → `verified` → `committed` / `failed` | 退避実体の削除、`retained` 削除、`retention_history.outcome` 更新 | DB 確定失敗時は `verified`+`pending` 保持 | `planned` かつ退避実体・保管履歴・journal の元パス一致 → `RolledBack`。それ以外は **`Held`** |

## 2. 確定判断ルール（`recover_journal`）

- **サイズのみで同一判定しない**: 必ず `expected_algo`（`blake3` / `sha256`）で実測ハッシュ（`hash_file`）を取得し、`expected_hash`・`byte_size`・カタログ行（`files` / `contents` / `retained`）と照合する。
- **未接続 ≠ `missing`**: `verify_live_for_operation` でオフライン・未マウント・ボリューム不一致・マウント変更を検知した場合は **`Held`** とし、`files.presence` は変更しない。
- **不整合を隠さない**: `journal_open` と `journal_pending` の双方向不一致（`only_in_history` / `only_in_pending`）および参照列不一致（`host_id` / `asset_id` / `file_id` / `src_storage` / `dst_storage`）は **`Held`** とし、終端遷移で隠蔽しない。
- **`failed` は再開しない**: `failed` 行は別レビュー対象として保持し、再試行は必ず新しいジャーナル ID で行う。宛先が同じでも別内容の成功では自動解決しない。
- **自己バックアップ・エイリアス拒否**: `backup` の `FinalizeCopyCommit` / `ResolveSuperseded` では `same_file::is_same_file` により `src` と `dst` が同一物理ファイル（ハードリンク等）でないことを確認し、同一物理ファイルの場合は **`Held`** とする。
- **ルート境界の事前検証**: ストレージ上のファイル観測では、`fs::symlink_metadata` の前に `ensure_path_contained_in_root` で親ディレクトリのルート境界逸脱（シンボリックリンク／ジャンクション）を検証し、逸脱時は `Missing` ではなく **`Unavailable`（`Held`）** とする。
- **`ingest` 外部ソース・`move` ソース行・D9 保管元の検証**: `ingest` は新規取り込み時に絶対パスを保存し、`RolledBack` は同一ホスト（`host_id` 一致）・絶対パス・非シンボリックリンク・実測ハッシュ一致を必須とする（相対パスや別ホスト・不在時は **`Held`**）。`move`・`trash_put`・`quarantine` のロールバックでは、元の `file_id` からストレージ、相対パス、Asset、ハッシュ方式と値を取得し、journal と照合する。D9 の保管元を伴う操作（`restore` / `trash_restore` / `quarantine_to_trash` / `trash_delete`）は、`d9_recovery` メタデータ（`op`・`event_id` / `source_event_id`）・`file_id IS NULL`・アクティブな `retained` 行・未完了 `retention_history`（`outcome IS NULL`）の種別／保管場所／内容および `contents` 行を照合する。`retained.held_path` と `retention_history.held_path` は両方とも `journal_history.src_rel_path` と一致する必要があり、不一致や欠落時は **`Held`** とする。
- **同時実行・冪等性・tx 内再検証**: すべての DB 更新は `TransactionBehavior::Immediate` 内で実行し、計画時の `JournalRow` の `state`・`op_group_id`・`op_type`・参照列・両端パス・期待ハッシュ／サイズ・`error_message` 等が一致しない場合は `SkippedAlreadyChanged` として二重適用・改変後適用を防ぐ。さらに確定・`RolledBack`・`ResolveSuperseded` 適用時に `IMMEDIATE` tx 内でエンドポイント観測と復旧計画を再検証し、状態が変化していれば **`Held`** とする。
- **残存物（tmp）の安全保護**: `wing-photovault-db` は `#![forbid(unsafe_code)]` のためパス指定 `fs::remove_file` に伴う TOCTOU 窓を避ける目的で、`recover_journal` は残存 tmp を一切削除しない（`tmp_removed_count == 0`）。`OwnedTmpCandidate` は外部から任意パスで構築不可（`pub(crate)`）とし、相対パス・既知命名（`.wingpv-tmp-{journal_id}-{uuid}` / 旧 `.wingpv-copy-*`）・カタログ保護・マウント・境界・`FileIdentity` を検証したうえで、すべての候補を `retained_artifacts` に操作 ID・場所・保留理由付きで報告する。
- **`dry_run` 純粋性**: `dry_run = true` では `mount_probe`・`journal_history`・`journal_pending`・ディスク上のファイルを一切変更しない。

## 3. 移行・切替（#73 / #74）への引き渡し契約

- **判定 API**: `V11Database::check_migration_readiness(&self) -> DbResult<MigrationReadinessReport>`（`wing_photovault_db::v11` から公開）
- **`ready == true` の条件**:
  1. `open_journal_count == 0`（`planned` / `copied` / `verified` が 0 件）
  2. `pending_journal_count == 0`（`journal_pending` が 0 件）
  3. `consistency.is_consistent() == true`（`only_in_history` / `only_in_pending` が空）
  4. `reference_mismatches.is_empty()`（履歴と pending の参照列が全一致）
- **`failed` の扱い**: `failed_journal_count` として別枠で返却する。切替ゲートでの確認対象だが、`open_journal_count` とは分離して扱う。
- **合成テストケース**: `crates/wing-photovault-db/src/v11/recover.rs` 内の `v11::recover` テスト群（`d10b_*` および回帰テスト全 24 件）を参照。
