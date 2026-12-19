# WING PhotoVault プロジェクト仕様書

> **v11 の標準開始経路**　旧版の実行ファイル・設定・DB を保全し、独立した設定と空の DB に実ファイルを全件登録する。旧 DB の変換は任意。再走査で失われる選別情報は DB バックアップから復元する。旧退避先は通常登録から外し、残存場所を確認する。[運用手順と検証範囲](e7-readiness.md) を参照。

> 開発版の独立ツール wingpv-migrate と wingpv-cutover の操作、照合範囲、書込再開条件は [D11b の切替・復帰手順](d11b-cutover.md) を参照。

> Phase 5 D工程の製品方針は [ADR 0012](adr/0012-v11-cutover.md) と [Schema v11設計契約](schema-v11.md) に従う。本体はv11専用、v10の読み取りと別ファイルへの変換は独立ツールが担当する。現行運用版はv10。[D12 の製品入口と検証手順](d12-product.md) に従い、読取確認中は更新を拒否する。未完了操作は実体を照合し、所有不明な一時ファイルは保全する。

- Version: 0.2.0-draft
- Date: 2026-11-25
- Status: 基本構想・要求仕様（設計提案を含む）

## 1. 目的・開発思想
大量の写真・動画の取り込み、選別、保存、重複排除、階層管理、バックアップ、検索、閲覧までのライフサイクルを効率化する。航空機・野鳥撮影など、1回に数千〜数万枚を撮影する用途を想定する。RAW現像・画像編集は Photoshop や Lightroom Classic 等に委ね、WING PhotoVault は写真資産の管理・検索・選別・保護に集中する。

- 個人開発の無料 OSS として開発・公開する（企業向け品質保証やサポートを期待させる表現は用いない）。
- 内部は堅牢かつ高速に保ちつつ、GUI は写真を主役とした軽快な操作感を目指し、利用者に内部の複雑さを意識させない。
- 「将来の拡張を妨げない設計」と「将来機能の先行実装」を明確に区別する。

### 命名コンセプト・構成名称
WINGは略語ではなく、写真資産を自由に探索するための翼という概念。PhotoVaultは写真資産を守る保管庫。既存の「PhotoVault」名称ソフトウェアとの衝突を避けるため、全体を **WING PhotoVault** と称する。

> WING is not an acronym. It is a concept.
>
> PhotoVault keeps your memories safe. WING gives them wings.

| 対象 | 正式名称 | 略称 / 識別名 |
|---|---|---|
| ソフトウェア全体 | WING PhotoVault | — |
| GUIフロントエンド | WING PhotoVault UI | WING-UI |
| CLI | WING PhotoVault CLI | WING-CLI（コマンド名: `wingpv`） |
| コア / バックエンド | WING PhotoVault Core | WING-Core |

## 2. アーキテクチャ

```mermaid
flowchart TD
 W[WING-UI：検索・閲覧・選別・統計] <-->|CLI / JSON / JSONL| P[WING-CLI / WING-Core：Rust]
 P --> DB[(SQLite / Operation Journal)]
 P --> I[Inbox / メモリーカード]
 P --> S[SSD Hot]
 P --> H[HDD Archive]
 P --> N[NAS Backup]
 P --> Q[Quarantine]
 P -.-> G[Google Photos：縮小JPEG]
```

WING-UIはGUIフロントエンド、WING-CLI / WING-Coreは独立して動作可能なバックエンド兼CLIとする。Windowsタスクスケジューラ等による定期実行に対応する。管理上の変更は原則WING-CLI / WING-Coreを経由する。

| 機能 | WING-UI | WING-CLI / WING-Core |
|---|---|---|
| スキャン・取り込み | 操作・進捗表示 | 実処理 |
| EXIF | 表示 | 抽出・DB管理 |
| 検索・統計 | 条件入力・可視化 | 検索・集計 |
| 閲覧 | プレビュー | ファイル情報提供 |
| 連写・評価 | 閲覧・選別 | グループ・評価管理 |
| 重複排除 | 確認・操作 | 判定・隔離 |
| 階層管理・NAS | 状態表示・操作 | 実処理 |
| Googleフォト | 対象選択 | 変換・送信 |
| 障害復旧 | 状態表示・操作 | リカバリー |

## 3. 設計原則
- Safety: オリジナルを失わないことを最優先とする。
- Performance: CPU、ストレージ、ネットワークの性能を活用する。
- Recoverability: 電源断、異常終了、通信切断から安全に復旧する。
- Transparency: 対象、予定、進捗、結果、エラーを可視化する。
- Portability: Windows優先、OS依存部分を分離しLinux/FreeBSD対応を妨げない。
- Maintainability: 過度な抽象化を避け、性能上の複雑化は測定に基づく。

### 3.1 相対パス名前空間の原則（Canonical Relative Path Principle）
WING PhotoVault は、すべての管理ストレージ（`hot` / `warm` / `archive`）およびバックアップストレージ（`backup`）にわたって **共通の相対パス名前空間（`rel_path`）** を前提とする（詳細は [ADR-0010](adr/0010-canonical-relative-path-namespace.md)）。

- **同一相対パス = 同一ファイルの論理スロット**: `storage1:/a/b/c.jpg` と `backup1:/a/b/c.jpg` のように、ストレージが異なっていても同じ `rel_path` にあるファイルは本来同じ内容（同じ `content_id`）であるべきものとして扱う。
- **パス維持**: `backup`・`backup --restore`・`move` はいずれも `rel_path` をそのまま維持してコピー／移動する。

| 相対パス（`rel_path`） | 内容（`content_id`） | WING PhotoVault での扱い | 主なコマンド |
|---|---|---|---|
| **同じ** | **同じ** | 正常な複製（冗長コピー / バックアップ済み） | `stats`, `backup`（自動スキップ） |
| **同じ** | **異なる** | **衝突（`conflict`）**。ビット腐敗・縮小上書き・同名別ファイル衝突として扱い、**`derivative` にはならない** | `conflict --diagnose`, `conflict --resolve` |
| **異なる** | **同じ** | **重複（`duplicates`）**。バックアップ同期では同一 `backup_domain` 内の別パスに既存なら二重コピーしない | `duplicates`, `duplicates --quarantine` |
| **異なる**（別拡張子・別名・`Export/` 等） | **異なる**（同一撮影由来） | **派生（`derivatives` / `role=exported`）**。原本 Asset へ紐付け可能 | `derivatives --candidates`, `derivatives --link` |

### 3.2 外部ツールによるファイル操作の許容（Filesystem-first 原則）
WING PhotoVault は写真ファイルを専用 DB や仮想 FS に閉じ込めず、**ファイルシステム上の実体を正（Source of Truth）** として扱う（詳細は [ADR-0011](adr/0011-filesystem-first-external-operations.md)）。

- **外での通常操作は自由**: ローカル管理ストレージ（`hot` / `warm` / `archive`）に対して、エクスプローラー・Finder・Lightroom・Photoshop 等から通常の **追加・リネーム・フォルダ移動・削除** を行ってよい。次回の `wingpv scan`（将来は定期・バックグラウンド自動巡回）が差分を検知してカタログを追従させる。
  - **追加**: 次回 `scan` で自動登録（既存と同一ハッシュなら同一 `content_id` / `asset_id` に合流）。
  - **リネーム・移動**: 新パスが `present`・旧パスが一時 `missing` となるが、ハッシュ（`content_id`）一致により `asset_id`・評価・タグ・バックアップ済み判定は失われない（旧 `missing` は `missing --prune` で掃除可能）。
  - **削除**: 次回 `scan` で即座に DB 消去せず `missing` にマークし、誤削除時に `backup --restore` で復元できる猶予を残す。
- **`wingpv` コマンド経由を強く推奨する操作**:
  - **初回取り込み（`wingpv import`）**: コピーと同時にストリーミング BLAKE3 ハッシュ検証・EXIF 抽出・DB 登録を 1 パスで完了するため、手動コピー＋後から `scan` より高速かつ安全。
  - **ドライブ間の階層移動（`wingpv move`）**: 未バックアップ保護・Pin 保護・検証コピー完了後の削除・即時 DB 更新が効く。
- **例外（原則直接触らない領域）**: `tier = "backup"` のバックアップ先ストレージは、冗長性・`conflict` 判定を保つため直接手動編集せず、`wingpv backup`（または External Backup の専用同期ツール）に委ねる。

## 4. 技術要件

### 4.1 一般的な技術要件・想定動作環境
- **WING-CLI / WING-Core**: Rust Stable、Cargo、ネイティブ CLI（`wingpv`）、SQLite WAL、TOML、JSON/JSONL、構造化ログ。同期 I/O とワーカースレッドを基本とし、`unsafe` は原則使用しない（`#![forbid(unsafe_code)]`）。
- **主対象・クロスプラットフォーム対応**:
  - **デスクトップ／ワークステーション**: Windows 11 x64 を主対象とし、macOS / Linux / FreeBSD でも動作する可搬設計（OS 依存処理は `platform` モジュールへ分離）。
  - **NAS ローカルスキャン／軽量エージェント（`wingpv-agent`）**: FreeBSD・Linux（x86_64 / aarch64 / 32bit ARM `armv7l` を含む旧カーネル・省メモリ環境）を想定。32bit 環境を意識しファイルサイズ・オフセットはすべて `u64` で扱い、C 依存ゼロの `musl` 静的バイナリでのローカルスキャン、またはデスクトップ側からの SMB/NFS 経由スキャンに対応する。
- **WING-UI**: Windows 11 x64 を先行対象とし、macOS 対応を視野に入れる。UI は SQLite を直接更新せず、すべて `WING-Core` / `WING-CLI` 経由で操作する（現行プロトタイプは Rust `egui`/`eframe` の単体実行バイナリ `wingpv-mini-ui`；本格ブラウザー UI のフレームワーク選定は Phase 7 で評価）。
- **マルチホスト・カタログ共有方針**:
  - 検索用 SQLite WAL DB とサムネイルは各ホストのローカル SSD 上に配置し、**SQLite DB を NAS 上に置いて複数ホストから直接開く方式は採用しない**。
  - 複数ホスト間での所在把握を見据え、Host ID / Storage ID / 外部交換用の永続 ID と、ホストごとのマウントパスを分離して設計する。ホスト間・NAS 間のメタデータ交換には JSONL マニフェスト（`manifest export` / `emit` / `import`）を用いる。
- **想定規模**: 数 TB〜数十 TB、数十万〜数百万ファイル、1 回の取り込み 1 万枚以上、複数 NVMe SSD / SATA SSD / HDD / NAS、1GbE〜10GbE、JPEG / RAW / DNG / 動画混在。

### 4.2 リファレンス検証環境（開発者環境例）
上記の一般要件を満たすための実データ検証・ベンチマーク基準として、開発者は以下の実機構成をリファレンス環境として使用している（これらの構成やホスト名にハードコード依存してはならない）：
- **メイン PC（`Ikaros`）**: Windows 11 x64、複数 NVMe SSD（`hot`）・SATA SSD（`warm`）・大容量 HDD（`archive`）、10GbE 接続
- **メインバックアップ NAS（`eagle`）**: FreeBSD 15.x、ZFS ストレージ（Rust ネイティブビルドの `wingpv` によるローカルスキャンおよび Managed Backup 対象）
- **外部・省リソース NAS（`Saturn`）**: ASUSTOR NAS（Linux 3.10 / `armv7l` 32bit ARM / 512 MB RAM / ExifTool なし、`musl` 静的ビルド `wingpv-agent` によるローカルスキャンおよび External Read-Only Backup 対象）
- **検証データ規模**: 24 年分・約 9 TB・40 万ファイル超（Canon EOS 系 CR3 / CR2 / CRW / JPEG / Lightroom Enhanced DNG / 動画）

## 5. WING-Core / WING-CLI 機能仕様
### 5.1 スキャン
複数のストレージ（複数NVMe SSD、HDD、NAS等）を横断し、パス、名前、サイズ、作成・更新日時、形式、ハッシュ、EXIF、階層、存在状態を登録する。既存のフォルダ構造（`YYYY/YYYY_MM_DD/`、`100EOSR5` 等のカメラサブフォルダ、NAS上の旧形式 `YYYY/MM_DD/` や `JPEG/`・`RAW/` 分割など）は原則そのまま維持し、まずはどのストレージにどのファイルがあるかを非破壊でマッピングする。レタッチ済み観賞用ワークフォルダ等は初期は除外設定で対象外とし、将来的にファイル名やEXIFからオリジナルAssetと関連付け（derivativeマッピング）できる拡張余地を残す。初回・差分・完全検証に対応し、未変更ファイルの再解析を省略する。アクセス不能なストレージを削除済みとみなさない。スキャンは写真ファイルを変更しない。

### 5.2 取り込み
カード、カメラ、任意ディレクトリからSSD Hotへコピーする。標準配置は `YYYY/YYYY_MM_DD/` とし、カメラサブフォルダ（`100EOSR5` 等）によるファイル名衝突回避も考慮する。日付はEXIF、mtime、実行日、明示指定から選択。サイズ・ハッシュ検証後DB登録。元ファイルはデフォルトで保持し、異内容の同名ファイルを上書きしない。

### 5.3 重複検出・隔離
サイズ→必要に応じ部分ハッシュ→全体ハッシュ→必要に応じバイト比較。SHA-256/BLAKE3は実測で選定しアルゴリズム識別子も保存する。検出と隔離を分離し、保持ポリシーまたは明示指定に従う。意図的なNASバックアップは除外。直接削除せず隔離し、元パス、理由、日時、保持ファイルを記録して復元可能にする。

### 5.4 RAW＋JPEG
同一撮影のRAW/JPEGを名前、撮影日時、カメラ情報等で関連付ける。曖昧な場合は自動確定しない。移動、選別、隔離、バックアップで整合性を維持する。RAWとJPEGは重複ではない。

### 5.5 連写
撮影日時、間隔、カメラ、利用可能な連写識別情報からグループ化する。基準は設定可能とし、推定結果を利用者が修正できるようにする。

### 5.6 階層管理
| 階層 | 用途 |
|---|---|
| Inbox | 未整理・未取り込み |
| Hot | NVMe SSD 等の最速作業データ（直近・現像中） |
| Warm | SATA SSD 等の準高速データ（NVMe より 1 段下、HDD より高速） |
| Archive | HDD 上の長期保存 |
| Backup | NAS バックアップ |
| Quarantine | 重複・不要ファイルの隔離 |

撮影日時等と SSD 容量上限を基準に Hot → Warm → Archive へ段階的に移動する。Hot 固定（ファイル・フォルダ単位の Pin）に対応し、Asset ID は維持する。同一階層に複数のストレージ（例: 複数台の NVMe SSD、SATA SSD）を登録可能とする。

ストレージの属性は以下の独立した軸で管理する:
- **役割（tier）**: `inbox` / `hot` / `warm` / `archive` / `backup` / `quarantine`
- **優先度（priority）**: ストレージ間の相対優先度（整数・大きいほど高優先）。省略時は `(tier, media)` から自動算出（例: `Hot+NVMe=100` > `Hot+SSD=85` > `Warm+NVMe=80` > `Warm+SSD=65` > `Archive+HDD=30` > `Backup=10`）。複数 NVMe 間の優劣も明示設定可能で、重複整理の残存コピー（`keep`）選定やバックアップ同期・エクスポートの読み出し元選定に用いる。
- **アクセス権限（access_mode）**: `managed`（WINGが書き込み可） / `read_only`（参照・検証・復元元のみ。Coreで変更操作を拒否し重複削除候補から除外）
- **接続・健全状態（status）**: `online` / `offline` / `failed` / `retired`（ファイルの存在状態 `present` / `missing` / `corrupted` とは別軸で管理し、未接続を消失とみなさない）
- **障害ドメイン（failure_domain）**: 同一物理ディスクや同一NAS筐体上の複数コピーを独立した冗長性とみなさない（RAIDとバックアップも区別する）
- **論理バックアップドメイン（backup_domain）・凍結（sealed）・空き容量下限（min_free_gb）** *(Phase 4.5 続き・実装予定)*:
  - `backup_domain`: 複数 NAS に容量分割して 1 系統のバックアップを構成するための論理ドメイン名（`failure_domain` とは独立。省略時は `failure_domain`、それも未設定なら `id` へフォールバック＝従来互換）。同一 `backup_domain` 内のいずれかにコピーがあれば「そのバックアップ系統にはバックアップ済み」と判定し、過去分の重複コピーを防ぐ。
  - `sealed`: 満杯になった Managed Backup の新規書き込み停止フラグ（`true` で新規投入をスキップし、既存バックアップの参照・復元元・集計対象として維持）。
  - `min_free_gb`: 書き込み前の空き容量下限ガード（GB）。下限を下回る前に安全停止し、同一 `backup_domain` 内に別の空き Managed Backup があれば自動で次ストレージへ切り替える。

オフラインストレージと故障復元:
- オリジナルがオフラインでも、ローカルSSD上のカタログ・EXIF・評価・永続縮小サムネイルから検索・閲覧できるようにする。
- マスターがオフラインでも、オンラインの正常な複製（Content一致）を参照できる。バックアップから編集する場合は作業領域にコピーする。
- 存在確認日時（`last_seen_at`）と内容検証日時（`last_verified_at`）を分離し、未接続コピーの健全性は未確認として扱う。
- 媒体故障時は、影響ファイル、復元可能な複製、接続が必要な媒体、既知の複製なしを一覧化し、Asset ID・評価・タグを維持したまま復元計画を生成できるようにする。

### 5.7 NASバックアップ・外部バックアップ・リモートスキャン
バックアップは **Managed Backup**（WING自身が実行）と **External Backup**（NAS側Pull型や外部ツールが実行）を区別する。
- **External Backup** は存在確認・必要に応じたハッシュ検証・所在管理・復元元としての読み取りのみを許可し、WINGからは一切更新・削除しない。
- **ランサムウェア対策**: アプリ内の Read Only 設定のみに依存せず、NAS側が独立して Pull 型バックアップを実行し、Windows側には SMB 読み取り専用共有を公開する構成（＋ZFSスナップショット等の世代管理）を前提にできる設計とする。
- SMB/UNC（例: `\\eagle\...`）およびマップ済みドライブの両方に対応。ドライブ文字の変更に影響されにくいよう、設定上の固定ストレージIDとホスト別マウントパスで管理する。
- バックアップ済み判定は相対パス一致ではなく Content（ハッシュ）一致を基本とし、過去データのフォルダ構造差（`YYYY/MM_DD` や `JPEG/`・`RAW/` 分割等）があっても二重バックアップを防ぐ。
- 毎回全件ハッシュ検証を行わず、存在確認と整合性検証（`verify`）を別タスクとする。階層移動でNASコピーを不要に再作成せず、デフォルトでは削除を伝播させない。robocopy利用はファイル単位の結果・検証管理が可能なことを条件とする。
- **容量分割（複数 NAS へのスパン）と本復元** *(実装予定)*: 1 台の NAS 容量上限を超えた場合は `backup_domain` による容量分割（満杯 NAS の `sealed = true` 凍結＋新 NAS への切替＋`min_free_gb` 空き容量ガード）で全写真をシームレスにカバーする。管理ストレージ故障時は `backup --restore <BACKUP[:path]> --to <DST>` により、元パス構造・Asset ID を維持したままハッシュ検証コピー復元＆DB 登録を行えるようにする。

NAS上の大量ファイルのスキャン・ハッシュ検証は、SMB越しの全量転送を避けるため NAS ホスト側でのローカル実行を想定する:
- **Step 1（JSONL連携）**: NAS 上で `wingpv` をローカル実行してスキャン結果（パス・サイズ・更新日時・ハッシュ・EXIF）を標準 JSONL 形式で出力し、Windows 側 DB へ取り込む（SSH 経由パイプ取り込みを含む）。
- **Step 2（常駐エージェント）**: 必要に応じて FreeBSD（`rc.d`）/ Linux（`systemd` 等）向けの常駐エージェントデーモン（`wingpv-agent`）を実装し、差分スキャン指示・進捗取得・コピー後ハッシュ検証をリモート実行できるようにする。

### 5.8 EXIF・対応ファイル形式
対応形式の優先度:
- **最優先**: JPEG（`.jpg`, `.jpeg`）、Canon RAW（`.cr3`, `.cr2`）、および `.crw`（優先度低め）
- **可能なら対応**: HEIF（`.heif`, `.heic`, `.hif`）、動画（`.mp4`, `.mov`, `.m4v`, `.avi`）
- **初期対象外（拡張余地を残す）**: Canon 以外のメーカーの RAW（実機検証不可のため初期は対象外とするが、拡張子設定とパーサ抽象化により将来追加可能にする）

撮影日時・サブ秒、カメラメーカー・機種・識別情報、レンズ、焦点距離・35mm換算、F値、シャッター速度、ISO、露出補正、画像サイズ、GPS、形式、動画解像度・fps・時間等を取得。表記ゆらぎを正規化する。速度を最重視しつつ、Rustネイティブ解析（JPEG / CR2 / CR3 の高速パス）と ExifTool 常駐モード（網羅性・フォールバック・比較検証用）を実験・ベンチマークしながら選定・併用する。

### 5.9 検索・統計
撮影期間、機材、焦点距離、F値、シャッター速度、ISO、形式、階層、バックアップ状態、評価、タグ、連写グループで検索する。JSON/CSV出力、指定先へのコピー・移動に対応する。

統計: 年月日別・カメラ別・レンズ別撮影枚数、焦点距離・ISO・シャッター速度分布、容量、重複容量、バックアップ進捗。論理写真単位と物理ファイル単位を選択可能にする。

### 5.10 評価
未選別、採用、不採用、お気に入り、レーティング、タグを管理する。不採用は即削除せず明示操作で隔離する。評価は物理パスに依存しない。

### 5.11 Googleフォト
スマホ検索・閲覧用の選別済み縮小JPEGを送信する。オリジナル保存は目的外。長辺・品質・バッチ上限を設定し、元データを変更しない。送信履歴、重複防止、再試行に対応する。API/OAuth/権限/制限は実装前に確認する。外部連携は独立モジュールとする。

### 5.12 外部アプリケーション連携・サイドカー管理
- 選択した写真を現在の物理パスで外部アプリ（Photoshop / Lightroom Classic 等）へ引き渡す。起動コマンドは設定可能とし、シェル文字列連結を避けて引数配列で起動する。
- Lightroom Classic のカタログ参照切れ対策として、ファイル・フォルダ単位の Pin（自動階層移動対象外）、移動履歴の記録、日付別ディレクトリ構造の維持を行う。Lightroom カタログ DB の直接変更は禁止する（SDK 連携は将来検討）。
- RAW / JPEG に加え、`.xmp` 等のサイドカー（関連）ファイルを管理対象として認識し、階層移動や隔離時に取り残さない。

## 6. WING-UI 機能仕様
- デザイン方針（候補）: ダークグレー基調と控えめな青系アクセント、写真を主役とするプロ向けツール風の UI（具体デザインは未確定）。
- 画面構成案: **Library**（一覧・検索）、**Import**（取り込み）、**Culling**（連写比較・選別・同期ズーム）、**Analytics**（機材・撮影統計）、**Storage**（容量・保護状況・復旧管理）。
- サムネイル・プレビュー: 縮小サムネイル（長辺 320〜512px 暫定）はローカル SSD 上の永続カタログデータとして保持し、オフライン閲覧を可能にする。高解像度プレビュー（1920〜2048px 暫定）は容量制限付きキャッシュとし、JPEG 優先・RAW 埋め込みプレビュー・非同期デコード・仮想スクロール・先読みを活用する。
- 検索: 複合条件、条件保存、結果再利用。
- 連写選別: 代表画像、グループ内一覧、同期ズーム比較、グループ・個別採否、RAW/JPEG 一括操作、キーボード操作、取り消し。将来は類似画像、ピント・ブレ評価。自動評価のみで削除しない。
- 取り込み: 元・先・日付・対象・重複確認、進捗、結果。
- ストレージ: 使用容量、ファイル数、障害ドメイン別の保護状況、移動予定、バックアップ、隔離、エラー、故障時復元計画。
- 統計: 機材利用傾向、焦点距離、撮影条件等のグラフ表示。

## 7. データモデル
物理ファイル、内容、論理資産、ストレージ、ホストを分離する。

```mermaid
flowchart TD
 A[Asset：論理写真・永続ID・評価・タグ] --> C1[Content A：CR3]
 A --> C2[Content B：JPEG]
 C1 --> F1[File 1：SSD Hot]
 C1 --> F2[File 2：NAS Backup]
 C2 --> F3[File 3：SSD Hot]
 C2 --> F4[File 4：NAS Backup]
```

論理写真1枚、コンテンツ2種類、物理ファイル4個。

| エンティティ | 主な項目 |
|---|---|
| Hosts | Host ID、ホスト名、OS |
| Storages | Storage ID、種別、階層、アクセス権限（`managed`/`read_only`）、バックアップ種別、接続状態（`online`/`offline`/`failed`/`retired`）、障害ドメイン |
| StorageMounts | Storage ID × Host ID ごとのルートパス（ドライブ文字や UNC / POSIX パス） |
| Assets | Asset ID（内部主キー）、Public ID（外部交換用永続ID）、撮影日時、メタデータ、評価、Pin |
| Contents | Content ID、ハッシュ方式、ハッシュ、サイズ、形式 |
| Files | File ID、Asset ID、Content ID、Storage ID、相対パス、更新日時、役割、存在状態（`present`/`missing`/`corrupted`）、存在確認日時、内容検証日時 |

その他: メタデータ、サイドカー関連付け、移動履歴、連写、タグ、隔離・送信・スキャン履歴、操作ジャーナル。移動・復元後も Asset ID を維持する。詳細スキーマとインデックスは [db-schema.md](db-schema.md) に定義する。

## 8. CLI 仕様
`wingpv [global-options] <command> [target] [options]`

> 全コマンド・全オプションの詳細リファレンス（共通オプショングループ・ショートオプション・終了コード規約・使用例）は **[docs/CLI-v2-reference.md](CLI-v2-reference.md)** を参照してください。

### 8.1 設計原則
1. **対象の名詞を 1 コマンドに集約**: 既定（または `--list`）は読み取り専用の一覧・確認とし、実行アクションは同じコマンド配下のオプション／サブコマンドで行う。
2. **同じ名前のオプションは全コマンドで必ず同じ意味にする**:
   - `--since <DATE>` / `--until <DATE>` / `--year <YYYY>`: 撮影日時（`captured_at`）の範囲指定（`--from`/`--to` は日付に使わない）。
   - `--from` / `--to`: データの移動・同期の向き（元 → 先）のみ。
   - `--limit <N>`: 表示・処理件数上限（`0` で無制限）。
   - `--dry-run` / `--yes`: 変更前プレビュー / 確認プロンプト省略（全変更系共通）。
3. **`<storage>:/<path>` 記法の共通採用**: 全コマンドの表示を UNIX 風の `hdd_archive:/2017/2017_12_24/IMG_1044.CR2` 形式に統一し、位置引数ターゲットとしてそのままコピペ指定可能とする（入力時は先頭 `/` 省略の `hdd_archive:2017/` や `hdd_archive` 単体も許容。コロン前 1 文字の Windows ドライブレター `F:\...` とは設定ストレージ ID 照合で明確に区別）。また `--path <TEXT>` は先頭 `/` 付きをルート前方一致、先頭 `/` なしを部分一致（`*`/`?` ワイルドカード対応）、`--path-regex`/`--path-rx` は正規表現一致として全コマンド共通で扱う。
4. **サブコマンド前方一致省略＆安全なショートオプション**:
   - `clap` の `infer_subcommands = true` をトップレベルおよびネストサブコマンド（`stats` / `db` / `manifest`）へ適用し、一意に区別できる最短接頭辞での省略入力を許可する（例: `derivatives` → `der`、`conflict` → `co`、`quarantine` → `q`、`stats gear` → `st g`。曖昧な接頭辞は Fail Closed で候補一覧エラー）。
   - 危険性の低い頻出オプションに統一ショートオプションを付与する（全コマンド共通、衝突禁止）：
     - `-v` / `--version`（`--verbose` はロングのみ）
     - `-c` / `--config`、`-q` / `--quiet`
     - `-n` / `--dry-run`（`rsync`/`git` 準拠の安全なプレビュー）
     - `-l` / `--list`（読み取り専用一覧）
     - `--yes` や `--allow-last-copy` / `--allow-larger-src` 等の安全ガード解除系には誤爆防止のためショートオプションを付けない。

グローバルオプション: `-c`/`--config <path>`、`--format <text|json|jsonl>`、`--verbose`、`-q`/`--quiet`、`-h`/`--help`、`--help-expert`、`-v`/`--version`。

### 8.2 コマンド一覧（19 コマンド）

#### 日常の基本操作（5 コマンド）
| コマンド | 機能 |
|---|---|
| `setup` | [基本] 対話式の設定ウィザード（新規作成・コメント保持差分編集） |
| `check` | [基本] 全体の状態・バックアップ達成率・注意項目を 1 画面で確認（読み取り専用） |
| `import` | [基本] カード／フォルダからの安全取り込み（おすすめ既定＋詳細レイアウト等） |
| `backup` | [基本] バックアップ同期（`[storage:/path]` 優先指定、`backup_domain` 分割対応、`--restore` でティア自動選択・日付指定の非破壊コピー復元） |
| `find` | [基本] 検索・詳細・破損診断・作業コピー（`[storage:/path]`、`--path`/`--path-rx`/`--file-id`/`--on`/`--not-on`/`--added-since`/`--updated-since`/`--details`/`--diagnose`/`--full-path`/`--copy-to`） |

#### 状態確認＋整理（名詞ベース・既定＝読み取り専用一覧：7 コマンド）
| コマンド | 確認系（読み取り専用） | 実行系 |
|---|---|---|
| `conflict` | `[--list]`（DB ヒント付き一覧） / `--diagnose`（実ファイル破損診断） | `--resolve use-backup\|rename\|quarantine\|trash`（`--only-corrupt` / `--allow-last-copy`） |
| `derivatives` | `[--list]`（リンク済み一覧） / `--candidates`（確証度・根拠付き候補一覧、JPEG / Lightroom 強化 DNG / 動画対応） | `--link` / `--unlink` |
| `quarantine` | `[--list]`（隔離中一覧） | `--restore <SPEC>`・`--restore-all` / `--trash <SPEC>`・`--trash-all` |
| `trash` | `[--list]`（ゴミ箱一覧・期限切れ通知・`LAST COPY` 表示） | `--put` / `--restore` / `--delete <SPEC>` / `--clean [--expired]` |
| `journal` | `[--list]`（操作履歴・`failed` 原因診断） | `--recover` / `--resolve-failed` / `--ack` / `--ignore` / `--cleanup-tmp` |
| `missing` | `[--list]`（`missing` レコード一覧） | `--prune`（DB から安全削除・孤児掃除） |
| `duplicates` | `[--list]`（完全一致ハッシュ重複の検出、`[storage:/path]`・`--path`/`--path-rx` 絞り込み対応） | `--quarantine`（冗長コピーを安全隔離） |

#### ストレージ操作・統計（4 コマンド）
| コマンド | 機能 | 主な記法 |
|---|---|---|
| `scan` | ストレージ非破壊スキャン・DB 更新 | `wingpv scan [storage]` |
| `verify` | ハッシュ再計算によるビットロット・欠損検証 | `wingpv verify [storage[:path]]` |
| `move` | Hot ↔ Warm ↔ Archive 階層移動（Asset ID 維持・ティア横断 `-l`・`--to hot\|warm\|archive`・`--demote 1\|2`・`--date`/`--since`/`--until`・`--free 1TB --cascade` 自動順送り） | `wingpv move [src\|tier] [--to dst\|tier]` |
| `stats` | 統計・可視化（引数なし＝全体サマリー、`storage` / `gear` / `photos` サブコマンド） | `wingpv stats [storage\|gear\|photos]` |

- `stats storage`: ドメイン別・フォーマット別・網羅マトリクス・`--export-svg <FILE>`
- `stats gear`: カメラ別・レンズ別・`--history`（年表）・`--cost`（1 ショット単価）・`--split-extenders`・`--export-svg <FILE>`
- `stats photos`: `--by-year`（年別推移）・`--focal`（焦点距離分布）・`--35mm`・`--year`/`--camera`/`--lens`

#### 保守・外部連携・検証（3 コマンド）
| コマンド | サブコマンド・機能 |
|---|---|
| `db` | `init` / `status` / `backup` / `restore` / `normalize-lenses` |
| `manifest` | `export` / `emit` / `import`（`-` 標準入力対応） |
| `benchmark` | ハッシュ・EXIF・大規模 DB 性能測定 |

将来拡張予定: `jobs`（Phase 6 バックグラウンド制御）、`groups`（連写）、`rate`（評価）、`upload-gphotos`（Phase 8）。

変更系操作の `--dry-run` は対象、予定、移動先、容量を出力し、写真資産・永続管理状態を変更しない。

## 9. インターフェース
CLIから検索・統計・進捗・結果・エラーを構造化出力し、安定した終了コードを提供する。JSONLによる逐次取得、stdoutとstderrの分離、インターフェースのバージョン管理を行う。WING-UIはSQLiteを直接更新しない。将来はPyO3、ライブラリ直接利用、IPCを検討する。

## 10. 設定例
```toml
[general]
db_path = "./wing-photovault.db"
log_dir = "./logs"
image_exts = [".jpg", ".jpeg", ".cr3", ".cr2", ".crw", ".dng", ".hif", ".heif", ".heic"]
video_exts = [".mp4", ".mov", ".m4v", ".avi"]
[paths]
quarantine_dir = 'G:\PhotoVault\_Quarantine'
gphotos_temp_dir = 'G:\PhotoVault\_GPhotosQueue'

# 複数ストレージ定義（同一階層に複数ドライブ登録可能、UNCパス対応）
[[storages]]
id = "hdd_archive_f"
root = 'F:\Photos'
media = "hdd"
tier = "archive"
exclude_paths = ['F:\Photos\_Showcase']

[[storages]]
id = "ssd_hot_g"
root = 'G:\Photos'
media = "nvme"
tier = "hot"
exclude_paths = ['G:\Photos\_Showcase']

[[storages]]
id = "ssd_hot_i"
root = 'I:\Photos'
media = "nvme"
tier = "hot"

[[storages]]
id = "ssd_hot_j"
root = 'J:\Photos'
media = "nvme"
tier = "hot"

[[storages]]
id = "nas_backup_eagle"
root = '\\eagle\photos'
media = "nas"
tier = "backup"
backup_mode = "managed"
failure_domain = "nas_eagle"
# backup_domain = "nas_primary" # 複数 NAS で容量分割して 1 系統構成する場合に同じ値を指定（省略時は failure_domain）
# sealed = false               # 満杯時に true へ切替（新規書込停止・参照/復元元として維持）
# min_free_gb = 200            # 空き容量下限ガード（GB）
[import]
directory_template = "%Y/%Y_%m_%d"
date_source = "exif"
delete_source = false
verify_after_copy = true
[scan]
incremental = true
follow_symlinks = false
follow_reparse_points = false
[hash]
algorithm = "sha256"
partial_hash_enabled = true
byte_compare_before_quarantine = true
[performance]
auto_tune = true
ssd_io_workers = 4
hdd_io_workers = 1
nas_io_workers = 2
cpu_workers = 0
queue_capacity = 1024
db_batch_size = 1000
[tiering]
archive_after_days = 90
ssd_max_gb = 0
date_source = "exif"
fallback_date_source = "mtime"
[nas_sync]
use_robocopy = true
robocopy_threads = 8
propagate_deletions = false
verify_after_copy = true
[exif]
backend = "auto"
exiftool_path = ""
persistent_exiftool = true
[exif.lens_aliases]
# "Canon RF200-800mm F6.3-9 IS USM" = "RF200-800mm F6.3-9 IS USM"
[burst]
enabled = true
max_interval_ms = 500
[quarantine]
auto_purge = false
[trash]
retention_days = 90   # 保持期限（日）。0 で期限なし
auto_clean = false    # false（既定）: 明示的 --clean のみ削除（list で期限切れ通知） / true: 期限超過分を自動削除可
[gphotos]
client_secret_path = "./client_secret.json"
token_cache_path = "./gphotos_token.json"
max_long_edge_px = 2048
jpeg_quality = 85
max_upload_mb = 70
batch_limit = 500
```

## 11. 性能・スケーラビリティ設計
数十万〜数百万ファイル規模でも普段の操作で規模を意識させないことを目指し、以下の3つの性能軸で設計・評価する:
1. **実性能**: 処理時間・スループット（files/sec、MB/sec）
2. **応答性能**: バックグラウンド処理中でもユーザー操作を阻害しない
3. **体感性能**: 逐次表示・先読み・並列パイプラインにより完了前から利用可能にする

```mermaid
flowchart TD
 S1[SSD 1 Scanner] --> Q[Bounded Queue / Scheduler]
 S2[SSD 2 Scanner] --> Q
 H[HDD / NAS Scanner] --> Q
 Q --> HW[Hash Workers]
 Q --> EW[EXIF Workers]
 HW --> D[DB Writer / Batch]
 EW --> D
 D --> SQL[(SQLite WAL)]
```
物理デバイス単位で並列度を制御し、CPU処理とI/O処理を分離する。同一ディスクの複数パーティションを別デバイスと扱わない。NVMeは積極的に並列化、HDDはシーク抑制、NASは通信性能に応じ調整する。有界キュー、バックプレッシャー、キャンセル、優先度制御（選択中画像 ＞ 画面内サムネイル ＞ 先読み ＞ 背景処理）、ストリーミングハッシュ、SIMD、差分スキャン、段階的重複判定、読み込み共有を採用・検討する。ExifToolは常駐またはバッチ利用。SQLiteはローカルSSD配置・単一書き込み担当・バッチトランザクション・prepared statement・インデックス・逐次取得・キーセットページングを活用し、DB全件ロードや起動時全件検証を行わない。耐障害性を犠牲にする設定は評価なしに採用しない。

ベンチマーク・評価方針:
- 規模: 1万、10万、50万、100万、300万（必要に応じ1000万）ファイル規模で評価。DB/GUIのダミーデータ試験と実ファイルI/O試験を分離する。
- 測定指標: Throughput（files/sec, hash MB/sec, EXIF files/sec, DB records/sec）、総処理時間、Time to First Result、Time to Interactive、P95/P99 latency、Frame Time、背景負荷中の応答、ピークメモリ、I/O量。
- 暫定目標案（実測で確定する目安であり保証値ではない）: 100万ファイル登録時のGUI起動 2秒以内、検索初期応答 100ms以内、一覧初期表示 500ms以内、スクロール 60fps。
- CI では小規模な回帰検査を行い、大規模性能評価は実機で実施する。

### 参考：5TBの理論読み込み時間
| 持続速度 | 時間 |
|---|---|
| HDD 150 MB/s | 9時間16分 |
| SATA SSD 550 MB/s | 2時間32分 |
| NAS 1000 MB/s | 1時間23分 |
| NVMe 3000 MB/s | 28分 |
| NVMe 7000 MB/s | 12分 |

10進単位の理論値。実際はファイルオープン、シーク、ハッシュ、DB等の負荷が加わる。

## 12. 安全性・復旧・Security by Design
### 12.1 安全なファイル移動と復旧
異なるファイルシステム間の移動手順:
1. 操作予定をジャーナルに永続化。
2. コピー先の一時ファイルに書き込み。
3. flush。
4. サイズ・ハッシュ検証。
5. 正式パス確定。
6. 検証済み状態を永続化。
7. 移動元の再確認（変更されていたら削除しない）。
8. 移動元削除。
9. DB更新。
10. 完了記録。

同一ファイルシステム内は安全なrenameを検討する。

```mermaid
flowchart TD
 P[Pending] --> C[Copying] --> D[Copied] --> V[Verified] --> K[DestinationCommitted] --> S[SourceRemoved] --> E[Completed]
 C -.失敗.-> F[Failed / Recovery]
 V -.失敗.-> F
 K -.失敗.-> F
 S -.失敗.-> F
 F --> R[実ファイルとジャーナルを照合]
```
ファイルシステムとDBの完全な原子性は前提としない。復旧時に実状態を照合する。異内容上書き、バックアップ隔離、自動purge、対象外変更を禁止。reparse point、長大パス、大文字小文字、ストレージ取り違え、多重起動、DBバックアップ、認証情報のログ漏洩に対処する。

中断時の一時ファイル掃除（`cleanup` / `recover`、将来実装）:
- `ingest` / `sync-backup` / `quarantine` 等のコピー中に `Ctrl+C` や電源断で残った孤立一時ファイル（`.wingpv-copy-<PID>-<連番>.tmp`）を、書き込み可能な管理対象ストレージ配下から安全に検出・削除する。
- 安全条件: `--dry-run` プレビュー対応、`read_only` / `external` ストレージおよび管理ルート外は対象外、現在実行中プロセスの PID または一定時間未満の新しい `.tmp` は保護する。

不要ファイルの 2 箱分離設計（`quarantine` ＋ `trash`、旧 `delete` は廃止予定）:
- **役割分離（2 箱方針）**:
  - `quarantine`（隔離ボックス）: 重複コピーや衝突時の旧ファイルなどを**気楽に一時退避**するための確認待ち領域。確認後、`--restore` で復元するか、`--trash` / `--trash-all` で不要確定分をまとめてゴミ箱へ送る。
  - `trash`（ゴミ箱）: ユーザーが「本当に不要」と判断したファイルを投入する削除待ち領域。直接物理削除する旧 `delete` を廃止し、可逆なゴミ箱経由へ一本化する。
- **実体の配置場所**:
  - 各管理対象ストレージ直下の隠しフォルダ **`<storage_root>/.wing-photovault-trash/`** へ同一ボリューム内 `rename` で即時移動する（別ストレージへの重いコピーや追加容量消費を発生させない）。スキャナは `.wing-photovault-trash/` を `.wing-photovault-meta/` と同様に自動除外する。
- **投入時の安全ガード（`--put` / `quarantine --trash`）**:
  - `--dry-run`（`-n`）プレビュー対応、`read_only` / `external` / `backup` ストレージは Fail Closed 拒否、`volume_id`・シンボリックリンク検証を行う。
  - ゴミ箱への投入時は確認プロンプトを挟む。他ストレージに健全コピーが存在しない**「最後の 1 コピー」を含む場合は投入時に強い警告と明示ガード（`--allow-last-copy` 等の確認）**を行う。
  - 一度ユーザーが確認してゴミ箱へ入れた後は、不要ファイルがゾンビのように残ったり復活したりしないよう、`--clean` / `--delete` で素直に物理削除できる（プレビュー・一覧には `LAST COPY` 件数・警告を明示する）。
- **保持期限・自動削除・一覧・復元・完全削除**:
  - `[trash].retention_days`（既定 `90` 日、`0` で期限なし）と `[trash].auto_clean`（既定 `false`、on/off 設定可能）を提供する。
  - `auto_clean = false` の場合は自動削除を行わず、`wingpv trash`（`-l/--list`）や `wingpv check` で「保持期限超過のファイルあり（N 件 / XX GB）」を通知し、明示的な `wingpv trash --clean`（全削除）または `--clean --expired`（期限超過分のみ削除）で物理削除する。
  - 個別操作として `wingpv trash --restore <SPEC>` / `--restore-all`（元パス＆元 Asset ID 維持復元）、`wingpv trash --quarantine <SPEC>` / `--quarantine-all`（`quarantine --trash` と対称に隔離ボックスへ戻す操作）、および `wingpv trash --delete <SPEC>`（単一・範囲 `10-20`・カンマ指定で個別完全削除）を提供する。
  - `quarantine --restore` / `trash --restore` の双方で、元パスへの衝突時や比較用取り出しのために `--to <DEST>`（Vault 内 `storage_id:rel_path` 指定なら新パスで `files` 登録＆Asset ID 維持、Vault 外ローカルパス指定なら管理外取り出し）および `--rename-on-conflict`（`_restored` / `_restored_2` … の自動付与で上書き回避）を提供する（`read_only` / `external` / `backup` 配下への復元は Fail Closed で拒否）。
  - DB（`trash_records` テーブル・Migration v9）で元ストレージ・元パス・Asset ID・投入日時・期限・理由・`is_last_copy` を管理し、投入・復元・隔離戻し・完全削除のすべてを `operation_journal` に監査記録する。完全削除時に DB の孤児 `assets` / `contents` 掃除とキャッシュ更新を行う。

### 12.2 Security by Design（信頼境界・入力検証・Core不変条件）
個人用であっても家庭内LAN・外部ファイル・外部カタログを無条件に信頼しない。

- **ホスト間通信（将来実装）**: ネットワーク待受はデフォルト無効。明示的に有効化し、登録済みホストのみ許可する。TLS・ホスト認証（mTLS候補、未決定）・認可・失効・監査を設計し、独自暗号は実装しない。初期のリモート操作は参照系（検索・所在確認・サムネイル取得等）に限定し、更新・移動・削除はデフォルト拒否とする。任意パス指定ではなく Asset / File ID で参照し、管理範囲と認可を検証する。
- **ローカルを含む入力検証**:
  | リスク | 方針 |
  |---|---|
  | SQL Injection | パラメータバインディングのみ。動的識別子は許可リスト |
  | Command Injection | シェルを介さない引数配列起動。`--` 等でオプション注入を防止 |
  | Path Traversal / Symlink / TOCTOU | 管理ルート境界、リンク・reparse point、競合を考慮した安全なファイル操作 |
  | 不正画像・EXIF・XMP | 信頼できない入力として扱い、パーサのサイズ・ループ・リソース制限を設ける |
  | XSS / IPC | Web GUI 採用時のエスケープ、CSP、最小権限 IPC |
  | 不正カタログ | エクスポート/インポート時のスキーマ・件数・サイズ・ID・パス検証 |
  | Replay | 更新 API 導入時に操作 ID・重複実行防止を検討 |
- **Core の不変条件（GUI/CLI/将来API共通）**:
  - 管理範囲外や `read_only` / `external` バックアップのファイルを変更しない。
  - 未認可の操作を拒否し、状態や権限が不明な場合は **Fail Closed** とする。
  - コピー先の永続化・整合性検証が完了するまでコピー元を削除しない。
  - オフラインを消失（`missing`）とみなさない。
  - 管理者 / root 権限を原則不要とする。

## 13. ソース構成案
```text
wing_photovault/
├── Cargo.toml
├── crates/
│   ├── wing-photovault-core/
│   ├── wing-photovault-db/
│   └── wing-photovault-cli/
├── config.example.toml
├── tests/
├── benches/
├── docs/
└── README.md
```
モジュール: scanner, importer, hashing, metadata, duplicate, burst, storage, tiering, backup, quarantine, journal, recovery, search, statistics, integrations, platform。

| 用途 | 候補 |
|---|---|
| CLI | clap |
| 設定・出力 | serde / toml / serde_json |
| 走査 | walkdir / jwalk |
| 並列 | rayon / crossbeam-channel |
| ハッシュ | sha2 / blake3 |
| SQLite | rusqlite |
| EXIF | kamadak-exif / ExifTool |
| 画像 | image / fast_image_resize |
| HTTP | reqwest |
| 進捗 | indicatif |
| ログ | tracing |
| エラー | thiserror / anyhow |

採用前に対応形式、性能、保守状況、ライセンスを確認する。

## 14. テスト・品質保証
ユニット、統合、CLI、DBマイグレーション、ベンチマーク、回帰テスト。実写真資産を破壊的テストには使用せず、必ずダミーデータで同名異内容、異名同内容、RAW/JPEG、権限エラー、容量不足、更新競合、NAS切断、DB失敗、強制終了、再実行、隔離復元を検証する。

品質・セキュリティ検査ツール: Clippy、`cargo audit`、単体/結合テストを初期導入し、`cargo deny`、`cargo fuzz`、`cargo-nextest`、Dependabot、CodeQL 等は必要に応じて検討する。AI レビューはセキュリティ・データ消失・障害復旧・競合・性能・ADR逸脱の観点で活用するが、AIの一致を正しさの保証とはしない。

不変条件:
- コピー先検証前に移動元を削除しない。
- 異内容を無条件に上書きしない。
- 管理範囲外や `read_only` / `external` バックアップを変更・隔離対象にしない（Fail Closed）。
- 物理移動・復元でAsset IDを変えない。
- オフラインをファイル消失とみなさない。
- 意図的なバックアップを通常の重複排除対象にしない。
- 再実行で意図しないデータ消失を発生させない。
- dry-runで永続管理状態や写真資産を変更しない。

プロパティベーステスト、状態遷移モデル、フォールトインジェクションを検討する。

## 15. 開発ロードマップ（2026-12 再定義版）
実装の進捗と実運用（22 万アセット / 9.3 TB）のフィードバックに合わせ、フェーズ構成を Phase 1〜8 に再整理した。

```mermaid
flowchart TD
 P1["Phase 1: 読み取り専用カタログ基盤 (完了)"] --> P2["Phase 2: 安全操作・取り込み・3-2-1 バックアップ (完了)"]
 P2 --> P3["Phase 3: 日常 UX・egui 管理 UI・AI 運用 (完了/β稼働)"]
 P3 --> P4["Phase 4〜4.5: 本番運用基盤・応答性・階層移動 (完了)"]
 P4 --> P5["Phase 5: 大規模性能改善・リファクタリング (進行中)"]
 P5 --> P6["Phase 6: 常駐バックグラウンド運用・自動化"]
 P6 --> P7["Phase 7: 写真ブラウザー・選別・ビジュアル管理 UI"]
 P7 --> P8["Phase 8: 外部サービス連携・AI 発展機能"]
```

| Phase | 名称 | 状態 | 内容 |
|---|---|---|---|
| **1** | 読み取り専用カタログ基盤 | 完了 | 設定（TOML / Fail Closed）、SQLite WAL（Schema v1〜v3）、走査、BLAKE3/SHA-256、ハイブリッド EXIF（Rust ネイティブ CR3/CR2/JPEG + 常駐 ExifTool）、差分スキャン、RAW+JPEG・サイドカー統合、検索（`find`）・統計（`stats`・機材年表・焦点距離・SVG）・ベンチマーク、FreeBSD / 32bit ARM Linux マニフェスト連携（`wingpv-agent`） |
| **2** | 安全操作・取り込み・3-2-1 バックアップ | 完了 | 操作ジャーナル（Schema v4）、整合性検証・復旧（`verify`/`journal`/`recover`）、カード取り込み（`ingest`/`import`、`--preserve-camera-dir`、並列 1 パス検証コピー、`.wing-volume-id` ガード）、重複検出・安全隔離／復元（`duplicates`/`quarantine`/`restore`、Schema v5）、Managed/External 3-2-1 バックアップ同期（`sync-backup`/`backup`、`--coverage`/`--export-coverage-svg`）、`warm`/`priority`（Schema v6）、`link-derivatives`、`prune-missing` |
| **3** | 日常 UX・egui 管理 UI・AI 運用 | 完了（β 稼働中） | タスク型 CLI（`setup`/`check`/`import`/`backup`）・日英ヘルプ統一（`--help-expert`）、egui デスクトップ管理 UI（ホームダッシュボード・初回ウィザード・2 段階安全ガード付きタスク画面）、段階的導入ガイド＆日英 AI オペレータ規約（`AGENTS.md`/`AI_OPERATOR_GUIDE.md`） |
| **4〜4.5** | 本番運用基盤・応答性・階層移動 | 完了 | 本番／開発分離＆アップデートインストーラ（`%LOCALAPPDATA%` 標準配置・`db-backup`/`db-restore`・別障害ドメインへの DB+設定自動ミラー）、応答性改善（書き込み時事前集計スナップショット＋`catalog_generation` キャッシュ＋`stderr` スピナー）、運用ユーティリティ（`delete`・`sync-backup --skip-exported`・`WPV_<ASSETID>` 作業コピー命名）、イベント／フォルダ単位の `Hot ↔ Warm ↔ Archive` 階層移動（空き容量シミュレーション・Pin 固定）、`wingpv-agent` 増分スキャン（`--state-cache` / `ctime` 基準 `--changed-since`） |
| **5** | 大規模性能改善・リファクタリング | 進行中 | 集計キャッシュと日時順検索の改善、SQLite統計・索引の比較、DB再設計の採否検討（[ロードマップ](ROADMAP.md)） |
| **6** | 常駐バックグラウンド運用・自動化 | 計画中 | 非同期バックグラウンドジョブ実行＆制御（`status`/`pause`/`resume`/`stop`・割り込み `import`/`backup` 後の自動再開）、PC スリープ復帰自動再開・時間バジェット実行（`--max-duration` で日次 `verify` 消化）・ノート PC AC 電源連動（`--ac-power-only`）、タスクトレイ常駐監視コンソール UI、Windows 側からの NAS ローカルスキャン SSH キック＆進捗モニター |
| **7** | 写真ブラウザー・選別・ビジュアル管理 UI | 計画中 | サムネイル生成＆高速ブラウザー、`derivatives` ビジュアル比較プレビュー・確信度フィルタ・別物マーク＆`derivatives --unlink` UI 連携、連写グルーピング・評価（レーティング）・タグ・重複ビジュアル比較、マルチターゲット配布パッケージ |
| **8** | 外部サービス連携・AI 発展機能 | 将来検討 | Google フォト縮小 JPEG 連携、外部現像／AI ツール連携（Photoshop ACR / Canon NNIP 等）、類似画像・ピント・ブレ判定、API・バインディング、iOS PhotoKit コンパニオン連携 |

インターフェース確定後は WING-UI の並行開発も可能。

## 16. 初期対象外
RAW現像、レタッチ、動画編集、AI完全自動削除、クラウド上のオリジナル管理、複数ユーザー同時編集、Web化、スマホ専用アプリ（将来検討事項は第17節参照）、仮想ファイルシステム（WinFsp / Dokan 等）、分散DB、NAS上SQLite DBの複数ホスト直接共有。

## 17. 未決定事項・将来検討項目
- **設計未確定事項**: WING-UI 言語・フレームワーク（Qt/QML, PySide6, Tauri, egui, Slint 等）・具体デザイン、SHA-256/BLAKE3 最終選定、CR3/MakerNote 解析方式、RAW/JPEG・サイドカー判定詳細、連写判定、保持優先順位、NASディレクトリ・検証方式、robocopyと独自コピーの使い分け、マルチホスト同期方式・認証方式（mTLS等）、Lightroom SDK 適合性、Google Photos API 適合性、実測に基づく最終性能目標。
- **iOS 版コンパニオンアプリ / PhotoKit 連携（Proposed / Phase 8 以降の将来検討）**:
  - Apple 公式 `PhotoKit`（`PHPhotoLibrary` / `PHAsset` / `PHAssetResourceManager`）を用い、ユーザーの明示的なフルアクセス許可のもとで iPhone「写真」アプリ内の写真・動画を非破壊リストアップ・原本ハッシュ化し、`ScanManifestRecord`（JSONL マニフェスト）または `wing-photovault-core` FFI 経由で自宅 PC/NAS カタログと突合（未バックアップ検出・モバイル検索）する構想。
  - 検討すべき制約: iCloud 写真「ストレージを最適化」時の不要なダウンロード抑止（`isNetworkAccessAllowed = false` 等の制御）、iOS バックグラウンド実行時間制限（フォアグラウンド差分スキャン / `BGProcessingTask`）、macOS + Xcode ビルドおよび署名運用要件。当面は iPhone から NAS/PC へ転送済みファイルを通常の `wingpv scan` で管理する運用を優先する。
- **姉妹ツール構想: WING MusicVault（Proposed / 別プロジェクトでの将来検討）**:
  - 本プロジェクトのコア基盤（論理 Asset・ハッシュ・複数ストレージ・オフライン耐性・NAS マニフェスト連携・ジャーナル付き安全コピー＆検証）を横展開し、`FLAC` / `WAV` / `M4A (ALAC, AAC)` 等の音楽ライブラリ管理と **DAP（microSD 等）への差分転送・検証管理** を行う姉妹ツール構想。
  - 写真管理のスコープ肥大化を防ぐため本リポジトリ（WING PhotoVault）には音楽専用機能を混在させず、PhotoVault のコア確立後に共通基盤の切り出しまたは別リポジトリとして検討する。
- **外部現像・AI処理ツール連携: Photoshop (ACR) / Canon NNIP・Upscaling Tool（Proposed / Phase 8 以降の将来検討・要実機確認）**:
  - WING-UI で検索・選別した対象カットのみを Hot SSD 作業フォルダへ展開（原本・`read_only` NAS には非破壊）し、Photoshop（Adobe Camera Raw）や Canon Digital Photo Professional（DPP）／Neural network Image Processing Tool（NNIP）／Neural network Upscaling Tool へ安全に渡す連携構想（引数配列渡し、直接 CLI 起動可否は実機確認が必要）。
  - NNIP 処理済み RAW/DNG や現像・アップスケーリング出力を元の撮影 `Asset ID` に派生物（`role = 'exported'`、将来的に派生元参照）として紐付け、原本と多段階生成物の対応関係を維持する。
- **長時間ジョブの既定バックグラウンド実行・キュー制御・再起動自動再開・完了通知（Proposed / Phase 6）**:
  - **既定バックグラウンド＆`--foreground`（`-f`）**: 長時間コマンド（`scan` / `verify` / `move` / `backup` / `import`）は既定でバックグラウンド実行とし、対話確認があるコマンドはプレビュー＆`y/N` 承認までを端末上で行い、承認直後に子プロセスをデタッチ起動して即プロンプトへ返却する（`--dry-run` は常にフォアグラウンドで即時返却）。バッチ連携（`&&` 等）向けに `--foreground`（`-f`）を提供し、`--quiet` で端末出力を抑えても DB の `background_jobs` テーブルへ進捗・速度・ETA を記録することで、別ターミナルの `wingpv jobs` からリアルタイム監視可能にする。
  - **ストレージ単位キューイング＆キュー上限（バックプレッシャー）**: 同一ストレージを扱うジョブは自動で `queued` にして直列実行し（別ストレージ同士は並列許可）、`[performance].max_queued_jobs`（既定 10 件）に達している場合は新規投入を Fail Closed で拒否し、完了を待ってから再実行するよう案内する。
  - **ジョブ制御（`wingpv jobs`）**: 一覧・進捗・速度・ETA 表示、`--follow <ID>` によるログ追従、およびファイル単位・チャンク境界での安全な `pause` / `resume` / `cancel` 制御を提供する。
  - **OS 再起動時の中断ジョブ自動再開**: `background_jobs` テーブルに元のコマンド引数（`args_json`）と `resume_policy`（`auto` / `manual`）を保持し、OS ログオン時スタートアップ（Windows タスクスケジューラ / Unix `@reboot`）から `wingpv jobs --resume-interrupted` を実行する。PID 不在の実行中ジョブを `interrupted` と判定して `operation_journal` を安全解消したのち、`auto` 対象（`move` / `backup` / `verify` / `scan`）で対象ストレージがオンラインのもののみ冪等に再開する（`import` 等リムーバブルカード系は `manual`、オフラインストレージは保留の Fail Closed）。
  - **完了／失敗時の OS 標準通知**: Phase 6-1 では常駐プロセス不要の OS 標準デスクトップ通知（Windows トースト通知 / macOS 通知 / Linux `notify-send`、ヘッドレス環境は自動スキップ、`[notifications]` 設定で有効化・エラー時のみ通知を切替）を提供し、タスクトレイ常駐監視 UI は Phase 6-2 以降の拡張とする。
- **長時間スキャン・検証への安全な割り込み中断＆自動再開（Proposed / Phase 6）**:
  - 長時間かかる `scan` / `verify` の実行中に、`import` や `backup` 等 DB 更新を伴う別操作をユーザーが行った場合、手動停止・手動再開を強いずに、現在のバッチ境界で安全に一時中断（チェックポイント保持・DB ロック解放）し、割り込み処理の完了後に自動で元のスキャン／検証を再開する協調的ジョブ制御機構。
- **タスクトレイ常駐のバックグラウンド監視・運用コンソール UI（Proposed / Phase 6）**:
  - 長時間スキャン、定期自動バックアップ、チェックサム再計算による整合性チェック（scrub / `verify`）をコンソール画面を開き続けずにバックグラウンド実行でき、タスクトレイ常駐からいつでも進捗・状態・履歴をモニター・制御できる専用管理コンソール。
  - CLI から構造化進捗イベント（対象ストレージ・処理フェーズ・処理件数／総数・転送速度・ETA 等）を受け取り、UI 上で **プログレスバー＋対象ストレージや処理内容の補足テキスト** として視覚的に表示する（`scan` / `import` / `backup` / `verify` 共通）。
- **NAS ローカルスキャンのリモート投入＆モニター（Proposed / Phase 6）**:
  - リモート NAS 上の `wingpv-agent` 等を SSH 経由で起動し、進捗やマニフェスト取り込み結果をメイン PC の UI からモニターできる仕組み。
  - セキュリティ要件: 公開鍵認証前提（パスワード平文保存禁止）、ホスト鍵検証、引数配列・固定コマンド制約によるコマンドインジェクション防止、NAS 側での読み取り専用・最小権限実行。
- **一般ユーザー向けインストーラー・標準データ配置・DB 簡単バックアップ（Phase 4 実装済み、[現状](STATUS.md)を参照）**:
  - 管理者権限不要のインストールスクリプト等で `%LOCALAPPDATA%`（`USERPROFILE` 配下）等の標準領域へ配置し、設定ファイルと SQLite DB も標準のアプリデータ領域をデフォルト参照とすることで、通常利用時にファイル配置を意識させない構成にする（デバッグ・上級者向けの `--config` 等の上書きオプションは維持）。
  - DB 破損・環境移行時に長時間の再スキャンを避けるため、WAL 整合性を保った DB の簡単バックアップ／復元機能（SQLite Online Backup API / `VACUUM INTO` 等によるスナップショット＋世代管理）および別障害ドメインの管理対象ストレージへの自動ミラーを提供する。
- **`derivatives` のビジュアル比較プレビュー・確信度フィルタ・除外マーク＆解除 UI 連携（Proposed / Phase 7）**:
  - 大量候補を効率的に確認するため、マッチ確信度（`timestamp+stem` / `timestamp+subsec` / `timestamp_unique` 等）によるフィルタや、書き出しフォルダ単位のグループ表示・一括承認／一括除外をサポートする。
  - 確信度が低い少数候補のみ UI 上で元写真（RAW 埋め込みプレビュー等）と候補 JPEG を並べてサムネイル比較し、キーボード操作で高速に承認／別物マーク（除外）／保留できるようにする。
  - 「別物」とマークしたペア（または単独アセット）を DB に永続記録して次回以降の候補から除外し、誤って除外した場合でも指定して復活（除外解除）できるようにする。
  - 誤って紐付けてしまった派生物を後から独立 Asset へ安全に再分離する **`wingpv derivatives --unlink`**（CLI 実装済み：`content_metadata` から独立 `assets` 行を再作成し `role = 'original'` へ復元、`--dry-run` 対応）を UI からも呼び出し、任意で除外リストへ同時登録できるようにする。

## 付録 A. 設計変更の理由
### A.1 原点と役割分担
撮影直後の大量写真の整理、保存場所・バックアップ管理、過去の写真資産の検索・活用という3課題を扱う。WING-Core / WING-CLIは管理基盤、WING-UIは人間が写真を操作する層とする。
### A.2 論理資産と物理ファイルの分離
RAW/JPEG/NAS複製を別々の撮影枚数として数えず、階層移動でも評価、タグ、連写、送信履歴を維持する。第7節の図を参照。
### A.3 スキャンと隔離の分離
```sh
wingpv scan
wingpv duplicates
wingpv quarantine --dry-run
wingpv quarantine
```
スキャンを写真に対して非破壊とし、定期実行とテストを容易にする。
### A.4 意図的な複製の保護
同じハッシュでも、意図しない重複とバックアップは異なる。ストレージ・ファイルの役割に基づき後者を保護する。
### A.5 Rust採用理由
高速なネイティブ実行、メモリ効率、並列処理、型による安全性を重視する。ただしI/O設計が性能を左右し、Rustだけでデータ消失を防げるわけではない。同期I/Oと単純なワーカーモデルから始める。
### A.6 GUIとCLIの独立
Phase 1からCLI単体で検索・統計が利用できる。GUI完成を待たずに実用化し、管理処理の定期実行も可能にする。

## 付録 B. 文書の位置付け
本書は会話中の仕様書と後続の設計コメントを統合・整理したドラフトであり、逐語的な会話記録ではない。データモデル、CLI、設定値、開発順序は設計提案。ライブラリのCR3対応、Google Photos APIの現行制約、性能値は未検証である。
