# WING PhotoVault — 開発ステータス・引き継ぎメモ

- Last Updated: 2026-12-10
- Current Phase: **Phase 5 開始（Phase 1〜4.5 完了済み・`main` 直接 push 禁止／PR 必須運用へ移行）**（Phase 定義は [docs/WING-PhotoVault-spec.md](WING-PhotoVault-spec.md) 第 15 節と同期）
- Branch: `main`（ワークスペース 82 テスト＋実画像コーパス E2E 1 本＋UI 7 テスト全合格 / `cargo clippy --workspace --all-targets -- -D warnings` ＆ UI clippy 警告 0 / Schema v10 / `Ikaros` Windows・`eagle.local` FreeBSD 実データ検証済み）

> 別マシン（メイン PC `Ikaros`、FreeBSD NAS `eagle` 等）で作業を引き継ぐ際は、`git pull` のあと [AGENTS.md](../AGENTS.md)・[GEMINI.md](../GEMINI.md) と本書を読んでから進めてください。
> ユーザー目線の段階的導入ガイドは [docs/ARCHITECTURE_AND_GUIDE.md](ARCHITECTURE_AND_GUIDE.md)、AI 運用プレイブックは [docs/AI_OPERATOR_GUIDE.md](AI_OPERATOR_GUIDE.md) を参照してください。
>
> **UX・応答性の基本姿勢**: **「遅い」「待たされる」「今何をしているか分からない」「どこまで進んだか分からない」を徹底的に排除する。**（全 CLI / UI で即時応答・事前集計／キャッシュ・`stderr` 進捗／スピナー・件数／速度／ETA 表示・長時間処理の非同期バックグラウンド化を基本方針とする）

---

## 1. 実装済み機能（Phase 1〜3 完了済み）

### Core (`crates/wing-photovault-core`)
- 複数ストレージ定義（`[[storages]]`）：`media`（`nvme`/`ssd`/`hdd`/`nas`/`removable`）、`tier`（`inbox`/`hot`/`warm`/`archive`/`backup`/`quarantine`）、`priority`（省略時は `tier`×`media` から自動算出、`Hot+NVMe=100` > `Warm+SSD=65` > `Archive+HDD=30`）、`io_workers`（ストレージ個別の I/O 並列度オーバーライド）、`access_mode`（`managed`/`read_only`）、`backup_mode`（`none`/`managed`/`external`）、`failure_domain`、`volume_id`、`exclude_paths`、`nvme_io_workers` 分離対応、`[general].lang`（`auto`/`en`/`ja`・`jp`）
- Fail Closed 設定検証（`backup_mode = "external"` は `access_mode = "read_only"` を必須強制、`io_workers = 0` や不正な `lang` を拒否）
- `platform.rs` / `config_edit.rs`（OS 別ドライブ／マウント候補検出、`toml_edit` による既存コメント・`[exif.lens_aliases]` 保持の差分編集、`.bak` 退避＋検証失敗時自動ロールバック）
- ストリーミング BLAKE3 / SHA-256 ハッシュ＋部分ハッシュ（32-bit 安全 `u64`）＋conflict 時の `src`/`dst` サイズ・解像度（EXIF＋JPEG SOF）・mtime 自動比較
- ハイブリッド EXIF 解析（`MetadataSession`）:
  - **高速 Rust ネイティブ**: JPEG / CR2 / Canon CR3（ISOBMFF `moov -> uuid -> CMT1/CMT2` 直接走査、画像本体スキップ）＋ CRW 同伴 `.THM` ネイティブ読み取り
  - **常駐 ExifTool（`-stay_open True`）**: `backend = "auto"` 時、CRW・動画（MP4/MOV）・HEIF、旧型 CR2、および `LensModel` 欠落の Canon EOS CR3/JPEG のみ自動フォールバック（コンデジ・スマホ JPEG は除外、静止画 ISOBMFF のダミー `Duration` は自動除外）。`[exif.lens_aliases]` による表記正規化対応
- DB レス軽量マニフェスト出力エンジン（`manifest_emit.rs`）＋マニフェスト入力検証（`ScanManifestRecord::validate`: `..` パストラバーサル・不正ハッシュ拒否）
- スキャナで macOS AppleDouble リソースフォーク（`._*`）を自動除外

### 軽量 NAS エージェント (`crates/wing-photovault-agent` / バイナリ名 `wingpv-agent`)
- SQLite / ExifTool を一切使わない **C 依存ゼロの純 Rust 静的バイナリ**（`armv7-unknown-linux-musleabihf` で約 1.61 MB）
- 低メモリ 32bit ARM NAS（ASUSTOR Linux 3.10.70 / 512 MB RAM 等）上でローカル高速読み取りし、BLAKE3 ハッシュ＋ネイティブ EXIF 付き JSONL マニフェストを SSH 経由で `stdout` ストリーミング出力（`--native-exif`, `--cooldown-every`, `--cooldown-secs`, `--max-files` 対応）

### DB (`crates/wing-photovault-db`)
- SQLite WAL（`rusqlite` bundled）＋前方マイグレーション（**Schema v6** 適用済み）
  - v1: `storages`, `assets`, `contents`, `content_metadata`, `scan_runs`, `files`
  - v2: `hosts`, `storage_mounts`, `storages` 権限/状態/障害ドメイン、`assets.public_id`（UUIDv7）、`files.last_seen_at` / `last_verified_at`、ストレージ状態（`online`/`offline`/`failed`/`retired`）とファイル存在状態（`present`/`missing`/`corrupted`）の完全分離
  - v3: `idx_files_storage_presence_stem(storage_id, presence, file_stem)` 複合インデックス（大規模ストレージでのサイドカー親 Asset 検索・RAW+JPEG 統合を O(log N) 化）
  - v4: `operation_journal` テーブル（コピー・取り込み・バックアップ・移動・隔離・復元・整合性検証の監査ログ兼クラッシュリカバリ用状態遷移テーブル）
  - v5: `quarantine_records` テーブル（重複隔離元・隔離先・復元用メタデータ、Asset ID 維持復元対応）
  - v6: `storages.priority` カラム（重複 `keep` 選定・`sync-backup` ＆ `find --copy-to` 読み出し元選定の優先度ソート対応）
- 差分スキャン（未変更ファイルは `last_seen_at` のみ更新し `last_verified_at` を保持）
- RAW + JPEG 論理 Asset 統合（同一フォルダ＋兄弟 `RAW/`・`JPEG/` フォルダ対応、曖昧時は非統合）
- サイドカー認識・親 Asset 自動紐付け（`.xmp`, `.thm`, 二重拡張子 `.CR3.xmp` 対応、`FileRole::Sidecar`、偽 Asset 非生成・曖昧時 Fail Closed）＋動画（MP4/MOV/AVI）メタデータ対応
- 3-2-1 複数障害ドメイン集計（`backed_up_2plus_domains` / `by_backup_domain`）および Managed Backup 未同期候補抽出（`select_sync_backup_candidates`）

### CLI (`crates/wing-photovault-cli` / バイナリ名 `wingpv`)
- **基本タスクコマンド（ユーザーフレンドリー層・`--help` 既定表示）**:
  - `setup`（対話式設定ウィザード: ドライブ検出＋用途選択から `[[storages]]` 自動生成、`toml_edit` による既存コメント・`lens_aliases` 保持の差分編集、`.bak` 退避＋検証失敗時自動ロールバック）
  - `check`（1 画面ヘルスチェック: ストレージ状態・バックアップ達成率・ストレージ別未バックアップ内訳・`missing` / `failed` / 未完了ジャーナル・おすすめの次の操作、`--format json` で UI ダッシュボード連携対応）
  - `import <CARD>`（`ingest` 簡略版: オンライン最優先 `hot` ストレージ自動選択＋`--preserve-camera-dir` 既定＋dry-run 確認付き）
  - `backup`（`sync-backup` 簡略版: 全オンライン Managed Backup へ dry-run 確認付き一括同期、`--yes` / `--to` / `--from` 対応）
  - `find`（キーセットページング、`--presence present|missing|corrupted|all`, `--role`, `--asset-id`, `--unbacked`, `--copy-to`＋`--with-companions`）
  - **日英ヘルプ統一 ＆ `--help-expert`**: `--lang <auto|en|ja>` / `[general].lang` で全 23 サブコマンド・全オプションの説明を日英統一（翻訳漏れ自動検出テスト付き）。通常 `--help` は基本 5 コマンドのみ表示し、`--help-expert` で上級者・スクリプト向け全コマンドを表示。
- **上級者・運用コマンド（`--help-expert` で表示、直接実行は従来どおり互換）**:
  - `init` / `scan`（3 ステージ有界キュー・ストリーミングパイプライン、`PauseGate` クールダウン、`--storage`, `--full`, `--export-jsonl`, `--cooldown-every`, `--cooldown-secs`, `--max-files`）
  - `export-manifest` / `emit-manifest` / `import-manifest`（FreeBSD NAS ローカルスキャンおよび `wingpv-agent` からの JSONL 取り込み、プログレスバー付き、`[exif.lens_aliases]` 自動適用）
  - `normalize-lenses`（再スキャン不要で既存 DB の `lens_model_raw` から `[exif.lens_aliases]` を再適用、`--dry-run` 対応）
  - `link-derivatives`（レタッチ／縮小 JPEG を元 Asset へ安全紐付け、`role = 'exported'` 付与、`--storage` / `--path-contains` / `--raw-only` / `--dry-run` 対応、DCF カメラ連番不一致ガード＆`operation_journal`/`quarantine_records` FK 自動付け替え対応）
  - `prune-missing`（確認済みの不要な `presence = 'missing'` レコードを DB から安全削除＋孤児 asset/content 掃除、`--storage` / `--path-contains` / `--show <N>` / `--dry-run` 対応、実ファイル非操作）
  - `verify` / `journal` / `recover`（Phase 2-1: 実体ファイルのハッシュ再計算によるサイレントビットロット・欠損・外部変更検知、異常の `operation_journal` 記録と `journal [--state failed] [--incomplete]` 閲覧、`recover [--cleanup-tmp] [--dry-run]` による未完了ジャーナル安全解消＆中断一時ファイル `.wingpv-copy-*.tmp` の `read_only`・経過時間ガード付き掃除）
  - `ingest` & `volume_id` 本人確認（Phase 2-2: 2 段階 `partial_hash` プリフィルタ＋`io_workers` 並列 1 パス検証コピー＋`MB/s`/`ETA` 表示＋逐次バッチ DB 登録、`--subdir` / `--preserve-camera-dir` / `--dry-run` 対応）
  - `quarantine` / `restore`（Phase 2-3: 管理対象ストレージの重複ファイルを安全隔離・元パス＆元 Asset ID 維持復元、`--dry-run` 対応）
  - `sync-backup`（`io_workers` 並列化＋100 件逐次バッチ DB/ジャーナル登録＋`MB/s`/`ETA` 表示＋conflict 時の `src`/`dst` 縦揃え詳細表示、`External Backup`・`read_only` は Fail Closed 拒否、`--dry-run`・完全冪等）
  - `status` / `stats`（デフォルトはコアサマリーのみ、`--by-domain` / `--by-format` / `--by-camera` / `--by-lens` / `--all` / `--percent` / `--by-year` / `--gear-history` / `--cost-per-shot` / `--split-extenders` / `--focal-dist` / `--focal-35mm` / `--year`/`--camera`/`--lens` / `--export-timeline-svg` / 3-2-1 複数障害ドメイン集計 / `--coverage` / `--export-coverage-svg` / `--coverage-by-bytes`）/ `duplicates` / `benchmark`

### デスクトップ UI (`tools/wingpv-mini-ui` / バイナリ名 `wingpv-mini-ui`)
- Rust (`egui` / `eframe` + `rfd` + `serde_json`) による単体実行 `.exe` ツール（ヘッドレス FreeBSD ビルドに影響しないようワークスペース `exclude` で分離しつつ、`wing-photovault-core` の型・`config_edit.rs`・`platform.rs`・Fail Closed 検証を共有。SQLite DB は直接開かず全操作を `wingpv` CLI 経由で実行）
- **ホーム（ダッシュボード）**: `wingpv check --format json` をバックグラウンド取得し、総アセット／容量・バックアップ達成率（プログレスバー＋2+ 障害ドメイン率）・未バックアップ内訳・注意項目・ストレージ一覧・おすすめの次の操作をワンクリック表示
- **初回起動・設定ウィザード（＋詳細エディタ）**: `platform::detect_candidate_drives` によるドライブ検出＋`StoragePurpose` 5 択から `config_edit::save_config_safely` でコメント保持・`.bak` 自動退避・再検証ロールバック付きで `wing-photovault.toml` を作成・差分編集（詳細エディタで全項目・`[exif.lens_aliases]` も編集可能）
- **タスク画面（すべて「プレビュー（`--dry-run`）→ 確認 → 実行」の 2 段階安全ガード統一）**:
  - **カード取り込み**（`import` / 詳細 `ingest`）
  - **バックアップ**（`backup` / 詳細 `sync-backup`、`external` 読取専用保護明示）
  - **検索・書き出し**（`find` ＋ `--copy-to`）
  - **整理・保守**（重複検出・`quarantine`・`restore` / `link-derivatives` / `prune-missing` / `normalize-lenses` / `verify`）
- **上級者向け**: 従来の `init` / `scan` / `status` / `stats` / `journal` / `export-manifest` / `import-manifest` 実行とリアルタイム出力・中断を格下げ集約

### ユーザー・AI 向けドキュメント
- [AGENTS.md](../AGENTS.md): リポジトリ共通入口（本体開発 vs 写真ライブラリ運用のルーティング）
- [docs/ARCHITECTURE_AND_GUIDE.md](ARCHITECTURE_AND_GUIDE.md): 3 段階導入ガイド（ライト導入 → Hot/Warm/Archive HDD → マルチ NAS 3-2-1）＋ OS/NAS 環境パターン別マトリクス
- [docs/AI_OPERATOR_GUIDE.md](AI_OPERATOR_GUIDE.md) & [docs/templates/USER_VAULT_AGENTS.md](templates/USER_VAULT_AGENTS.md): 日英併記 AI オペレータ規約＆ユーザー環境配置用テンプレート

---

## 2. 実データでの確認済みベンチマーク・検証結果

- **NVMe SSD（Windows / Canon EOS R5m2: CR3 + JPEG）**:
  - 200 ファイル / 8.11 GB: コールド BLAKE3 **3,540 MB/s**、ウォーム BLAKE3 **36.2 GB/s**
  - Native CR3 EXIF: **92,000〜97,000 files/s**
  - 322 ファイル / 13.73 GB 初回フルスキャン（DB 登録込み）: **1.08〜2.83 秒**、2回目差分スキャン: **2 ms**
- **FreeBSD NAS（`eagle.local` / 24 年分実写真データ）**:
  - **401,381 ファイル / 8.94 TB / 206,381 論理アセット** のフルスキャン・DB 構築完了
  - `link-derivatives` 実適用: **4,577 アセット（4,846 ファイル）** のレタッチ書き出し JPEG を元アセットへ安全統合（210,958 → 206,381 Assets）
  - 35mm 換算焦点距離解析: 全アセットの **99.99%** を自動解決
  - `verify --dry-run --limit 5`: 145.32 MB を 1.85 秒で全件 `ok` 確認
- **ASUSTOR 32bit ARM NAS（`saturn.local` / Linux 3.10.70 `armv7l` / 512 MB RAM / ExifTool なし）**:
  - 静的クロスコンパイルした `wingpv-agent`（1.61 MB）を `/volume1/Public/Photo` の実データ 100 件（3.13 GB、EOS R5 CR3 + JPEG）で実行: **34.43 秒（約 90.9 MB/s）**・エラー 0 件・ネイティブ EXIF 全抽出
  - SSH ストリームで `eagle` の 401,381 件 DB コピーへ `import-manifest` 照合: **100/100 件すべて既存 Asset ＆ BLAKE3 ハッシュとビット単位で完全一致**、`2+ Backup Domains` 集計および `sync-backup` の Fail Closed 拒否を確認

---

## 3. 進行中・次のタスク候補（spec 第 15 節の Phase 4〜7 に整合）

### 実運用稼働状況（Phase 1〜3 β 運用中）
- `Ikaros`（NVMe `ssd_hot_j/g/i` + SATA `ssd_warm_d/e` + HDD `hdd_archive_f` + `eagle` Managed Backup）で **220,451 アセット / 420,019 コンテンツ / 9.32 TB** の実データ管理稼働済み（CFexpress 286.11 GB を ~550 MB/s で実取り込み、`eagle` への `sync-backup` 実稼働・`io_workers = 4`）。
- `saturn.local`（`/volume1/Public/Photo` 約 8.2 TB）の `wingpv-agent` フルスキャン完走＆`import-manifest` 取り込み完了。築城基地航空祭（5,663 枚）の `Ikaros` SSD `ingest` → `eagle` Managed Backup → 翌朝 `eagle` cron `rsync` で `saturn` 複製まで 3-2-1 実運用サイクルを一巡達成。

### Phase 4: 本番運用基盤・応答性・階層移動（完了・実データ検証中）
1. **✅ 本番／開発分離・アップデートインストーラ＆ DB スナップショット（Step 4-1 完了）**:
   - 標準設定探索順（`--config` ＞ `WINGPV_CONFIG` ＞ `./wing-photovault.toml` ＞ 本番標準配置 `%LOCALAPPDATA%\WING-PhotoVault\config\` / `~/.config/wing-photovault/`）を Core / CLI / UI 共通で実装。
   - `wingpv db-backup [OUT.db] [--keep N] [--mirror] [--mirror-storage ID] [--dry-run]`（SQLite `VACUUM INTO`＋`PRAGMA integrity_check`＋世代ローテーション＋別障害ドメイン `<root>/.wing-photovault-meta/` 自動ミラー、`read_only`/`external` Fail Closed 拒否＆スキャナ自動除外）および `wingpv db-restore <SNAP.db> [--to ...] [--config-from ...] [--dry-run]`（整合性事前検証＋BLAKE3 検証コピー＋旧 DB 自動退避）を実装。
   - アップデート／インストールスクリプト（`scripts/install-windows.ps1` / `scripts/install-unix.sh`：起動中確認 → 自動 `db-backup` → release ビルド＆配置 → ユーザー `PATH`・スタートメニュー登録 → 疎通確認）を追加。
2. **✅ 応答速度改善＆「読み込み中」フィードバック（Step 4-2 完了）**:
   - **Schema v7**（`catalog_meta` の単調増加 `catalog_generation`、`summary_cache`、カバリングインデックス `idx_files_presence_content_storage(presence, content_id, storage_id)`）を追加。
   - DB 変更系コマンド（`scan` / `ingest` / `sync-backup` / `import-manifest` / `normalize-lenses` / `link-derivatives` / `prune-missing`）完了時に標準サマリー（`status`・`coverage`・`stats:default`）を事前集計キャッシュし、すべてのカタログ変更で `catalog_generation` を自動インクリメントして古いキャッシュを自動無効化。
   - `check` / `status` / `stats`（フィルタ・`--by-year`・`--gear-history`・`--focal-dist`・`--coverage` 含む）でキャッシュヒット時は即座（数 ms）に応答し、キャッシュミス時のみ `stderr` スピナー（`stdout` の `--format json` 非汚染）を表示して計算結果をオンデマンドキャッシュへ書き戻し。`--no-cache` での強制再計算にも対応。
3. **✅ 運用ユーティリティ＆作業コピー命名（Step 4-3 完了）**:
   - ✅ **4-3a: `failed` ジャーナル診断＆解消**: `wingpv journal --state failed` に原因別の対処ヒント（オフライン→リトライ、JPEG 衝突→`link-derivatives`、同名別ファイル→リネーム、`quarantine`/`restore`・容量不足・権限エラー、すでに解消済み→`recover --resolve-failed`）と操作グループ別サマリーを自動表示。`wingpv recover --resolve-failed [--ack <SPEC>] [--ignore <SPEC>] [--reason ...] [--dry-run]`（単一・範囲 `10-20`・カンマ・`group:<op_group_id>` 指定対応）で監査ログを残したまま `resolved` / `ignored` へ遷移可能にし、`ingest`/`sync-backup` の後続成功時にも同一宛先の過去 `failed` を自動 `resolved` 化。
   - ✅ **4-3b: `sync-backup --skip-exported` / `backup --skip-exported`**（`role = 'exported'` かつ親 Asset の非 exported オリジナルが宛先バックアップ障害ドメインにバックアップ済みの場合のみ安全除外、Fail Closed）。
   - ✅ **4-3c: `wingpv delete`**（`--file-id` / `--asset-id` / `--storage`+`--path`、`--dry-run`、`read_only`/`external`/`backup` 保護、`volume_id`・シンボリックリンク検証、最後の 1 コピー時は `--allow-last-copy`＋確認語 `DELETE` 完全一致必須、`operation_journal` 記録＋DB/孤児 asset・content 掃除＋キャッシュ自動更新）。
   - ✅ **4-3d: `find --copy-to --unique-names`**（`WPV_<ASSETID>_<元ファイル名>` 形式で連番衝突を防ぎ、RAW/JPEG/XMP・`.CR3.xmp` をペアのまま維持＋現像書き出し後の `link-derivatives` で `wpv_asset_id` 100% 逆引きに対応）。
4. **✅ イベント／フォルダ単位の高速階層移動 CLI（`Hot ↔ Warm ↔ Archive`・Step 4-4 完了）**:
   - `wingpv move --from <SRC> --list-folders`（古い順のイベント／日付フォルダ一覧＋容量・バックアップ率・Pin 数表示）および `wingpv move --from <SRC> --to <DST> [--path-prefix ...] [--year ...] [--older-than-days N] [--free-gb N] [--allow-unbacked] [--include-pinned] [--workers N] [--dry-run]` を実装。
   - **安全不変条件**: `read_only`/`external`/`backup`/`quarantine` ストレージ拒否、双方の `volume_id` 検証、既定で未バックアップ＆`hot_pinned` を保護、並列検証コピー（`sync_all`＋ハッシュ検証）完了後にのみ元ファイル削除＆空フォルダ掃除、`files.storage_id`/`rel_path` 原子的更新で **Asset ID・評価・タグ・Pin を完全維持**、`operation_journal` (`move`) 記録＋キャッシュ自動更新。
5. **✅ `wingpv-agent` 増分スキャン（Step 4-5 完了）**:
   - `wingpv-agent` および `wingpv emit-manifest` に **`--state-cache <file>`**（軽量 TSV `size\tmtime_ns\trel_path` の原子的保存＆未変更スキップ、~25 MB RAM）と **`--changed-since <24h|7d|YYYY-MM-DD|RFC3339|epoch>`**（`max(ctime, mtime)` 基準・O(1) 追加メモリ 0 で `rsync` 直後の増分抽出に対応）を実装。
   - `eagle` の cron で `rsync`（`eagle` → `saturn`）直後に `wingpv-agent --changed-since 26h`（または `--state-cache`）で差分 JSONL を出力し、`Ikaros` から数秒で `import-manifest` 取り込み可能。
6. **✅ 実データ検証による運用改善（Phase 4 磨き込み）**:
   - **`link-derivatives` の確証度・根拠可視化＆絞り込み**: 確証度ランク（`high`/`medium`/`low`）・一致／欠落シグナル内訳（`By Evidence`）・段階適用フィルタ（`--min-confidence` / `--confidence` / `--evidence` / `--year` / `--from` / `--to`）・Canon 旧連番 `NNN_MMMM` 別コマ衝突ガード・`stderr` スピナーを追加。
   - **`find` 実フルパス表示**: 設定ストレージのルートと結合したネイティブ OS フルパスをテキスト出力および JSON `full_path` に表示。
   - **`recover --resolve-failed` 高速化＆進捗表示**: `has_present_content_hash_on_storage` を両テーブルのカバリングインデックス引きへ最適化＋単一トランザクションバッチ更新化（実データ 4,887 件で 10 分超 → 1 秒未満）、`stderr` スピナーを追加。
   - **`wingpv resolve-conflict`（単一＆一括解決）**: 同パス内容衝突（Picasa 縮小版 vs NAS 原本等）をエクスプローラー操作・再スキャン不要の 1 コマンドで安全解決。`--mode use-backup`（元を隔離退避して原本を検証コピー復元、一括時は既定で `src >= dst` を自動スキップ保護、`--dry-run` は隔離先未指定でもプレビュー可能）および `--mode rename-src --suffix ...`（上書き拒否付きリネーム＋DB・失敗ジャーナル即時更新）に対応（`--journal-id` / `--path` / `--path-prefix` / `--all`）。
   - **`wingpv-agent` 5 秒進捗表示＆`import-manifest -` 標準入力対応**: `wingpv-agent` の進捗を 5 秒ごとの時間ベース（`scanned`/`emitted`/`skipped`/`MB/s`）に改善し、`wingpv import-manifest -` で標準入力パイプ取り込みに対応。

### Phase 4.5: CLI v2 統一リファクタリング（Step C-1〜C-5 完了・整理継続中）
> 正式仕様・全オプション定義は **[docs/CLI-v2-reference.md](CLI-v2-reference.md)** および [docs/WING-PhotoVault-spec.md](WING-PhotoVault-spec.md) 第 8 節を参照。α/β 段階のため旧重複コマンドは互換維持せずクリーンに廃止・統合する。各ステップは独立して `cargo test --workspace` / `cargo clippy --workspace --all-targets -- -D warnings` を通過する単位で分割。

- [x] **Step C-1: `storage:path` 共通ターゲット記法・サブコマンド省略・共通オプション規約の整備**
  - `#[command(infer_subcommands = true)]` を有効化（`der`→`derivatives`, `co`→`conflict` 等、曖昧時は Fail Closed）し、安全なショートオプション（`-v`/`--version`, `-c`/`--config`, `-q`/`--quiet`, `-n`/`--dry-run`, `-l`/`--list`；`--yes` 等危険系はロングのみ）を統一。
  - `parse_storage_target` 共通ヘルパー（`hdd_archive_f:2017/...` / `hdd_archive_f:/2017/...` / `hdd_archive_f`、Windows ドライブレター衝突回避）を実装。
  - `find` の日付範囲を `--since` / `--until` へ変更＋位置引数 `[TARGET]` 対応。`scan` / `verify` / `duplicates` / `delete` / `move` に `[TARGET]` 対応を追加。
- [x] **Step C-2: 名詞ベース整理コマンド群の新設・統合（`conflict` / `derivatives` / `duplicates` / `quarantine` / `journal` / `missing`）**
  - `conflict`（既定 `-l/--list` で全衝突のストレージ組・フォルダ別集計＆一覧、`--resolve use-backup|rename`、一意ペア自動推定、旧 `resolve-conflict` 廃止）。
  - `derivatives`（既定 `-l/--list` / `--candidates` / `--link` / `--unlink`、`--since`/`--until`/`--year`/`--evidence`/`--min-confidence`、旧 `link-derivatives` 廃止）。
  - `duplicates`（既定 `-l/--list` で重複検出、`--quarantine` / `--quarantine-dir` で冗長コピーを安全に隔離ボックスへ移動）。
  - `quarantine`（既定 `-l/--list` で隔離ボックス一覧、`--restore <ID>` / `--restore-all` で復元、旧 `restore` 廃止）。
  - `journal`（既定 `-l/--list` / `--recover` / `--resolve-failed` / `--ack` / `--ignore` / `--cleanup-tmp`、旧 `recover` 廃止）。
  - `missing`（既定 `-l/--list` / `--prune`、`--limit` 統一、旧 `prune-missing` 廃止）。
- [x] **Step C-3: 日常コマンドの重複解消（`import` / `backup`）**
  - `ingest` の詳細オプション（`--layout`, `--event`, `--no-camera-dir`, `--no-sidecars`, `--workers`）を `import` へ統合し、`ingest` を廃止。
  - `sync-backup` の詳細オプション（`--no-sidecars`, `--limit`, `--cooldown-every`, `--cooldown-secs`）を `backup` へ統合し、`sync-backup` を廃止。
- [x] **Step C-4: `stats` の 3 サブコマンド分割（`storage` / `gear` / `photos`）**
  - `stats`（全体サマリー）、`stats storage`（ドメイン・フォーマット・網羅・`--coverage-metric`・`--export-svg`）、`stats gear`（カメラ・レンズ・`--history`・`--cost`・`--split-extenders`・`--export-svg`）、`stats photos`（`--by-year`・`--focal`・`--35mm`）。
  - 共通フィルタ（`--percent`, `--year`, `--camera`, `--lens`, `--no-cache`）は `global = true` でサブコマンド前後どちらでも指定可能、かつ `stats s/g/p` の短縮推論およびネスト日本語ヘルプに対応。
- [x] **Step C-5: 保守サブコマンド集約（`db` / `manifest`）＆ Mini UI・ドキュメント同期**
  - `db`（`init`/`status`/`backup`/`restore`/`normalize-lenses`）と `manifest`（`export`/`emit`/`import`）へ集約し旧フラットコマンドを廃止（`wingpv im` 短縮も一意化）。
  - `tools/wingpv-mini-ui` の CLI 呼び出し、`crates/wing-photovault-cli/src/ux.rs` ネスト日本語ヘルプ、`tests/cli_e2e.rs`、全ドキュメント・インストーラー（`v0.2.0`）を同期更新。
  - Codex レビュー P1/P2 全 6 件（`journal` 個別アクション分離、`storage:path` 境界付き前方一致統一、`missing --prune --limit` 実削除上限、`find --limit 0` 無制限化、`import`/`backup --format json` 単一 JSON 出力、Mini UI ストレージ未指定時 `--path-contains` 保持）を回帰テスト付きで修正済み。

### Phase 4.5 続き: CLI v2 整理・UX・性能ブラッシュアップ（バッチ1〜4 完了・追加試用フィードバック）
- [x] **`import` / `backup` の即実行化（不要な事前プレビュー二重走査・`y/N` 確認の廃止）**:
  - `import` / `backup` は非破壊・追加のみ（上書き禁止・読取専用絶対保護・重複スキップ）のため、`-n`（`--dry-run`）なしなら事前プレビュー二重走査・`y/N` 確認なしで即コピー／同期を開始する（特に `import` のカード二重読み込み待ちを解消）。確認したいときだけ `-n` を使用し、`--yes` はスクリプト互換のため残してノーオペとする。
  - 一方、既存データの移動・置換・復元・削除を伴う操作（`move` / `conflict --resolve` / `trash` / `quarantine --trash/--restore` / `backup --restore`）は従来どおり `y/N` 確認付き（`--yes` で省略可）を維持する。
- [x] **廃止コマンド名の残存メッセージ・ヒント・Mini UI ラベル一掃**:
  - DB 内部の履歴値（`operation_journal.op_type` / `scan_runs.mode` 等）は互換維持しつつ、ユーザーに見える出力（プログレスバー・サマリー行・エラー／ヒント文言・Mini UI ラベルおよび `check` 推奨操作の遷移判定）に残っている旧コマンド名（`ingest` / `sync-backup` / `recover` / `resolve-conflict` / `link-derivatives` / `prune-missing` / `wingpv init` / `export-manifest` / `import-manifest`）をすべて現行 CLI v2 名へ統一済み。
- [x] **`wingpv check` のフェーズ別スピナー表示**:
  - `check` 全体を通して「カタログ状態を確認中...」→「カタログ統計／バックアップ網羅を集計中...」→「操作ジャーナルの状態を確認中...」→「ストレージ接続を確認中 (<ID>)...」と処理内容を切り替えながら最後まで `stderr` スピナーを表示するよう改善。
- [x] **`conflict` の高速化＋`stderr` スピナー追加**:
  - 1.06 GB 規模の本番 DB で `wingpv conflict` が無表示のまま長時間応答しない問題を解消。
  - Migration v8 にてカバリングインデックス `idx_files_presence_rel_path_storage_content(presence, rel_path, storage_id, content_id)` を追加し、`list_all_managed_conflicts` / `list_same_path_conflicts` を `GROUP BY rel_path HAVING MIN(content_id) != MAX(content_id)` の単一スキャン CTE へ最適化（`EXPLAIN QUERY PLAN` で一時 B-tree なしの Covering Index スキャンを回帰テストで検証）＋ `stderr` スピナー表示を追加済み。
- [x] **`duplicates` の集計中 `stderr` スピナー追加**:
  - 大規模 DB での待ち時間中にだんまりにならないよう `cmd_duplicates` に `stderr` スピナー（「重複ファイルグループを集計中...」）を追加済み。
- [x] **`derivatives --list` の 2 段グループ表示化（親原本パス＋派生パスの可視化）**:
  - `duplicates` と同様の 2 段グループ形式（`[original]` 原本パス＋`[exported]` 派生パス、バックアップコピー数は `[+N copies]` 集約、`--limit` はアセットグループ数基準、`stderr` スピナー付き）へ刷新済み。
- [x] **`trash` サブコマンド新設・`delete` 廃止・`quarantine --trash` 追加**:
  - **2 箱分離方針**: `quarantine`（確認待ち隔離ボックス）と `trash`（不要確定ゴミ箱）の 2 箱運用を実装し、直接物理削除の旧 `delete` サブコマンドを廃止済み。
  - **実体配置**: 各管理ストレージ直下の隠しフォルダ `<storage_root>/.wing-photovault-trash/` へ同一ボリューム内 O(1) リネーム移動（スキャナ自動除外、異ボリューム時のみ検証コピー＋元削除フォールバック）。
  - **保持期限・通知**: `[trash].retention_days = 90`（`0` で期限なし）・`auto_clean = false` を `Config` に追加し、`wingpv trash` (`-l`) / `wingpv check` で期限超過件数・容量を通知、`wingpv trash --clean` / `--clean --expired` で削除可能。
  - **安全ガード＆操作**: 最後の 1 コピーは投入時（`--put` / `quarantine --trash`）に `--allow-last-copy` ガード＋警告を行い、投入済みアイテムは `--clean` / `--delete <SPEC>` で素直に完全削除＋孤児 `assets`/`contents` 掃除。DB `trash_records`（Schema v9）＋ `operation_journal` 監査記録を実装済み。
- [x] **`quarantine` の統一感向上（`trash` と合わせて整備）**:
  - `quarantine --restore <SPEC>` / `--trash <SPEC>` を単一・範囲 `1-5`・カンマ指定に対応させ、`--trash-all` を追加済み。
  - `tier = "quarantine"` ストレージ未設定時は、各管理ストレージ直下の隠しフォルダ `.wing-photovault-quarantine/` へ同一ボリューム内 O(1) リネーム退避するフォールバックを追加（スキャナ自動除外）。
- [x] **複数 NAS 容量分割バックアップ（`backup_domain`）・満杯凍結（`sealed`）・空き容量下限ガード（`min_free_gb`）**:
  - `[[storages]]`（`StorageConfig`）に `backup_domain`（Schema v10 `storages.backup_domain`、`failure_domain` と独立・省略時は `failure_domain` へフォールバック）・`sealed`（満杯凍結）・`min_free_gb`（空き容量下限ガード＆同ドメイン内次ストレージへの自動切替、`platform::available_disk_bytes` 実装）を追加済み。
  - 同一 `backup_domain` 内のいずれかにコピーがあればバックアップ済みと判定し、`NAS1`（過去分・凍結）＋`NAS2`（新着分）のように複数 NAS へ容量分割しても重複コピーせず、`check` / `stats` も正確に集計。
- [x] **`backup [TARGET]`（フォルダ単位優先バックアップ）＆ `backup --restore <BACKUP[:path]> --to <DST>`（災害・故障時の本復元）**:
  - `backup` で `storage:path` による特定イベントフォルダの優先バックアップに対応済み。
  - 媒体故障・誤削除時に、バックアップストレージから管理ストレージへ元パス構造・Asset ID 維持のままハッシュ検証コピー復元＆DB 登録する `--restore` を実装済み（バックアップ側は非破壊、`-n` プレビュー・`y/N` 確認対応）。
- [x] **`conflict` の破損診断（`--diagnose` / DB ヒント強化）＆ `--resolve quarantine` / `--resolve trash` / `--only-corrupt` 追加**:
  - **通常一覧の DB ヒント強化**: 他ストレージとのハッシュ一致数（多数決 `copies=XvY`）、正確なバイト数差（`same-bytes` / `±B`）、片方のみ EXIF 欠損タグ（`[src:EXIF欠損]`）を表示済み。
  - **精密診断 `wingpv conflict [TARGET] --diagnose`**: 共通診断コア（`wing-photovault-core::diagnose`）で両側の実ファイルを読み取り専用検査し、先頭不一致オフセットと総合判定（`SRC CORRUPT` / `BAK CORRUPT` / `BOTH CORRUPT` / `RESIZED/SHRUNK` / `BOTH VALID (DIFF)` / `OFFLINE/MISSING`）＆推奨コマンドを表示済み。
  - **`--resolve <MODE>` 拡張**: `use-backup` / `rename` に加え、`src` 側をそのまま隔離またはゴミ箱送りにする **`quarantine`** / **`trash`**（`LAST COPY` 時は `--allow-last-copy` ガード＋確認付き、バックアップ側非破壊）および `SRC CORRUPT` 判定のみに絞る **`--only-corrupt`** を実装済み。
- [x] **`duplicates` の `[TARGET]` (`<storage>:<path>`)・`--path` 絞り込み対応＆冗長な `--storage` 廃止**:
  - 大量の重複グループをフォルダ単位で段階的に確認・隔離できるよう、`duplicates` の `[TARGET]` を `<storage>:<path_prefix>`（境界付き前方一致）に対応させ、`--path <TEXT>`（大文字小文字無視の部分一致・ストレージ未指定でも利用可）を追加済み。
  - `--quarantine` 併用時は、指定パスに該当する重複コピーのみを隔離対象に限定（`keep` 原本の健全性検証は従来どおり全ストレージ横断で実施）。
  - `[TARGET]` と重複する冗長な `--storage` オプションを廃止済み（Mini UI 側も位置引数 `[TARGET]` 形式へ統一）。
- [x] **全コマンドの冗長オプション整理・`--path` 統一・ヘルプ微修正**:
  - 位置引数 `<STORAGE[:path]>` と重複する冗長オプションを一括廃止（`scan`/`verify`/`duplicates`/`find` の `--storage`、`backup --from`、`move --from`/`--to`/`--path-prefix`、`trash --storage`/`--path`。Mini UI 側引数ビルダーも同期済み）。
  - パス部分一致オプションを `find` / `derivatives` / `missing` / `duplicates` すべて **`--path`** に統一（`--path-contains` はエイリアス維持）。
  - 即実行化で no-op になった `import --yes` をヘルプ非表示（`hide = true`）とし、`import` / `backup` / `journal` の doc コメントに残った旧記述も修正済み。
- [x] **`find` の詳細表示（`--details`）＆破損診断（`--diagnose`）オプション追加**:
  - `wing-photovault-core::diagnose` に共通の読み取り専用診断コア（ゼロ埋め検出・CR2/TIFF・CR3/MP4/MOV・JPEG・PNG 構造整合性・EXIF 読取・ハッシュ照合・先頭不一致オフセット）を実装済み。
  - `wingpv find ... --details`（DB 詳細メタデータ＋同一コンテンツの全ストレージ所在一覧）および `wingpv find ... --diagnose`（実ファイル健全性診断・`OK` / `CORRUPT` / `HASH MISMATCH` / `MISSING` / `OFFLINE` / `WARNING` 表示）を追加済み。
- [x] **バッチ D: `find` のストレージ所在フィルタ（`--on <STORAGE>` / `--not-on <STORAGE>`）追加**:
  - `stats --coverage`（Storage Coverage & Overlap Matrix）の特定行（例: `[BACKED] nas_backup_eagle + ssd_hot_j` にあり `nas_backup_saturn` にはまだないファイル群）を直接掘り出せるよう、`wingpv find` に複数指定可能な `--on <STORAGE>` / `--not-on <STORAGE>` を実装済み（`EXISTS` / `NOT EXISTS` で既存カバリングインデックス `idx_files_presence_content_storage` を活用）。
- [x] **バッチ E: ティアベース移動・昇格＆バックアップ復元（`move` / `backup --restore`）**:
  - **ティア横断の配置一覧＆日付絞り込み**: `move -l` をストレージ未指定で `HOT`/`WARM`/`ARCHIVE` 横断表示に対応させ、`--year` に加え `--date` / `--since` / `--until`（`YYYY` / `YYYY-MM` / `YYYY-MM-DD`）で各ティア・各ストレージの件数・容量を一覧化済み。
  - **ティア指定による移動＆1〜2段階落とし・昇格**: 物理ストレージ ID を意識せず `hot` / `warm` / `archive` ティア指定（`--to hot|warm|archive`、`--demote 1|2`）で、対象ティア内のオンライン・`!sealed`・`min_free_gb` 順守・優先度／空き容量順のストレージへ自動振り分けを実装済み（`ARCHIVE / WARM → HOT / WARM` の昇格移動も Asset ID 維持で対応）。
  - **バックアップからの非破壊コピー復元（`backup --restore` 拡張）**: `move` に混ぜず **`wingpv backup --restore`** 側で `--to hot|warm|archive`（ティア自動選択）および日付指定（`--date`/`--since`/`--until`、`--restore` 値省略時のオンラインバックアップ自動選択）に対応済み。`move` にバックアップを指定した場合は Fail Closed で拒否し `backup --restore` を案内。
- [x] **バッチ F: 容量目標による自動カスケード順送り（`HOT → WARM → ARCHIVE`）＆ `ARCHIVE` 溢れ時の安全ハンドリング**:
  - **自動カスケード順送り**: `--free <SIZE>`（例: `1TB`, `500GB`, `200GiB`、既存 `--free-gb` と互換維持）＋ `--cascade`（移動先省略時は `--free` 単体でも自動カスケード）で、指定ストレージ／ティアから古いフォルダを自動選択し、下流 `WARM → ARCHIVE` を先に押し出してから上流 `HOT → WARM` を移動する実行計画＆空き容量シミュレーションを生成（`-n` プレビュー・`y/N` 承認）を実装済み。
  - **`ARCHIVE` 溢れ時の安全ハンドリング（Fail Closed）**: `ARCHIVE` の空きが不足する場合は、必ずバックアップ済みの古い `ARCHIVE` フォルダのみを解放候補として提示し、明示確認（対話 `y/N` または `--evict-backed-archive`）後にのみローカル解放（`operation_journal` 記録・バックアップ非破壊）。バックアップが無く不足を賄えない場合は Fail Closed で停止し、`ARCHIVE` 追加または `wingpv backup` 実施を案内。
- [x] **アーキテクチャ原則の明文化（ADR-0010 / ADR-0011）＆ドキュメント同期**:
  - Canonical Relative Path Namespace（[ADR-0010](adr/0010-canonical-relative-path-namespace.md)）および Filesystem-first 外部操作原則（[ADR-0011](adr/0011-filesystem-first-external-operations.md)）を仕様書・導入ガイドへ明文化済み。
  - [docs/CLI-v2-reference.md](CLI-v2-reference.md) および [docs/WING-PhotoVault-spec.md](WING-PhotoVault-spec.md) を Batches A〜F・最新オプション・統一パス表記へ同期済み。
- [x] **Lightroom Enhanced DNG 対応・`find` 強化・全コマンドの `<storage>:/<rel_path>` 表記統一**:
  - 既定スキャン対象拡張子に `.dng` を追加し、`derivatives` で Lightroom Classic Enhanced DNG（`-強化-NR` / `-強化-SR` / `-Enhanced-NR` 等および同 `captured_at` RAW 同伴 DNG）を派生候補として安全に紐付け可能化（単体ネイティブ DNG 原本は誤検出せず保護）。
  - `find` の一覧表示を `#<file_id> | <fmt> | <metric> | <captured_at> | <camera> | <storage>:/<rel_path>` 形式へ刷新し、`--added-since` / `--updated-since` / `--file-id` / `--full-path` および `--details` 内の `disk:` 行を追加。
  - `find` / `derivatives` / `duplicates` / `missing` の `--path` で先頭 `/` 指定時のルート前方一致アンカーを統一し、全コマンド（`find` / `trash` / `quarantine` / `derivatives` / `journal` / `missing`）のパス表示を `<storage>:/<rel_path>` 形式へ統一済み。
- [x] **実運用バグ修正（`conflict` / `quarantine` / `trash` / インクリメンタル `scan`）**:
  - `conflict --resolve use-backup` のコピー方向ラベル明確化・`--backup` 一意自動推定・同一ストレージ Fail-Closed 拒否を実装済み。
  - `quarantine --trash` で `resolve-conflict` 置換済み残骸（元パスに健全な `present` 置換先あり）を `LAST-COPY` 誤判定しないよう改善。
  - `trash` 状態遷移（`commit_quarantine_to_trash` / `commit_trash_permanent_delete` / `commit_trash_restore` / `commit_trash_record`）で `content_id`・`role` を厳格照合し、置換済み残骸の完全削除時に健全 `files` 行が巻き込まれないよう修正。
  - インクリメンタル `scan` の既登録インデックス（`load_storage_file_index`）から非 `present` / `deleted` / `trashed` / `quarantined` 行を除外し、欠落・削除扱い後に復帰した実ファイルを `--full` なしで自動再登録するよう修正。
- [x] **網羅的 E2E テスト基盤＆実画像コーパス検証スイート整備**:
  - 共通 5 ストレージ分離サンドボックス（`crates/wing-photovault-cli/tests/common/mod.rs`: 毎ステップのディスク↔DB 完全一致検証、`--dry-run` 純粋性検証、`<storage>:/<rel_path>` 形式検証）および通常 `cargo test` で走る 5 本の連鎖 E2E テスト（`tests/e2e_comprehensive.rs`）を追加。
  - 実カメラ画像（CR2 / CR3 / JPG / Enhanced DNG、5 年分・4 機種・18 ファイル）を読み取り専用コピーで展開して 8 ステップの一気通貫ライフサイクル（実画像 CR3/CR2/JPG の `find --diagnose` 含む）を検証する実画像コーパス E2E（`tests/e2e_real_corpus.rs`、`WINGPV_TEST_CORPUS` / 既定 `D:\wingpv-test-corpus`）を追加・完走確認済み。
- [x] **別マシン向け AI ブラインドテスト基盤整備＆実機完走・P1/P2 全 8 件修正**:
  - ソース非公開・期待値非開示のブラインドテスト用 ZIP キット一式（`scripts/blind-test-package.ps1` / `blind-test-init.ps1` / `blind-test-verify.ps1`、`docs/templates/BLIND_TEST_MISSION.md` / `test-env.psd1`、主催者専用 `docs/BLIND_TEST_ANSWER_KEY.md` / `docs/BLIND_TEST_GUIDE.md`）を整備し、別マシン（ローカル 3 ドライブ＋仮想マシン SMB 2 台）で M01〜M15 を全件完走（P0=0 件）。
  - ブラインドテストで発見した P1×4・P2×4 を全件修正し回帰テストを追加：`extract_native` の拡張子ドット正規化（`find --diagnose` / `conflict --diagnose` での CR3/CR2/JPEG ネイティブ EXIF 読取修正）、`check` 推奨コマンド `wingpv stats storage` 修正、`trash --put -n` / `quarantine --trash -n` の `blocked_last_copy` 予告、`journal --cleanup-tmp` の `.wingpv-copy-<pid>-<seq>.tmp` 明記、`import` エラー時の非 0 終了、`duplicates` 同一優先度時の先登録 `file_id` 優先、`derivatives` の JPEG/Enhanced DNG 文言統一、`asset=#N` 出力整形。

### Phase 5: 常駐バックグラウンド運用・自動化（計画中 / Proposed）
- **長時間ジョブの既定バックグラウンド実行・キュー制御・再起動自動再開・OS 通知（Phase 5-1 仕様策定済み）**:
  - `scan` / `verify` / `move` / `backup` / `import` は既定でバックグラウンド実行（プレビュー＆`y/N` 承認後に即デタッチ返却、`--dry-run` は常にフォアグラウンド、バッチ連携向け `--foreground`/`-f` は `--quiet` 時も `background_jobs` 経由で別ターミナルの `wingpv jobs` から監視可能）。
  - 同一ストレージ競合を防ぐ自動キューイング（別ストレージは並列可）＋ `[performance].max_queued_jobs`（既定 10）のバックプレッシャー上限。
  - `wingpv jobs`（状態・進捗・速度・ETA・`--follow`・安全な `pause`/`resume`/`cancel`）およびスタートアップ連携 `wingpv jobs --resume-interrupted`（`operation_journal` 回復＋オンライン確認後の冪等自動再開、カード系は `manual`）。
  - ジョブ完了／失敗時の OS 標準通知（Windows トースト通知 / macOS / Linux、常駐プロセス不要、`[notifications]` 設定対応、ヘッドレス環境自動スキップ）。
- **割り込み自動再開・スリープ復帰・時間バジェット・電源連動**: 割り込み `import`/`backup` 後の自動再開、PC スリープ復帰後の自動レジューム、一定時間実行して安全停止（`--max-duration` で日次 `verify` 消化）、ノート PC の AC 電源接続時のみ実行（`--ac-power-only`）。
- **`scan` 時の外部リネーム・フォルダ移動の自動追従（Filesystem-first 快適化）**: エクスプローラー等での外部リネーム／同ストレージ内フォルダ移動に対し、`scan` 完了時に同一ストレージ内で「消えた旧パス（`missing`）」と「増えた新パス（`present`）」の `content_id` 一致を検知して自動統合（不要な `missing` 残存を解消）。
- **タスクトレイ常駐の監視・運用コンソール UI（Phase 5-2）**: 構造化進捗イベントからプログレスバー＋対象ストレージ・件数・速度・ETA を常時モニター。
- **Windows 側からの NAS ローカルスキャン SSH キック＆進捗モニター**: SMB 20 MB/s ボトルネックを避け、SSH 経由で NAS ローカル `wingpv` / `wingpv-agent`（~90 MB/s）を起動〜自動 `manifest import`（鍵認証・ホスト鍵検証・最小権限・コマンドインジェクション対策必須）。

### Phase 6〜7: 写真ブラウザー・ビジュアル選別 UI・外部連携（計画中 / 将来検討）
- **Phase 6**: サムネイル生成＆高速ブラウザー、`derivatives` ビジュアル比較プレビュー・確信度フィルタ・別物マーク＆`derivatives --unlink` UI 連携、連写グルーピング・評価・タグ・重複ビジュアル比較、マルチターゲット静的ビルド配布。
- **Phase 7**: Google フォト縮小 JPEG 連携、外部現像／AI ツール連携（Photoshop ACR / Canon NNIP 等）、類似画像・ピント・ブレ判定、iOS PhotoKit コンパニオン連携。

---

## 4. 複数マシン運用・Git ワークフローの注意

- **`main` への直接 push 禁止（GitHub Ruleset 適用済み）**: 作業開始前に `git checkout main` → `git pull` で最新化し、必ずトピックブランチ（`feat/...`, `fix/...`, `docs/...`, `refactor/...`）を切って作業する。
- 区切りごとに `cargo clippy --workspace --all-targets -- -D warnings` と `cargo test --workspace` を通したうえでトピックブランチを `git push -u origin <branch>` し、**Pull Request 経由で `main` へマージ**する。
- ローカル専用設定（`wing-photovault.toml`, `eagle.toml`, `test-*.toml`）と DB（`*.db*`）は `.gitignore` 対象のため、各マシンで個別に配置して運用する。
