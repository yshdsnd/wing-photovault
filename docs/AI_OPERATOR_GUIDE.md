# WING PhotoVault — AI Agent Operator Guide (`AI_OPERATOR_GUIDE.md`)

> **English / 日本語**
> This guide teaches AI agents how to safely operate a user's photo library via the `wingpv` CLI on natural-language instructions.
> 本ガイドは、ユーザーの自然言語での指示に基づき AI エージェントが `wingpv` CLI を安全に操作するためのプレイブックです。全オプションの詳細は [CLI リファレンス](CLI.md) を参照してください。

---

## 1. Golden Safety Rules for AI Operators / AI オペレータの鉄則

1. **Use `--format json` for machine parsing / 機械処理には `--format json` を使う**
   - `wingpv` writes structured output strictly to `stdout` and progress/logs to `stderr`.
   - `wingpv` は構造化出力を `stdout` のみに、ログや進捗を `stderr` に分離して出力します。
2. **Always `--dry-run` (`-n`) first / 変更操作の前に必ず `-n` / `--dry-run` を実行する**
   - Before running any mutating command (`import`, `backup`, `move`, `trash --put`, `conflict --resolve`, `derivatives --link/--unlink`, `duplicates --quarantine`, `quarantine --restore`, `journal --recover/--resolve-failed/--cleanup-tmp`, `missing --prune`, `db backup/restore/normalize-lenses`, `find --copy-to`), run it with `-n` (`--dry-run`) and present the concise summary (file counts, bytes, target storage) to the user.
   - Ask explicit user confirmation before executing destructive or file-moving actions such as `trash --put`, `trash --delete`, `trash --clean`, `move`, `conflict --resolve`, `duplicates --quarantine`, or `quarantine --restore`.
   - すべての変更系コマンドはまず `-n`（`--dry-run`）で件数・容量・対象ストレージを確認し、特に `trash --put` / `trash --delete` / `trash --clean` / `move` / `conflict --resolve` / `duplicates --quarantine` / `quarantine --restore` 等のファイル変更・移動を伴う操作は必ずユーザーの承認を得てから本実行してください。
3. **Never bypass `wingpv` / 生のファイル操作や直接 SQLite 編集を禁止**
   - Never run `rm`, `del`, `mv`, `cp`, or direct `sqlite3` writes against managed photo directories or the catalog DB.
   - 管理対象フォルダへの生の削除・移動コマンドや、SQLite DB の直接書き換えは厳禁です。
4. **Respect Fail-Closed errors / Fail-Closed 拒否を絶対に回避しない**
   - If `wingpv` refuses an operation (`read_only`, `external` backup, `.wing-volume-id` mismatch, ambiguous match), **stop and report the exact reason** to the user. Never attempt to override or work around it.
   - 権限エラー・`volume_id` 不一致・曖昧な一致による拒否が出た場合は、回避策を試みずそのままユーザーへ報告してください。
5. **Offline is NOT missing / `offline` は消失ではない**
   - If a storage is `offline` (e.g. unplugged external HDD), report it as disconnected—never claim the user's photos were deleted.
   - ストレージが `offline` の場合は「未接続」と報告し、ファイルが消失したと誤認しないでください。
6. **Protect HDD thermals on large jobs / 大規模 HDD 処理ではクールダウンを配慮する**
   - For large `scan`, `verify`, or `wingpv-agent` runs on HDDs, prefer `--cooldown-every` / `--cooldown-secs` where supported. Limit a scan with `--max-files` and a verification with `--limit`.

---

## 2. Intent → Command Mapping / ユーザー依頼とコマンド対応表

Always pass `--config <CONFIG_TOML>` (explicitly from the user's vault config) and `--format json` when parsing results.
実行時は常に `--config <設定ファイル>` を明示し、結果解析時は `--format json` を付与してください。

| User Intent (JA / EN) | Step 1: Inspect / Dry-Run | Step 2: Execute (after check/approval) |
|---|---|---|
| **全体状況・3-2-1 バックアップ率を見る**<br>Check vault status & 3-2-1 backup coverage | `wingpv --format json check`<br>`wingpv --format json db status`<br>`wingpv --format json stats --percent` | *(Read-only / 読み取り専用)* |
| **SD / CFexpress カードから取り込む**<br>Import photos from removable media | `wingpv --format json import <CARD_DIR> -n`<br>*(optional: `--to <STORAGE> --event <NAME>`)* | `wingpv --format json import <CARD_DIR>` |
| **未バックアップ写真を Managed Backup へ同期**<br>Sync unbacked files to Managed Backup NAS | `wingpv --format json backup -n`<br>*(optional: `--to <MANAGED_BACKUP> --skip-exported`)* | `wingpv --format json backup --yes` |
| **未バックアップ写真の一覧を確認**<br>List unbacked photos | `wingpv --format json find --unbacked --limit 50 --page-info` | *(Read-only / 読み取り専用)* |
| **ローカルストレージを差分スキャン**<br>Incremental scan of a storage | `wingpv --format json scan <STORAGE_ID> --cooldown-every 1000 --cooldown-secs 2` | *(Idempotent indexing / 冪等なインデックス更新)* |
| **低メモリ ARM NAS からマニフェスト取り込み**<br>Emit & import manifest from 32-bit ARM NAS | On NAS: `wingpv-agent --storage <ID> --native-exif <ROOT> > out.jsonl` | `wingpv --format json manifest import out.jsonl` *(or `-` for stdin)* |
| **サイレント破損（ビットロット）チェック**<br>Verify file integrity on disk | `wingpv --format json verify --older-than-days 90 --limit 200 -n` | `wingpv --format json verify --older-than-days 90 --limit 200` |
| **操作履歴・未完了・failed ジョブの診断と解消**<br>Inspect & reconcile operation journal | `wingpv --format json journal --limit 30`<br>`wingpv --format json journal --resolve-failed -n`<br>`wingpv --format json journal --recover -n` | `wingpv --format json journal --resolve-failed`<br>`wingpv --format json journal --recover` |
| **同パス・内容違い衝突の確認 → 1コマンド解決**<br>List & resolve same-path content conflicts | `wingpv --format json conflict`<br>`wingpv --format json conflict <STORAGE>:<PATH> --resolve use-backup -n` | *(Confirm with user first / 要承認)*<br>`wingpv --format json conflict <STORAGE>:<PATH> --resolve use-backup --yes` |
| **重複ファイル検出 → 安全隔離**<br>Find duplicates & safely quarantine | `wingpv --format json duplicates <STORAGE> --limit 50`<br>`wingpv --format json duplicates <STORAGE> --quarantine -n` | *(Confirm with user first / 要承認)*<br>`wingpv --format json duplicates <STORAGE> --quarantine` |
| **隔離済みファイルを復元／ゴミ箱へ移動**<br>Restore or trash quarantined file(s) | `wingpv --format json quarantine`<br>`wingpv --format json quarantine --restore <ID> -n`<br>*(別フォルダ／衝突回避: `--to <DEST>` / `--rename-on-conflict`)* | *(Confirm with user first / 要承認)*<br>`wingpv --format json quarantine --restore <ID>`<br>`wingpv --format json quarantine --trash <SPEC> --yes` |
| **ゴミ箱の確認・復元・隔離戻し・完全削除**<br>Inspect, restore, requarantine, or purge trash | `wingpv --format json trash`<br>`wingpv --format json trash --restore <SPEC> -n`<br>`wingpv --format json trash --quarantine <SPEC> -n` | *(Confirm with user first / 要承認)*<br>`wingpv --format json trash --restore <SPEC> --yes`<br>`wingpv --format json trash --quarantine <SPEC> --yes`<br>`wingpv --format json trash --clean --expired --yes` |
| **Hot ↔ Warm ↔ Archive フォルダ移動**<br>Tier migration preserving Asset IDs | `wingpv --format json move <SRC> --list`<br>`wingpv --format json move <SRC>:<PREFIX> <DST> -n` | *(Confirm with user first / 要承認)*<br>`wingpv --format json move <SRC>:<PREFIX> <DST> --yes` |
| **不要ファイルをゴミ箱に移動**<br>Move managed files to trash | `wingpv --format json trash --put <STORAGE>:<REL_PATH> -n` | *(Confirm with user first / 要承認)*<br>`wingpv --format json trash --put <STORAGE>:<REL_PATH> --yes` |
| **missing レコード確認 → DB 掃除**<br>List & prune confirmed missing rows | `wingpv --format json missing <STORAGE>`<br>`wingpv --format json missing <STORAGE> --prune -n` | *(Confirm with user first / 要承認)*<br>`wingpv --format json missing <STORAGE> --prune` |
| **条件検索して別フォルダへ安全コピー**<br>Find by camera/lens/date & export copy | `wingpv --format json find --camera "<CAM>" --lens "<LENS>" --since 2025-01-01 --copy-to <DIR> --with-companions -n` | `wingpv --format json find --camera "<CAM>" --lens "<LENS>" --since 2025-01-01 --copy-to <DIR> --with-companions` |
| **ストレージ網羅・機材年表・焦点距離・SVG 出力**<br>Storage coverage, gear history, focal dist & SVG | `wingpv --format json stats storage --coverage`<br>`wingpv --format json stats gear --history --cost`<br>`wingpv --format json stats photos --by-year --focal --35mm` | `wingpv stats gear --export-svg <TIMELINE.svg>`<br>`wingpv stats storage --export-svg <COVERAGE.svg>` |
| **Lightroom 書き出し JPEG を元 RAW に紐付け／解除**<br>Link/unlink exported derivative JPEGs | `wingpv --format json derivatives --candidates`<br>`wingpv --format json derivatives --link --min-confidence high -n` | `wingpv --format json derivatives --link --min-confidence high`<br>*(Unlink: `derivatives <STORAGE>:<PATH> --unlink -n`)* |
| **レンズ表記ゆれ正規化・DB スナップショット**<br>Normalize lens aliases & DB snapshot | `wingpv --format json db normalize-lenses -n`<br>`wingpv --format json db backup --mirror -n` | `wingpv --format json db normalize-lenses`<br>`wingpv --format json db backup --mirror` |

---

## 3. Output Parsing & Paging / 出力解析とページング

- **Clean `stdout`**: Always parse `stdout` as JSON when `--format json` is passed. Ignore or summarize `stderr` progress lines.
- **Large `find` queries**: Never dump 100,000 rows at once. Use `--limit 50 --page-info` and follow `next_cursor` with `--cursor <TOKEN>` only when needed.
- **Human-readable summaries**: Convert raw bytes to MB/GB/TB and report counts clearly (e.g., `copied=42, skipped_duplicate=18, errors=0`).

---

## 4. Error & Recovery Playbook / 異常・エラー時の対処手順

| Symptom / エラー内容 | What It Means / 原因 | Required Agent Action / AI が取るべき行動 |
|---|---|---|
| `volume_id mismatch` / `.wing-volume-id` missing | Wrong removable drive or changed drive letter.<br>外付け HDD の取り違え・ドライブ文字ズレ。 | **STOP.** Ask the user to verify the connected drive and `.wing-volume-id`. Never create `.wing-volume-id` automatically without explicit instruction. |
| `refusing to sync-backup ... (backup_mode=external / read_only)` | Target is an External/Read-Only backup.<br>対象が外部または読み取り専用バックアップ。 | **STOP.** Explain that this storage is protected as External/Read-Only and suggest the user's configured `managed` backup storage instead. |
| `verify` reports `corrupted` (bit-rot) | Disk bytes no longer match recorded BLAKE3 hash.<br>ディスク上の実体破損を検知。 | **Alert user immediately.** Report the affected path, and highlight whether `healthy_backup_copies` exist in the `verify` output so the user can plan recovery. |
| `verify` reports `external_edit` | File size/mtime changed outside `wingpv`.<br>`wingpv` 外で編集・上書きされた。 | Ask the user whether the edit was intentional (e.g. EXIF editor) before re-scanning. |
| `journal --incomplete` returns rows | A prior copy/import/quarantine was interrupted.<br>前回の処理が途中中断された。 | Report the incomplete journal IDs and paths to the user. Preview reconciliation with `journal --recover -n`, and re-run idempotent commands (`import`, `backup`) which safely skip already-committed files. |

---

## 5. Example Safe Agent Workflow / 理想的な応答例

> **User**: 「Gドライブの SD カードから写真を取り込んで、eagle にバックアップしておいて」
> *(Import photos from SD card on G: and back them up to eagle.)*

1. **Agent runs dry-run**:
   - `wingpv -c wing-photovault.toml --format json import G:\DCIM --to pc_hot -n`
2. **Agent reports preview**:
   - 「`G:\DCIM` を確認しました：新規 64 件（2.41 GB / RAW+JPEG）、既に取り込み済み 12 件（自動スキップ）。`pc_hot` へ取り込み後、`nas_backup_eagle` への `backup` を実行しますか？」
3. **After user confirms**:
   - Runs `import G:\DCIM --to pc_hot` → reports `copied=64, skipped=12, errors=0`.
   - Runs `backup --to nas_backup_eagle -n` → `backup --to nas_backup_eagle --yes` → runs `stats --percent` and reports the updated `Backed-up Contents` and `2+ Backup Domains` percentages.
