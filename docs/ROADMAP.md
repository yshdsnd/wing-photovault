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
| B1 | AssetとContentの所属を物理コピーから独立して管理する関連表 |
| B2 | Contentごとの抽出EXIFとAssetの代表値の分離・選択規則 |
| B3 | [検索専用テーブルを試作・比較](benchmarks/b3-find.md)。既存索引での改善を先に検証し、目標未達なら更新・再構築コストを含めて再評価 |
| B4 | ハッシュのTEXTからBLOBへの変更。外部の16進表記は維持 |
| B5 | 公開ストレージ名を維持した内部IDの整数化 |
| B6 | 日時の保存形式、サブ秒、タイムゾーン不明値の扱い |
| B7 | ゴミ箱・隔離中の実体、元パス、存在状態、履歴の分離 |
| B8 | ストレージ設定・ホスト別マウント・観測状態の整理 |
| B9 | 操作履歴と未完了ジャーナルの参照・回復手順の整理 |
| B10 | 旧DBから新DBへの変換ツールと移行検証 |

**互換性を失う場合は切替前にB10を完成させる。** 旧DBを保存し、整合したスナップショットから別ファイルへ変換する。ID・評価・所属・退避先・操作履歴を照合し、未完了操作や移行不能データが残る場合は切替を止める。事前確認、中断後の再実行、旧DBへ戻す手順をテストする。

### 5-3. 既存Issueのリファクタリング

構造変更と挙動変更を別PRに分ける。特にDBのファイル分割とスキーマ移行は独立させる。

- [#23](https://github.com/yshdsnd/wing-photovault/issues/23) ストレージ安全確認の共通化
- [#24](https://github.com/yshdsnd/wing-photovault/issues/24) conflictの単体・一括処理の共通化
- [#25](https://github.com/yshdsnd/wing-photovault/issues/25) trash.rsの責務別分割
- [#26](https://github.com/yshdsnd/wing-photovault/issues/26) 箱間移動・復元と元削除条件の整理
- [#27](https://github.com/yshdsnd/wing-photovault/issues/27) Mini UIの統計選択の修正
- [#28](https://github.com/yshdsnd/wing-photovault/issues/28) Mini UIの旧名称と引数生成の整理
- [#29](https://github.com/yshdsnd/wing-photovault/issues/29) statsのカテゴリ別要求型
- [#30](https://github.com/yshdsnd/wing-photovault/issues/30) moveの計画・実行・表示の分離
- [#31](https://github.com/yshdsnd/wing-photovault/issues/31) DBのrepo.rsの機能別分割
- [#32](https://github.com/yshdsnd/wing-photovault/issues/32) statsのキャッシュ読取・計算・保存の共通化
- [#33](https://github.com/yshdsnd/wing-photovault/issues/33) CLIのモジュール依存の明示
- [#34](https://github.com/yshdsnd/wing-photovault/issues/34) journalの操作・状態の型整理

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
