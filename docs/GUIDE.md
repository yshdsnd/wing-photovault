# WING PhotoVault の導入と日常操作

初めて使うときは、[写真フォルダを一つ登録](#first)して検索結果を確認します。外付けドライブや NAS は後から追加できます。

[日常の操作](#daily) · [バックアップと復元](RECOVERY.md) · [CLI リファレンス](CLI.md)

---

## 1. WING PhotoVault とは？

**WING PhotoVault** は、写真ライブラリの **「どこに何があり、正しくバックアップされ、壊れていないか」** を一元管理するための、ローカル完結・安全最優先の写真資産管理ツールです。

### 3 つの設計思想
1. **今のフォルダ構成を変えなくていい（非破壊・インデックス型）**
   - 既存の `2025/2025_05_01/...` のようなフォルダ構造をそのまま読み込みます。アプリ独自のブラックボックスに写真を閉じ込めません。
2. **コピーの検証と操作履歴**
   - 曖昧な条件・読み取り専用ストレージ・外部バックアップ先への書き込みや削除は、推測で進めず**必ず拒否**します。
   - コピー後はハッシュで内容を検証します。中断した操作は `journal` で確認できます。
3. **3-2-1 バックアップとサイレント破損（ビットロット）を可視化**
   - 「別筐体の NAS に何％バックアップできているか」「オフラインの外付け HDD に何が眠っているか」「数年前に保存した RAW が壊れていないか」を数値で把握できます。

### 使い始める前に知っておきたい 2 つの基本前提

1. **媒体が異なっても同じ相対パスには同じ内容を置く**
   - `ssd_hot_j:2025/2025_05_01/IMG_0001.CR3` と `nas_backup:2025/2025_05_01/IMG_0001.CR3` のように、**ストレージが違っても同じ相対パスにあるファイルは本来同じ内容**として扱います（`backup` / `move` / `backup --restore` は相対パスを維持します）。
   - そのため、**同じ相対パスに異なる内容（ハッシュ）がある場合は、現像派生（`derivatives`）ではなく常に「衝突（`conflict`）」**（ビット腐敗・縮小上書き・同名別ファイル衝突）として検知されます。
   - 現像書き出し JPEG（`derivatives`）は、原本と別拡張子・別ファイル名・`Export/` 等の別パスに保存してください。
2. **外部アプリで変更した後は再スキャンする**
   - ローカルの `hot` / `warm` / `archive` では、エクスプローラーや Lightroom / Photoshop から **追加・リネーム・フォルダ移動・削除を普通にやって構いません**。次回 `wingpv scan` が差分を拾ってカタログを追従させます（ハッシュ一致で Asset ID やバックアップ済み判定も維持されます）。
   - ただし、**初回取り込みは `wingpv import` を使うのが圧倒的におすすめ**です（コピーと同時に 1 パスでハッシュ検証・EXIF 抽出・DB 登録が終わるため、手動コピー＋後から `scan` より速くて安全）。ドライブ間の引っ越しも `wingpv move` を使うと未バックアップ保護が効いて安全です。
   - **例外**: `backup` ストレージだけは手で直接編集せず、`wingpv backup`（または外部バックアップの同期仕組み）に任せてください。

---

## 2. 全体アーキテクチャ

### 2.1 推奨 3 層ストレージ構成（実運用モデル）

WING PhotoVault は、PC・外付け HDD・複数 NAS を **役割（`tier`）** と **障害ドメイン（`failure_domain`）** で整理します。

```mermaid
flowchart LR
    Card["SD / CFexpress カード\n(一時メディア / 読み取り専用)"]
    PC["Tier 1: 母艦 PC\nHot NVMe / Archive HDD\n(managed / domain: pc-local)"]
    Eagle["Tier 2: Managed Backup NAS\n例: FreeBSD NAS (eagle)\n(backup / managed / domain: nas-eagle)"]
    Saturn["Tier 3: External Backup NAS\n例: 32bit ARM NAS (saturn)\n(backup / external / read_only / domain: nas-saturn)"]
    DB[("写真カタログ")]

    Card -- "wingpv import\n(重複スキップ + 日付整理 + ハッシュ検証)" --> PC
    PC -- "wingpv backup\n(未バックアップを検証付きコピー)" --> Eagle
    Eagle -. "外部ツール / rsync / NAS同期" .-> Saturn

    PC -- "wingpv scan" --> DB
    Eagle -- "wingpv scan / manifest export" --> DB
    Saturn -- "wingpv-agent (SSH JSONL)\n→ wingpv manifest import -" --> DB
```

| ストレージ役割 | `tier` | `access_mode` | `backup_mode` | 特徴・挙動 |
|---|---|---|---|---|
| **作業用 NVMe SSD（母艦 PC）** | `hot` | `managed` | `none` | SD カードからの取り込み先・直近の現像作業用（既定 `priority=100`、複数 NVMe 間で明示設定可） |
| **準高速 SATA SSD（母艦 PC）** | `warm` | `managed` | `none` | NVMe より 1 段下・HDD より高速な中間層（既定 `priority=65`）。今年の過去撮影分などに最適 |
| **保管用 HDD（内蔵 / 外付け）** | `archive` | `managed` | `none` | 長期保管用（既定 `priority=30`）。外付け HDD は `.wing-volume-id` で取り違え防止 |
| **管理バックアップ NAS** | `backup` | `managed` | `managed` | `wingpv backup` で自動同期・検証する第 1 バックアップ |
| **外部バックアップ NAS** | `backup` | `read_only` | `external` | 別ツール同期や別筐体 NAS。WING からは**絶対に変更しない**（読み取り専用） |
| **重複隔離領域** | `quarantine` | `managed` | `none` | 重複ファイルを即削除せず一時退避（いつでも元パス・元 Asset ID へ復元可） |

> **ポイント（古い 32bit ARM NAS でも動く理由）**:
> NAS 上で `wingpv-agent` を使うと、写真をネットワーク越しに読み出さず、ハッシュやファイル情報を JSONL で PC に送れます。

---

### 2.2 RAW、JPEG、バックアップの数え方

WING PhotoVault は「写真」を 3 層に分けて記録します。

```mermaid
flowchart TD
    A["Logical Asset（論理的な 1 枚の撮影）\n例: 2026-05-01 11:43:00.83 / EOS R5 / 076A6794"]
    C1["Content A（RAW 実体）\nBLAKE3: c1ec7907... / 44.3 MB"]
    C2["Content B（撮って出し JPEG）\nBLAKE3: 82228e13... / 12.1 MB"]
    C3["Content C（現像書き出し JPEG）\nrole = exported"]
    C4["Content D（サイドカー .xmp）\nrole = sidecar"]

    F1["File: pc_hot / 2026/2026_05_01/076A6794.CR3"]
    F2["File: nas_eagle / 2026/2026_05_01/076A6794.CR3"]
    F3["File: nas_saturn / 2026/2026_05_01/076A6794.CR3"]

    A --> C1
    A --> C2
    A --> C3
    A --> C4
    C1 --> F1
    C1 --> F2
    C1 --> F3
```

- **Asset（論理アセット）**: 「その瞬間に撮った 1 枚」。RAW・同時記録 JPEG・Lightroom 現像書き出し（`derivatives --link`）・`.xmp` サイドカーを 1 つに束ねます。
- **Content（実体データ）**: BLAKE3 ハッシュで一意に識別。ファイル名やフォルダが変わっても同一データと判定します。
- **File（物理ファイル）**: どのストレージのどのパスに存在するか。**「ストレージが未接続（`offline`）」と「ファイル消失（`missing`）」を厳密に分離**しているため、外付け HDD を繋ぎ忘れても誤って削除扱いされません。

---

## 3. 段階的な導入ガイド（小さく始めて、必要に応じて広げる）

WING PhotoVault は最初から NAS や複雑な設定を用意する必要はありません。**既存の DB やフォルダを壊さずに、`wing-photovault.toml` に `[[storages]]` を 1 ブロックずつ足していくだけ**で段階的に拡張できます。

```mermaid
flowchart LR
    S1["Stage 1: ライト導入\n取り込みソフト & ローカル管理\n(PC フォルダ 1 つ + SD/CFexpress)"]
    S2["Stage 2: アーカイブ HDD 拡張\nHot ↔ Archive 運用\n(外付け HDD + volume_id + 隔離)"]
    S3["Stage 3: 外部バックアップ NAS\nManaged & External (3-2-1)\n(FreeBSD NAS / 32bit ARM NAS)"]

    S1 -- "SSD が手狭になったら\n[[storages]] を追記" --> S2
    S2 -- "NAS を導入したら\n[[storages]] を追記" --> S3
```

---

<a id="first"></a>

### Stage 1　PC の写真フォルダを登録する

まずは **PC の写真フォルダ 1 つだけ** で始めます。設定はわずか十数行です。

1. **バイナリ配置**: `wingpv`（Windows なら `wingpv-mini-ui.exe` も）を任意のフォルダに置きます。
2. **設定を作る**　`wingpv -c wing-photovault.toml setup` でホスト、DB の保存先、写真フォルダを登録します。手動で作成する場合の例を以下に示します。

```toml
[general]
db_path = "./wing-photovault.db"

[performance]
cpu_workers = 4
hdd_io_workers = 1

[exif]
backend = "auto"     # 高速 Rust ネイティブ優先 + 必要時のみ ExifTool 自動フォールバック

[[storages]]
id = "pc_hot"
root = "D:/Photos"
tier = "hot"
media = "nvme"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc-local"
```

3. **初期化・初回スキャン・カード取り込み**:

```bash
# DB 作成 & 既存フォルダをインデックス化
wingpv -c wing-photovault.toml db init
wingpv -c wing-photovault.toml scan pc_hot

# 撮影後: SD / CFexpress から重複スキップ＋日付整理で取り込み（Mini UI からも実行可）
wingpv -c wing-photovault.toml import G:\DCIM --to pc_hot -n
wingpv -c wing-photovault.toml import G:\DCIM --to pc_hot

# これだけで使える機能: 状態確認・高速検索・機材統計
wingpv -c wing-photovault.toml check
wingpv -c wing-photovault.toml stats gear --history --percent
```

> **Stage 1 で得られるメリット**: 取り込みソフトとしての重複排除・日付整理、RAW+JPEG 自動統合、カメラ・レンズ・焦点距離の高速検索と統計。

---

### Stage 2: アーカイブ用 HDD を追加する（Hot ↔ Archive 運用）

PC の作業用 SSD（`Hot`）がいっぱいになってきたら、**保管用の内蔵 / 外付け HDD（`Archive`）** と **重複隔離フォルダ（`Quarantine`）** を設定に追記します。DB の作り直しは不要です。

1. **`wing-photovault.toml` に追記**:

```toml
[[storages]]
id = "ext_hdd_archive"
root = "E:/PhotoArchive"
tier = "archive"
media = "hdd"
access_mode = "managed"
backup_mode = "none"
failure_domain = "ext-hdd-01"
volume_id = "WING-EXT-HDD-01"   # 外付け HDD の取り違え防止
enabled = true

[[storages]]
id = "local_quarantine"
root = "D:/Photos_Quarantine"
tier = "quarantine"
media = "ssd"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc-local"
enabled = true
```

2. **外付け HDD の本人確認ファイルを設置**（ドライブ文字 `E:`/`F:` の入れ替わり事故を Fail Closed で防止）:

```text
E:\PhotoArchive\.wing-volume-id
内容: WING-EXT-HDD-01
```

3. **Archive のスキャン & Hot ↔ Archive 運用**:

```bash
# HDD 温度保護付きで Archive をスキャン
wingpv -c wing-photovault.toml scan ext_hdd_archive --cooldown-every 1000 --cooldown-secs 2

# 普段は外付け HDD を外していても OK（offline 扱いになり、DB から全写真の検索・確認が可能）
wingpv -c wing-photovault.toml find --camera "EOS R5" --lens "RF800"

# Hot → Archive へ古いフォルダを安全移動（Asset ID・Pin・未バックアップ保護付き）
wingpv -c wing-photovault.toml move pc_hot --list
wingpv -c wing-photovault.toml move pc_hot:2024/ ext_hdd_archive -n

# Hot と Archive にまたがる重複を検出 → 安全隔離（元パス・Asset ID へいつでも復元可）
wingpv -c wing-photovault.toml duplicates
wingpv -c wing-photovault.toml duplicates --quarantine -n
```

> **Stage 2 で得られるメリット**: SSD は直近の現像案件だけ残して軽く保ちつつ、過去の全写真をオフライン HDD ごと横断検索・重複整理できる。

---

### Stage 3: 外部バックアップ NAS へ拡張する（Managed & External / 3-2-1 構成）

本格的に **3-2-1 バックアップ** を組みたくなったら、NAS を 1 台（または 2 台）設定に追記します。

- **Managed Backup**（例: FreeBSD NAS `eagle`）: WING が検証付きコピー（`wingpv backup`）で責任を持って同期するバックアップ先。
- **External Backup**（例: 32bit ARM NAS `saturn` 等）: 別ツール・NAS 独自機能で同期する読み取り専用バックアップ先。WING からは**絶対に変更しない**（`read_only` 必須）。

1. **`wing-photovault.toml` に追記**:

```toml
[[storages]]
id = "nas_backup_eagle"
root = "//eagle/Pictures"       # FreeBSD 上なら "/home/yoshi/Pictures"
tier = "backup"
media = "nas"
access_mode = "managed"
backup_mode = "managed"         # wingpv backup の同期先
failure_domain = "nas-eagle"

[[storages]]
id = "nas_backup_saturn"
root = "/volume1/Public/Photo"
tier = "backup"
media = "nas"
access_mode = "read_only"       # external の場合は read_only 必須（Fail Closed）
backup_mode = "external"
failure_domain = "nas-saturn"
```

2. **既存 NAS の初回取り込み（ネットワーク負荷を抑えるローカルハッシュ方式）**:

```bash
# 例 A　FreeBSD NAS 側で登録済みの媒体を走査する（初回のみ先に db init）
wingpv -c eagle.toml scan nas_backup_eagle
wingpv -c eagle.toml manifest export nas_backup_eagle eagle.jsonl

# 例 B　軽量 Agent で収集する。成功を確認してから PC で取り込む
ssh user@nas "wingpv-agent --storage nas_backup_saturn /volume1/Public/Photo" > scan.jsonl &&
  wingpv -c wing-photovault.toml manifest import scan.jsonl
```

3. **日々のバックアップ同期 & 3-2-1 達成率確認**:

```bash
# 未バックアップ分だけを Managed Backup (eagle) へ検証付き同期
wingpv -c wing-photovault.toml backup --to nas_backup_eagle -n
wingpv -c wing-photovault.toml backup --to nas_backup_eagle

# 2 箇所以上の障害ドメインに保護されている割合（3-2-1 達成率）を確認
wingpv -c wing-photovault.toml stats --percent
```

---

### Stage 3 補足：バックアップ先の環境パターン別ガイド（OS・NAS 機種別）

上の例では FreeBSD NAS と 32bit ARM NAS を挙げましたが、WING PhotoVault は **特定の OS や NAS に依存しない構成** を採っています。お使いのバックアップ先に応じて、以下のパターンを組み合わせて利用できます。

| バックアップ先パターン | 推奨 `backup_mode` / `access_mode` | 同期方法 | インデックス登録（スキャン）方法 | 備考・ポイント |
|---|---|---|---|---|
| **1. 外付け USB HDD**（コールド保管） | `managed` / `managed`<br>（または `external` / `read_only`） | `wingpv backup`（接続時） | 母艦で `wingpv scan` | **`.wing-volume-id` 必須**。普段は外しておいて OK（`offline` 維持） |
| **2. Windows PC / Windows NAS**（SMB 共有） | `managed` / `managed` または `external` / `read_only` | SMB（`//host/share`）へ `backup`、または Robocopy 等（External） | NAS 側で `wingpv.exe` ローカル実行 → `manifest export` → 母艦へ `manifest import`（小規模なら SMB 越しスキャン可） | Windows 同士なら `wingpv.exe` をそのままコピーして動かせる |
| **3. Linux NAS / 自作サーバー**<br>（Ubuntu / Debian / TrueNAS SCALE / Synology x86・ARM64 等） | `managed` / `managed` または `external` / `read_only` | SMB へ `backup`、または `rsync` / ZFS send（External） | SSH で `wingpv` または軽量 `wingpv-agent`（`x86_64` / `aarch64` 静的バイナリ）をローカル実行 → `manifest import` | ローカルハッシュ化によりネットワーク帯域をほぼ消費しない |
| **4. FreeBSD NAS**<br>（TrueNAS CORE / 自作 ZFS 等） | `managed` / `managed` または `external` / `read_only` | SMB へ `backup`、または `rsync` / ZFS send | FreeBSD ネイティブ `wingpv` でローカル `scan` → `manifest export` → `manifest import` | [FreeBSD での手順](nas-local-scan-freebsd.md) |
| **5. 低メモリの NAS** | `external` / `read_only` 推奨 | NAS 独自同期 / `rsync` / 外部ツール | `wingpv-agent` で収集 → `manifest import` | NAS 側の DB は不要 |
| **6. SSH 不可の SMB 専用 NAS**<br>（家庭用簡易 NAS 等） | `managed` / `managed` または `external` / `read_only` | 母艦から SMB マウント経由で `backup` | 母艦から SMB マウント経由で `wingpv scan --cooldown-every ...` | ネットワーク越しの全件ハッシュは時間がかかるため `--max-files` / クールダウン併用を推奨 |

---

### レンズ名の統一と現像データの関連付け

```bash
# レンズ表記ゆれを再スキャンなしで一括正規化（[exif.lens_aliases] 定義後）
wingpv -c wing-photovault.toml db normalize-lenses -n
wingpv -c wing-photovault.toml db normalize-lenses

# Lightroom 等の現像書き出し JPEG の候補確認 → 確証度 high を元の RAW アセットに紐付け
wingpv -c wing-photovault.toml derivatives --candidates
wingpv -c wing-photovault.toml derivatives --link --min-confidence high
```

---

<a id="daily"></a>

## 4. 日常の運用ワークフロー

### 4.1 撮影後：SD / CFexpress カードからの取り込み
カードは読み取り専用で扱い、DB の `storages` には登録しません（使い捨て一時メディア扱い）。すでに PC へ取り込み済みの写真（同一ハッシュ）は自動スキップされます。

```bash
# まずプレビュー（ファイルも DB も変更しない）
wingpv -c wing-photovault.toml import G:\DCIM --to pc_hot -n

# 本番取り込み（撮影日ごとに YYYY/YYYY_MM_DD/ へ整理＋ハッシュ検証＋即時 DB 登録）
wingpv -c wing-photovault.toml import G:\DCIM --to pc_hot
```
> Windows では `wingpv-mini-ui` の **「カード取り込み」** タブから GUI で実行できます。

### 4.2 バックアップ同期 & 3-2-1 達成率チェック
```bash
# Managed Backup (eagle) へ未バックアップ分だけを検証付き同期
wingpv -c wing-photovault.toml backup --to nas_backup_eagle -n
wingpv -c wing-photovault.toml backup --to nas_backup_eagle

# 3-2-1 バックアップ状況を確認（2 箇所以上の障害ドメインに存在するか）
wingpv -c wing-photovault.toml stats --percent

# まだどこにもバックアップされていない写真を一覧
wingpv -c wing-photovault.toml find --unbacked
```

### 4.3 定期メンテナンス（ビットロット検知・重複整理・衝突解消・DB 保護）
```bash
# 90 日以上検証していないファイルをハッシュ再計算して破損チェック
wingpv -c wing-photovault.toml verify --older-than-days 90 --limit 500

# 操作ジャーナル（取り込み・バックアップ・異常検知の履歴）の確認と解消
wingpv -c wing-photovault.toml journal --limit 30
wingpv -c wing-photovault.toml journal --resolve-failed -n

# 同パス・内容違いの衝突を一覧確認 → 1 コマンドで安全解決
wingpv -c wing-photovault.toml conflict
wingpv -c wing-photovault.toml conflict pc_hot:2017/ --resolve use-backup -n

# 管理領域内の重複を検出 → 安全隔離（最後の 1 コピーや Backup は絶対に触らない）
wingpv -c wing-photovault.toml duplicates
wingpv -c wing-photovault.toml duplicates --quarantine -n
wingpv -c wing-photovault.toml duplicates --quarantine

# 万一戻したくなったら元パス・元 Asset ID のまま復元
wingpv -c wing-photovault.toml quarantine
wingpv -c wing-photovault.toml quarantine --restore <QUARANTINE_ID>

# SQLite DB の WAL 整合スナップショット＋別障害ドメイン自動ミラー
wingpv -c wing-photovault.toml db backup --mirror
```

### 4.4 写真の検索・機材データの振り返り
```bash
# 条件検索＆RAW+JPEG まとめて安全コピー（提出用フォルダ作成など）
wingpv -c wing-photovault.toml find --camera "EOS R5" --lens "RF800" --copy-to ./export --with-companions -n

# 使用機材年表・焦点距離分布（35mm 換算）・SVG タイムライン／網羅リボン図出力
wingpv -c wing-photovault.toml stats gear --history --cost --percent
wingpv -c wing-photovault.toml stats photos --by-year --focal --35mm
wingpv -c wing-photovault.toml stats gear --export-svg ./my-camera-history.svg
wingpv -c wing-photovault.toml stats storage --export-svg ./coverage.svg
```

---

## 5. AI エージェントから操作する

最初に対象フォルダと操作内容を確認します。ファイルを移動・退避する場合はプレビューの結果を確認してから実行します。

- [AI 操作ガイド](AI_OPERATOR_GUIDE.md)
- [CLI リファレンス](CLI.md)
- [設定テンプレート](templates/USER_VAULT_AGENTS.md) を設定ファイルと同じフォルダに置き、媒体 ID とパスを自分の環境に合わせます。

---

## 6. よくある質問（FAQ）

- **Q. 外付け HDD を外した状態で `scan` や `verify` を実行したら、ファイルが消えた扱いになりますか？**
  - A. なりません。ルートディレクトリが存在しないストレージは `offline` としてスキップされ、登録済みファイルの `present` 状態は維持されます。
- **Q. SD カード取り込み（`import`）や `backup` の途中で PC が落ちたらどうなりますか？**
  - A. 正しい媒体を接続し、`journal -l` で履歴を確認します。未完了の操作は `journal --recover -n` で復旧案を確認してください。詳細は [中断時の手順](RECOVERY.md) を参照してください。
- **Q. `backup` で間違えて読み取り専用 NAS（`saturn` 等）を指定してしまったら？**
  - A. `backup_mode = "managed"` かつ `access_mode = "managed"` でない限り、1 バイトも書き込まず即座にエラー終了（Fail Closed）します。
