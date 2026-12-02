# WING PhotoVault — 開発ステータス・引き継ぎメモ

- Last Updated: 2026-12-02
- Current Phase: **Phase 2 完了 ＋ UX 改善 Phase A（CLI タスク型コマンド・`setup` ウィザード・日英ヘルプ統一）＆ Phase B（egui UI 作り直し）完了**
- Branch: `main`（ワークスペース 54 テスト＋UI 7 テスト全合格 / `cargo clippy --workspace --all-targets -- -D warnings` ＆ UI clippy 警告 0 / `Ikaros` Windows・`eagle.local` FreeBSD 実データ検証済み）

> 別マシン（メイン PC `Ikaros`、FreeBSD NAS `eagle` 等）で作業を引き継ぐ際は、`git pull` のあと [AGENTS.md](../AGENTS.md)・[GEMINI.md](../GEMINI.md) と本書を読んでから進めてください。
> ユーザー目線の段階的導入ガイドは [docs/ARCHITECTURE_AND_GUIDE.md](ARCHITECTURE_AND_GUIDE.md)、AI 運用プレイブックは [docs/AI_OPERATOR_GUIDE.md](AI_OPERATOR_GUIDE.md) を参照してください。
>
> **UX・応答性の基本姿勢**: **「遅い」「待たされる」「今何をしているか分からない」「どこまで進んだか分からない」を徹底的に排除する。**（全 CLI / UI で即時応答・事前集計／キャッシュ・`stderr` 進捗／スピナー・件数／速度／ETA 表示・長時間処理の非同期バックグラウンド化を基本方針とする）

---

## 1. 実装済み機能（Phase 1 + Phase 2 + マルチ NAS 運用）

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

## 3. 進行中・次のタスク候補

1. **実運用 3 層トポロジの継続運用**
   - `Ikaros`（NVMe `ssd_hot_j/g/i` + SATA `ssd_warm_d/e` + HDD `hdd_archive_f` + `eagle` Managed Backup）で **220,451 アセット / 420,019 コンテンツ / 9.32 TB** の実データ管理稼働済み（CFexpress 286.11 GB を ~550 MB/s で実取り込み、`eagle` への `sync-backup` 実稼働・`io_workers = 4`）。
   - `saturn.local`（`/volume1/Public/Photo` 約 8.2 TB）の `wingpv-agent` フルスキャン完走＆`import-manifest` 取り込み完了。築城基地航空祭（5,663 枚）の `Ikaros` SSD `ingest` → `eagle` Managed Backup → 翌朝 `eagle` cron `rsync` で `saturn` 複製まで 3-2-1 実運用サイクルを一巡達成。
2. **Phase 2 補完・運用ユーティリティ**
   - 失敗写真など不要ファイルを 1 コマンドで安全削除する `wingpv delete` サブコマンド（`--asset-id`/`--file-id`/`--storage`+`--path` 指定、`--dry-run`、`read_only`/`external`/`backup` 保護、最後の 1 コピー時は対話プロンプトで指定確認語の完全一致入力を必須とし、`operation_journal` 記録＋DB/孤児 asset・content 掃除を同時実行）
   - `sync-backup --skip-exported`（`link-derivatives` で `role = 'exported'` かつ親 Asset のオリジナルがバックアップ済みの場合に除外するオプション）
3. **Phase 3 検討（応答性・バックグラウンド常駐運用・リモート NAS キック・パッケージング / Proposed 開発メモ）**
   - **応答速度改善＆「読み込み中」フィードバック（だんまり解消）**:
     - `stats` / `check` など数秒かかる集計コマンドで無反応に見えないよう、`stderr` にスピナー／処理中メッセージ（例: `集計中...`）を表示（`stdout` の `--format json` は汚さない）。
     - **集計結果キャッシュ＆書き込み時事前集計（マテリアライズド・サマリー）**:
       - DB 変更系コマンド（`scan` / `ingest` / `sync-backup` / `import-manifest` 等）の完了直後に、標準サマリー（`check`・基本 `stats`・`--coverage`）を事前計算して DB 内スナップショットとして保存し、読み取り側は `SELECT` 1 発（数 ms）で初回から待ち時間ゼロ応答。
       - フィルタ付き `stats`（`--year` / `--camera` / `--lens` 等）は DB 変更世代番号 `catalog_generation`＋条件ハッシュをキーにオンデマンドキャッシュし、更新・設定変更時は自動無効化。
     - 40 万件超 DB での `stats` / `check` クエリ計測・インデックス最適化検討。
   - **長時間ジョブの非同期バックグラウンド実行＆ジョブ制御**:
     - 長時間かかる `scan` / `verify` 等はコマンド実行時に端末をブロックせず即リターンし、バックグラウンドで継続実行。
     - 実行中ジョブの状態把握（`status`：進捗・速度・ETA）・一時中断（`pause`）・再開（`resume`）・完全停止（`stop`/`cancel`）を制御できる CLI/UI オプション。
     - 長時間 `scan` / `verify` 実行中でも `import` / `backup` 等を割り込み実行でき、完了後に自動でスキャン再開する協調的ジョブ制御。
   - **スリープ復帰自動再開・時間バジェット・電源連動（ノート PC 対応）**:
     - PC スリープ／休止してもレジューム後にチェックポイントから自動でスキャン／検証を再開。
     - **一定時間実行して安全停止**（例: `--max-duration 30m` / `2h`）：`verify`（ビットロット検査）等を毎日少しずつ自動消化する日次バジェット運用に対応。
     - **電源接続時のみ実行（`--ac-power-only` 等）**: ノート PC でバッテリー駆動時は自動一時停止し、AC 電源接続時のみスキャン／検証を回すポリシー。
   - **タスクトレイ常駐の監視・運用コンソール UI**: 長時間スキャン・定期自動バックアップ・日次 `verify`（scrub）をバックグラウンド実行＆いつでもモニター（CLI の構造化進捗イベントから **プログレスバー＋対象ストレージ・件数・速度・ETA の補足表示** を描画）。
   - **Windows 側からの NAS ローカルスキャン SSH キック＆自動取り込み（SMB 20 MB/s 問題の解消）**:
     - 低スペック NAS は SMB 経由 `scan` だと ~20 MB/s 程度に頭打ちになるため、Windows 側（CLI / UI）から SSH で NAS ローカルの `wingpv` / `wingpv-agent`（実測 ~90 MB/s）をキックし、進捗モニター〜マニフェスト自動取得・`import-manifest` まで一気通貫で完了させる（鍵認証・ホスト鍵検証・最小権限・コマンドインジェクション対策必須）。
   - **`wingpv-agent` 増分スキャン＆`eagle` cron 連携（External Backup 追従の高速化）**:
     - 毎回 8.2 TB フルスキャン（26 時間超）を避けるため、DB レスのまま増分だけを出力するオプションを検討：
       - `--state-cache <file>`：`rel_path + size + mtime` の軽量キャッシュ比較で未変更ファイルをスキップ（40 万件でも ~25 MB、512 MB RAM の Saturn で稼働可能）
       - `--changed-since <duration/timestamp>`：Linux の `ctime` 基準で直近コピー分のみ抽出（`rsync -a` が `mtime` を保持しても `ctime` は着弾時刻になるため追加メモリ 0 で確実に捕捉可能）
     - `eagle` の cron で `rsync`（`eagle` → `saturn`）直後に `wingpv-agent` 増分モードを実行 → 差分 JSONL を `eagle` 共有領域へ自動配置（＋ `eagle-scan.db` 反映）し、`Ikaros` から数秒で `import-manifest` できる運用フロー。
   - **本番／開発分離・アップデートインストーラ＆ DB スナップショット（優先度高）**:
     - 本番環境を `%LOCALAPPDATA%\WING-PhotoVault\`（`bin/`・`config/`・`data/`・`backups/`；Unix 系は `~/.local/bin`・`~/.config/wing-photovault`・`~/.local/share/wing-photovault`）に集約し、開発リポジトリ内のバイナリ・DB と完全分離して並行運用できるようにする。
     - デフォルト設定探索順を `--config` ＞ `WINGPV_CONFIG` ＞ `./wing-photovault.toml` ＞ 本番標準配置 とし、どこから実行しても安全に本番／開発を使い分け可能にする。
     - 開発の区切りで実行するアップデートスクリプト（`scripts/install-windows.ps1` / `scripts/install-unix.sh`）：起動中チェック → SQLite `VACUUM INTO` による本番 DB の自動退避 → release バイナリ差し替え（初回はユーザー `PATH`・スタートメニュー登録）→ `wingpv status` 疎通確認。
     - `wingpv db-backup <OUT.db>`（SQLite `VACUUM INTO`）：WAL 整合を保った 1 ファイルスナップショットを作成し、再スキャン回避の本番バックアップおよび開発用 DB クローン複製に活用。
     - **別障害ドメインへの DB＋設定の自動ミラーバックアップ（OS ドライブ故障対策）**: C: ドライブがクラッシュして OS 再インストールになっても写真ディスクが無事なら 9 TB 再スキャンなしで即復帰できるよう、`wing-photovault.db`（`VACUUM INTO` スナップショット＋世代ローテーション）と `wing-photovault.toml` を、別 `failure_domain` の管理対象ストレージ（内蔵 SSD / Archive HDD / Managed Backup NAS 等の `<root>/.wing-photovault-meta/`、`read_only`/`external` には絶対書かない＆スキャナ自動除外）へ自動バックアップし、OS 再構築後に `db-restore` で即原状復帰できる仕組み。
   - **`link-derivatives` の画像比較プレビュー・確信度フィルタ・別物マーク（除外／復活）＆ 誤紐付け解除（`unlink-derivative`）**: 確信度別フィルタとフォルダ単位グループレビューで大量候補を絞り込み、要確認分だけサムネイル比較して別物マーク／復活・誤統合時の独立 Asset への安全再分離を行える仕組み。
   - **イベント／フォルダ単位の高速階層移動 UI＆CLI（`Hot ↔ Warm ↔ Archive`）**: 22 万枚規模でも迷わず動かせるよう、撮影日・イベントフォルダ単位の一覧＋空き容量シミュレーション＋未バックアップ警告＋Pin（Hot 固定）付きで、RAW+JPEG+`.xmp` 同伴のまま Asset ID 維持＆検証付き移動。
   - **作業コピー時のユニーク命名オプション（`WPV_<ASSETID>.<ext>` 等）**: バックアップ／アーカイブから作業フォルダへコピー（`find --copy-to` 等）する際、カメラ連番の衝突を避けるため `WPV_<ASSETID>.CR3`（または日付＋AssetID＋元名テンプレート）で書き出せるオプション。RAW/JPEG/XMP がペアのまま衝突ゼロで揃い、現像書き出し後の `link-derivatives` でもファイル名の `WPV_<ASSETID>` から元 Asset を 100% 逆引き可能。
   - 各種バックアップ先向けの設定テンプレート整備と `wingpv` / `wingpv-agent` マルチターゲット静的ビルド配布。

---

## 4. 複数マシン運用時の注意

- 作業開始前に `git pull`、区切りごとに `cargo clippy --workspace --all-targets -- -D warnings`・`cargo test --workspace` を通してから `git commit && git push` する。
- ローカル専用設定（`wing-photovault.toml`, `eagle.toml`, `test-*.toml`）と DB（`*.db*`）は `.gitignore` 対象のため、各マシンで個別に配置して運用する。
