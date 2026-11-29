# WING PhotoVault — アーキテクチャ & 導入ガイド（プロトタイプ）

> **対象読者**: 数万〜数十万枚（数 TB 規模）の RAW / JPEG 写真を PC・外付け HDD・複数台の NAS にまたがって管理したい写真家・個人ユーザー
> **ステータス**: Prototype v0.1（Phase 2 完了時点の実装に基づく）

---

## 1. WING PhotoVault とは？

**WING PhotoVault** は、写真ライブラリの **「どこに何があり、正しくバックアップされ、壊れていないか」** を一元管理するための、ローカル完結・安全最優先の写真資産管理ツールです。

### 3 つの設計思想
1. **今のフォルダ構成を変えなくていい（非破壊・インデックス型）**
   - 既存の `2025/2025_05_01/...` のようなフォルダ構造をそのまま読み込みます。アプリ独自のブラックボックスに写真を閉じ込めません。
2. **オリジナル写真は絶対に壊さない・消さない（Fail Closed）**
   - 曖昧な条件・読み取り専用ストレージ・外部バックアップ先への書き込みや削除は、推測で進めず**必ず拒否**します。
   - コピー・取り込み・隔離・バックアップ同期はすべて **BLAKE3 ハッシュ検証＋操作ジャーナル（`operation_journal`）** を経て実行されます。
3. **3-2-1 バックアップとサイレント破損（ビットロット）を可視化**
   - 「別筐体の NAS に何％バックアップできているか」「オフラインの外付け HDD に何が眠っているか」「数年前に保存した RAW が壊れていないか」を数値で把握できます。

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
    DB[("SQLite カタログ DB\n(Schema v5 / WAL)")]

    Card -- "wingpv ingest\n(重複スキップ + 日付整理 + ハッシュ検証)" --> PC
    PC -- "wingpv sync-backup\n(未バックアップを検証付きコピー)" --> Eagle
    Eagle -. "外部ツール / rsync / NAS同期" .-> Saturn

    PC -- "wingpv scan" --> DB
    Eagle -- "wingpv scan / export-manifest" --> DB
    Saturn -- "wingpv-agent (SSH JSONL)\n→ wingpv import-manifest" --> DB
```

| ストレージ役割 | `tier` | `access_mode` | `backup_mode` | 特徴・挙動 |
|---|---|---|---|---|
| **作業用 SSD（母艦 PC）** | `hot` | `managed` | `none` | SD カードからの取り込み先・現像作業用 |
| **保管用 HDD（内蔵 / 外付け）** | `archive` | `managed` | `none` | 長期保管用。外付け HDD は `.wing-volume-id` で取り違え防止 |
| **管理バックアップ NAS** | `backup` | `managed` | `managed` | `wingpv sync-backup` で自動同期・検証する第 1 バックアップ |
| **外部バックアップ NAS** | `backup` | `read_only` | `external` | 別ツール同期や別筐体 NAS。WING からは**絶対に変更しない**（読み取り専用） |
| **重複隔離領域** | `quarantine` | `managed` | `none` | 重複ファイルを即削除せず一時退避（いつでも元パス・元 Asset ID へ復元可） |

> **ポイント（古い 32bit ARM NAS でも動く理由）**:
> 低スペック NAS（例: 512 MB RAM の ASUSTOR NAS、ExifTool なし）には DB を置かず、C 依存ゼロの軽量単体バイナリ **`wingpv-agent`**（約 1.6 MB）だけを配置します。NAS 上でローカル高速ハッシュ化（実測 ~90 MB/s）して JSONL を SSH 経由で母艦 DB に取り込めます。

---

### 2.2 データモデル（なぜ RAW+JPEG や複数コピーを迷わず管理できるか）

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

- **Asset（論理アセット）**: 「その瞬間に撮った 1 枚」。RAW・同時記録 JPEG・Lightroom 現像書き出し（`link-derivatives`）・`.xmp` サイドカーを 1 つに束ねます。
- **Content（実体データ）**: BLAKE3 ハッシュで一意に識別。ファイル名やフォルダが変わっても同一データと判定します。
- **File（物理ファイル）**: どのストレージのどのパスに存在するか。**「ストレージが未接続（`offline`）」と「ファイル消失（`missing`）」を厳密に分離**しているため、外付け HDD を繋ぎ忘れても誤って削除扱いされません。

---

## 3. 導入ガイド（ステップバイステップ）

### Step 1: バイナリの準備
- **母艦 PC（Windows / Linux / FreeBSD）**: `wingpv` CLI（および Windows なら設定・取り込み用の `wingpv-mini-ui.exe`）を配置します。
- **低メモリ ARM NAS がある場合**: クロスコンパイル済み `wingpv-agent` を NAS の `~/bin/wingpv-agent` にコピーします（依存ライブラリ不要）。

### Step 2: 設定ファイル `wing-photovault.toml` の作成
テキストエディタ、または `wingpv-mini-ui` の **Tab 1（設定エディタ）** から作成します。

```toml
[database]
path = "./wing-photovault.db"

[scan]
hash_workers = 4
hdd_io_workers = 1   # HDD のシーク負荷を抑えるため 1 推奨

[exif]
backend = "auto"     # 高速 Rust ネイティブ優先 + 必要時のみ ExifTool 自動フォールバック

# レンズ名の表記ゆれを統一したい場合
[exif.lens_aliases]
"RF24-70mm F2.8 L IS USM" = "Canon RF 24-70mm F2.8L IS USM"

# --- ストレージ定義 ---
[[storages]]
id = "pc_hot"
root = "D:/Photos"
tier = "hot"
media = "nvme"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc-local"
enabled = true

[[storages]]
id = "ext_hdd_archive"
root = "E:/PhotoArchive"
tier = "archive"
media = "hdd"
access_mode = "managed"
backup_mode = "none"
failure_domain = "ext-hdd-01"
volume_id = "WING-EXT-HDD-01"   # ルートに .wing-volume-id ファイルを配置（取り違え防止）
enabled = true

[[storages]]
id = "nas_backup_eagle"
root = "//eagle/Pictures"       # FreeBSD 上なら "/home/yoshi/Pictures"
tier = "backup"
media = "nas"
access_mode = "managed"
backup_mode = "managed"         # wingpv sync-backup の同期先
failure_domain = "nas-eagle"
enabled = true

[[storages]]
id = "nas_backup_saturn"
root = "/volume1/Public/Photo"
tier = "backup"
media = "nas"
access_mode = "read_only"       # external の場合は read_only 必須（Fail Closed）
backup_mode = "external"
failure_domain = "nas-saturn"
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

### Step 3: 外付け HDD の本人確認ファイル作成（該当する場合）
Windows でドライブ文字（`E:` / `F:`）が入れ替わっても別ディスクを誤スキャン・誤書き込みしないよう、外付け HDD のルート直下に `.wing-volume-id` を置きます。

```text
E:\PhotoArchive\.wing-volume-id
内容: WING-EXT-HDD-01
```

不一致または欠落時は、`scan` / `verify` / `ingest` が即座に安全停止（Fail Closed）します。

### Step 4: DB 初期化と初回スキャン
```bash
# 1. DB 作成・マイグレーション適用
wingpv --config wing-photovault.toml init

# 2. ローカルストレージのスキャン（HDD 温度保護を入れる例）
wingpv --config wing-photovault.toml scan --storage pc_hot --cooldown-every 1000 --cooldown-secs 2

# 3. 状態確認
wingpv --config wing-photovault.toml status
```

### Step 5: NAS（FreeBSD / 低メモリ ARM NAS）の取り込み
ネットワーク越し（SMB）に数 TB を読むより、**NAS ローカルでハッシュ化して JSONL マニフェストだけ母艦へ取り込む**方が圧倒的に高速です。

```bash
# 例 A: FreeBSD NAS (eagle) でローカルスキャンしてマニフェスト出力
wingpv --config eagle.toml scan --storage nas_backup_eagle
wingpv --config eagle.toml export-manifest --storage nas_backup_eagle -o eagle.jsonl

# 例 B: 32bit ARM NAS (saturn) で DB レスエージェントを実行（SSH ストリーム）
ssh -4 yoshi@saturn.local "~/bin/wingpv-agent --storage nas_backup_saturn --native-exif --cooldown-every 500 --cooldown-secs 1 /volume1/Public/Photo" > saturn.jsonl

# 母艦 DB へ取り込み（ハッシュ照合で既存 Asset と自動統合）
wingpv --config wing-photovault.toml import-manifest saturn.jsonl
```

### Step 6: 既存ライブラリの仕上げ（任意）
```bash
# レンズ表記ゆれを再スキャンなしで一括正規化（まず --dry-run で確認）
wingpv --config wing-photovault.toml normalize-lenses --dry-run
wingpv --config wing-photovault.toml normalize-lenses

# Lightroom 等の現像書き出し JPEG を元の RAW アセットに紐付け
wingpv --config wing-photovault.toml link-derivatives --dry-run
wingpv --config wing-photovault.toml link-derivatives
```

---

## 4. 日常の運用ワークフロー

### 4.1 撮影後：SD / CFexpress カードからの取り込み
カードは読み取り専用で扱い、DB の `storages` には登録しません（使い捨て一時メディア扱い）。すでに PC へ取り込み済みの写真（同一ハッシュ）は自動スキップされます。

```bash
# まずプレビュー（ファイルも DB も変更しない）
wingpv --config wing-photovault.toml ingest G:\DCIM --to pc_hot --dry-run

# 本番取り込み（撮影日ごとに YYYY/YYYY_MM_DD/ へ整理＋ハッシュ検証＋即時 DB 登録）
wingpv --config wing-photovault.toml ingest G:\DCIM --to pc_hot
```
> Windows では `wingpv-mini-ui` の **Tab 4「カード取り込み (Ingest)」** から GUI で実行できます。

### 4.2 バックアップ同期 & 3-2-1 達成率チェック
```bash
# Managed Backup (eagle) へ未バックアップ分だけを検証付き同期
wingpv --config wing-photovault.toml sync-backup --to nas_backup_eagle --dry-run
wingpv --config wing-photovault.toml sync-backup --to nas_backup_eagle

# 3-2-1 バックアップ状況を確認（2 箇所以上の障害ドメインに存在するか）
wingpv --config wing-photovault.toml stats --percent

# まだどこにもバックアップされていない写真を一覧
wingpv --config wing-photovault.toml find --unbacked
```

### 4.3 定期メンテナンス（ビットロット検知 & 重複整理）
```bash
# 90 日以上検証していないファイルをハッシュ再計算して破損チェック
wingpv --config wing-photovault.toml verify --older-than-days 90 --limit 500

# 操作ジャーナル（取り込み・バックアップ・異常検知の履歴）を確認
wingpv --config wing-photovault.toml journal --limit 30

# 管理領域内の重複を検出 → 安全隔離（最後の 1 コピーや Backup は絶対に触らない）
wingpv --config wing-photovault.toml duplicates
wingpv --config wing-photovault.toml quarantine --duplicates --to local_quarantine --dry-run
wingpv --config wing-photovault.toml quarantine --duplicates --to local_quarantine

# 万一戻したくなったら元パス・元 Asset ID のまま復元
wingpv --config wing-photovault.toml restore <QUARANTINE_ID>
```

### 4.4 写真の検索・機材データの振り返り
```bash
# 条件検索＆RAW+JPEG まとめて安全コピー（提出用フォルダ作成など）
wingpv --config wing-photovault.toml find --camera "EOS R5" --lens "RF800" --copy-to ./export --with-companions --dry-run

# 使用機材年表・焦点距離分布（35mm 換算）・SVG タイムライン出力
wingpv --config wing-photovault.toml stats --percent --by-year --gear-history
wingpv --config wing-photovault.toml stats --focal-dist --focal-35mm
wingpv --config wing-photovault.toml stats --export-timeline-svg ./my-camera-history.svg
```

---

## 5. AI エージェントに運用を任せる（AI-Native 運用）

WING PhotoVault は人間向け GUI だけでなく、**AI エージェント（Antigravity / Claude Code / Codex / Gemini CLI 等）に自然言語で安全に運用を任せる**ことも前提に設計されています（全コマンド `--format json`・`--dry-run`・Fail Closed・`operation_journal` 対応）。

- **リポジトリ共通入口**: [AGENTS.md](../AGENTS.md)
- **AI オペレータ向け操作プレイブック（日英併記）**: [docs/AI_OPERATOR_GUIDE.md](AI_OPERATOR_GUIDE.md)
- **ユーザー環境配置用テンプレート**: [docs/templates/USER_VAULT_AGENTS.md](templates/USER_VAULT_AGENTS.md)（自分の `wing-photovault.toml` の横に `AGENTS.md` / `GEMINI.md` として配置するだけで、「SD カードから取り込んで eagle に同期しておいて」といった自然言語指示が安全に動きます）

---

## 6. よくある質問（FAQ）

- **Q. 外付け HDD を外した状態で `scan` や `verify` を実行したら、ファイルが消えた扱いになりますか？**
  - A. なりません。ルートディレクトリが存在しないストレージは `offline` としてスキップされ、登録済みファイルの `present` 状態は維持されます。
- **Q. SD カード取り込み（`ingest`）や `sync-backup` の途中で PC が落ちたらどうなりますか？**
  - A. 1 ファイルごとに一時ファイルへのコピー → ハッシュ検証 → アトミックリネーム → `operation_journal` 記録を行うため、壊れたファイルは残りません。再実行すれば完了済み分は自動スキップされ、続きから安全に再開できます。
- **Q. `sync-backup` で間違えて読み取り専用 NAS（`saturn` 等）を指定してしまったら？**
  - A. `backup_mode = "managed"` かつ `access_mode = "managed"` でない限り、1 バイトも書き込まず即座にエラー終了（Fail Closed）します。
- **Q. 2 台の NAS の実データでどれくらいの規模・速度で動きますか？**
  - A. 実運用データ **401,381 ファイル（8.94 TB / 206,381 アセット）** での検証において、FreeBSD NAS 上の統計・検索は 1 秒未満、512 MB RAM の 32bit ARM NAS 上の `wingpv-agent` は **約 90 MB/s** で安定稼働しています。
