# WING PhotoVault — 開発ステータス・引き継ぎメモ

- Last Updated: 2026-11-30
- Current Phase: **Phase 2（操作ジャーナル・整合性検証・リムーバブル取り込み・安全隔離／復元）＋ 3-2-1 バックアップ同期＆軽量 ARM エージェント＋`warm`/`priority` (Schema v6) 完了**
- Branch: `main`（ワークスペース 45 テスト＋Mini UI 3 テスト全合格 / `cargo clippy --workspace --all-targets -- -D warnings` 警告 0 / `eagle.local` FreeBSD 検証済み）

> 別マシン（メイン PC `Ikaros`、FreeBSD NAS `eagle` 等）で作業を引き継ぐ際は、`git pull` のあと [AGENTS.md](../AGENTS.md)・[GEMINI.md](../GEMINI.md) と本書を読んでから進めてください。
> ユーザー目線の段階的導入ガイドは [docs/ARCHITECTURE_AND_GUIDE.md](ARCHITECTURE_AND_GUIDE.md)、AI 運用プレイブックは [docs/AI_OPERATOR_GUIDE.md](AI_OPERATOR_GUIDE.md) を参照してください。

---

## 1. 実装済み機能（Phase 1 + Phase 2 + マルチ NAS 運用）

### Core (`crates/wing-photovault-core`)
- 複数ストレージ定義（`[[storages]]`）：`media`（`nvme`/`ssd`/`hdd`/`nas`/`removable`）、`tier`（`inbox`/`hot`/`warm`/`archive`/`backup`/`quarantine`）、`priority`（省略時は `tier`×`media` から自動算出、`Hot+NVMe=100` > `Warm+SSD=65` > `Archive+HDD=30`）、`access_mode`（`managed`/`read_only`）、`backup_mode`（`none`/`managed`/`external`）、`failure_domain`、`volume_id`、`exclude_paths`、`nvme_io_workers` 分離対応
- Fail Closed 設定検証（`backup_mode = "external"` は `access_mode = "read_only"` を必須強制）
- ストリーミング BLAKE3 / SHA-256 ハッシュ＋部分ハッシュ（32-bit 安全 `u64`）
- ハイブリッド EXIF 解析（`MetadataSession`）:
  - **高速 Rust ネイティブ**: JPEG / CR2 / Canon CR3（ISOBMFF `moov -> uuid -> CMT1/CMT2` 直接走査、画像本体スキップ）＋ CRW 同伴 `.THM` ネイティブ読み取り
  - **常駐 ExifTool（`-stay_open True`）**: `backend = "auto"` 時、CRW・動画（MP4/MOV）・HEIF、旧型 CR2、および `LensModel` 欠落の Canon EOS CR3/JPEG のみ自動フォールバック（コンデジ・スマホ JPEG は除外）。`[exif.lens_aliases]` による表記正規化対応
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
- **基本タスクコマンド（ユーザーフレンドリー層）**:
  - `setup`（対話式設定ウィザード: ドライブ検出＋用途選択から `[[storages]]` 自動生成、`toml_edit` による既存コメント・`lens_aliases` 保持の差分編集、`.bak` 退避＋検証失敗時自動ロールバック）
  - `check`（1 画面ヘルスチェック: ストレージ状態・バックアップ達成率・ストレージ別未バックアップ内訳・`missing` / `failed` / 未完了ジャーナル・おすすめの次の操作、`--format json` で UI ダッシュボード連携対応）
  - `import <CARD>`（`ingest` 簡略版: オンライン最優先 `hot` ストレージ自動選択＋`--preserve-camera-dir` 既定＋dry-run 確認付き）
  - `backup`（`sync-backup` 簡略版: 全オンライン Managed Backup へ dry-run 確認付き一括同期、`--yes` / `--to` / `--from` 対応）
- `init` / `scan`（3 ステージ有界キュー・ストリーミングパイプライン、`PauseGate` クールダウン、`--storage`, `--full`, `--export-jsonl`, `--cooldown-every`, `--cooldown-secs`, `--max-files`）
- `export-manifest` / `emit-manifest` / `import-manifest`（FreeBSD NAS ローカルスキャンおよび `wingpv-agent` からの JSONL 取り込み、`[exif.lens_aliases]` 自動適用）
- `normalize-lenses`（再スキャン不要で既存 DB の `lens_model_raw` から `[exif.lens_aliases]` を再適用、`--dry-run` 対応）
- `link-derivatives`（Lightroom Classic 等のレタッチ済み／リサイズ書き出し JPEG を撮影日時 `captured_at`＋`subsec`/ファイル名/カメラ・シリアル互換ガードで元の論理 Asset に関連付け、`role = 'exported'` 付与・元 Asset ID 維持・曖昧時 Fail Closed・`--dry-run` 対応）
- `verify` / `journal`（Phase 2-1: 実体ファイルのハッシュ再計算によるサイレントビットロット・欠損・外部変更検知、他ストレージ上の健全コピー有無の即時表示、`--older-than-days` / `--limit` / `--cooldown-*` / `--dry-run` 対応、異常の `operation_journal` 記録と `journal [--incomplete]` 閲覧）
- `ingest` & `volume_id` 本人確認（Phase 2-2: SD/CFexpress 等の使い捨て一時メディアからの安全取り込み — カードは読み取り専用＆`storages` 非登録、既出ハッシュ自動スキップ、`YYYY/YYYY_MM_DD/` 日付整理＋`--subdir`＋`--preserve-camera-dir`（`100EOSR5`/`101EOSR5`/`100EOSR6` 等のカメラフォルダ構造維持で連番ラップ・複数ボディ衝突を回避）＋ハッシュ検証付きコピー＋`db_batch_size` 件ごとの逐次バッチ DB 登録＆RAW+JPEG 統合＋`operation_journal` 記録、`--dry-run` 対応。外付け HDD 等には `<root>/.wing-volume-id` によるボリューム取り違え Fail Closed 保護を `scan`/`verify`/`ingest` 全般に適用）
- `quarantine` / `restore`（Phase 2-3: 管理対象ストレージの重複ファイルを「keep コピー実体検証 → 隔離先へハッシュ検証付きコピー → `operation_journal` / `quarantine_records` 記録 → 元ファイル削除」の順序で安全隔離、`read_only`/`backup`/`external` および最後の1コピーは完全保護、`restore <ID>|--all` で元パス＆元 Asset ID をそのまま復元、いずれも `--dry-run` 対応）
- `sync-backup`（未バックアップファイルを `Managed Backup` へハッシュ検証付き安全同期＋`operation_journal` 記録＋即時 DB 登録、`External Backup` や `read_only` への書き込みは Fail Closed 拒否、`--dry-run`・完全冪等）
- `status` / `stats`（`--percent`, `--by-year`, `--gear-history`, `--cost-per-shot`, `--split-extenders`, `--focal-dist` / `--focal-35mm`＋`[stats.camera_crop_factors]`, `--year`/`--camera`/`--lens` 絞り込み、`--export-timeline-svg`、3-2-1 複数障害ドメイン集計、**`--coverage` / `--export-coverage-svg` / `--coverage-by-bytes`** ストレージ横断分布・重複・未バックアップ帯グラフ可視化）/ `duplicates` / `find`（キーセットページング、`--role`, `--asset-id`, `--unbacked`, `--copy-to`＋`--with-companions`）/ `benchmark`

### テスト用ミニ UI (`tools/wingpv-mini-ui` / バイナリ名 `wingpv-mini-ui`)
- Rust (`egui` / `eframe` + `rfd`) による単体実行 `.exe` ツール（ヘッドレス FreeBSD ビルドに影響しないようワークスペース `exclude` で分離しつつ、`wing-photovault-core` の型・Fail Closed 検証を共有）
- Tab 1: `.toml` 設定エディタ（`external` → `read_only` 自動強制、`warm` / `quarantine` tier、`priority` / `volume_id`、`[exif.lens_aliases]`、ラウンドトリップ検証）
- Tab 2–3: `wingpv` CLI 実行＆リアルタイム出力
- Tab 4: **カード取り込み (Ingest)**（SD/CFexpress フォルダ選択、書込可能ストレージ自動ドロップダウン、`--date-layout`/`--subdir`/`--preserve-camera-dir` チェックボックス、`--dry-run` → `ingest` 実行、未バックアップ確認・取り込み履歴ワンクリック確認）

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

## 3. 進行中・次のタスク候補

1. **メイン PC `Ikaros` での実戦取り込み（築城基地航空祭 5,663 枚）**
   - `Ikaros` で `git pull` → `cargo build --release -p wing-photovault-cli`（および必要なら `wingpv-mini-ui` ビルド）
   - 本番 `wing-photovault.toml` 作成（複数 NVMe `hot`・SATA SSD `warm`・HDD `archive`・`eagle` Managed Backup・`saturn` External Backup、`priority` / `volume_id` 設定）
   - `wingpv ingest <CARD> --to <hot_nvme> --subdir tsuiki --preserve-camera-dir --dry-run` → 本取り込み → `sync-backup` で `eagle` へ同期
   - `eagle.local` も最新 `main`（Schema v6 / `warm` / `priority` / `--preserve-camera-dir`）へ `git pull` & release ビルド更新（現在 `eagle` は `49772a8` / Schema v5）
2. **実運用 3 層トポロジの本格稼働**
   - `saturn.local`（`/volume1/Public/Photo` 約 8.2 TB）の `wingpv-agent` フルスキャン（`tmux`＋`--cooldown-every`、目安 26〜30 時間）→ `eagle-scan.db` / `Ikaros` DB へ `import-manifest` し、全写真の 3-2-1 バックアップ達成率を実測
   - `eagle` を `Managed Backup`（`access_mode = "managed"`, `backup_mode = "managed"`）として運用する設定切り替え＆実運用テスト
3. **ミニ UI (`wingpv-mini-ui`) の実用拡充**
   - `sync-backup` / `verify` / `quarantine` / `restore` 操作タブの追加、および 3-2-1 バックアップ状況の簡易ダッシュボード表示
4. **Phase 2 補完・運用ユーティリティ**
   - 中断一時ファイル（`.wingpv-copy-<PID>-<seq>.tmp`）を安全に検出・掃除する `wingpv cleanup`（または `recover`）サブコマンド（`--dry-run`・`read_only` 保護・稼働中 PID / 経過時間ガード付き）
   - 失敗写真など不要ファイルを 1 コマンドで安全削除する `wingpv delete` サブコマンド（`--asset-id`/`--file-id`/`--storage`+`--path` 指定、`--dry-run`、`read_only`/`external`/`backup` 保護、最後の 1 コピー時は対話プロンプトで指定確認語の完全一致入力を必須とし、`operation_journal` 記録＋DB/孤児 asset・content 掃除を同時実行）
5. **Phase 3 検討（本格 GUI / マルチ環境パッケージング / 運用自動化）**
   - 定期 `verify` スケジューリング、Windows / FreeBSD / Linux / macOS 間の DB・マニフェスト運用フロー整理
   - 各種バックアップ先（Windows NAS / Linux x86_64・ARM64 NAS / FreeBSD NAS / 32bit ARM NAS / SMB 専用 NAS / USB HDD）向けの設定テンプレート整備と `wingpv` / `wingpv-agent` マルチターゲット静的ビルド配布
   - 本格的なデスクトップ GUI 設計

---

## 4. 複数マシン運用時の注意

- 作業開始前に `git pull`、区切りごとに `cargo clippy --workspace --all-targets -- -D warnings`・`cargo test --workspace` を通してから `git commit && git push` する。
- ローカル専用設定（`wing-photovault.toml`, `eagle.toml`, `test-*.toml`）と DB（`*.db*`）は `.gitignore` 対象のため、各マシンで個別に配置して運用する。
