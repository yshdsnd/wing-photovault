# WING PhotoVault CLI v2 リファレンス（ユーザーマニュアル兼実装仕様）

> **位置づけ**: 本ドキュメントは `wingpv` CLI v2 の全コマンド・全オプションの正準仕様書であり、そのままユーザーマニュアルとしても利用できます。
> Phase 4.5（[docs/STATUS.md](STATUS.md)）の実装時は、**コマンド名・オプション名・ショートオプション・意味を本ドキュメントと完全一致**させてください。

---

## 1. 共通ルール（最初に覚える 4 つだけ）

1. **サブコマンドは区別できる最短文字まで省略可能**（`clap` `infer_subcommands = true`）
   - 例: `wingpv der` → `derivatives`、`wingpv co` → `conflict`、`wingpv q` → `quarantine`、`wingpv st g` → `stats gear`
   - 曖昧な省略（例: `wingpv d`）は安全のため実行せず候補一覧エラーを出します（Fail Closed）。
2. **同じ名前のオプションは全コマンドで必ず同じ意味**
   - 日付範囲は **`--since` / `--until` / `--year`**（`--from` / `--to` は日付には使わない）
   - データの向き（元 → 先）は **`--from` / `--to`**
   - 件数上限は **`--limit`**（`0` で無制限）
3. **`storage:path` 記法（`[TARGET]`）**
   - ログ出力と同じ形式でそのまま指定できます：
     - ストレージ全体: `hdd_archive_f`
     - フォルダ配下: `hdd_archive_f:2017/` または `hdd_archive_f:/2017/`（先頭 `/` や `\` は自動正規化）
     - 単一ファイル: `hdd_archive_f:2017/2017_12_24/IMG_1044.CR2`
   - コロン前が 1 文字（`F:\Photos\...` 等）の場合は Windows のローカルパスとして区別します。
4. **変更系コマンドは必ず `-n`（`--dry-run`）で事前プレビュー可能**
   - `-n` / `--dry-run` はディスク実体・SQLite DB を一切変更しません。
   - `--yes` や `--allow-last-copy` / `--allow-larger-src` 等の安全ガード解除オプションには、誤爆防止のためショートオプションを付けません。

---

## 2. 共通オプショングループ

以下の記号は各コマンド表の「共通グループ」列に対応します。

### `[G]` グローバルオプション（全コマンド共通）
| オプション | 短縮 | 説明 |
|---|---|---|
| `--config <PATH>` | `-c` | 設定ファイル（`wing-photovault.toml`）のパスを明示指定 |
| `--format <FMT>` | — | 出力形式: `text`（既定） / `json` / `jsonl`（`stdout` は機械可読、`stderr` のみログ・進捗） |
| `--quiet` | `-q` | 進捗バー・スピナー・情報ログ（`stderr`）を抑制 |
| `--verbose` | — | 詳細デバッグログを `stderr` に出力 |
| `--help` | `-h` | ヘルプ表示（トップレベルでは基本コマンド中心、`--help-expert` で全コマンド表示） |
| `--version` | `-v` | バージョンおよびビルド時の Git コミットハッシュを表示 |

### `[M]` 変更・安全確認オプション（変更系コマンド共通）
| オプション | 短縮 | 説明 |
|---|---|---|
| `--dry-run` | `-n` | 実ファイル・DB を一切変更せず、予定のみプレビュー表示 |
| `--yes` | — | 実行前の対話確認プロンプト（`y/N`）を省略（スクリプト向け） |

### `[D]` 撮影日時フィルタ（検索・整理系共通）
| オプション | 短縮 | 説明 |
|---|---|---|
| `--year <YYYY>` | — | 撮影年（EXIF `captured_at`）で絞り込み（`--since YYYY --until YYYY` と同義） |
| `--since <DATE>` | — | 撮影日時の下限（`YYYY` / `YYYY-MM` / `YYYY-MM-DD` / ISO 日時） |
| `--until <DATE>` | — | 撮影日時の上限（`YYYY` / `YYYY-MM` / `YYYY-MM-DD` / ISO 日時） |

### `[P]` 表示・処理件数オプション（一覧・検索系共通）
| オプション | 短縮 | 説明 |
|---|---|---|
| `--limit <N>` | — | 表示または処理する最大件数（`0` で全件） |

---

## 3. A. 日常の基本操作（5 コマンド）

### `wingpv setup`
対話式の設定ウィザード。初回設定の作成、既存 `wing-photovault.toml` のコメント保持差分編集（`.bak` 退避＋検証ロールバック）を行います。
- 共通グループ: `[G]`

### `wingpv check`
全体の健全性・ストレージ状態・バックアップ達成率・注意項目を 1 画面で確認します（読み取り専用・事前集計キャッシュで高速応答）。
- 共通グループ: `[G]`
- 固有オプション:
  - `--details`: 各ストレージのルートパスや未バックアップ詳細をすべて表示
  - `--no-cache`: 事前集計キャッシュを使わず DB から再計算

### `wingpv import <SOURCE_DIR>`（旧 `ingest` を統合）
SD / CFexpress カードや任意フォルダから、ハッシュ検証付きで管理ストレージへ安全に取り込みます（重複自動スキップ・上書き拒否・ジャーナル記録）。
- 共通グループ: `[G]` `[M]`
- 固有オプション:
  - `--to <STORAGE_ID>`: 取り込み先の管理ストレージ ID（省略時は最優先の Hot SSD を自動選定）
  - `--event <NAME>`: 日付フォルダ末尾へイベント名を付与（例: `2026_12_01_Tsuiki`、旧 `--subdir` もエイリアス対応）
  - `--layout <LAYOUT>`: 日付フォルダ構成（既定: `YYYY/YYYY_MM_DD`、他に `YYYY/MM/YYYY_MM_DD`, `YYYY-MM-DD`, `flat`）
  - `--no-camera-dir`: カメラ側サブフォルダ（`100EOSR5` 等）を維持せず日付フォルダ直下へ配置（既定: 維持して連番衝突を防止）
  - `--no-sidecars`: カード内の `.xmp` / `.thm` サイドカーを除外（既定: 同梱）
  - `--workers <N>`: 並列コピー／ハッシュワーカー数を上書き
- 使用例:
  ```powershell
  wingpv import L:\DCIM -n
  wingpv import L:\DCIM --to ssd_hot_j --event Tsuiki
  ```

### `wingpv backup [TARGET]`（旧 `sync-backup` を統合）
未バックアップのファイルを Managed Backup ストレージへハッシュ検証付きで同期します（`read_only` / `external` ストレージには絶対書き込みません）。`[TARGET]`（`storage:path`、実装予定）を指定すると特定フォルダだけ優先バックアップできます。
- 共通グループ: `[G]` `[M]` `[P]`
- 固有オプション:
  - `--from <STORAGE_ID>`: バックアップ元ストレージを 1 つに限定（省略時は全オンライン管理ストレージ）
  - `--to <STORAGE_ID>`: バックアップ先 Managed Backup（または `--restore` 時の復元先管理ストレージ）を 1 つに限定（省略時は各 `backup_domain` のオンライン書込可能 Managed Backup）
  - `--restore <BACKUP_STORAGE[:path]>` *(実装予定)*: 媒体故障・誤削除時に、バックアップストレージから `--to <DST_STORAGE>` へ元パス構造・Asset ID を維持したままハッシュ検証コピー復元＆DB 登録を実行（バックアップ側は非破壊、`-n` でプレビュー）
  - `--skip-exported`: 親 Asset の原本が宛先障害ドメインにバックアップ済みの場合のみ、`role = 'exported'` 派生 JPEG を安全スキップ
  - `--no-sidecars`: `.xmp` / `.thm` サイドカーを除外（既定: 同梱）
  - `--cooldown-every <N>` / `--cooldown-secs <N>`: HDD 温度保護のクールダウン設定
- 複数 NAS 容量分割・安全ガード（`[[storages]]` 設定・実装予定）:
  - `backup_domain = "<NAME>"`: 複数 NAS で 1 系統のバックアップを容量分割構成（同一ドメイン内のいずれかにコピーがあればバックアップ済みと判定し、過去分の重複コピーを防ぐ。`failure_domain` とは独立、省略時は `failure_domain` へフォールバック）
  - `sealed = true`: 満杯になった Managed Backup の新規書き込みを凍結（既存バックアップの参照・`--restore` 元・集計対象としては有効）
  - `min_free_gb = <GB>`: 空き容量下限ガード（下限到達時は同 `backup_domain` 内の次の空き Managed Backup へ自動切替、無ければ Fail Closed で安全停止）
- 使用例:
  ```powershell
  wingpv backup -n
  wingpv backup --to nas_backup_eagle --skip-exported
  wingpv backup ssd_hot_j:2026/2026_12_01_Tsuiki -n
  wingpv backup --restore nas_backup_eagle:2024/ --to hdd_archive_f -n
  ```

### `wingpv find [TARGET]`
カタログ内の写真を検索・抽出し、実フルパス付きで表示します。`--copy-to` で現像作業用コピーも安全に作成できます。
- 共通グループ: `[G]` `[D]` `[P]`（`--copy-to` 時は `[M]` の `-n`/`--dry-run` も有効）
- 固有オプション:
  - `--ext <EXT>`: 拡張子／フォーマット（例: `cr3`, `jpeg`, `mp4`）
  - `--camera <TEXT>`: カメラ機種名の部分一致
  - `--lens <TEXT>`: レンズ名の部分一致
  - `--min-focal <MM>` / `--max-focal <MM>`: 焦点距離（mm）範囲
  - `--min-iso <N>` / `--max-iso <N>`: ISO 感度範囲
  - `--min-f <F>` / `--max-f <F>`: 絞り値（F 値）範囲
  - `--asset-id <ID>`: 論理 Asset ID の完全一致
  - `--role <ROLE>`: `original` / `backup` / `exported` / `sidecar`
  - `--presence <STATE>`: `present`（既定） / `missing` / `corrupted` / `all`
  - `--unbacked`: バックアップ先が存在しないファイルのみ
  - `--cursor <CURSOR>` / `--page-info`: Keyset ページング用
  - `--copy-to <DIR>`: ヒットしたファイルをハッシュ検証付きで非破壊コピー
  - `--with-companions`: `--copy-to` 時にペア RAW/JPEG・`.xmp`/`.thm` サイドカーも同梱
  - `--flat`: `--copy-to` 時にサブフォルダを作らず直下へ配置
  - `--unique-names`: `--copy-to` 時に `<PREFIX>_<ASSETID>_<元ファイル名>` 形式で連番衝突防止＆逆引き対応
  - `--name-prefix <PREFIX>`: `--unique-names` の接頭辞（既定: `WPV`）
- 使用例:
  ```powershell
  wingpv find hdd_archive_f:2017/ --camera "R5" --since 2017-12-01
  wingpv find --year 2026 --min-focal 400 --copy-to D:\Work --unique-names -n
  ```

---

## 4. B. 状態確認＋整理（名詞ベース・既定＝読み取り専用一覧：7 コマンド）

すべて **引数なし（または `-l` / `--list`）で読み取り専用の一覧表示** になり、同じコマンドのアクションオプションで解決・適用します。

### `wingpv conflict [TARGET]`（旧 `resolve-conflict` を置換）
ストレージ間の同パス内容衝突（例: HDD 側の Picasa 縮小版 vs NAS 側の原本）を自動検出し、エクスプローラー操作・再スキャン不要で 1 コマンド解決します。
- 共通グループ: `[G]` `[M]` `[P]`
- アクションオプション:
  - `-l`, `--list`: 衝突一覧をストレージ組・フォルダ別集計付きで表示（既定）
  - `--resolve <use-backup|rename>`:
    - `use-backup`: 元の管理側ファイルを隔離退避した上で、バックアップ側の原本をハッシュ検証コピー復元（一括時は既定で `src < dst` のみ対象とし、`src >= dst` は自動保護スキップ）
    - `rename`: 管理側ファイルを同フォルダ内で安全リネーム（上書き拒否）＋DB 即時更新
- 絞り込み・詳細オプション:
  - `--backup <STORAGE_ID>`: 原本側のバックアップストレージ ID（衝突組が 1 組だけなら省略可）
  - `--journal-id <ID>`: 特定の失敗ジャーナル ID の衝突のみ対象化
  - `--suffix <SUFFIX>`: `--resolve rename` 時の接尾辞（既定: `_conflict`）
  - `--quarantine-dir <DIR>`: `--resolve use-backup` 時の元ファイル退避先（既定: 設定済み `tier = "quarantine"` ストレージ。`-n` 時は未指定でもプレビュー可）
  - `--allow-larger-src`: 一括 `--resolve use-backup` 時に `src >= dst` のファイルも許可（安全ガード解除・ショートなし）
- 使用例:
  ```powershell
  wingpv conflict
  wingpv conflict hdd_archive_f:2017/ --resolve use-backup --quarantine-dir F:\Quarantine -n
  wingpv conflict hdd_archive_f:2017/2017_12_30/IMG_1047.JPG --resolve rename --suffix _picasa
  ```

### `wingpv derivatives [TARGET]`（旧 `link-derivatives` を置換＋`--unlink` 追加）
レタッチ・縮小書き出し JPEG を元の論理 Asset へ紐付け（`role = 'exported'`）・解除・確認します。
- 共通グループ: `[G]` `[M]` `[D]` `[P]`
- アクションオプション:
  - `-l`, `--list`: 現在リンク済みの派生物一覧を表示（既定）
  - `--candidates`: 未リンクのリンク候補を確証度（`high`/`medium`/`low`）・根拠（`By Evidence`）付きで一覧表示
  - `--link`: 候補を元 Asset へリンク適用（`-n` でプレビュー）
  - `--unlink`: 誤ってリンクした派生物を独立 Asset（`role = 'original'`）へ切り離し（ディスク非変更）
- 絞り込みオプション:
  - `--raw-only`: RAW を持つ元 Asset への紐付けのみ対象（JPEG 同士をスキップ）
  - `--min-confidence <high|medium|low>`: 対象とする最小確証度（既定: `low`）
  - `--confidence <high|medium|low>`: 特定の確証度ランクのみ抽出・適用
  - `--evidence <TEXT>`: 一致根拠表記の部分一致フィルタ（例: `"j2j:"`, `"no-serial"`）
  - `--file-id <ID>`: `--unlink` 対象を `file_id` で直接指定
- 使用例:
  ```powershell
  wingpv derivatives --candidates --year 2006
  wingpv derivatives --link --min-confidence high
  wingpv derivatives --unlink hdd_archive_f:Export/IMG_1234_edit.jpg -n
  ```

### `wingpv quarantine`（旧 `restore` を統合）
隔離ボックス（`quarantine_records`）内のファイル一覧確認と、元パス・元 Asset ID への安全復元、不要確定分のゴミ箱送りを行います。重複ファイルの隔離移動自体は `wingpv duplicates --quarantine` から行います（`tier = "quarantine"` ストレージ未設定時は、実装予定として各管理ストレージ直下の隠しフォルダ `.wing-photovault-quarantine/` へ同一ボリューム内 O(1) リネーム退避）。
- 共通グループ: `[G]` `[M]` `[P]`
- アクションオプション:
  - `-l`, `--list`: 現在隔離中のファイル一覧を表示（既定）
  - `--restore <SPEC>`: 指定 ID の隔離ファイルを元パス・元 Asset ID へ復元（単一・範囲 `10-20`・カンマ指定対応予定、`-n` でプレビュー）
  - `--restore-all`: 隔離中の全ファイルを復元（`-n` でプレビュー）
  - `--trash <SPEC>` *(実装予定)*: 確認済みの不要な隔離ファイルをゴミ箱（`trash`）へ移動（単一・範囲 `10-20`・カンマ指定可、`-n` でプレビュー）
  - `--trash-all` *(実装予定)*: 隔離中の全ファイルをまとめてゴミ箱（`trash`）へ移動（`-n` でプレビュー）
- 例:
  ```powershell
  wingpv quarantine
  wingpv quarantine --restore 12 -n
  wingpv quarantine --restore-all
  wingpv quarantine --trash 1-5 -n
  wingpv quarantine --trash-all -n
  ```

### `wingpv trash [TARGET]` *(実装予定・旧 `delete` を置換・廃止)*
本当に不要と判断した管理対象ファイルを、同一ストレージ内の隠しフォルダ（`<storage_root>/.wing-photovault-trash/`）へ O(1) リネーム移動して安全に一時保管し、保持期限や明示操作で完全削除します（`read_only`/`external`/`backup` は絶対拒否）。
- 共通グループ: `[G]` `[M]` `[P]`
- アクションオプション:
  - `-l`, `--list`: ゴミ箱内のファイル一覧を表示（既定・読み取り専用。保持期限超過分がある場合は件数・容量を強調通知し、`EXPIRED` / `LAST COPY` を表示）
  - `--put`: 指定ファイル／Asset をゴミ箱へ移動（確認付き、`-n` でプレビュー。`[TARGET]` / `--file-id` / `--asset-id` と併用）
  - `--restore <SPEC>`: 指定 ID（単一・範囲 `10-20`・カンマ可）のファイルを元パス・元 Asset ID へ復元（`-n` でプレビュー）
  - `--restore-all`: ゴミ箱内の全ファイルを復元（`-n` でプレビュー）
  - `--delete <SPEC>`: 指定 ID（単一・範囲 `10-20`・カンマ可）をゴミ箱から個別に完全削除（実ファイル＋DB・孤児掃除、`-n` でプレビュー）
  - `--clean`: ゴミ箱を空にする（完全削除＋DB・孤児掃除、`-n` でプレビュー）
- 絞り込み・安全ガードオプション:
  - `--expired`: `--list` / `--clean` を保持期限（`[trash].retention_days`、既定 90 日）超過分のみに限定
  - `--file-id <ID>` / `--asset-id <ID>`: `--put` 対象を ID 指定（複数指定可、`--asset-id` は RAW+JPEG+サイドカー一括）
  - `--allow-last-copy`: 他ストレージにコピーがない「最後の 1 コピー」を `--put` でゴミ箱へ入れる際の安全ガード解除（警告＋確認付き・ショートなし）
- 設定（`wing-photovault.toml` の `[trash]`）:
  - `retention_days = 90`（`0` で期限なし）
  - `auto_clean = false`（`false` 時は `--list`/`check` で期限切れを通知するのみで自動削除しない、`true` で期限超過分の自動削除を有効化）
- 使用例:
  ```powershell
  wingpv trash
  wingpv trash --put ssd_hot_j:2026/2026_12_01/IMG_0099.CR3 -n
  wingpv trash --restore 5 -n
  wingpv trash --delete 1-3,7 -n
  wingpv trash --clean --expired -n
  wingpv trash --clean
  ```

### `wingpv journal [TARGET]`（旧 `recover` を統合）
操作ジャーナル（監査履歴・`failed` 原因診断）の確認と、未完了／失敗ジャーナルの解消・中断 `.tmp` 掃除を行います。
- 共通グループ: `[G]` `[M]` `[P]`
- アクションオプション:
  - `-l`, `--list`: ジャーナル一覧と `failed` 原因診断・グループ集計を表示（既定）
  - `--recover`: 未完了ジャーナル（`planned`/`copied`/`verified`）を安全に照合・解消
  - `--resolve-failed`: 既にカタログ上で解消済みの `failed` エントリを一括 `resolved` 化
  - `--ack <SPEC>`: ユーザー確認済みの `failed` を `resolved` 化（単一・範囲 `10-20`・カンマ・`group:<ID>`）
  - `--ignore <SPEC>`: 対応不要な `failed` を `ignored` 化（同書式）
  - `--cleanup-tmp`: 管理対象ストレージ内の古い中断 `.wingpv-copy-*.tmp` を安全削除（`[TARGET]` でストレージ限定可）
- 絞り込み・詳細オプション:
  - `--op <TYPE>`: 操作種別フィルタ（`backup`, `ingest`, `move`, `verify`, `delete`, `resolve_conflict` 等）
  - `--state <STATE>`: 状態フィルタ（`failed`, `committed`, `resolved`, `ignored`, `planned` 等）
  - `--incomplete`: 未完了状態のみ抽出
  - `--reason <TEXT>`: `--ack` / `--ignore` 時の監査理由メモ
  - `--min-age-mins <N>`: `--cleanup-tmp` で削除対象とする最小経過分（既定: `30`）

### `wingpv missing [TARGET]`（旧 `prune-missing` を置換）
ディスクから消えた `presence = 'missing'` レコードの確認と、確認済み不要レコードの DB 掃除を行います（ディスク実体には一切触れません）。
- 共通グループ: `[G]` `[M]` `[P]`
- アクションオプション:
  - `-l`, `--list`: `missing` レコード一覧を表示（既定）
  - `--prune`: 該当 `missing` レコードを DB から安全削除＆孤児 Asset/Content 掃除（`-n` でプレビュー、`--limit <N>` で最大削除件数を制限可能）
- 固有オプション:
  - `--path-contains <TEXT>`: 相対パスの部分一致フィルタ（ストレージ未指定でも全ストレージ横断で適用可、例: `._`）

### `wingpv duplicates [TARGET]`
完全同一ハッシュの重複ファイルグループを検出・表示し、必要に応じて管理対象ストレージ上の冗長コピーを安全に隔離ボックスへ移動します（意図的な階層間バックアップ・最後の 1 コピーは絶対保護）。
- 共通グループ: `[G]` `[M]` `[P]`
- アクションオプション:
  - `-l`, `--list`: 重複グループ一覧を表示（既定・読み取り専用）
  - `--quarantine`: 冗長な管理対象重複コピーを隔離ボックスへ安全移動（`-n` でプレビュー）
- 固有オプション:
  - `--quarantine-dir <DIR>`: `--quarantine` 時の隔離先ディレクトリを明示指定（既定: 設定済み `tier = "quarantine"` ストレージ）
  - `--min-bytes <N>`: 対象とする単一ファイルの最小サイズ（バイト）
  - `--include-backups`: `read_only` / バックアップストレージ内の同一ストレージ重複も含める（保護マーク付き・一覧のみ）
  - `--include-sidecars`: `.xmp` / `.thm` サイドカーも含める（一覧のみ）
- 例:
  ```powershell
  wingpv duplicates hdd_archive_f
  wingpv duplicates hdd_archive_f --quarantine -n
  wingpv duplicates hdd_archive_f --quarantine --quarantine-dir F:\Quarantine
  ```

---

## 5. C. ストレージ操作・統計（5 コマンド）

### `wingpv scan [TARGET]`
ストレージを非破壊スキャンし、ハッシュ計算・EXIF 抽出・ペアリングを行って DB を更新します。
- 共通グループ: `[G]`
- 固有オプション:
  - `--full`: `size`/`mtime` 一致ファイルも全件再ハッシュ
  - `--export-jsonl`: スキャン結果を JSONL 出力
  - `--cooldown-every <N>` / `--cooldown-secs <N>`: HDD 温度保護のクールダウン設定
  - `--max-files <N>`: 最大処理ファイル数制限

### `wingpv verify [TARGET]`
ディスク上の実ファイルからハッシュを再計算し、ビットロット（サイレント破損）や欠損を検証します。
- 共通グループ: `[G]` `[M]` `[P]`
- 固有オプション:
  - `--older-than-days <N>`: 最終検証から指定日数以上経過したファイルのみ検証
  - `--cooldown-every <N>` / `--cooldown-secs <N>`: HDD 温度保護のクールダウン設定

### `wingpv move <SRC_TARGET> [DST_STORAGE]`
イベント／フォルダ単位で `Hot ↔ Warm ↔ Archive` 間の階層移動を行います（Asset ID・評価・タグ・Pin 完全維持、検証コピー完了後にのみ元削除）。
- 共通グループ: `[G]` `[M]` `[D]`
- 固有オプション:
  - `--list-folders`: 移動候補フォルダ一覧を古い順・容量・バックアップ率・Pin 数付きで表示
  - `--older-than-days <N>`: 最終撮影日から指定日数以上古いフォルダのみ対象
  - `--free-gb <GB>`: 移動元から指定 GB 以上空くまで古いフォルダを自動選定
  - `--allow-unbacked`: 未バックアップファイルも移動許可（安全ガード解除・ショートなし）
  - `--include-pinned`: `hot_pinned` 固定アセットも移動許可（安全ガード解除・ショートなし）
  - `--workers <N>`: 並列移動ワーカー数
- 使用例:
  ```powershell
  wingpv move ssd_hot_j --list-folders
  wingpv move ssd_hot_j:2024/ hdd_archive_f -n
  wingpv move ssd_hot_j hdd_archive_f --free-gb 200 -n
  ```

### `wingpv delete [TARGET]` *(⚠️ 廃止予定 → `wingpv trash` へ移行)*
失敗写真などの不要な管理対象ファイルを、実ファイル＋DB＋孤児レコード込みで安全に 1 コマンド削除します（`read_only`/`external`/`backup` は絶対拒否）。可逆なゴミ箱方式（`wingpv trash`）へ置換・廃止予定です。
- 共通グループ: `[G]` `[M]`
- 固有オプション:
  - `--file-id <ID>`: 削除対象を `file_id` で指定（複数指定可）
  - `--asset-id <ID>`: 論理 Asset 単位（RAW+JPEG+サイドカー一括）で指定（複数指定可）
  - `--allow-last-copy`: 最後の 1 コピーの削除を許可（実行時に確認語 `DELETE` の手入力必須・ショートなし）

### `wingpv stats [storage | gear | photos]`
統計・機材年表・焦点距離分布・SVG グラフをジャンル別に整理して表示します。
- **共通オプション（全サブコマンド共通）**: `[G]`, `--percent`, `--year <YYYY>`, `--camera <TEXT>`, `--lens <TEXT>`, `--no-cache`
- **`wingpv stats`（引数なし）**: 全体サマリー（総アセット数・総容量・バックアップ達成率・形式概要）
- **`wingpv stats storage`**: ストレージ・バックアップ網羅系
  - `--by-domain` / `--by-format` / `--coverage` / `--coverage-metric <assets|bytes>` / `--export-svg <FILE>`
- **`wingpv stats gear`**: 機材（カメラ・レンズ）系
  - `--history`（機材使用期間タイムライン） / `--cost`（1 ショット単価） / `--split-extenders` / `--export-svg <FILE>` / `--min-shots <N>` / `--exclude-camera <TEXT>`
- **`wingpv stats photos`**: 撮影傾向系
  - `--by-year`（年別枚数・撮影日数・最多機材） / `--focal`（焦点距離分布） / `--35mm`（35mm 換算分布）

---

## 6. D. 保守・外部連携・検証（3 コマンド）

### `wingpv db <subcommand>`（旧 `init`, `status`, `db-backup`, `db-restore`, `normalize-lenses` を集約）
| サブコマンド | 共通 | 固有オプション・機能 |
|---|---|---|
| `db init` | `[G]` | `--write-config`: DB 初期化とスターター設定作成 |
| `db status` | `[G]` | `--no-cache`: スキーマ世代・テーブル件数・ストレージ一覧 |
| `db backup [OUT_DB]` | `[G]` `[M]` | `--keep <N>`, `--mirror`, `--mirror-storage <ID>`: `VACUUM INTO` スナップショット＆別ドメイン自動ミラー |
| `db restore <SNAP_DB>` | `[G]` `[M]` | `--to <DB_PATH>`, `--config-from <TOML>`: 整合性検証付き安全復元 |
| `db normalize-lenses` | `[G]` `[M]` | `[exif.lens_aliases]` を既存 DB へ再適用 |

### `wingpv manifest <subcommand>`（旧 `export-manifest`, `emit-manifest`, `import-manifest` を集約）
| サブコマンド | 共通 | 固有オプション・機能 |
|---|---|---|
| `manifest export <STORAGE_ID> <OUT_JSONL>` | `[G]` | 既存 DB から指定ストレージの JSONL マニフェストを書き出す |
| `manifest emit <SOURCE_DIR>` | `[G]` | `--storage <ID>`, `-o/--output <FILE>`, `--hash <blake3\|sha256>`, `--native-exif`, `--state-cache <FILE>`, `--changed-since <SPEC>`, `--cooldown-every <N>`, `--cooldown-secs <N>`, `--max-files <N>`, `--exclude <PATH>` |
| `manifest import <IN_JSONL_OR_DASH>` | `[G]` | `--storage <ID>`: JSONL（または `-` 標準入力）を DB へ取り込み |

### `wingpv benchmark [PATH]`
ハッシュ・EXIF・大規模合成 DB クエリの性能測定を行います。
- 共通グループ: `[G]` `[P]`
- 固有オプション: `--with-exiftool`, `--db-scale <N>`

---

## 7. 旧 CLI（v1）→ 新 CLI（v2）廃止・移行対応表

| 旧コマンド（廃止） | 新コマンド（v2） |
|---|---|
| `wingpv ingest ...` | `wingpv import ...` |
| `wingpv sync-backup ...` | `wingpv backup ...` |
| `wingpv resolve-conflict ...` | `wingpv conflict --resolve ...` |
| `wingpv link-derivatives ...` | `wingpv derivatives --candidates` / `--link` / `--unlink` |
| `wingpv restore ...` | `wingpv quarantine --restore ...` |
| `wingpv recover ...` | `wingpv journal --recover` / `--resolve-failed` / `--ack` / `--ignore` |
| `wingpv prune-missing ...` | `wingpv missing --prune ...` |
| `wingpv init` / `status` / `db-backup` / `db-restore` / `normalize-lenses` | `wingpv db init` / `status` / `backup` / `restore` / `normalize-lenses` |
| `wingpv export-manifest` / `emit-manifest` / `import-manifest` | `wingpv manifest export` / `emit` / `import` |
| `wingpv delete ...` *(廃止予定)* | `wingpv trash --put ...` / `wingpv trash --clean` / `--delete <SPEC>` |
| `wingpv stats --by-camera --gear-history --export-timeline-svg ...` | `wingpv stats gear --history --export-svg ...` |
| `wingpv stats --focal-dist --focal-35mm --by-year` | `wingpv stats photos --focal --35mm --by-year` |
| `wingpv stats --coverage --export-coverage-svg ...` | `wingpv stats storage --coverage --export-svg ...` |
