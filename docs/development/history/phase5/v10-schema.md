# WING PhotoVault DB スキーマ仕様（Schema v10・Phase 5）

> この文書は旧運用版・変換元の仕様。develop/v11 の製品入口は [v11 設計](../../schema-v11.md) と [D12 接続一覧](d12-product.md) を参照。

> 開発版の独立ツール wingpv-migrate と wingpv-cutover の操作、照合範囲、書込再開条件は [D11b の切替・復帰手順](d11b-cutover.md) を参照。

> 次期仕様は [v11の変換対応表と不変条件](../../schema-v11.md)・[全表の参照DDL](../../../../crates/wing-photovault-db/src/schema.sql) を参照。以下はD0保全版の仕様。

- Version: 0.2.0-draft
- Engine: SQLite 3（WAL モード、`rusqlite` bundled、**各ホストのローカル SSD 上に配置**）
- Migration: `schema_migrations` テーブルによる前方マイグレーション
- 禁止事項: SQLite WAL DB を NAS 上に置き複数ホストから直接開く運用は採用しない

## 1. 書き込み可能な接続の PRAGMA 方針と世代判定ガード

```sql
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA foreign_keys = ON;
PRAGMA busy_timeout = 5000;
PRAGMA temp_store = MEMORY;
```

- `foreign_keys = ON` により参照整合性を常に強制する。
- `journal_mode = WAL` により読み取り（検索・統計・将来の WING-UI）と書き込み（スキャン）の競合を抑える。
- 耐障害性を損なう `synchronous = OFF` は採用しない。
- **v10 世代判定ガード（D0 / Issue #60）**: `Database::open`・`Database::open_read_only`・`run_migrations` は、上記 PRAGMA 設定変更や DDL 実行の**前**に読み取り専用プレフライト検査（単独ファイル時は `immutable=1`）を行い、`PRAGMA user_version = 0` かつ `schema_migrations.version` が `1..=10` の整数であること（新規作成時のみ空 DB を許容）を検証する。v11 相当（`user_version = 11`、`schema_migrations` > 10、`catalog_meta.schema_version` > 10）、試作形式（`user_version = 1001..=1003`、`version` 列欠落）、未知世代・外部 DB は入力バイト不変かつ補助ファイル（`-wal`/`-shm`/`-journal`）未生成のまま `DbError::UnsupportedSchema` で拒否する。保全・分離・復帰手順の詳細は [docs/development/history/v10-preservation.md](d0-v10-preservation.md) を参照。

## 2. 主要テーブルの関係（Schema v10 抜粋）

```mermaid
erDiagram
    HOSTS ||--o{ STORAGE_MOUNTS : "mounts"
    STORAGES ||--o{ STORAGE_MOUNTS : "mounted_as"
    STORAGES ||--o{ FILES : "contains"
    CONTENTS |o--o{ FILES : "stored_as"
    ASSETS |o--o{ FILES : "grouped_in"
    CONTENTS ||--o| CONTENT_METADATA : "extracted"
    SCAN_RUNS |o--o{ FILES : "last_seen_in"
```

## 3. テーブル定義

> **実装状況の注記**:
> - **Migration v1**（実装済み）: `schema_migrations`, `storages`, `assets`, `contents`, `content_metadata`, `scan_runs`, `files` の基本構造。
> - **Migration v2**（実装済み）: `hosts`, `storage_mounts`, `storages` の権限/状態/障害ドメイン、`assets.public_id`、`files` の `last_seen_at` / `last_verified_at` および `presence` の純化（`offline` をストレージ側へ分離）。
> - **Migration v3〜v5**（実装済み）: `idx_files_storage_presence_stem` 複合インデックス（v3）、`operation_journal`（v4）、`quarantine_records`（v5）。
> - **Migration v6**（実装済み）: `storages.priority`（複数 NVMe / SATA SSD `warm` / HDD `archive` 間の優先度スコア）を追加。
> - **Migration v7**（実装済み）: `catalog_meta`（`catalog_generation` 世代カウンタ）、`summary_cache`（書き込み時事前集計スナップショット＆オンデマンド集計キャッシュ）、および `idx_files_presence_content_storage(presence, content_id, storage_id)` カバリングインデックスを追加。
> - **Migration v8**（実装済み）: 同パス内容衝突検出（`wingpv conflict`）高速化用のカバリングインデックス `idx_files_presence_rel_path_storage_content(presence, rel_path, storage_id, content_id)` を追加。
> - **Migration v9**（実装済み）: 可逆な同一ボリュームゴミ箱管理用の `trash_records` テーブル（`status + trashed_at` / `status + expires_at` / `file_id` インデックス付き）を追加。
> - **Migration v10**（実装済み）: 複数 NAS 容量分割バックアップ用の `storages.backup_domain` カラム（`failure_domain` と独立・省略時は `failure_domain` へフォールバック）を追加。

### 3.1 `schema_migrations`
適用済みマイグレーションのバージョン履歴を管理する。

```sql
CREATE TABLE IF NOT EXISTS schema_migrations (
    version     INTEGER PRIMARY KEY,
    name        TEXT NOT NULL,
    applied_at  TEXT NOT NULL
);
```

### 3.2 `hosts` *(Migration v2)*
カタログを操作・スキャンする計算機（Windows PC、macOS、FreeBSD NAS 等）の識別台帳。ホスト名変更に依存しない永続 `id`（UUID 等）を持つ。

```sql
CREATE TABLE IF NOT EXISTS hosts (
    id              TEXT PRIMARY KEY,   -- 永続 Host ID (UUID 等)
    name            TEXT NOT NULL,      -- 表示名 (例: 'main-pc', 'eagle')
    os              TEXT NOT NULL,      -- 'windows' | 'macos' | 'freebsd' | 'linux'
    created_at      TEXT NOT NULL,
    updated_at      TEXT NOT NULL
);
```

### 3.3 `storages`
管理対象ドライブ・NAS 共有の台帳。役割（`tier`）、アクセス権限（`access_mode`）、バックアップ種別（`backup_mode`）、接続・健全状態（`status`）、障害ドメイン（`failure_domain`）を別軸で管理する。

```sql
CREATE TABLE IF NOT EXISTS storages (
    id              TEXT PRIMARY KEY,   -- 固定 Storage ID (例: 'ssd_hot_g', 'nas_backup_eagle')
    root_path       TEXT NOT NULL,      -- ローカル既定パス（v2以降は storage_mounts を正とする）
    media_type      TEXT NOT NULL,      -- 'nvme' | 'ssd' | 'hdd' | 'nas' | 'removable'
    tier            TEXT NOT NULL,      -- 'inbox' | 'hot' | 'warm' | 'archive' | 'backup' | 'quarantine'
    priority        INTEGER NOT NULL DEFAULT 0,        -- (v6) 優先度スコア（大きいほど高優先：keep・読出元選定）
    access_mode     TEXT NOT NULL DEFAULT 'managed',   -- (v2) 'managed' | 'read_only'
    backup_mode     TEXT NOT NULL DEFAULT 'none',      -- (v2) 'none' | 'managed' | 'external'
    status          TEXT NOT NULL DEFAULT 'online',    -- (v2) 'online' | 'offline' | 'failed' | 'retired'
    failure_domain  TEXT,               -- (v2) 同一物理ディスク/同一筐体の識別子 (例: 'pc-disk-g', 'nas-eagle')
    backup_domain   TEXT,               -- (v10) 未指定時は failure_domain を使用
    volume_id       TEXT,               -- OSボリュームシリアル / 共有識別子
    last_seen_at    TEXT,
    created_at      TEXT NOT NULL,
    updated_at      TEXT NOT NULL
);
```

### 3.4 `storage_mounts` *(Migration v2)*
同一ストレージを複数ホストから異なるパス（Windows のドライブ文字 / UNC パス、macOS の `/Volumes/...`、FreeBSD の `/mnt/...` 等）で参照するためのマッピング。

```sql
CREATE TABLE IF NOT EXISTS storage_mounts (
    storage_id      TEXT NOT NULL REFERENCES storages(id) ON DELETE CASCADE,
    host_id         TEXT NOT NULL REFERENCES hosts(id) ON DELETE CASCADE,
    root_path       TEXT NOT NULL,
    created_at      TEXT NOT NULL,
    updated_at      TEXT NOT NULL,
    PRIMARY KEY (storage_id, host_id)
);
```

### 3.5 `assets`

Phase 5 のA6以降、scan・importで既存アセットに撮影情報を反映するときは、保存値が変わった場合に限り `assets.updated_at` を更新する。入力のNULLは既存値を保持する。ファイルの確認・検証日時は `files` に記録する。

人間にとっての「1枚の写真（論理資産）」。ローカル内部主キー `id` と、マルチホスト交換・復元用の永続識別子 `public_id`（UUIDv7 等）を分離する。

```sql
CREATE TABLE IF NOT EXISTS assets (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    public_id           TEXT       ,    -- (v2) 外部交換用永続ID (UUID 等)
    captured_at         TEXT,           -- ISO-8601 (例: '2026-11-24T10:15:30')
    captured_subsec     TEXT,           -- サブ秒文字列 (例: '42')
    camera_make         TEXT,
    camera_model        TEXT,
    camera_serial       TEXT,
    lens_model_raw      TEXT,
    lens_model          TEXT,           -- 正規化後のレンズ名
    focal_length_mm     REAL,
    focal_length_35mm   REAL,
    f_number            REAL,
    shutter_speed_s     REAL,
    shutter_speed_str   TEXT,           -- 表示用 (例: '1/2000')
    iso                 INTEGER,
    exposure_bias       REAL,
    width               INTEGER,
    height              INTEGER,
    orientation         INTEGER,
    gps_lat             REAL,
    gps_lon             REAL,
    duration_ms         INTEGER,        -- 動画用
    fps                 REAL,           -- 動画用
    rating              INTEGER NOT NULL DEFAULT 0,
    pick_status         TEXT NOT NULL DEFAULT 'unreviewed', -- 'unreviewed' | 'pick' | 'reject'
    is_favorite         INTEGER NOT NULL DEFAULT 0,
    hot_pinned          INTEGER NOT NULL DEFAULT 0,
    created_at          TEXT NOT NULL,
    updated_at          TEXT NOT NULL
);
```

### 3.6 `contents`
ファイルの内容（ハッシュ単位）。`(hash_algo, hash_hex)` がグローバルな内容識別子となり、異なるフォルダ構造・ホスト間でのバックアップ済み判定や重複検出の基準となる。

```sql
CREATE TABLE IF NOT EXISTS contents (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    hash_algo       TEXT NOT NULL,      -- 'blake3' | 'sha256'
    hash_hex        TEXT NOT NULL,
    byte_size       INTEGER NOT NULL,
    partial_hash    TEXT,               -- 段階的重複検出用（任意）
    media_kind      TEXT NOT NULL,      -- 'image' | 'raw' | 'video' | 'other'
    format          TEXT NOT NULL,      -- 'jpeg' | 'cr3' | 'cr2' | 'crw' | 'heif' | 'mp4' | ...
    created_at      TEXT NOT NULL,
    UNIQUE(hash_algo, hash_hex)
);
```

### 3.7 `content_metadata`
コンテンツ単位で抽出した EXIF / 動画メタデータの取得元・生情報を保持する。

```sql
CREATE TABLE IF NOT EXISTS content_metadata (
    content_id        INTEGER PRIMARY KEY REFERENCES contents(id) ON DELETE CASCADE,
    extractor         TEXT NOT NULL,    -- 'native' | 'native-cr3' | 'exiftool' | 'none'
    captured_at       TEXT,
    captured_subsec   TEXT,
    camera_make       TEXT,
    camera_model      TEXT,
    camera_serial     TEXT,
    lens_model_raw    TEXT,
    lens_model        TEXT,
    focal_length_mm   REAL,
    focal_length_35mm REAL,
    f_number          REAL,
    shutter_speed_s   REAL,
    shutter_speed_str TEXT,
    iso               INTEGER,
    exposure_bias     REAL,
    width             INTEGER,
    height            INTEGER,
    orientation       INTEGER,
    gps_lat           REAL,
    gps_lon           REAL,
    duration_ms       INTEGER,
    fps               REAL,
    raw_json          TEXT,
    extracted_at      TEXT NOT NULL
);
```

### 3.8 `scan_runs`
スキャン実行の履歴と統計。

```sql
CREATE TABLE IF NOT EXISTS scan_runs (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    storage_id          TEXT REFERENCES storages(id),
    started_at          TEXT NOT NULL,
    finished_at         TEXT,
    mode                TEXT NOT NULL,  -- 'incremental' | 'full' | 'verify'
    status              TEXT NOT NULL,  -- 'running' | 'completed' | 'failed'
    files_scanned       INTEGER NOT NULL DEFAULT 0,
    files_added         INTEGER NOT NULL DEFAULT 0,
    files_updated       INTEGER NOT NULL DEFAULT 0,
    files_skipped       INTEGER NOT NULL DEFAULT 0,
    files_missing       INTEGER NOT NULL DEFAULT 0,
    bytes_hashed        INTEGER NOT NULL DEFAULT 0,
    error_count         INTEGER NOT NULL DEFAULT 0,
    message             TEXT
);
```

### 3.9 `files`
各ストレージ上に存在する物理ファイル1個1個のレコード。
- ストレージの未接続（`storages.status = 'offline'`）とファイルの存在状態（`files.presence`）を別軸で管理する。
- 存在確認日時（`last_seen_at`）と内容検証日時（`last_verified_at`）を分離する。

```sql
CREATE TABLE IF NOT EXISTS files (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    storage_id          TEXT NOT NULL REFERENCES storages(id),
    rel_path            TEXT NOT NULL,  -- スラッシュ正規化した相対パス (例: '2026/2026_11_24/100EOSR5/IMG_0001.CR3')
    file_name           TEXT NOT NULL,
    file_stem           TEXT NOT NULL,
    ext                 TEXT NOT NULL,  -- 小文字 (例: '.cr3')
    byte_size           INTEGER NOT NULL,
    mtime_ns            INTEGER NOT NULL,
    ctime_ns            INTEGER,
    content_id          INTEGER REFERENCES contents(id),
    asset_id            INTEGER REFERENCES assets(id),
    role                TEXT NOT NULL DEFAULT 'original', -- 'original' | 'backup' | 'quarantined' | 'exported' | 'sidecar'
    presence            TEXT NOT NULL DEFAULT 'present',  -- 'present' | 'missing' | 'corrupted'
    last_seen_scan_id   INTEGER REFERENCES scan_runs(id),
    last_seen_at        TEXT,           -- (v2) 最後にファイル存在を確認した日時
    last_verified_at    TEXT,           -- (v2) 最後にハッシュ整合性を検証した日時
    created_at          TEXT NOT NULL,
    updated_at          TEXT NOT NULL,
    UNIQUE(storage_id, rel_path)
);
```

### 3.10 `operation_journal` (v4 / Phase 2)
コピー・取り込み・移動・隔離・復元・整合性検証の監査ログ兼クラッシュリカバリ用状態遷移テーブル。

```sql
CREATE TABLE IF NOT EXISTS operation_journal (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    op_group_id     TEXT NOT NULL,
    op_type         TEXT NOT NULL,     -- 'copy' | 'ingest' | 'move' | 'quarantine' | 'restore' | 'verify'
    state           TEXT NOT NULL,     -- 'planned' | 'copied' | 'verified' | 'committed' | 'failed' | 'rolled_back'
    host_id         TEXT REFERENCES hosts(id),
    asset_id        INTEGER REFERENCES assets(id),
    file_id         INTEGER REFERENCES files(id),
    src_storage_id  TEXT REFERENCES storages(id),
    src_rel_path    TEXT,
    dst_storage_id  TEXT REFERENCES storages(id),
    dst_rel_path    TEXT,
    expected_algo   TEXT,
    expected_hash   TEXT,
    actual_hash     TEXT,
    byte_size       INTEGER,
    error_message   TEXT,
    created_at      TEXT NOT NULL,
    updated_at      TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_op_journal_group ON operation_journal(op_group_id);
CREATE INDEX IF NOT EXISTS idx_op_journal_state ON operation_journal(state, updated_at DESC);
CREATE INDEX IF NOT EXISTS idx_op_journal_type_created ON operation_journal(op_type, created_at DESC);
```

### 3.11 `quarantine_records` (v5 / Phase 2-3)
重複ファイルの安全な隔離元・隔離先・復元用メタデータ（`Asset ID` 完全維持）。

```sql
CREATE TABLE IF NOT EXISTS quarantine_records (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    file_id         INTEGER NOT NULL REFERENCES files(id),
    asset_id        INTEGER REFERENCES assets(id),
    content_id      INTEGER NOT NULL REFERENCES contents(id),
    orig_storage_id TEXT NOT NULL REFERENCES storages(id),
    orig_rel_path   TEXT NOT NULL,
    orig_role       TEXT NOT NULL,
    quarantine_path TEXT NOT NULL,
    hash_algo       TEXT NOT NULL,
    hash_hex        TEXT NOT NULL,
    byte_size       INTEGER NOT NULL,
    reason          TEXT NOT NULL,
    status          TEXT NOT NULL DEFAULT 'quarantined', -- 'quarantined' | 'restored' | 'trashed'
    quarantined_at  TEXT NOT NULL,
    restored_at     TEXT
);

CREATE INDEX IF NOT EXISTS idx_quarantine_status ON quarantine_records(status, quarantined_at DESC);
CREATE INDEX IF NOT EXISTS idx_quarantine_file_id ON quarantine_records(file_id);
```

### 3.12 `trash_records` (v9)
同一ボリューム内ゴミ箱（`<storage_root>/.wing-photovault-trash/`）へ移動したファイルの復元・隔離戻し・保持期限管理・完全削除用メタデータ。

```sql
CREATE TABLE IF NOT EXISTS trash_records (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    file_id         INTEGER REFERENCES files(id) ON DELETE SET NULL,
    asset_id        INTEGER REFERENCES assets(id) ON DELETE SET NULL,
    content_id      INTEGER REFERENCES contents(id) ON DELETE SET NULL,
    orig_storage_id TEXT NOT NULL REFERENCES storages(id),
    orig_rel_path   TEXT NOT NULL,
    orig_role       TEXT NOT NULL,
    trash_path      TEXT NOT NULL,
    hash_algo       TEXT NOT NULL,
    hash_hex        TEXT NOT NULL,
    byte_size       INTEGER NOT NULL,
    reason          TEXT NOT NULL,
    is_last_copy    INTEGER NOT NULL DEFAULT 0,
    status          TEXT NOT NULL DEFAULT 'trashed', -- 'trashed' | 'restored' | 'quarantined' | 'deleted'
    trashed_at      TEXT NOT NULL,
    expires_at      TEXT,
    restored_at     TEXT,
    deleted_at      TEXT
);

CREATE INDEX IF NOT EXISTS idx_trash_status ON trash_records(status, trashed_at DESC);
CREATE INDEX IF NOT EXISTS idx_trash_expires ON trash_records(status, expires_at);
CREATE INDEX IF NOT EXISTS idx_trash_file_id ON trash_records(file_id);
```

### 3.13 `catalog_meta` と `summary_cache` (v7)

`catalog_generation` と同じ世代の集計を再利用する。Phase 5 の A1 ではストレージの確認日時だけが変わっても世代を進めず、status と stats の読み出し時に最新の確認日時を反映する。

[A2](../../benchmarks/a2-summary-dependencies.md)では、変更内容に依存しない集計に限り、直前の有効世代から新世代へ `summary_cache.generation` を進める。保存データの変更と同じトランザクションで実施し、引き継いだ行の `computed_at` は元の計算日時を保つ。再計算結果の保存時は共通の `catalog_generation` を再確認する。世代用の列・テーブルの追加はない。

```sql
CREATE TABLE IF NOT EXISTS catalog_meta (
    key         TEXT PRIMARY KEY,
    value       TEXT NOT NULL,
    updated_at  TEXT NOT NULL
);

INSERT OR IGNORE INTO catalog_meta (key, value, updated_at)
VALUES ('catalog_generation', '1', datetime('now'));

CREATE TABLE IF NOT EXISTS summary_cache (
    cache_key    TEXT PRIMARY KEY,
    generation   INTEGER NOT NULL,
    payload_json TEXT NOT NULL,
    computed_at  TEXT NOT NULL
);
```

## 4. 検索・集計用インデックス

```sql
CREATE INDEX IF NOT EXISTS idx_files_storage_presence ON files(storage_id, presence);
CREATE INDEX IF NOT EXISTS idx_files_content_id ON files(content_id);
CREATE INDEX IF NOT EXISTS idx_files_asset_id ON files(asset_id);
CREATE INDEX IF NOT EXISTS idx_files_stem_ext ON files(file_stem, ext);
CREATE INDEX IF NOT EXISTS idx_contents_size ON contents(byte_size);
CREATE INDEX IF NOT EXISTS idx_contents_format ON contents(format);
CREATE INDEX IF NOT EXISTS idx_assets_captured_at ON assets(captured_at);
CREATE INDEX IF NOT EXISTS idx_assets_camera_lens ON assets(camera_model, lens_model);
CREATE INDEX IF NOT EXISTS idx_assets_rating_pick ON assets(rating, pick_status);
CREATE UNIQUE INDEX IF NOT EXISTS idx_assets_public_id ON assets(public_id);
-- (v2) キーセットページング・検証タスク用
CREATE INDEX IF NOT EXISTS idx_assets_captured_id ON assets(captured_at DESC, id ASC);
CREATE INDEX IF NOT EXISTS idx_files_last_verified ON files(storage_id, last_verified_at);
-- (v3) サイドカー親検索・RAW+JPEG 統合用複合インデックス
CREATE INDEX IF NOT EXISTS idx_files_storage_presence_stem ON files(storage_id, presence, file_stem);
```

```sql
-- v7 / v8
CREATE INDEX IF NOT EXISTS idx_files_presence_content_storage ON files(presence, content_id, storage_id);
CREATE INDEX IF NOT EXISTS idx_files_presence_rel_path_storage_content ON files(presence, rel_path, storage_id, content_id);
```

[A4](../../benchmarks/a4-index-review.md)で比較した索引はすべて維持した。[A5](../../benchmarks/a5-find.md)の日時順検索は撮影日時の索引を利用し、ファイルの結合に `idx_files_asset_id` を明示する。A1・A5 に伴うマイグレーションはない。

## 5. 将来のテーブル候補（未実装）

[ロードマップ](../../ROADMAP.md)に沿った候補。Phase 5 の検索専用テーブル（B3）は採否未定。採用時の版番号は別途決める。

- `background_jobs`（Proposed / Phase 6 / 版番号未定: 非同期バックグラウンド実行・同一ストレージ直列キューイング・キュー上限制御・`pause`/`resume`/`cancel`・OS 再起動時自動再開用のジョブ管理テーブル。主なカラム: `id`, `host_id`, `pid`, `op_type`, `args_json`, `target_storages_json`, `state` (`queued`/`running`/`paused`/`completed`/`failed`/`cancelled`/`interrupted`), `requested_state` (`pause`/`cancel`), `resume_policy` (`auto`/`manual`), `progress_done`, `progress_total`, `bytes_done`, `speed_mbps`, `log_path`, `error_message`, `created_at`, `started_at`, `updated_at`, `finished_at`）
- `file_move_history`（時期未定: 物理パス移動履歴 — Lightroom 等の外部アプリ参照復旧支援）
- `folder_pins`（時期未定: フォルダ単位の自動移動除外 Pin）
- `thumbnails`（Phase 7: ローカル SSD 上の永続縮小サムネイル管理）
- `burst_groups` / `tags` / `asset_tags`（Phase 7: 連写グループ・タグ管理）
- `gphotos_uploads`（Phase 8: Google フォト送信履歴）
