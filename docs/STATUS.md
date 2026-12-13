# WING PhotoVault — 現在の開発ステータス (`STATUS.md`)

- Last Updated: 2026-12-13
- **Phase 5 大規模性能改善・リファクタリング** 進行中（Phase 1〜4.5 完了、Schema v10）
- ワークスペーステストとclippy成功。実画像コーパス1件は未実行。Mini UIは今回の検証対象外。

> - これからの予定（Phase 5〜8）は **[docs/ROADMAP.md](ROADMAP.md)** を参照してください。
> - ユーザー向け導入ガイドは **[docs/ARCHITECTURE_AND_GUIDE.md](ARCHITECTURE_AND_GUIDE.md)**、CLI 正準仕様は **[docs/CLI-v2-reference.md](CLI-v2-reference.md)**、AI 運用プレイブックは **[docs/AI_OPERATOR_GUIDE.md](AI_OPERATOR_GUIDE.md)** を参照してください。
> - **UX・応答性の基本姿勢**: **「遅い」「待たされる」「今何をしているか分からない」「どこまで進んだか分からない」を徹底的に排除する。**

---

## Phase 5 の進捗

### 標準集計の完全再生成

[実DBコピーでの比較](benchmarks/full-summary-refresh.md)で、標準3集計の完全再生成は初回7.67秒から0.75秒に短縮し、4回とも2秒以内だった。Schema v10を維持した。

### import の部分ハッシュ照合

v10の照合改善を含む構成でワークスペース124件成功。部分ハッシュ不明時も完全ハッシュの確認候補に残す回帰テストを追加した。

[サイズ・部分ハッシュ照合の比較](benchmarks/partial-hash-lookup.md)では、統計更新前の実DBコピーで部分ハッシュ照合22件が2.58秒から1.14 msになった。既存のサイズ索引から候補を絞る。Schema v10と完全ハッシュ検証の条件は維持した。

### A2 集計キャッシュの部分再生成（完全再生成の改善前）

[A2の比較](benchmarks/a2-summary-dependencies.md)では、同一内容の再登録後に標準集計を更新する時間が7.33秒から0.19 ms、カメラ名だけの変更後は7.98秒から3.28秒になった（各1回の参考値）。ファイル消失後は全標準集計の再生成が必要で約7.58秒。Schema v10を維持した。

### A8 ピークメモリ

[A8の比較](benchmarks/a8-memory.md)では、423,143件の差分判定用一覧の作成とペアリングを続けて実行したプロセスのピークが114.19 MiBから40.98 MiBに減った。フルスキャンでは一覧を作成せず、進捗表示が必要なときだけ件数を取得する。

### A7 RAW+JPEGペアリング

[A7の比較](benchmarks/a7-pairing.md)では、約42万ファイルのストレージでペアリングの後処理が1,714 msから298 msに短縮した。対象ストレージのファイル一覧は引き続き確認し、撮影情報の取得対象を絞った。差分スキャンでファイルの消失だけがあった場合も再判定する。

### A6 scan・importのDB書き込み

[A6の比較](benchmarks/a6-scan-import.md)では実DBコピー上のJPEG 5,000件の再登録が880 msから144 ms、差分なしの存在確認が122 msから16 msに短縮した。ファイル読み取り・コピー・ハッシュ計算は計測外。Schema v10を維持した。

### A1・A3・A4・A5 の実装と検証

通常検索は120万件を通過した位置でも0.71 msだった。[B3の比較](benchmarks/b3-find.md)を踏まえ、検索専用テーブルの導入は保留。[A5-1](benchmarks/a5-find.md#a5-1)でカメラ＋レンズ検索の先頭100件は0.92 ms、12件と該当なしの条件は約110 msになった。

[A5-2](benchmarks/a5-find.md#a5-2)では2025年指定の先頭100件が0.41 ms、JPEG指定が0.56 msになった。[A5-3](benchmarks/a5-find.md#a5-3)では日時不明の行に切り替わるページが5.44 msになり、末尾まで全4,134件のIDと順序を確認した。

A1でストレージの確認日時だけが変わった場合の再集計を削減。statusとstatsはキャッシュ取得時に最新の確認日時を反映する。実DBコピーでの命中時の中央値（2〜5周目）はstatus 0.27ms、stats 0.08ms、coverage 0.02ms。差分なしのスキャン自体の所要時間は未計測。

[A5の比較](benchmarks/a5-find.md)では、通常の先頭100件取得が1,417 msから0.54 msに短縮した（DB API、ウォーム時の中央値）。件数が不足する場合は従来の検索に戻る。DB変換は不要。

[A4の比較](benchmarks/a4-index-review.md)では、索引3本の削減で使用ページが47.8 MiB減ったが、ストレージ別件数取得が遅くなり、マニフェスト出力の実行計画に一時ソートが加わった。スキーマはv10のまま維持する。

[A3の比較](benchmarks/a3-sqlite-stats.md)では、PRAGMA optimize適用後にキャッシュを使わないstatusが平均2.34秒から1.56秒に短縮した（2・3周目）。通常検索の一時ソートは残り、統計作成の自動実行は保留した。

[A5-4](benchmarks/a5-find.md#a5-4)で16条件を比較した。ISO 65535以上の検索は1,076 msから83 msに短縮した。役割指定で該当なしの場合は約318 msかかる。

### PR #35 時点の比較（A5 適用前）

| 処理 | 改善前 | 改善後 |
|---|---:|---:|
| find 先頭100件 | 2.47秒 | 1.41秒 |
| find 次の100件 | 2.49秒 | 1.43秒 |
| カメラ＋レンズ検索 | 1.89秒 | 1.44秒 |
| 標準キャッシュ再生成 | 7.77秒 | 6.06秒 |

実DBコピー（219,628 Asset、428,540 Content、1,211,727 files）を使ったrelease版DB APIの計測。検索は5周中2〜5周目の中央値、再生成は各1回の参考値。OSキャッシュは消去していない。[検索の計測条件と詳細](benchmarks/find-2026-12-12.md)

- 件数制限付き検索は対象IDを先に選び、詳細取得をページ内に限定した。一時ソートは残っている。
- 標準集計はstatusの計算結果をstatsでも再利用する。世代が変わった結果は保存せず、3種類のキャッシュを同一トランザクションで更新する。

## 1. 完了済み機能サマリー（Phase 1〜4.5）

### Core (`crates/wing-photovault-core`) & 軽量エージェント (`crates/wing-photovault-agent`)
- **複数ストレージ＆Fail Closed 検証**: `[[storages]]`（`media`/`tier`/`priority`/`io_workers`/`access_mode`/`backup_mode`/`failure_domain`/`backup_domain`/`sealed`/`min_free_gb`/`volume_id`/`exclude_paths`）、`config_edit.rs`（`toml_edit` コメント保持・`.bak` 退避・自動ロールバック）、`[general].lang`（`auto`/`en`/`ja`）
- **ハッシュ・安全コピー・診断コア**: ストリーミング BLAKE3 / SHA-256（32-bit 安全 `u64`）、検証コピー（既存宛先＋元ファイル再ハッシュ検証・上書き拒否）、共通読み取り専用診断コア `diagnose.rs`（ゼロ埋め・コンテナ整合性・ネイティブ EXIF・ハッシュ照合・先頭不一致オフセット）
- **ハイブリッド EXIF 解析**: 高速純 Rust ネイティブ（JPEG / CR2 / CR3 ISOBMFF / DNG / TIFF / CRW `.THM`）＋必要時のみ常駐 ExifTool（`-stay_open True`）フォールバック、`[exif.lens_aliases]` 正規化
- **軽量 NAS エージェント (`wingpv-agent`)**: C 依存ゼロ純 Rust 静的バイナリ（`armv7l` 約 1.61 MB）、`--native-exif`・`--state-cache`・`--changed-since`・`--exclude` 対応、JSONL マニフェスト出力＆入力検証

### DB (`crates/wing-photovault-db`)
- **SQLite WAL（Schema v10）**: `storages` / `assets`（UUIDv7 `public_id`） / `contents` / `content_metadata` / `scan_runs` / `files` / `hosts` / `storage_mounts` / `operation_journal` / `quarantine_records` / `trash_records` / `catalog_meta` / `summary_cache`
- **不変条件＆性能**: ストレージ状態（`online`/`offline`）とファイル存在状態（`present`/`missing`/`corrupted`）の完全分離、差分スキャン（非 `present` 除外インデックスで復帰時自動再登録）、RAW+JPEG 統合・サイドカー紐付け、3-2-1 複数障害ドメイン集計、カバリングインデックス＆事前集計キャッシュ

### CLI (`crates/wing-photovault-cli` / バイナリ名 `wingpv`)
- **19 コマンド統一体系**（`infer_subcommands = true`・日英ヘルプ統一・`<storage>:/<rel_path>` 統一表記・終了コード規約 `0`/`1`/`2`）：
  - **基本操作 (5)**: `setup`, `check`（フェーズ別スピナー＆推奨操作）, `import`, `backup`（`--restore` 災害復元・`backup_domain` 容量分割・`--skip-exported`）, `find`（`--path` ワイルドカード・`--path-regex`/`--path-rx`・`--on`/`--not-on`・`--details`・`--diagnose`・`--copy-to` 宛先事前検証・`--unique-names`・キーセットページング）
  - **確認・整理 (7)**: `conflict`（`--diagnose` / `--only-corrupt` / `--resolve use-backup|rename|quarantine|trash`）, `derivatives`（JPEG / Lightroom Enhanced DNG 対応・`--candidates`/`--link`/`--unlink`）, `quarantine`（`--restore`/`--trash`）, `trash`（2 箱運用・`--put`/`--restore`/`--delete`/`--clean`・最終コピー保護）, `journal`（`--recover`/`--resolve-failed`/`--ack`/`--ignore`/`--cleanup-tmp`）, `missing`（`--prune`）, `duplicates`（先登録原本優先 `keep`・`--quarantine`）
  - **ストレージ・統計 (4)**: `scan`, `verify`（`<storage>:<path>` 単一ファイル／フォルダ対応）, `move`（ティア指定降格・昇格・`--demote 1|2`・`--free --cascade` 自動順送り＆`ARCHIVE` 解放ガード）, `stats`（`storage` / `gear` / `photos`・SVG 出力）
  - **保守・連携 (3)**: `db`（`init`/`status`/`backup`/`restore`/`normalize-lenses`）, `manifest`（`export`/`emit`/`import`・`-` 標準入力対応）, `benchmark`

### デスクトップ UI (`tools/wingpv-mini-ui`) & 運用基盤
- Rust `egui`/`eframe` 単体実行 `.exe`（SQLite 非直接操作、全操作を `wingpv` CLI 経由・`--dry-run` 2 段階安全ガード統一）
- 標準設定探索順（`--config` ＞ `WINGPV_CONFIG` ＞ `./wing-photovault.toml` ＞ OS 標準データ領域）、インストーラー（`scripts/install-windows.ps1` / `scripts/install-unix.sh`）

### テスト・品質保証基盤
- **自動テスト** ワークスペース104件（CLI 31、CLI E2E 3、包括E2E 8、Core 35、DB 27）。別途、実画像コーパスE2E 1件とMini UI 7件。
- **ブラインドテスト基盤**: ソース非公開・期待値非開示の ZIP キット一式（`scripts/blind-test-package.ps1` / `blind-test-init.ps1` / `blind-test-verify.ps1`、`docs/templates/BLIND_TEST_MISSION.md` / `test-env.psd1`、`docs/BLIND_TEST_ANSWER_KEY.md`）。別マシン実機（5 ストレージ＋SMB 2 台）で通常 M01〜M16 ＆敵対的 T01〜T20 を完走し、P0=0・発見した 19 件すべてを修正＆回帰テスト化済み（PR #8〜#12）。

---

## 2. 実データでの確認済みベンチマーク・検証結果

- **NVMe SSD（Windows / Canon EOS R5m2: CR3 + JPEG）**:
  - 200 ファイル / 8.11 GB: コールド BLAKE3 **3,540 MB/s**、ウォーム BLAKE3 **36.2 GB/s**
  - Native CR3 EXIF: **92,000〜97,000 files/s**
  - 322 ファイル / 13.73 GB 初回フルスキャン: **1.08〜2.83 秒**、2 回目差分スキャン: **2 ms**
- **FreeBSD NAS（24 年分実写真データ）**:
  - **401,381 ファイル / 8.94 TB / 206,381 論理アセット** のフルスキャン・DB 構築完了
  - `derivatives --link` 実適用: **4,577 アセット（4,846 ファイル）** 統合、35mm 換算焦点距離 **99.99%** 自動解決
- **32bit ARM NAS（Linux 3.10.70 `armv7l` / 512 MB RAM / ExifTool なし）**:
  - 静的 `wingpv-agent`（1.61 MB）で 100 件（3.13 GB）を **34.43 秒（約 90.9 MB/s）**・エラー 0 件で完走、約 8.2 TB のフルスキャン＆`manifest import` で 3-2-1 実運用サイクルを一巡達成

---

## 3. 複数マシン運用・Git ワークフロー

- **`main` への直接 push 禁止（GitHub Ruleset 適用済み）**: 作業開始前に `git checkout main && git pull` で最新化し、必ずトピックブランチ（`feat/...`, `fix/...`, `docs/...`, `refactor/...`, `test/...`）を切って作業する。
- 区切りごとに `cargo clippy --workspace --all-targets -- -D warnings` と `cargo test --workspace` を通したうえでトピックブランチを push し、**Pull Request 経由で `main` へマージ**する。
- ローカル専用設定（`wing-photovault.toml`, `eagle.toml`, `test-*.toml`）と DB（`*.db*`）は `.gitignore` 対象のため、各マシンで個別に配置して運用する。
