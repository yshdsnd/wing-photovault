# WING PhotoVault — 開発ロードマップ・これからの予定 (`ROADMAP.md`)

> 本ファイルは、**進行中の作業と今後の計画（Phase 5〜8）**を管理します。
> 現在の実装済み機能・テスト状況・実データベンチマーク・Git 運用ルールは **[docs/STATUS.md](STATUS.md)** を参照してください。
> 全体の正準仕様は **[docs/WING-PhotoVault-spec.md](WING-PhotoVault-spec.md)** にあります。

---

## Phase 5: 大規模性能改善・リファクタリング（進行中）

約121万ファイルの実DBコピーで検索・集計を計測した。件数制限付き検索の詳細取得を後回しにし、標準キャッシュ再生成時の重複集計を削減した。[STATUS.md](STATUS.md) に実測値と検証条件を記載する。

### 5-1. 現行スキーマでの改善

A1・A2・A5〜A8 の実装と A3・A4 の比較を完了した。[B3の比較](benchmarks/b3-find.md)を踏まえ、検索専用テーブルの導入は保留し、既存索引で追加フィルター検索と日時不明ページを改善した。[標準集計の完全再生成](benchmarks/full-summary-refresh.md)は実DBコピーで初回0.75秒となり、2秒目標を達成した。

| ID | 状態・優先度 | 作業 |
|---|---|---|
| A1 | 実装済み | ストレージ確認日時だけの更新では集計世代を維持し、読取時に最新の確認日時を反映する |
| A2 | 実装済み | [集計の依存関係と部分再生成](benchmarks/a2-summary-dependencies.md)。共通世代を維持し、影響のない集計を引き継ぐ |
| A3 | 検証済み | [SQLite統計の比較](benchmarks/a3-sqlite-stats.md)。A4でもstatus再集計の短縮を確認。自動導入は保留 |
| A4 | 検証済み | [索引3本の削減比較](benchmarks/a4-index-review.md)。マニフェスト出力とA5の日時順検索を考慮し現状維持 |
| A5 | 実装済み | [findの日時順検索](benchmarks/a5-find.md)。通常・ストレージ指定のページ取得を高速化。同日時・日時不明を含むページ送りを検証 |
| A5-1 | 実装済み | [カメラ・レンズ検索](benchmarks/a5-find.md#a5-1)。少数・該当なしの機材条件も検証 |
| A5-2 | 実装済み | [撮影日・ファイル形式検索](benchmarks/a5-find.md#a5-2)。日付範囲とカーソルの併用、低頻度形式と該当なしを検証 |
| A5-3 | 実装済み | [日時不明の行を含むページ送り](benchmarks/a5-find.md#a5-3)。日時の境界から最終ページまで検証 |
| A5-4 | 実装済み | [低頻度・該当なしを含む16条件](benchmarks/a5-find.md#a5-4)を比較。撮影条件・役割・ストレージ配置の検索を改善 |
| A6 | 実装済み | [scan・importのDB書き込み](benchmarks/a6-scan-import.md)。SQLを再利用し、同値のアセットとファイル索引の更新を削減 |
| A7 | 実装済み | [RAW+JPEGペアリング](benchmarks/a7-pairing.md)。ファイル一覧から統合・曖昧判定の候補を絞り、従来の全件処理と比較 |
| A8 | 実装済み | [スキャン・ペアリングのピークメモリ](benchmarks/a8-memory.md)。フルスキャンの一覧保持を省き、差分判定と候補抽出のメモリを削減 |

**性能目標案**（同じ実DBコピー・releaseビルドのDB APIで評価）

| 操作 | 目標 |
|---|---:|
| 通常検索の先頭・次ページ（各100件） | 各100ms以下 |
| カメラ＋レンズ検索（100件上限） | 300ms以下 |
| 標準集計キャッシュ再生成 | 2秒以下 |
| キャッシュ命中時の集計取得 | 繰り返し時1ms未満を維持 |

### 5-2. DBの再設計候補と移行

同一入力で現行版と比較し、結果の整合性、性能、容量、更新負荷を確認して採否を決める。スキーマの版番号は採用内容に応じて決める。

| ID | 検討内容 |
|---|---|
| B1 | [PR #41マージ後に所属の一意制約を再検証](benchmarks/b1-asset-contents.md)。Contentの親は最大1つ。未確定を許し、競合時は移行停止。全コピー解除後の所属一致を確認。関連表と退避・復元の一括更新をB7・B10で検証する |
| B2 | [Content別EXIF・代表選択と撮影時差を試作](benchmarks/b2-exif.md)。代表IDと索引付き検索列を保持する案。各抽出経路、差分更新、既存の補正値保護を製品化前に検証する |
| B3 | [検索専用テーブルを試作・比較](benchmarks/b3-find.md)。既存索引での改善を先に検証し、目標未達なら更新・再構築コストを含めて再評価 |
| B4 | [ハッシュのBLOB化を比較](benchmarks/b4-hash.md)。全対象で50.25 MiB削減。検索性能は変動があり単独採用を保留。B5への追加で50.09 MiB削減。外部の16進表記は維持 |
| B5 | [公開ストレージ名を維持した内部IDの整数化を比較](benchmarks/b5-storage-id.md)。単独で120.97 MiB削減。次期スキーマの候補として公開名解決のコストを再検証する |
| B6 | [日時の保存形式を比較](benchmarks/b6-timestamps.md)。管理日時をUTCナノ秒整数にすると205.18 MiB削減。撮影日時とサブ秒はTEXT維持を推奨。移行時の範囲・表記検査をB10で検証 |
| B7 | [退避中の実体と履歴の分離を試作](benchmarks/b7-retention.md)。元パス再利用1,628件を検出。B8で観測条件、B10で復元・削除と障害復旧を検証する |
| B8 | [設定とホスト別観測の分離を試作](benchmarks/b8-storage.md)。8件とも期待ID未設定。実機確認、並行更新、ホスト別の参照経路を製品適用前に検証する |
| B9 | [操作履歴と未完了参照の分離を試作](benchmarks/b9-journal.md)。一覧高速化には部分索引が有効。B10で未完了時の切替停止と回復後の再検査を検証する |
| B10 | [B10-4 中断・再実行とコピー上の切替・復帰](benchmarks/b10-convert.md)、[B10-5 検索・集計・固定更新の比較](benchmarks/b10-workloads.md)を実施。試作の標準集計は中央値620 ms。製品の全読み書き経路、CLIの切替と書き込み再開後の復帰は未検証 |

**B2の撮影時差情報（検討案）** EXIFの `OffsetTimeOriginal` をContentごとに符号付き分数 `captured_offset_minutes` で保持する。UTCは0、不明はNULLとし、PCの時差を補わない。Assetの代表日時・サブ秒・時差は同じContentから選ぶ。検索と日付分類はカメラの記録日時を維持し、時差が判明した場合のみ絶対時刻への換算を検討する。B10では既存の撮影日時を保持し、日付境界をまたぐ時差、負の時差、未記録、複数Content間の不一致を検証する。

**互換性を失う場合は切替前にB10を完成させる。** 旧DBを保存し、整合したスナップショットから別ファイルへ変換する。ID・評価・所属・退避先・操作履歴を照合し、未完了操作や移行不能データが残る場合は切替を止める。事前確認、中断後の再実行、旧DBへ戻す手順をテストする。

### 5-3. C工程 — v10のまま責務を分割する（完了：C1〜C8 + 独立Issue #27〜#29, #33）

C1〜C8 および独立Issue 4件（#27〜#29, #33）をすべて完了した。B10-5までの検証結果を比較基準に、既存のCLI引数、JSON出力、DB更新結果を維持したまま責務分割・共通化・Mini UI 整合性修正を完了した。

| 順序 | 状態 | 対象 | 完了条件 |
|---|---|---|---|
| C1 | 完了 | #31 DBのrepo.rs | 公開APIを維持して検索・集計・登録・退避・履歴を機能別に分割し、新旧比較テストを再実行できる |
| C2–C4 | 完了 | #23 ストレージ確認、#34 ジャーナル型、#32 集計キャッシュ | 接続判定、状態遷移、キャッシュ失効の規則が各呼び出し元で一致する |
| C5–C6 | 完了 | #25 ゴミ箱、#26 箱間移動・復元 | 元パス再利用時の上書き防止と元削除条件を共通テストで確認する |
| C7–C8 | 完了 | #30 move、#24 conflict | 計画と実行、単体と一括の結果が一致する |
| 独立枠 | 完了 | #29 stats要求型、#33 CLI依存明示、#27/#28 Mini UI | CLIカテゴリ要求型・明示import・Mini UI統計選択と引数生成の整合をテストで確認する |

#### 関連Issue（全12件完了）

構造変更と挙動変更を別PRに分けて実施済み。

- [#23](https://github.com/yshdsnd/wing-photovault/issues/23) ストレージ安全確認の共通化（完了 / PR #47）
- [#24](https://github.com/yshdsnd/wing-photovault/issues/24) conflictの単体・一括処理の共通化（完了 / PR #53）
- [#25](https://github.com/yshdsnd/wing-photovault/issues/25) trash.rsの責務別分割（完了 / PR #50）
- [#26](https://github.com/yshdsnd/wing-photovault/issues/26) 箱間移動・復元と元削除条件の整理（完了 / PR #51）
- [#27](https://github.com/yshdsnd/wing-photovault/issues/27) Mini UIの統計選択の修正（完了 / PR #56）
- [#28](https://github.com/yshdsnd/wing-photovault/issues/28) Mini UIの旧名称と引数生成の整理（完了 / PR #57）
- [#29](https://github.com/yshdsnd/wing-photovault/issues/29) statsのカテゴリ別要求型（完了 / PR #54）
- [#30](https://github.com/yshdsnd/wing-photovault/issues/30) moveの計画・実行・表示の分離（完了 / PR #52）
- [#31](https://github.com/yshdsnd/wing-photovault/issues/31) DBのrepo.rsの機能別分割（完了 / PR #46）
- [#32](https://github.com/yshdsnd/wing-photovault/issues/32) statsのキャッシュ読取・計算・保存の共通化（完了 / PR #49）
- [#33](https://github.com/yshdsnd/wing-photovault/issues/33) CLIのモジュール依存の明示（完了 / PR #55）
- [#34](https://github.com/yshdsnd/wing-photovault/issues/34) journalの操作・状態の型整理（完了 / PR #48）

### 5-4. D工程 — 次期スキーマの製品実装（計画）

製品版番号はv11を仮称とする。検証用の1003は製品に接続しない。B1・B2・B5〜B9を採用候補とし、B3の検索専用表とB4のハッシュBLOB化は保留する。

| 順序 | 作業 | 完了条件 |
|---|---|---|
| D1–D3 | db-schema.md確定、生成・世代判定、内部IDと日時の変換 | 対応外DBへの書き込みを拒否し、公開名とローカル撮影日時を維持する |
| D4–D6 | Asset・Content・File、代表EXIF、検索・集計 | 旧公開IDと補正値を保全し、所属変更後も代表値・検索・集計が一致する |
| D7–D8 | scan・import・ingest、backup・verify・move | 差分登録、複数ストレージ、未接続・誤接続を含む読み書きを検証する |
| D9–D10 | 隔離・ゴミ箱・復元、journal・recover | 退避先、履歴、未完了操作の整合を中断前後で確認する |
| D11–D12 | 変換ツールの製品化、CLI・Mini UI対応 | 事前検査・別ファイル変換・照合・切替・復帰を製品経路で実行できる |

### 5-5. E工程 — 統合試験と移行判断（計画）

- E1〜E3で全コマンドの新旧比較、実DBコピーでの性能目標の再測定、実画像コーパスでのスキャンとEXIF検証を行う。
- E4〜E6で複数ストレージの接続障害、容量不足、プロセス中断、製品CLIによる切替と復帰を検証する。新DBへの書き込み後は差分の保全を確認できるまで旧DBへの自動復帰を禁止する。
- E7でREADME、仕様書、運用手順を更新する。旧DBの保存、全件照合、未完了操作の解消と復帰手順の確認を終えてから本番移行を判断する。

---

## Phase 6: 常駐バックグラウンド運用・自動化（仕様検討中 / Proposed）

> **基本設計メモ（2026-12 議論反映）**:
> - CLI のみで裏ジョブを走らせると存在を忘れやすいため、**ジョブ台帳（`background_jobs`）→ GUI ジョブモニター＆タスクトレイ常駐 → バックグラウンド起動（`-b` / 設定オプトイン）**の順に整備する。
> - 既定は全コマンドフォアグラウンド（最小驚き原則）とし、`-b` / `--background` または `[jobs].default_background` でオプトイン切替可能にする（`-n`・`--format json|jsonl`・非 TTY 時は設定を無視して常に FG）。

### 6-0. `scan` 時の外部リネーム・フォルダ移動の自動追従（独立枠）
- エクスプローラー等での外部リネーム／同ストレージ内フォルダ移動に対し、`scan` 完了時に同一ストレージ内で「消えた旧パス（`missing`）」と「増えた新パス（`present`）」の `content_id` 一致を検知して Asset ID 維持のまま自動統合（不要な `missing` 残存を解消）。

### 6-1. ジョブ台帳＆可視化コア（CLI + DBスキーマ拡張）
- `background_jobs` テーブルと `wingpv jobs`（一覧・進捗・速度・ETA・`--format json`・`--follow`・安全な `pause`/`resume`/`cancel`）を実装。
- フォアグラウンド実行中でも進捗・対象ストレージ・PID を `background_jobs` へ記録し、別ターミナルや GUI から監視可能にしつつ同一ストレージの重複書き込み競合を自動キューイング／ガード（`[performance].max_queued_jobs` 上限）。

### 6-2. タスクトレイ常駐の監視・運用コンソール UI（`wingpv-mini-ui` 拡張）
- UI/Core 分離原則を維持（`wingpv jobs --format json` のみ参照、SQLite 非直接アクセス）。
- 実行中／待機中／完了ジョブのプログレスバー・転送速度・ETA・一時停止／キャンセル操作、タスクトレイ常駐バッジ、完了・失敗時の OS 標準トースト通知（Windows / macOS / Linux、ヘッドレス自動スキップ）。

### 6-3. バックグラウンド起動・再起動自動再開・割り込み・時間バジェット
- `-b` / `--background`、`-f` / `--foreground`、`[jobs].default_background`、起動時のカード抜去注意メッセージ。
- OS ログオン時スタートアップ連携 `wingpv jobs --resume-interrupted`（PID 不在ジョブの `operation_journal` 回復＋オンライン確認後の冪等自動再開；カード取り込み系は `manual`、オフラインは保留の Fail Closed）。
- 長時間 `verify` / `scan` 実行中への `import` / `backup` 協調的割り込み一時停止＆自動再開。
- 時間バジェット（`--max-duration` で日次 `verify` を少しずつ消化）・電源連動（`--ac-power-only`）・スリープ復帰後の自動レジューム。

### 6-4. Windows 側からの NAS ローカルスキャン SSH キック＆進捗モニター
- SMB ボトルネックを避け、SSH 経由で NAS ローカル `wingpv` / `wingpv-agent`（~90 MB/s）を起動〜自動 `manifest import`（鍵認証・ホスト鍵検証・最小権限・コマンドインジェクション対策必須）。

---

## Phase 7: 写真ブラウザー・ビジュアル選別 UI・配布整備（将来検討 / Proposed）

- サムネイル生成＆仮想スクロール対応の高速写真ブラウザー UI
- `derivatives` のビジュアル比較プレビュー（RAW 埋め込みプレビュー vs 候補）・確信度フィルタ・別物除外マーク＆`derivatives --unlink` UI 連携
- 連写グルーピング（`groups`）・評価（`rate`）・タグ・重複ビジュアル比較
- マルチターゲット静的ビルド配布

---

## Phase 8: 外部サービス連携・AI 発展機能（将来検討 / Proposed）

- Google フォト縮小 JPEG 連携（`upload-gphotos`）
- 外部現像／AI ツール連携（Photoshop ACR / Canon DPP / NNIP・Upscaling Tool 等、実機確認のうえ検討）
- 類似画像・ピント・ブレ判定
- iOS PhotoKit コンパニオン連携
