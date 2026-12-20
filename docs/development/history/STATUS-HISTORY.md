# WING PhotoVault — 開発履歴（D3a まで）

> 2026-12-15 に [PR #80 統合時点](https://github.com/yshdsnd/wing-photovault/commit/44a088c) の旧 STATUS.md を保全した固定記録。以下の進捗・予定・作業手順は当時のもの。最新情報は [STATUS.md](../STATUS.md) を参照。

## D工程の関連PR

- [D0 #77](https://github.com/yshdsnd/wing-photovault/pull/77)　v10 の世代判定を追加。`v10-preserved` と `develop/v11` の起点は `c74e140`。
- [D1 #78](https://github.com/yshdsnd/wing-photovault/pull/78)　[v11 設計契約](../schema-v11.md) と変換対応表を確定。
- [D2 #79](https://github.com/yshdsnd/wing-photovault/pull/79)　明示初期化、世代・構造検査、ライブ読み取りと固定スナップショットの検査を分離。
- [D3a #80](https://github.com/yshdsnd/wing-photovault/pull/80)　ホスト別の観測を実装。観測 ID と `storage_probe_epoch` を照合し、退役やパス変更の前に取得した古い結果を破棄する。

---

# WING PhotoVault — 現在の開発ステータス (`STATUS.md`)

- Last Updated: 2026-12-14
- **Phase 5 大規模性能改善・リファクタリング** 進行中（Phase 1〜4.5 完了、Schema v10）
- ワークスペーステスト（164件成功・2件ignored）および Mini UI テスト（10件成功）と clippy 成功。実画像コーパス1件・実DB比較1件は未実行。

> - これからの予定（Phase 5〜8）は **[docs/development/ROADMAP.md](../ROADMAP.md)** を参照してください。
> - ユーザー向け導入ガイドは **[docs/GUIDE.md](../../GUIDE.md)**、CLI 正準仕様は **[docs/CLI.md](../../CLI.md)**、AI 運用プレイブックは **[docs/AI_OPERATOR_GUIDE.md](../../AI_OPERATOR_GUIDE.md)** を参照してください。
> - **UX・応答性の基本姿勢**: **「遅い」「待たされる」「今何をしているか分からない」「どこまで進んだか分からない」を徹底的に排除する。**

---

## Phase 5 の進捗

### 現在地と次の作業

| 工程 | 状態 | 成果・次の確認事項 |
|---|---|---|
| A 現行DB性能改善 | 完了 | Schema v10で標準3集計を初回0.75秒に短縮 |
| B DB再設計・移行試作 | B10-5まで検証済み | 出力829.01 MiB（元DB比28.52%減）。製品CLIはv10のまま。検証形式1003への自動移行は行わない |
| C 既存コードの整理 | 完了（C1〜C8 + #27〜#29, #33） | C1〜C8および独立Issue 4件（#27〜#29, #33）をすべて完了。次はD工程（次期スキーマの製品実装）へ進む |
| D 次期スキーマの製品実装 | D0〜D3a 実装済み | [親Issue #59](https://github.com/yshdsnd/wing-photovault/issues/59) と子16件を登録済み。D0 (#60)・D1 (#61)・D2 (#62) に続き、D3a (#63) で `wing_photovault_db::v11::storage` に公開名↔内部整数 `storage_key` 解決、ホスト別 `mount_probe` 観測、`probe_id`・競合破棄、識別子登録・再登録、段階厳格化および操作別 Fail-Closed ポリシーを実装済み。次は D3b (#64)・D11a (#73) へ進む |
| E 統合試験・正式移行 | 未着手 | 実画像、実機、製品CLIの切替と復帰を確認して移行を判断する |

[ROADMAP §5-4](phase5-roadmap.md#d-plan) に決定事項・依存関係・完了条件を記載した。製品本体はv11専用とし、独立した wingpv-migrate でv10を別ファイルに変換する計画。現行製品は引き続きv10。B系統の専用テストは21件成功（B10の9件を含む）。実DB比較は通常のテストから除外し、releaseで別途実行した。書き込み再開後の差分移行と次期スキーマへのMini UI対応は未検証。

### C1〜C8 および独立Issue（#27〜#29, #33）既存コードの整理（Schema v10 維持・完了）

- **C1（#31 / PR #46）**: `crates/wing-photovault-db/src/repo.rs`（約15,380行）を公開API・SQL・トランザクション境界を変更せずに機能別サブモジュール（`scan` / `derivatives` / `journal` / `backup` / `boxes` / `stats` / `find` + 既存 `standard` / `workloads`）へ分割し、単体テストも対応領域へ移動。
- **C2（#23 / PR #47）**: `crates/wing-photovault-cli/src/storage_guard.rs` を新設し、操作別ポリシー（`ReadSource` / `ManagedWrite` / `MutableStorage` / `TierMove` / `ArchiveEvict` / `ConflictTarget` / `BackupWrite`）、online・`.wing-volume-id` 検証、保護ルート包含判定を各CLIコマンドへ共通化。
- **C3（#34 / PR #48）**: `JournalOpType`（18種）・`JournalState`（8種）を導入し、ジャーナル書込APIを型安全化。読込側 `JournalRow` は未知値をそのまま保持してDB・JSON契約を維持。
- **C4（#32 / PR #49）**: `commands/stats.rs`（5箇所）および `commands/status.rs` の集計キャッシュ読取・スピナー・計算・世代付き保存の定型処理を `SummaryCacheLoader` に共通化（`check` の別ポリシーキャッシュは対象外）。
- **C5（#25 / PR #50）**: `trash.rs` を `record_selector` / `box_transfer` / `restore_destination` / `report` / `box_ops` に責務別分割し、他コマンドからの共通部品参照を直接接続。
- **C6（#26 / PR #51）**: `trash/box_transfer.rs` に結果型（`ExistingDestPolicy`, `TransferMethod`, `SourceRemoval`, `BoxTransferOutcome`）と共通手順を導入し、隔離復元での元残存報告を明示化。
- **C7（#30 / PR #52）**: `commands/move_cmd.rs` を `plan` / `execute` / `render` へ分離し、通常移動とカスケード移動が共通の `MoveExecutionPlan` → `execute_move_plan` を使う構造へ統一。
- **C8（#24 / PR #53）**: `commands/conflict.rs` の単体・一括解決の 1 件実行処理（`use-backup` / `rename`）を共通関数（`execute_conflict_use_backup_pair`, `execute_conflict_rename_pair`）へ統合。
- **#29（PR #54）**: `commands/stats.rs` のフラットな boolean 群 (`StatsOpts`) を `StatsCommonOpts` + `StatsCategory` (`Summary` / `Storage` / `Gear` / `Photos`) の `StatsRequest` に整理し、CLI 引数変換を `StatsRequest::from_cli_args` へ集約、未使用の `show_all` を除去。
- **#33（PR #55）**: `commands/mod.rs`・`main.rs`・`trash.rs`・`commands/move_cmd.rs` の glob 再 export と `#[allow(unused_imports)]`（計23箇所）を全廃し、`format_resolution` を `common.rs` へ移動してモジュール依存を明示化。
- **#27（PR #56）**: Mini UI の `stats` 設定を現行 CLI と一致する単一カテゴリ選択（`Summary` / `Storage` / `Gear` / `Photos`）＋カテゴリ別オプション構造へ修正し、全 UI 選択状態の網羅テストおよび実 `wingpv` バイナリによる引数解析・実行検証テストを追加。
- **#28（PR #57）**: Mini UI の旧コマンド名（`IngestParams` / `build_import_or_ingest_args` / `build_ingest_args`・`ingest`/`sync-backup` コメント）を現行 `import` / `backup` へ整理し、標準／詳細モード差を維持したまま共通引数ヘルパを共有。

### B10-5 新旧DBでの検索・集計・固定更新

[同じデータでの比較](../benchmarks/b10-workloads.md)で検索6条件の各100件と標準3集計が一致。標準集計再生成の中央値はv10の716 msから試作の620 msに短縮。反復時の3集計キャッシュ取得は0.151 ms。100件の固定設定更新は0.365 ms。比較用テストは通常実行から除外し、releaseで別途実行した。製品CLIは引き続きv10を使用する。

### B10-4 中断・再実行・切替・復帰

[切替リハーサル](../benchmarks/b10-convert.md)で新旧の検証用コピーを開き直し、双方でファイル1,211,794件・公開ID 219,628件を確認。合成DBでプロセス終了、SQLite容量制限、未完了操作、復帰前の変更を検証した。B10専用テスト9件成功。製品の接続設定は未変更。

### B10-3 代表EXIFと旧公開IDの保全

[変換リハーサル](../benchmarks/b10-convert.md)で統合元17件を含む公開ID 219,628件を保全した。代表EXIFは219,610件。撮影日時が1秒異なる1件も既存値を維持した。出力は829.01 MiB。

### B10-2 退避・ストレージ・操作履歴の統合

[統合変換](../benchmarks/b10-convert.md)で旧表と再構成結果の全列照合に成功。退避履歴4,641件、操作履歴69,726件、外部キー違反0件。出力は826.48 MiB（VACUUM込み）。製品DBはv10のまま。

### B10-1 別ファイルへの変換

[変換リハーサル](../benchmarks/b10-convert.md)で旧コピーの所属競合を検出して停止。PR #41の判定を一時コピーに適用した場合は全列照合に成功し、元サイズ比27.75%減。統合元17件の公開IDはB10-3で保全し、コピー上の切替・復帰はB10-4で検証した。

### B9 操作履歴と未完了参照

[B9の試作](../benchmarks/b9-journal.md)で69,726件の履歴を全列照合し差分なし。未完了0件のID検索は部分索引で中央値16.76 msから約0.001 msに短縮した。回復判定は合成データで検証し、製品のrecover処理は変更していない。

### B8 ストレージ設定とホスト別観測

[B8の試作](../benchmarks/b8-storage.md)で8件のストレージ設定を全列照合し、差分なし。すべて期待するボリュームIDが未設定。旧onlineは履歴として保持し、各ホストの接続状態は未観測から開始する。製品の接続判定は変更していない。

### B7 ゴミ箱・隔離中の実体と履歴

[B7の試作](../benchmarks/b7-retention.md)で履歴4,641件を全列照合し、差分なし。ゴミ箱の1,628件はすべて元のFile IDとパスが別Contentに再利用されており、元位置への自動復元を保留する。隔離中3件は元の行が残る。実体は全件未観測。製品DBはv10のまま。

### B2 EXIFの代表選択と撮影時差

[B2の試作](../benchmarks/b2-exif.md)では219,610件の代表Contentを選択し、保存済みJSONから96 Content（86 Asset）の時差を確認した。同一撮影秒の原本候補を比較すると、現行とのサブ秒の差は0件になった。代表IDと索引付き検索列の保持を推奨する。撮影日時・機材・寸法に差が残るため、製品への適用は保留中。

### B1 AssetとContentの所属

[PR #41マージ後の再検証](../benchmarks/b1-asset-contents.md)では、元のコピーの競合1件を検出し、動画リンク後の一時コピーで428,539組の所属が一致した。単独解除は拒否され、全コピー解除後もv10と試作の所属差分は0件。14.82 MiB増加し、検索は短縮、付け替え負荷は増加した。製品への適用は保留中。

### B6 日時の保存形式

[B6の比較](../benchmarks/b6-timestamps.md)では、管理日時のUTCナノ秒整数化で205.18 MiB、B5・B4併用で375.05 MiB削減した。文字列に戻すコストがある。撮影日時とサブ秒はTEXTの維持を推奨する。Schema v10を維持し、B10での移行検証前に製品DBは切り替えない。

### B5 ストレージ内部IDの整数化

[B5の比較](../benchmarks/b5-storage-id.md)では同条件のTEXT再構築版からB5単独で120.97 MiB、B4併用で171.06 MiB削減した。バックアップ集計は約半分の時間になった。公開名からのパス照合はB5単独でやや遅くなり、内部キー解決の再利用が検討課題。製品のスキーマ変更は保留中。

### B4 ハッシュ保存形式とDB容量

[現行DBの容量分析とB4の試作](../benchmarks/b4-hash.md)では、全対象のBLOB化で50.25 MiB（全体の約4.33%相当）減った。検索の高速化は再現性が低く、単独採用を保留した。現行DBのfilesと付属索引は733.62 MiBを占める。

### 標準集計の完全再生成

[実DBコピーでの比較](../benchmarks/full-summary-refresh.md)で、標準3集計の完全再生成は初回7.67秒から0.75秒に短縮し、4回とも2秒以内だった。Schema v10を維持した。

### import の部分ハッシュ照合

v10の照合改善を含む構成でワークスペース124件成功。部分ハッシュ不明時も完全ハッシュの確認候補に残す回帰テストを追加した。

[サイズ・部分ハッシュ照合の比較](../benchmarks/partial-hash-lookup.md)では、統計更新前の実DBコピーで部分ハッシュ照合22件が2.58秒から1.14 msになった。既存のサイズ索引から候補を絞る。Schema v10と完全ハッシュ検証の条件は維持した。

### A2 集計キャッシュの部分再生成（完全再生成の改善前）

[A2の比較](../benchmarks/a2-summary-dependencies.md)では、同一内容の再登録後に標準集計を更新する時間が7.33秒から0.19 ms、カメラ名だけの変更後は7.98秒から3.28秒になった（各1回の参考値）。ファイル消失後は全標準集計の再生成が必要で約7.58秒。Schema v10を維持した。

### A8 ピークメモリ

[A8の比較](../benchmarks/a8-memory.md)では、423,143件の差分判定用一覧の作成とペアリングを続けて実行したプロセスのピークが114.19 MiBから40.98 MiBに減った。フルスキャンでは一覧を作成せず、進捗表示が必要なときだけ件数を取得する。

### A7 RAW+JPEGペアリング

[A7の比較](../benchmarks/a7-pairing.md)では、約42万ファイルのストレージでペアリングの後処理が1,714 msから298 msに短縮した。対象ストレージのファイル一覧は引き続き確認し、撮影情報の取得対象を絞った。差分スキャンでファイルの消失だけがあった場合も再判定する。

### A6 scan・importのDB書き込み

[A6の比較](../benchmarks/a6-scan-import.md)では実DBコピー上のJPEG 5,000件の再登録が880 msから144 ms、差分なしの存在確認が122 msから16 msに短縮した。ファイル読み取り・コピー・ハッシュ計算は計測外。Schema v10を維持した。

### A1・A3・A4・A5 の実装と検証

通常検索は120万件を通過した位置でも0.71 msだった。[B3の比較](../benchmarks/b3-find.md)を踏まえ、検索専用テーブルの導入は保留。[A5-1](../benchmarks/a5-find.md#a5-1)でカメラ＋レンズ検索の先頭100件は0.92 ms、12件と該当なしの条件は約110 msになった。

[A5-2](../benchmarks/a5-find.md#a5-2)では2025年指定の先頭100件が0.41 ms、JPEG指定が0.56 msになった。[A5-3](../benchmarks/a5-find.md#a5-3)では日時不明の行に切り替わるページが5.44 msになり、末尾まで全4,134件のIDと順序を確認した。

A1でストレージの確認日時だけが変わった場合の再集計を削減。statusとstatsはキャッシュ取得時に最新の確認日時を反映する。実DBコピーでの命中時の中央値（2〜5周目）はstatus 0.27ms、stats 0.08ms、coverage 0.02ms。差分なしのスキャン自体の所要時間は未計測。

[A5の比較](../benchmarks/a5-find.md)では、通常の先頭100件取得が1,417 msから0.54 msに短縮した（DB API、ウォーム時の中央値）。件数が不足する場合は従来の検索に戻る。DB変換は不要。

[A4の比較](../benchmarks/a4-index-review.md)では、索引3本の削減で使用ページが47.8 MiB減ったが、ストレージ別件数取得が遅くなり、マニフェスト出力の実行計画に一時ソートが加わった。スキーマはv10のまま維持する。

[A3の比較](../benchmarks/a3-sqlite-stats.md)では、PRAGMA optimize適用後にキャッシュを使わないstatusが平均2.34秒から1.56秒に短縮した（2・3周目）。通常検索の一時ソートは残り、統計作成の自動実行は保留した。

[A5-4](../benchmarks/a5-find.md#a5-4)で16条件を比較した。ISO 65535以上の検索は1,076 msから83 msに短縮した。役割指定で該当なしの場合は約318 msかかる。

### PR #35 時点の比較（A5 適用前）

| 処理 | 改善前 | 改善後 |
|---|---:|---:|
| find 先頭100件 | 2.47秒 | 1.41秒 |
| find 次の100件 | 2.49秒 | 1.43秒 |
| カメラ＋レンズ検索 | 1.89秒 | 1.44秒 |
| 標準キャッシュ再生成 | 7.77秒 | 6.06秒 |

実DBコピー（219,628 Asset、428,540 Content、1,211,727 files）を使ったrelease版DB APIの計測。検索は5周中2〜5周目の中央値、再生成は各1回の参考値。OSキャッシュは消去していない。[検索の計測条件と詳細](../benchmarks/find-2026-12-12.md)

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
- **自動テスト**: ワークスペース 164 件成功・2 件 ignored（実画像コーパス E2E 1 件・実 DB 比較 1 件）。別途、Mini UI 10 件成功（実 `wingpv` バイナリによる引数解析・実行検証を含む）。
- **ブラインドテスト基盤**: ソース非公開・期待値非開示の ZIP キット一式（`scripts/blind-test-package.ps1` / `blind-test-init.ps1` / `blind-test-verify.ps1`、`docs/development/testing/templates/BLIND_TEST_MISSION.md` / `test-env.psd1`、`docs/development/testing/BLIND_TEST_ANSWER_KEY.md`）。別マシン実機（5 ストレージ＋SMB 2 台）で通常 M01〜M16 ＆敵対的 T01〜T20 を完走し、P0=0・発見した 19 件すべてを修正＆回帰テスト化済み（PR #8〜#12）。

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

<a id="d-git"></a>

### D工程のブランチと引き継ぎ

1. 計画文書とD0は最新の `main` からトピックを切り、PRで `main` に統合する。D0完了後にv10安定版のタグ・実行ファイル・設定と復帰手順を保全し、そのコミットから `develop/v11` を作成する。既配布版との誤接続を避けるため新旧のDB名、設定、実行ファイルを分ける。
2. D1〜D12は最新の `develop/v11` からIssueごとにトピックを切り、PRのbaseを明示的に `develop/v11` に指定する。E工程で正式移行を承認するまで `main` はv10を維持する。統合先への直接pushは禁止。
3. 着手前に AGENTS.md、GEMINI.md、[作業一覧](phase5-roadmap.md#d-plan)、対象Issueと前提PRを確認する。担当者・ブランチ・対象ファイルをIssueで共有し、他の担当者と重複する変更を調整する。D1の正準仕様確定まではB系試作を製品仕様とみなさない。
4. 各PRに対象Issue、正常系・拒否系の再現手順、検証結果、未検証事項、後続への申し送りを記載する。`cargo test --workspace` と `cargo clippy --workspace --all-targets -- -D warnings` を実行し、UI変更時はMini UIもテストする。仕様・ADRを同期し、統合後に完了条件とIssueの状態を確認する。

- ローカル専用設定（`wing-photovault.toml`, `eagle.toml`, `test-*.toml`）と DB（`*.db*`）は `.gitignore` 対象のため、各マシンで個別に配置して運用する。
