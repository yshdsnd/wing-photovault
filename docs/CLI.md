# WING PhotoVault CLI リファレンス

初めて使う場合は [導入ガイド](GUIDE.md) を参照してください。コマンドの一覧は `wingpv --help-expert`、個別の使い方は `wingpv <コマンド> --help` で確認できます。

---

## 1. 共通ルール（最初に覚える 4 つだけ）

1. **サブコマンドは区別できる最短文字まで省略可能**（`clap` `infer_subcommands = true`）
   - 例: `wingpv der` → `derivatives`、`wingpv co` → `conflict`、`wingpv q` → `quarantine`、`wingpv st g` → `stats gear`
   - 曖昧な省略（例: `wingpv d`）は安全のため実行せず候補一覧エラーを出します（Fail Closed）。
2. **同じ名前のオプションは全コマンドで必ず同じ意味**
   - 日付範囲は **`--since` / `--until` / `--year`**（`--from` / `--to` は日付には使わない）
   - データの向き（元 → 先）は **`--from` / `--to`**
   - 件数上限は **`--limit`**（`0` で無制限）
3. **`<storage>:/<path>` 記法（`[TARGET]`）**
   - 出力はすべて UNIX 風の `<storage>:/<rel_path>` 形式に統一されており、そのままコピーして位置引数に指定できます：
     - ストレージ全体: `hdd_archive_f`
     - フォルダ配下: `hdd_archive_f:/2017/`（手打ち時は `/` 省略の `hdd_archive_f:2017/` も可、`\` は自動正規化）
     - 単一ファイル: `hdd_archive_f:/2017/2017_12_24/IMG_1044.CR2`
   - コロン前が 1 文字（`F:\Photos\...` 等）の場合は Windows のローカルパスとして区別します。
   - `--path <TEXT>`（`find` / `derivatives` / `duplicates` / `missing` 共通・大文字小文字無視）:
     - `*` / `?` を含まない場合: 先頭 `/` 付き（例: `/2024/`）はルート前方一致、なし（例: `2024/`）は部分一致。
     - `*` / `?` を含む場合: `*`（0 文字以上）・`?`（任意 1 文字）のワイルドカード一致（先頭 `/` 付きはルート前方アンカー、末尾 `/` 付きはフォルダ配下一致、例: `/2025/*.dng` / `_MG_382?.CR2`）。
   - `--path-regex <REGEX>`（短縮エイリアス `--path-rx`、`find` / `derivatives` / `duplicates` / `missing` 共通）:
     - 全 OS 共通で既定は大文字小文字無視（区別したい場合は `(?-i)` を併用、例: `(?-i)\.CR3$`）。不正な正規表現は Fail Closed で即エラー。
   - **組み合わせ規約**: `[TARGET]`（`<storage>:/<prefix>`）・`--path`・`--path-rx` の併用はすべて **AND 条件**。同一オプション（`--path` 同士・`--path-rx` 同士）の複数回指定は **エラー（重複指定不可）**。OR 条件が必要な場合は `--path-rx "(patternA|patternB)"` を使用します。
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
| `--since <DATE>` | — | 撮影日時の下限（`YYYY` / `YYYY-MM` / `YYYY-MM-DD` / ISO 日時；実在しない暦日や `--since > --until` の逆転レンジは非 0 エラーで拒否） |
| `--until <DATE>` | — | 撮影日時の上限（`YYYY` / `YYYY-MM` / `YYYY-MM-DD` / ISO 日時；実在しない暦日や逆転レンジは非 0 エラーで拒否） |

### 終了コード規約（自動化・スクリプト向け）
- `0`: 全件正常完了（または読み取り専用・`-n` プレビュー正常完了）
- `1`: 実行時エラー、Fail Closed 拒否、または非 `-n` 実行における部分失敗・未解決衝突・不正行拒否が残存（`import`・`backup`・`trash`・`find --copy-to`・`manifest import` は、構造化レポートを `stdout` へ出力したうえで `stderr` に要約を出して非 0 終了）
- `2`: CLI 引数・構文エラー（`clap` によるパース拒否）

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

### `wingpv import <SOURCE_DIR>`
SD / CFexpress カードや任意フォルダから、ハッシュ検証付きで管理ストレージへ安全に取り込みます（重複自動スキップ・上書き拒否・ジャーナル記録）。
- 共通グループ: `[G]` `[M]`
- 固有オプション:
  - `--to <STORAGE_ID>`: 取り込み先の管理ストレージ ID（省略時は最優先の Hot SSD を自動選定）
  - `--event <NAME>`: 日付フォルダ末尾へイベント名を付与（例: `2026_12_01_Tsuiki`）
  - `--layout <LAYOUT>`: 日付フォルダ構成（既定: `YYYY/YYYY_MM_DD`、他に `YYYY/MM/YYYY_MM_DD`, `YYYY-MM-DD`, `flat`）
  - `--no-camera-dir`: カメラ側サブフォルダ（`100EOSR5` 等）を維持せず日付フォルダ直下へ配置（既定: 維持して連番衝突を防止）
  - `--no-sidecars`: カード内の `.xmp` / `.thm` サイドカーを除外（既定: 同梱）
  - `--workers <N>`: 並列コピー／ハッシュワーカー数を上書き
- 使用例:
  ```powershell
  wingpv import L:\DCIM -n
  wingpv import L:\DCIM --to ssd_hot_j --event Tsuiki
  ```

### `wingpv backup [TARGET]`
未バックアップのファイルを Managed Backup ストレージへハッシュ検証付きで同期します（`read_only` / `external` ストレージには絶対書き込みません）。`[TARGET]`（`<storage>:<パス/パターン>`、ワイルドカード `*`/`?` 可）や `--path` / `--path-regex` で特定のファイルやフォルダだけ優先バックアップできます。
- 実行時にコピー・復元の失敗、異内容の競合、コピー元の未接続、または同一 `backup_domain` の全候補で容量下限による未同期が残ると、結果を出力して終了コード 1 を返します。完了したコピーは保持します。容量確保や接続の復旧後に再実行してください。後続の保存先に切り替えて完了した場合や `-n` のプレビューでは、容量下限だけで失敗にしません。
- 共通グループ: `[G]` `[M]` `[P]`
- 固有オプション:
  - `--path <PATTERN>`（エイリアス `--path-contains`）: 相対パスに対する部分一致またはワイルドカード（`*`, `?`）絞り込み（先頭 `/` でルート固定、ストレージ横断可、`--restore` 時にも有効）
  - `--path-regex <REGEX>`（エイリアス `--path-rx`）: 相対パスに対する正規表現絞り込み（大文字小文字無視、`(?-i)` で区別可、`--restore` 時にも有効）
  - `--to <STORAGE_ID|hot|warm|archive>`: バックアップ先 Managed Backup（または `--restore` 時の復元先管理ストレージ／ティア自動選択）を指定（省略時は各 `backup_domain` のオンライン書込可能 Managed Backup）
  - `--restore [BACKUP_STORAGE[:path]]`: 媒体故障・誤削除・作業用呼び戻し時に、バックアップストレージから `--to <DST|hot|warm|archive>` へ元パス構造・Asset ID を維持したまま非破壊コピー復元＆DB 登録を実行（日付または `--path` / `--path-regex` 指定時はターゲット省略でオンラインバックアップを自動選択、`<BACKUP>:<パターン>` のワイルドカードも可、`-n` でプレビュー）
  - `--date <DATE>` / `--since <DATE>` / `--until <DATE>`: `--restore` 時の撮影日絞り込み（`YYYY`, `YYYY-MM`, `YYYY-MM-DD`）
  - `--skip-exported`: 親 Asset の原本が宛先障害ドメインにバックアップ済みの場合のみ、`role = 'exported'` 派生ファイルを安全スキップ
  - `--no-sidecars`: `.xmp` / `.thm` サイドカーを除外（既定: 同梱）
  - `--cooldown-every <N>` / `--cooldown-secs <N>`: HDD 温度保護のクールダウン設定
  - `--ac-power-only`: AC 電源接続時のみ実行（バッテリー駆動・判定不能時は Fail Closed で保留 / `ON_BATTERY`・`POWER_STATE_UNKNOWN`）
- 複数 NAS 容量分割・安全ガード（`[[storages]]` 設定）:
  - `backup_domain = "<NAME>"`: 複数 NAS で 1 系統のバックアップを容量分割構成（同一ドメイン内のいずれかにコピーがあればバックアップ済みと判定し、過去分の重複コピーを防ぐ。`failure_domain` とは独立、省略時は `failure_domain` へフォールバック）
  - `sealed = true`: 満杯になった Managed Backup の新規書き込みを凍結（既存バックアップの参照・`--restore` 元・集計対象としては有効）
  - `min_free_gb = <GB>`: 空き容量下限ガード（下限到達時は同 `backup_domain` 内の次の空き Managed Backup へ自動切替、無ければ Fail Closed で安全停止）
- 使用例:
  ```powershell
  wingpv backup -n
  wingpv backup --to nas_backup_eagle --skip-exported
  wingpv backup ssd_hot_j:2026/*Tsuiki* -n
  wingpv backup --path "2026/*.CR3" -n
  wingpv backup --restore nas_backup_eagle:2024/*Tsuiki* --to hdd_archive_f -n
  wingpv backup --restore --date 2024-11-03 --to hot -n
  wingpv backup --restore --path "Tsuiki" --to hot -n
  ```

### `wingpv find [TARGET]`
カタログ内の写真を検索・抽出し、`#<file_id>` と `<storage>:/<rel_path>` 付きで表示します。`--details` / `--diagnose` で詳細・破損診断、`--copy-to` で現像作業用コピーも安全に作成できます。
- 共通グループ: `[G]` `[D]` `[P]`（`--copy-to` 時は `[M]` の `-n`/`--dry-run` も有効）
- 固有オプション:
  - `--ext <EXT>`: 拡張子／フォーマット（例: `cr3`, `dng`, `jpeg`, `mp4`）
  - `--camera <TEXT>` / `--lens <TEXT>`: カメラ機種名・レンズ名の部分一致
  - `--min-focal <MM>` / `--max-focal <MM>` / `--min-iso <N>` / `--max-iso <N>` / `--min-f <F>` / `--max-f <F>`: 撮影条件範囲
  - `--path <TEXT>`: 相対パスフィルタ（部分一致または `*`/`?` ワイルドカード、先頭 `/` 付きはルート前方一致）
  - `--path-regex <REGEX>`（エイリアス `--path-rx`）: 相対パスの正規表現フィルタ（全 OS 既定で大文字小文字無視、`(?-i)` で区別可、`--path` とは AND 条件・同一オプションの重複指定はエラー）
  - `--file-id <ID>` / `--asset-id <ID>`: カタログ `file_id`（一覧の `#12345`）・論理 `asset_id` の完全一致
  - `--role <ROLE>`: `original` / `backup` / `exported` / `sidecar`
  - `--presence <STATE>`: `present`（既定） / `missing` / `corrupted` / `all`
  - `--unbacked`: バックアップ先が存在しないファイルのみ
  - `--on <STORAGE>` / `--not-on <STORAGE>`: 同一コンテンツが指定ストレージに存在する／存在しないファイルに絞り込み（複数指定可、`stats storage --coverage` の特定行を掘り出す用途に最適）
  - `--added-since <DUR|DATE>` / `--updated-since <DUR|DATE>`: 直近の `scan`/`import` で新規追加／更新されたファイルのみ抽出（例: `10m`, `24h`, `7d`, `2026-12-07`、新しい順表示）
  - `--details`: 各ファイルの詳細メタデータ・OS 実フルパス（`disk`）・全ストレージの所在一覧（`copies`）を表示
  - `--diagnose`: ヒットした実ファイルを読み取り専用で健全性診断（ゼロ埋め・CR2/TIFF/CR3/MP4/MOV/JPEG/PNG 構造整合性・EXIF・ハッシュ照合）
  - `--full-path`: 通常一覧のパスを `<storage>:/<rel_path>` ではなく OS 実フルパスで表示
  - `--cursor <CURSOR>` / `--page-info`: Keyset ページング用
  - `--copy-to <DIR>` / `--with-companions` / `--flat` / `--unique-names` / `--name-prefix <PREFIX>`: ハッシュ検証付き非破壊作業コピー
- 使用例:
  ```powershell
  wingpv find hdd_archive_f:/2017/ --camera "R5" --since 2017-12-01
  wingpv find ssd_hot_j --on nas_backup_eagle --not-on nas_backup_saturn
  wingpv find --added-since 10m
  wingpv find --file-id 123456 --diagnose
  wingpv find --year 2026 --min-focal 400 --copy-to D:\Work --unique-names -n
  ```

---

## 4. B. 状態確認＋整理（名詞ベース・既定＝読み取り専用一覧：7 コマンド）

すべて **引数なし（または `-l` / `--list`）で読み取り専用の一覧表示** になり、同じコマンドのアクションオプションで解決・適用します。

### `wingpv conflict [TARGET]`
ストレージ間の同パス内容衝突（例: サイレントビット腐敗、HDD 側の Picasa 縮小版 vs NAS 側の原本）を自動検出・診断し、エクスプローラー操作・再スキャン不要で 1 コマンド解決します。
- 共通グループ: `[G]` `[M]` `[P]`
- アクションオプション:
  - `-l`, `--list`: 衝突一覧を DB ヒント（多数決コピー数 `copies=XvY`・正確なバイト差 `same-bytes`/`±B`・`[src:EXIF欠損]`）およびフォルダ別集計付きで表示（既定）
  - `--diagnose`: 衝突ペア双方の実ファイルを読み取り専用で精密診断（`SRC CORRUPT` / `BAK CORRUPT` / `BOTH CORRUPT` / `RESIZED/SHRUNK` / `BOTH VALID (DIFF)` / `OFFLINE/MISSING`・先頭不一致オフセット・推奨コマンド表示）
  - `--resolve <use-backup|rename|quarantine|trash>`:
    - `use-backup`: 元の管理側ファイルを隔離退避した上で、バックアップ側の原本をハッシュ検証コピー復元（一括時は既定で `src < dst` のみ対象とし、`src >= dst` は自動保護スキップ）
    - `rename`: 管理側ファイルを同フォルダ内で安全リネーム（上書き拒否）＋DB 即時更新
    - `quarantine`: バックアップ側には触れず、管理側ファイルのみを隔離先へ退避
    - `trash`: バックアップ側には触れず、管理側ファイルのみを同一ボリューム `.wing-photovault-trash/` へ退避
- 絞り込み・詳細オプション:
  - `--backup <STORAGE_ID>`: 原本側のバックアップストレージ ID（衝突組が 1 組だけなら自動推定で省略可）
  - `--only-corrupt`: `--diagnose` で `SRC CORRUPT` と判定された衝突のみに対象を限定
  - `--journal-id <ID>`: 特定の失敗ジャーナル ID の衝突のみ対象化
  - `--suffix <SUFFIX>`: `--resolve rename` 時の接尾辞（既定: `_conflict`）
  - `--quarantine-dir <DIR>`: `--resolve use-backup` / `quarantine` 時の退避先（既定: `tier = "quarantine"` ストレージまたは管理ストレージ直下 `.wing-photovault-quarantine/`）
  - `--allow-larger-src`: 一括 `--resolve use-backup` 時に `src >= dst` のファイルも許可（安全ガード解除・ショートなし）
  - `--allow-last-copy`: `--resolve trash` / `quarantine` で他に同一ハッシュのコピーがないファイル（`LAST COPY`）の退避を許可（安全ガード解除・ショートなし）
- 使用例:
  ```powershell
  wingpv conflict
  wingpv conflict hdd_archive_f:/2011/2011_09_17/_MG_3822.CR2 --diagnose
  wingpv conflict hdd_archive_f:/2017/ --resolve use-backup -n
  wingpv conflict hdd_archive_f --resolve trash --only-corrupt --allow-last-copy -n
  ```

### `wingpv derivatives [TARGET]`
レタッチ・縮小書き出し JPEG、Lightroom Classic 由来強化 DNG（`-強化-NR` / `-Enhanced-NR` / `-Enhanced-SR` 等、ネイティブ DNG 原本は自動保護）、およびトランスコード／書き出し動画（`.MOV`/`.AVI` 原本に対する `.mp4` 等）を元の論理 Asset へ紐付け（`role = 'exported'`）・解除・確認します。リンク適用後は影響ストレージの未紐付けサイドカー（`.thm` / `.xmp`）も自動で親 Asset へ再解決されます（`.thm` は同一フォルダに複数候補がある場合でもカメラ原本形式の RAW / `.mov` / `.avi` を優先して紐付け、原本同士が競合する場合は Fail Closed）。
- 共通グループ: `[G]` `[M]` `[D]` `[P]`
- アクションオプション:
  - `-l`, `--list`: 現在リンク済みの派生物一覧を表示（既定）
  - `--candidates`: 未リンクのリンク候補を確証度（`high`/`medium`/`low`）・根拠（`By Evidence`）付きで一覧表示
  - `--link`: 候補を元 Asset へリンク適用（`-n` でプレビュー）
  - `--unlink`: 誤ってリンクした派生物を独立 Asset（`role = 'original'`）へ切り離し（ディスク非変更、`duration_ms` / `fps` も復元）
- 絞り込みオプション:
  - `--path <TEXT>`: 相対パスフィルタ（部分一致または `*`/`?` ワイルドカード、先頭 `/` 付きはルート前方一致）
  - `--path-regex <REGEX>`（エイリアス `--path-rx`）: 相対パスの正規表現フィルタ（既定で大文字小文字無視、`--path` とは AND 条件）
  - `--raw-only`: RAW を持つ元 Asset への紐付けのみ対象（JPEG 同士・動画同士をスキップ）
  - `--min-confidence <high|medium|low>`: 指定確証度以上の候補のみ対象（既定: `low`）
  - `--confidence <high|medium|low>`: 指定した単一の確証度のみ対象（例: `--candidates --confidence low`）
  - `--evidence <TEXT>`: 根拠文字列（`[HIGH] ...` / `[MED] ...` / `[LOW] ...`）に対する部分一致フィルタ（大文字小文字無視）
  - `--file-id <ID>`: `--unlink` 対象を `file_id` で直接指定
  - `--all-copies`: `--unlink` 時、同一コンテンツの全コピーを 1 トランザクションで新 Asset へ移す（複数ストレージにコピーが存在する場合は単独解除を拒否するため必須）
- `--evidence` に指定できる根拠フォーマットとトークン一覧:
  - 形式: `[<TIER>] [<PREFIX>]<一致シグナルを + 結合> [(<欠落シグナルを , 結合>)]`
  - **カテゴリプレフィックス**:
    - プレフィックスなし: JPEG / 強化 DNG → RAW 原本 Asset（例: `ts+serial+model+stem`）
    - `j2j:`: JPEG → JPEG 原本 Asset（例: `j2j:ts+model+stem`）
    - `v2v:`: 動画 → 動画原本 Asset（例: `v2v:same_dir+duration+stem+fmt`）
  - **確証度ラベル（先頭）**: `[HIGH]` / `[MED]` / `[LOW]`
  - **一致シグナル（静止画: RAW 基準 / `j2j:`）**:
    - `wpv_id`: `find --copy-to --unique-names` が付与した `WPV_<ASSETID>` プレフィックス一致
    - `ts`: 撮影日時（`captured_at`）の秒単位一致
    - `serial`: カメラシリアル番号一致（先頭 `0` 正規化）
    - `subsec`: サブ秒（`captured_subsec`）一致（末尾 `0` 正規化）
    - `model`: カメラ機種名一致
    - `stem`: ファイル名 stem の一致／包含（例: `IMG_1234_edit` ↔ `IMG_1234`）
    - `exposure`: 露出 4 値（焦点距離・F 値・シャッター速度・ISO）完全一致
    - `unique`: 同一撮影秒の互換 RAW がカタログ全体で 1 件のみ
  - **一致シグナル（動画: `v2v:`）**:
    - `wpv_id`: `WPV_<ASSETID>` プレフィックス一致
    - `ts`: 撮影日時（`captured_at`）一致
    - `same_dir`: 同一相対ディレクトリ内
    - `serial` / `model`: カメラシリアル番号・機種名一致
    - `duration`: 再生時間（`duration_ms`）が許容誤差内（±max(5%, 2 秒)）で一致
    - `stem`: ファイル名 stem の一致／包含
    - `fmt`: カメラ原本コンテナ（`.mov`/`.avi`）→ 変換コンテナ（`.mp4`）
  - **欠落シグナル（括弧内）**:
    - 静止画: `no-serial`, `no-model`
    - 動画: `no-ts`, `no-duration`, `no-model`
- 使用例:
  ```powershell
  wingpv derivatives --candidates --path /2024/
  wingpv derivatives --candidates --evidence v2v:
  wingpv derivatives --candidates --evidence j2j:
  wingpv derivatives --candidates --evidence no-serial --confidence medium
  wingpv derivatives --link --min-confidence high
  wingpv derivatives --link --evidence v2v: -n
  wingpv derivatives --unlink hdd_archive_f:/Export/IMG_1234_edit.jpg -n
  ```

### Windows での退避先のファイル名

隔離中・ゴミ箱内のファイル名は、実体が見つからないときも予約されます。スキャン、移動、復元では、たとえば `É.jpg` と `é.jpg`、`ΑΣ.jpg` と `ασ.jpg` は同じ予約として扱います。`Straße.jpg` と `STRASSE.jpg` は別の名前として扱いますが、ハードリンクなどで同じ実体を指す場合は保護が働きます。

実体がない場合も予約の取り違えを防ぐため、大文字・小文字を区別するフォルダーでも、文字ごとの大文字化または小文字化で一致する名前は保守的に予約します。予約と衝突した場合は、大小文字以外も異なる名前を選んでください。

### `wingpv quarantine`
隔離ボックス（`quarantine_records`）内のファイル一覧確認と、元パス・元 Asset ID への安全復元、不要確定分のゴミ箱送りを行います。重複ファイルの隔離移動自体は `wingpv duplicates --quarantine` から行います（`tier = "quarantine"` ストレージ未設定時は、各管理ストレージ直下の隠しフォルダ `.wing-photovault-quarantine/` へ同一ボリューム内 O(1) リネーム退避）。
- 共通グループ: `[G]` `[M]` `[P]`
- アクションオプション:
  - `-l`, `--list`: 現在隔離中のファイル一覧を表示（既定）
  - `--restore <SPEC>`: 指定 ID（単一・範囲 `10-20`・カンマ可）の隔離ファイルを元パス・元 Asset ID へ復元（`-n` でプレビュー）
  - `--restore-all`: 隔離中の全ファイルを復元（`-n` でプレビュー）
  - `--trash <SPEC>`: 確認済みの不要な隔離ファイルをゴミ箱（`trash`）へ移動（単一・範囲 `10-20`・カンマ可、`-n` でプレビュー）
  - `--trash-all`: 隔離中の全ファイルをまとめてゴミ箱（`trash`）へ移動（`-n` でプレビュー）
- 復元先カスタマイズオプション（`--restore` / `--restore-all` と併用）:
  - `--to <DEST>`: 別フォルダまたは別名パスへ復元。Vault 内（`storage_id:rel_path` または書き込み可能管理ストレージ配下）なら新パスでカタログ DB を更新（Asset ID 維持）、Vault 外のローカルパスなら管理外取り出し（DB の `files` は `present` に戻さずレコードのみ完了）
  - `--rename-on-conflict`: 復元先に既存ファイルがある場合に上書きせず `_restored` / `_restored_2` … を自動付与して衝突回避
- 例:
  ```powershell
  wingpv quarantine
  wingpv quarantine --restore 12 -n
  wingpv quarantine --restore 12 --rename-on-conflict -n
  wingpv quarantine --restore 12 --to C:\tmp\check -n
  wingpv quarantine --trash 1-5 -n
  wingpv quarantine --trash-all -n
  ```

### `wingpv trash [TARGET]`
本当に不要と判断した管理対象ファイルを、同一ストレージ内の隠しフォルダ（`<storage_root>/.wing-photovault-trash/`）へ O(1) リネーム移動して安全に一時保管し、保持期限や明示操作で完全削除します（`read_only`/`external`/`backup` は絶対拒否）。
- 共通グループ: `[G]` `[M]` `[P]`
- アクションオプション:
  - `-l`, `--list`: ゴミ箱内のファイル一覧を表示（既定・読み取り専用。保持期限超過分がある場合は件数・容量を強調通知し、`EXPIRED` / `LAST COPY` を表示）
  - `--put`: 指定ファイル／Asset をゴミ箱へ移動（確認付き、`-n` でプレビュー。`[TARGET]` / `--file-id` / `--asset-id` と併用）
  - `--restore <SPEC>`: 指定 ID（単一・範囲 `10-20`・カンマ可）のファイルを元パス・元 Asset ID へ復元（`-n` でプレビュー、`--to` / `--rename-on-conflict` で別フォルダ・別名復元可）
  - `--restore-all`: ゴミ箱内の全ファイルを復元（`-n` でプレビュー、`--to` / `--rename-on-conflict` 併用可）
  - `--quarantine <SPEC>`: 指定 ID（単一・範囲 `10-20`・カンマ可）のファイルを隔離ボックス（`quarantine`）へ戻す（`quarantine` 経由・`--put` 経由いずれも可、`-n` でプレビュー）
  - `--quarantine-all`: ゴミ箱内の全ファイルを隔離ボックス（`quarantine`）へ戻す（`-n` でプレビュー）
  - `--delete <SPEC>`: 指定 ID（単一・範囲 `10-20`・カンマ可）をゴミ箱から個別に完全削除（実ファイル＋DB・孤児掃除、`-n` でプレビュー）
  - `--clean`: ゴミ箱を空にする（完全削除＋DB・孤児掃除、`-n` でプレビュー）
- 復元先カスタマイズ・絞り込み・安全ガードオプション:
  - `--to <DEST>`: `--restore` / `--restore-all` 時の別フォルダまたは別名パス指定（Vault 内 `storage_id:rel_path` なら DB 更新、Vault 外ローカルパスなら管理外取り出し）
  - `--rename-on-conflict`: `--restore` / `--restore-all` 時に既存ファイルと衝突した場合、`_restored` / `_restored_2` … を自動付与して回避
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
  wingpv trash --restore 5 --rename-on-conflict -n
  wingpv trash --restore 5 --to ssd_hot_j:recovered/IMG_0099_old.CR3 -n
  wingpv trash --quarantine 5 -n
  wingpv trash --delete 1-3,7 -n
  wingpv trash --clean --expired -n
  wingpv trash --clean
  ```

### `wingpv journal [TARGET]`
操作ジャーナル（監査履歴・`failed` 原因診断）の確認と、未完了／失敗ジャーナルの解消・中断 `.tmp` 掃除を行います。
- 共通グループ: `[G]` `[M]` `[P]`
- アクションオプション:
  - `-l`, `--list`: ジャーナル一覧と `failed` 原因診断・グループ集計を表示（既定）
  - `--recover`: 未完了ジャーナル（`planned`/`copied`/`verified`）を安全に照合・解消
  - `--resolve-failed`: 既にカタログ上で解消済みの `failed` エントリを一括 `resolved` 化
  - `--ack <SPEC>`: ユーザー確認済みの `failed` を `resolved` 化（単一・範囲 `10-20`・カンマ・`group:<ID>`）
  - `--ignore <SPEC>`: 対応不要な `failed` を `ignored` 化（同書式）
  - `--cleanup-tmp`: 管理対象ストレージ内の古い中断 `.wingpv-copy-*.tmp` を調査。所有を証明できないものは held_unverified_owner として保存（`[TARGET]` でストレージ限定可）
- 絞り込み・詳細オプション:
  - `--op <TYPE>`: 操作種別フィルタ（`backup`, `import`, `move`, `verify`, `trash --put`, `resolve_conflict` 等）
  - `--state <STATE>`: 状態フィルタ（`failed`, `committed`, `resolved`, `ignored`, `planned` 等）
  - `--incomplete`: 未完了状態のみ抽出
  - `--reason <TEXT>`: `--ack` / `--ignore` 時の監査理由メモ
  - `--min-age-mins <N>`: `--cleanup-tmp` で調査対象とする最小経過分（既定: `30`）

### `wingpv missing [TARGET]`

Explorer などで移動した後は、移動元と移動先をスキャンします。途中で打ち切らずに完了したスキャンで、以後の照合に使うファイル ID を記録します。初回は既存ファイルの ID も取得するため時間がかかることがあります。

- 同じストレージ内で旧パスが消え、ボリュームとファイル ID が一致し、内容を再検証できた一意の移動は、元のファイルの登録 ID を維持してパスを更新します。結果は `reconciled` として表示し、更新件数に含めます。
- 別ストレージへの移動、ID 記録前の移動、ハードリンク、同一内容の複数コピーなどは自動統合しません。新しいファイルのハッシュとサイズが消失行に一致すれば `candidate` として表示します。JSON では `relocations` の `reconciled` で判別できます。

`missing` と `missing --prune -n` は同じストレージ、別ストレージ、バックアップの代表パスを表示します。これは DB の観測記録です。実行時に実ファイルの存在や内容を再確認することはありません。

既定の整理対象には、同じ内容・サイズでハッシュ検証の記録がある別の `present` 行が必要です。このホストでのオンライン観測とファイル確認がともに過去 30 日以内のコピーを数えます。媒体 ID を設定したストレージでは、さらに媒体 ID の一致が必要です。未設定なら媒体 ID の照合を省略します。未確認の代表パスには判定理由を表示します（JSON の `unverified_reason`）。未接続、媒体 ID の不一致、古い記録、未確認のコピーしかない場合と、コピーの記録がない場合は分けて集計し、どちらも保護します。`--limit` は整理時には保護行を除いて適用します。`--limit 0` で全件を確認できます。

ディスクから消えた `presence = 'missing'` レコードの確認と、確認済み不要レコードの DB 掃除を行います（ディスク実体には一切触れません）。
- 共通グループ: `[G]` `[M]` `[P]`
- アクションオプション:
  - `-l`, `--list`: `missing` レコード一覧を表示（既定）
  - `--prune` は対象のファイル行だけを DB から削除します。まず `wingpv missing --prune -n` で対象を確認してください。
  - `--prune --include-unverified` は最後のコピーかもしれない記録も対象にします。終了済みを含む隔離履歴、処理中のゴミ箱・未確定ジャーナルが参照する行は常に保護します。
- 固有オプション:
  - `--path <TEXT>`: 相対パスフィルタ（部分一致または `*`/`?` ワイルドカード、先頭 `/` 付きはルート前方一致、ストレージ未指定でも全ストレージ横断で適用可、例: `._*`）
  - `--path-regex <REGEX>`（エイリアス `--path-rx`）: 相対パスの正規表現フィルタ（既定で大文字小文字無視、`--path` とは AND 条件）

### missing の状態で絞り込む

`--status` は一覧・予行・整理で共通です。省略するとすべての状態が対象になります。

| 値 | 対象 |
|---|---|
| `known` | 確認済みの別コピーがある。未確認のコピーもある場合はこちらに分類 |
| `unverified` | 別コピーはあるが、オフラインや未検証などで確認できるものがない |
| `lost` | DB に別コピーの候補がない。実ファイルの喪失が確定したわけではない |
| `eligible` | 指定したオプションで整理できる |
| `protected` | 指定したオプションで保護される |

`wingpv missing --status known,unverified` と `wingpv missing --status known --status unverified` は同じ結果になります。いずれかに一致する行を重複なく集計し、その後に `--limit` を適用します。ストレージやパスの条件も指定すると、その範囲内で絞り込みます。

```powershell
wingpv missing --status lost
wingpv missing --status unverified,lost --limit 0
wingpv missing --status eligible --prune -n
```

状態指定だけでは保護は解除されません。`--prune --include-unverified` を併用すると、`eligible` と `protected` はその指定を反映して判定します。隔離履歴などで保護された行は `known` と `protected` の両方に該当することがあります。

### `wingpv duplicates [TARGET]`
完全同一ハッシュの重複ファイルグループを検出・表示し、必要に応じて管理対象ストレージ上の冗長コピーを安全に隔離ボックスへ移動します（意図的な階層間バックアップ・最後の 1 コピーは絶対保護）。`[TARGET]`（`<storage>:/<path>`）および `--path` での絞り込みに対応。
- 共通グループ: `[G]` `[M]` `[P]`
- アクションオプション:
  - `-l`, `--list`: 重複グループ一覧を表示（既定・読み取り専用）
  - `--quarantine`: 冗長な管理対象重複コピーを隔離ボックスへ安全移動（`-n` でプレビュー、パス絞り込み時は該当コピーのみ対象）
- 固有オプション:
  - `--path <TEXT>`: 相対パスフィルタ（部分一致または `*`/`?` ワイルドカード、先頭 `/` 付きはルート前方一致）
  - `--path-regex <REGEX>`（エイリアス `--path-rx`）: 相対パスの正規表現フィルタ（既定で大文字小文字無視、`--path` とは AND 条件）
  - `--quarantine-dir <DIR>`: `--quarantine` 時の隔離先ディレクトリを明示指定（既定: `tier = "quarantine"` ストレージまたは `.wing-photovault-quarantine/`）
  - `--min-bytes <N>`: 対象とする単一ファイルの最小サイズ（バイト）
  - `--include-backups`: `read_only` / バックアップストレージ内の同一ストレージ重複も含める（保護マーク付き・一覧のみ）
  - `--include-sidecars`: `.xmp` / `.thm` サイドカーも含める（一覧のみ）
- 例:
  ```powershell
  wingpv duplicates hdd_archive_f:/2017/
  wingpv duplicates --path /2024/ --quarantine -n
  ```

---

## 5. C. ストレージ操作・統計（4 コマンド）

### `wingpv scan [TARGET]`
ストレージを非破壊スキャンし、ハッシュ計算・EXIF 抽出・ペアリングを行って DB を更新します。
- 共通グループ: `[G]`
- 固有オプション:
  - `--full`: `size`/`mtime` 一致ファイルも全件再ハッシュ
  - `--export-jsonl`: スキャン結果を JSONL 出力
  - `--cooldown-every <N>` / `--cooldown-secs <N>`: HDD 温度保護のクールダウン設定
  - `--max-files <N>`: 最大処理ファイル数制限
  - `--max-duration <DURATION>`: 時間バジェット上限（例: `30s`, `15m`, `1h30m`）。打ち切り時は `missing` 判定をスキップして安全終了
  - `--ac-power-only`: AC 電源接続時のみ実行（バッテリー駆動・判定不能時は Fail Closed で保留 / `ON_BATTERY`・`POWER_STATE_UNKNOWN`）

### `wingpv verify [TARGET]`
ディスク上の実ファイルからハッシュを再計算し、ビットロット（サイレント破損）や欠損を検証します。
- 共通グループ: `[G]` `[M]` `[P]`
- 固有オプション:
  - `--older-than-days <N>`: 最終検証から指定日数以上経過したファイルのみ検証
  - `--cooldown-every <N>` / `--cooldown-secs <N>`: HDD 温度保護のクールダウン設定
  - `--max-duration <DURATION>`: 時間バジェット上限（例: `30s`, `15m`, `1h30m`）。到達時は `truncated_by_budget=true` で安全終了し、次回実行時に残分から継続
  - `--ac-power-only`: AC 電源接続時のみ実行（バッテリー駆動・判定不能時は Fail Closed で保留 / `ON_BATTERY`・`POWER_STATE_UNKNOWN`）

### `wingpv move [SRC_TARGET] [DST_STORAGE]`
イベント／フォルダ単位で `Hot ↔ Warm ↔ Archive` 間の階層移動（降格・昇格・容量確保カスケード順送り）を行います（Asset ID・評価・タグ・Pin 完全維持、検証コピー完了後にのみ元削除。バックアップからの呼び戻しは非破壊コピーの `wingpv backup --restore` を使用）。
- 共通グループ: `[G]` `[M]` `[D]`
- 固有オプション:
  - `-l`, `--list`: 移動候補フォルダ一覧を古い順・容量・バックアップ率・Pin 数付きで表示（移動元省略時は `HOT`/`WARM`/`ARCHIVE` 全ティア横断サマリーを表示）
  - `--to <STORAGE|hot|warm|archive>`: 移動先ストレージ ID またはティア名（ティア指定時は優先度・空き容量・`!sealed`・`min_free_gb` を考慮して自動選択）
  - `--demote [1|2]`: 1〜2 段階下のティアへ自動降格（`1`: `hot→warm` / `warm→archive`、`2`: `hot→archive`）
  - `--date <DATE>`: 特定の撮影日で絞り込み（`YYYY`, `YYYY-MM`, `YYYY-MM-DD`）
  - `--older-than-days <N>`: 最終撮影日から指定日数以上古いフォルダのみ対象
  - `--free <SIZE>` / `--free-gb <GB>`: 指定容量（例: `1TB`, `500GB`, `200GiB`）が空くまで古いフォルダを自動選定（移動先省略時は自動カスケード順送り）
  - `--cascade`: 下流ティア（`WARM → ARCHIVE`）を先に押し出してから上流（`HOT → WARM`）を移動する順送り計画・空き容量シミュレーションを実行（`--year` / `--date` / `--since` / `--until` / `--older-than-days` およびパス指定は上流移動元の選定に適用され、下流の押し出し・`ARCHIVE` 解放は下流内の最古の適格フォルダから順に選定される）
  - `--evict-backed-archive`: `--cascade` で `ARCHIVE` が満杯の際、バックアップ済みの古い `ARCHIVE` フォルダをローカルから解放することを許可（未バックアップは絶対解放しない・安全ガード解除・ショートなし）
  - `--allow-unbacked` / `--include-pinned` / `--workers <N>`
- 使用例:
  ```powershell
  wingpv move -l --year 2024
  wingpv move --date 2024-11-03 --to archive -n
  wingpv move hot --demote 1 --year 2024 -n
  wingpv move archive --date 2024-11-03 --to hot -n
  wingpv move ssd_hot_i --free 1TB -n
  ```

### `wingpv stats [storage | gear | photos]`
ストレージ別の容量、撮影機材、焦点距離などを集計します。ストレージは ID 順、機材の上位一覧は各30件です。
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

### `wingpv db <subcommand>`

[カタログの保存・復元手順](RECOVERY.md) を参照してください。通常のコマンドは DB を自動作成しません。

| サブコマンド | 共通 | 固有オプション・機能 |
|---|---|---|
| `db init` | `[G]` | 初回に指定したパスに DB を作成。`--write-config` で設定も作成 |
| `db status` | `[G]` | `--no-cache`: スキーマ世代・テーブル件数・ストレージ一覧 |
| `db backup [OUT_DB]` | `[G]` `[M]` | `--keep <N>`, `--mirror`, `--mirror-storage <ID>`: `VACUUM INTO` スナップショット＆別ドメイン自動ミラー |
| `db restore <SNAP_DB>` | `[G]` `[M]` | `--to <DB_PATH>`, `--config-from <TOML>`: 整合性検証付き安全復元 |
| `db normalize-lenses` | `[G]` `[M]` | `[exif.lens_aliases]` を既存 DB へ再適用 |

### `wingpv manifest <subcommand>`

出力先には未使用のファイル名を指定します。収集に失敗した場合は出力を完全な一覧として取り込まないでください。

| サブコマンド | 共通 | 固有オプション・機能 |
|---|---|---|
| `manifest export <STORAGE_ID> [OUT_JSONL]` | `[G]` | 既存 DB から指定ストレージの JSONL マニフェストを書き出す（`OUT_JSONL` 省略時は標準出力。`--storage <ID>` / `-o <FILE>` フラグ形式も互換対応） |
| `manifest emit <SOURCE_DIR>` | `[G]` | SQLite DB を使わずに指定ディレクトリを直接読み取り専用走査し、ハッシュ・EXIF 付きの JSONL マニフェストを生成・出力する（`-o` 省略時は標準出力。固有オプション: `--storage <ID>`, `-o/--output <FILE>`, `--hash <blake3\|sha256>`, `--native-exif`, `--state-cache <FILE>`, `--wait-cache-ack`, `--changed-since <SPEC>`, `--cooldown-every <N>`, `--cooldown-secs <N>`, `--max-files <N>`, `--exclude <PATH>`） |
| `manifest import <IN_JSONL_OR_DASH>` | `[G]` | `--storage <ID>`: JSONL（または `-` 標準入力）を DB へ取り込み（正常行は取り込み、壊れた行／検証不合格行は `stderr` 警告のうえスキップして `rejected > 0` ならサマリー出力後に非 0 終了） |
| `manifest remote-scan <STORAGE_ID>` | `[G]` | `-n` / `--dry-run`, `--max-files <N>`, `--changed-since <SPEC>`, `--cooldown-every <N>`, `--cooldown-secs <N>`: `[[storages]].remote_scan` 設定に基づき、強化 SSH オプション（`BatchMode=yes`, `StrictHostKeyChecking=yes`, `ClearAllForwardings=yes`, `-T`, `-x`, `-a`, `--`）で NAS 上の `wingpv-agent`（または `wingpv manifest emit`）を直接起動し、`stdout` の JSONL を DB へストリーミング取込（`remote_state_cache` 未指定時は `-n` を付与。指定時は `--wait-cache-ack` を付与し、EOF センチネル＋DB 反映成功＋拒否 0 件後に `ACK` を返した場合のみ送信側キャッシュを確定。`stderr` の構造化 `JobEvent` 進捗を `jobs.db` へ反映。`storage_id` 不一致・壊れた行は拒否し `scan_runs` / `jobs.db` ともに `failed`。一時停止は `ResumePolicy::Manual` のため再開時は再実行。終了コード `255` かつ 0 件時は `Blocked(SSH_CONNECTION_FAILED)`）。 |

#### `[[storages]].remote_scan` 設定例（NAS ローカルスキャン SSH キック）
```toml
[[storages]]
id = "nas_saturn"
root = "//saturn/Photos"
media = "nas"
tier = "backup"
access_mode = "read_only"
backup_mode = "external"

[storages.remote_scan]
ssh_host = "saturn.local"
ssh_port = 22
ssh_user = "wingscan"
identity_file = "C:/Users/user/.ssh/id_ed25519"
known_hosts_file = "C:/Users/user/.ssh/known_hosts"
binary_kind = "wingpv_agent" # wingpv_agent（既定）| wingpv
remote_bin = "/opt/wing/bin/wingpv-agent"
remote_root = "/volume1/Photos"
remote_state_cache = "/var/cache/wing/saturn.tsv"
changed_since = "7d"
native_exif = true
cooldown_every = 200
cooldown_secs = 2
connect_timeout_secs = 15
```

- `wingpv-agent` は `--progress-format jsonl --job-id <ID>` を指定すると、`stdout` を純粋な `ScanManifestRecord` JSONL のまま維持しつつ、`stderr` に構造化 `JobEvent` JSONL（`running` / `progress` / `completed` / `failed`）を出力します。
- SSH 引数はローカルシェルを介さず引数配列で渡し、リモートコマンドの全トークンは POSIX シングルクォートでエスケープします（制御文字・先頭 `-`・相対リモートパス・`..` トラバーサルは設定検証で Fail Closed 拒否）。

### `wingpv benchmark [PATH]`
ハッシュ・EXIF・大規模合成 DB クエリの性能測定を行います。
- 共通グループ: `[G]` `[P]`
- 固有オプション: `--with-exiftool`, `--db-scale <N>`

### `wingpv jobs [subcommand]`
ジョブ台帳（`jobs.db`）の参照・協調制御・中断検出・安全復旧・キュー実行を行います。

| コマンド / オプション | 共通 | 説明 |
|---|---|---|
| `jobs` | `[G]` | 現在のカタログの非終端ジョブを一覧（`--all`: 終端含む、`--all-catalogs`: 全カタログ、`--state <LIST>`: 状態フィルタ、`--limit <N>`） |
| `jobs --detect-interrupted` | `[G]` | OS ロックが解放されたまま残った実行中ジョブを `interrupted` として検出（停止要求 `cancel` / `pause` は保持） |
| `jobs --resume-interrupted` | `[G]` | `-n` / `--dry-run`, `--no-dispatch`: 中断ジョブを Fail Closed で検証し、`op_group_id` 限定でジャーナル整合性確認・復旧の上、Stage 1 許可リスト（`scan` / `verify` / `backup` かつ `resume_policy=auto`）を再キュー投入。`import` / `move` / `manual` / キャンセル・ユーザー一時停止要求 / `journal_history` と `journal_pending` 不整合は `Blocked` 保留 |
| `jobs show <JOB_ID>` | `[G]` | ジョブ詳細と試行履歴を表示 |
| `jobs follow <JOB_ID>` | `[G]` | 完了・終端状態まで進捗を監視 |
| `jobs pause <JOB_ID>` | `[G]` | 安全な処理境界での一時停止を要求 |
| `jobs resume <JOB_ID>` | `[G]` | `paused` / `blocked` ジョブの再検証付き再開（`resumable=true` のみ） |
| `jobs cancel <JOB_ID>` | `[G]` | 安全な処理境界でのキャンセルを要求 |
| `jobs run` | `[G]` | 待機キューを優先度・`io_group` 調停ルールで実行 |
| `jobs purge` | `[G]` | 終端ジョブ履歴の整理（既定: 現在のカタログのみ） |

### `wingpv daemon <subcommand>`
常駐ジョブマネージャーを起動・監視・停止・自動起動設定します（二重起動防止・低負荷待機・ローカル IPC によるスナップショット＋差分購読）。TCP ネットワークリスナーは開かず、現ユーザー限定 ACL（Windows Named Pipe / Unix Domain Socket）で保護します。

| サブコマンド | 共通 | 固有オプション・機能 |
|---|---|---|
| `daemon run` | `[G]` | `--interval-ms <50..5000>`（既定: `250`）, `--idle-interval-ms <100..30000>`（既定: `1500`）, `--idle-exit-secs <N>`（既定: `0` = 常駐継続）, `--resume-interrupted`: 単一インスタンスロック取得後・ディスパッチ開始前に再開可能な中断ジョブを安全に復旧・再キュー投入 |
| `daemon status` | `[G]` | ローカル IPC 経由で稼働状況（PID・アイドル状態・実行中/待機中件数・購読者数等）を表示 |
| `daemon stop` | `[G]` | `--timeout-ms <MS>`（既定: `5000`）: ローカル IPC 経由で安全停止を要求し、ロック解放を待機 |
| `daemon watch` | `[G]` | ローカル IPC でスナップショット＋差分イベント（`snapshot`/`upsert`/`remove`/`shutdown`）を購読表示 |
| `daemon autostart status` | `[G]` | `--entry-id <ID>`: 現在の設定に対する OS ログオン時自動起動の登録状態を確認（設定消失・破損時は `--entry-id` 指定で確認可。Windows: `HKCU\...\Run`、macOS: `~/Library/LaunchAgents`、Linux/FreeBSD: `~/.config/autostart`） |
| `daemon autostart install` | `[G]` | `-n` / `--dry-run`, `--no-resume-interrupted`: 管理者権限なしで現ユーザー向けのログオン時自動起動を登録（既定で `daemon run --resume-interrupted`） |
| `daemon autostart uninstall` | `[G]` | `-n` / `--dry-run`, `--entry-id <ID>`: 現在の設定向けのログオン時自動起動登録を削除（設定消失・破損時も `--entry-id` 指定で削除可） |

### 定期実行（`wingpv schedule` / `[schedule]` 設定）
`wing-photovault.toml` の `[schedule]` / `[[schedule.tasks]]` で定義した `scan` / `verify` / `backup` を `jobs.db`（v2 `schedule_runs`）で管理し、多重起動防止・スリープ/オフライン復帰時の未実行分 1 回集約・連続失敗上限（`max_consecutive_failures`）による自動停止を行います。`wingpv daemon run` 稼働中は自動評価され、単独でも `wingpv schedule tick` で評価できます。

| コマンド | 区分 | 説明 |
|---|---|---|
| `schedule status` | `[G]` | 設定済みの定期タスク・前回ジョブ実状態・精算後結果・連続失敗回数・`time_due` / `eligible` / `planned_outcome`・次回予定を表示（読み取り専用、`jobs.db` 未作成でも可） |
| `schedule tick` | `[G]` | `-n` / `--dry-run`, `--no-dispatch`: 期限到来の定期タスクを評価し、各タスク最大 1 件をキュー投入（`-n` は `jobs.db` 非作成・非変更。`catalog_id` 取得失敗時は投入せず `last_triggered_at` を維持） |
| `schedule reset <TASK_ID>` | `[G]` | 連続失敗上限で停止した定期タスクの失敗カウンタを `0` にリセット |

```toml
[schedule]
enabled = true

[[schedule.tasks]]
id = "daily-verify"
op = "verify"                # scan | verify | backup
every = "1d"                 # s, m, h, d（最大 365d）
target = "hdd_archive"       # 任意（scan はストレージ ID のみ、verify/backup は storage:prefix も可）
# to = "nas_backup"          # op = "backup" 時は必須（書き込み可能な非 sealed Managed Backup）
max_duration = "30m"         # scan / verify のみ
ac_power_only = true         # AC 電源接続時のみ実行（Fail Closed）
max_consecutive_failures = 3 # 連続 failed 停止上限（既定 3）
```

### バックグラウンド実行（`-b` / `--background`, `-f` / `--foreground`）
既定は全コマンドフォアグラウンド実行です。以下のグローバルフラグおよび設定でジョブキュー経由のバックグラウンド実行に切り替えられます。

| オプション / 設定 | 説明 |
|---|---|
| `-b`, `--background` | 対象ワーカーコマンド（`scan` / `verify` / `backup` / `move` / `import`）を `jobs.db` に登録してバックグラウンド実行します。稼働中の `wingpv daemon` があればローカル IPC（`Wake`）で即時起動を通知し、不在時はデタッチされた単独ワーカー（`wingpv --job-id <id>`）を起動します。非 TTY や `--format json\|jsonl` でも有効で、登録結果 JSON（`job_id`, `op_type`, `state`, `priority`, `dispatch_mode`, `worker_argv`, `card_removal_warning`）を返します |
| `-f`, `--foreground` | `[jobs].default_background = true` 設定時でもフォアグラウンド実行を強制します（`-b` とは併用不可） |
| `[jobs].default_background = true` | 対話 TTY かつ `--format text` の対象コマンドのみ既定でバックグラウンド実行します。非 TTY・`--format json\|jsonl`・`--dry-run`・`--export-jsonl`・`--job-id`・対象外コマンドは常にフォアグラウンドのままです |

制約（Fail Closed）:
- `-b` と `-n` / `--dry-run`、`-b` と `--export-jsonl`、`-b` と `--job-id` の併用は拒否します。
- `backup --restore`、`move --list` / `--cascade` / `--demote` / `--evict-backed-archive`、明示的な単一 `(src, dst)` を持たない `move`、および対象外コマンド（`find` / `stats` 等）は `-b` で拒否します。
- `[jobs].max_queued_jobs` 上限超過時は新規投入を拒否します。
- バックグラウンド実行を理由に暗黙的な `--yes` は付与しません。
- `import -b`（SD / CFexpress 取り込み）では、完了確認コマンド（`wingpv jobs follow <job_id>`）とあわせてカード抜去注意メッセージ（`text` 出力および JSON の `card_removal_warning`）を表示します。

### 優先度・協調的割り込み（プリエンプション）と並行実行
`wingpv daemon run` / `wingpv jobs run` は、ジョブの優先度と対象ストレージ・`[[storages]].io_group` の競合状態に応じて並行実行および協調的割り込みを調停します。

- **優先度**: `import`（`high`） > `backup` / `move`（`normal`） > `scan` / `verify`（`low`）。
- **競合しないデバイスの並行実行**: 対象ストレージおよび `io_group` が競合せず `[jobs].max_concurrent_jobs` の上限内であれば、低優先度ジョブを止めずに並行実行します。
- **競合時の協調的割り込み**: 同一ストレージまたは同一 `io_group` で高優先度ジョブが待機すると、実行中の低優先度ジョブ（`scan` / `verify` / `backup`、かつ再ディスパッチ可能なバックグラウンド/キュージョブ）へ `Pause(preempted)` を要求し、安全境界で一時停止させます。高優先度ジョブの完了後、`Paused(preempted)` ジョブは自動的に再キュー投入・再開されます（ユーザー操作による `Paused(user)` は自動再開しません）。
- **クールダウン待機中の即時応答**: `scan` / `verify` / `backup` は `--cooldown-secs` による HDD 温度保護待機中でも、制御要求および `--max-duration` 期限は約 200ms 間隔で確認し、割り込み時に数十秒待たずに安全に停止します。`--ac-power-only` の AC 電源状態は 10 秒間隔およびクールダウン終了（再開直前）時に再確認します。また `verify` はファイル数単位のチャンク境界（DB 更新は `db_batch_size` 単位にまとめて確定）で、`scan` はパイプライン待機中（`recv_timeout`）にも制御要求を確認します。
- **割り込み時の安全保証**: `scan` が一時停止（`paused` / `paused_power`）またはキャンセルされた場合、`reconcile_scan`（未走査ファイルの `missing` 判定）は実行せず、既処理バッチのみをコミットして終了します。
