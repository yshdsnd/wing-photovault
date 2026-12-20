# WING PhotoVault — 開発ロードマップ・これからの予定 (`ROADMAP.md`)

> 本ファイルは、**完了した Phase 5 の記録と今後の計画（Phase 6〜8）**を管理します。
> 現在の進捗・テスト状況・Git 運用ルールは **[docs/development/STATUS.md](STATUS.md)** を参照してください。
> 全体の正準仕様は **[docs/development/WING-PhotoVault-spec.md](WING-PhotoVault-spec.md)** にあります。

---

## Phase 5: 大規模性能改善・リファクタリング（完了）

[F工程（F1〜F23）](refactoring.md) を完了し、[F23 評価](history/f23-review.md) で重複削減・責務分割と全構成の回帰試験を確認した。あわせて、同一ストレージ内の外部移動追従（PR #184 / #137）と `missing` のコピー有無・整理判定（PR #185・#186）を完了した。実機での手動確認（[#113](https://github.com/yshdsnd/wing-photovault/issues/113)）は一般配布前の確認ゲートとして [STATUS.md](STATUS.md) で引き続き管理する。

約121万ファイルの実DBコピーで検索・集計を計測した。件数制限付き検索の詳細取得を後回しにし、標準キャッシュ再生成時の重複集計を削減した。[開発履歴](history/STATUS-HISTORY.md) と [benchmarks/](benchmarks/) に実測値と検証条件を記載している。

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

<a id='d-plan'></a>

### 5-4. D工程 — Schema v11 製品実装

[親Issue #59](https://github.com/yshdsnd/wing-photovault/issues/59) · [マイルストーン](https://github.com/yshdsnd/wing-photovault/milestone/1) · [ブランチ運用](STATUS.md#d-git)

**対象範囲**　既存機能の移植、安全性強化、データ基盤の刷新に限定する。本体では `db init` で新しいカタログを作り、スキャンで登録する。初回スキャンを短縮したい場合のみ、独立ツール `wingpv-migrate` で旧 DB から新規カタログへ取り込む。Live Photosのペアリング（[#42](https://github.com/yshdsnd/wing-photovault/issues/42)）、一括補正CLI、補正GUI、高度な時差検索は別途扱う。

#### [D1設計契約・移行対応表](schema-v11.md) と決定事項

- **B1**　Contentの所属は0または1 Asset。複数コピーの所属は一括更新し、統合元の公開IDは永続的に統合先へ解決する。所属や評価に曖昧さが残る場合は変換を止める。
- **B2・B6**　Content別原本EXIF、代表IDと検索列、ユーザー補正を分離する。v10で補正有無が不明な既存値は由来を記録して保護する。撮影日時・サブ秒はTEXT、時差は符号付き分数（不明NULL、UTCは0）。日時と対応する時差だけを採用し、PCの時差で補完しない。検索・日付分類は現地日時、管理日時はUTCナノ秒整数。
- **B5・B8**　ストレージ公開名を保ち、内部IDを整数化する。接続観測はホスト別に未観測から開始する。検証元8件は期待ID未登録のため、登録・再登録手順を整えて段階的に厳格化する。識別不一致・状態不明では変更を拒否し、最終的に書き込みは識別一致かつ権限のある対象に限定する。未接続をmissingにしない。
- **B7・B9**　退避実体と履歴を分離する。元パス再利用1,628件を踏まえ、元File IDだけで復元しない。実体と復元先を照合し、衝突時は明示選択を求める。操作履歴を保全し、未完了参照に部分索引を使う。
- **保留**　B3の検索専用表とB4のハッシュBLOB化は導入しない。既存索引とハッシュTEXTを維持する。

#### 作業一覧と完了条件

前提欄は統合順を示す。D11aはD2直後から進め、D3〜D10の各PRで変換・照合ケースを追加する。D10aはファイル更新経路より先に実装する。

| Issue | 前提 | 作業 | 完了条件 |
|---|---|---|---|
| [D0 #60](https://github.com/yshdsnd/wing-photovault/issues/60) | — | v10運用版を保全し、新旧の誤接続を防ぐ | v10の既存動作を維持し、v11相当・1003・未知世代を接続設定変更やDDLの前に拒否。入力不変をテストする。 保全する版のコミット、バイナリ、設定、起動と復帰の手順を記録し、専用コピーで確認する。 |
| [D1 #61](https://github.com/yshdsnd/wing-photovault/issues/61) | D0 | v11のデータモデルとv10変換対応表を確定する | 全表・列の変換元、制約、索引、NULL、削除規則、世代判定、異常時の停止条件を定義する。 公開ID別名、補正値の由来、退避実体、ホスト別観測、未完了操作を含め、各不変条件をテスト項目に対応付ける。 現行コマンドとDBアクセス箇所をD3〜D12に割り当て、旧SQLを除去する順番と各PRでビルドを維持する方法を決める。 |
| [D2 #62](https://github.com/yshdsnd/wing-photovault/issues/62) | D0 D1 | v11の明示初期化と世代判定を実装する | 新規初期化したv11を再接続できる。読み取り専用・通常接続ともv10、1003、未知、世代情報不整合を拒否する。 既存の空ファイルや欠損DBを自動初期化しない。v10には変換手順を案内し、拒否時に変更がないことを確認する。 |
| [D3a #63](https://github.com/yshdsnd/wing-photovault/issues/63) | D2 | ストレージ内部キーとホスト別の接続判定を導入する | 別ホストでは未観測から開始し、未登録・一致・不一致・未接続を区別する。識別子の登録と再登録手順を用意する。 未登録からの段階移行、誤接続拒否、read_only・external保護を操作別にテストする。 |
| [D3b #64](https://github.com/yshdsnd/wing-photovault/issues/64) | D2 | 管理日時と撮影日時の変換規則を実装する | 範囲端、精度、負の時差、日付境界、不明とUTCの区別を往復検証する。不正値は対象を報告し変換停止する。 |
| [D4 #65](https://github.com/yshdsnd/wing-photovault/issues/65) | D3a D3b | 所属の一意性と旧公開IDの永続解決を実装する | 複数コピー、単独解除拒否、全解除、再統合、別名の連鎖と循環、評価競合をテストする。曖昧な統合は停止する。 B1とB10の統合元IDを含むケースで旧IDから現Assetを解決し、一覧件数に重複計上しない。 |
| [D5 #66](https://github.com/yshdsnd/wing-photovault/issues/66) | D4 | 原本EXIF、代表選択、ユーザー補正を分離する | native、CR3、ExifToolで日時と対応する時差を取得する。推測で時差を補わない。 再抽出・所属変更・代表変更時は対象のみ再選択し、補正、解除、既存日時1秒差、時差競合を検証する。 |
| [D6 #67](https://github.com/yshdsnd/wing-photovault/issues/67) | D5 | 検索・集計・評価更新をv11に移す | 検索6条件の全項目、順序、カーソル、標準3集計、固定100件更新を照合する。観測状態など意図した差異は明記する。 補正・所属変更後のキャッシュ失効を確認し、一時トリガーなしで性能目標と比較する。 |
| [D7 #69](https://github.com/yshdsnd/wing-photovault/issues/69) | D5 D10a | scan・import・ingestの登録経路を移す | 再実行で重複せず、所属・代表・集計が一致する。途中失敗時に原本と再開に必要な記録を保全する。 |
| [D8 #70](https://github.com/yshdsnd/wing-photovault/issues/70) | D7 | backup・verify・moveをホスト別の接続判定に統一する | 正常、未接続、誤接続、途中切断、容量不足を再現し、検証失敗時に元ファイルが残る。dry-runで変更しない。 |
| [D9 #71](https://github.com/yshdsnd/wing-photovault/issues/71) | D4 D10a | 退避実体と履歴を分離し、安全な復元を実装する | 元File ID・パス再利用、退避実体未観測、欠落、内容不一致、復元先衝突を再現し、上書きを防ぐ。衝突時は明示選択を要求する。 |
| [D10a #68](https://github.com/yshdsnd/wing-photovault/issues/68) | D4 | 操作履歴と未完了操作の記録基盤を先行実装する | 開始・進行・完了・失敗の各遷移で履歴と未完了参照が一致する。未完了0件と複数件をテストする。 |
| [D10b #72](https://github.com/yshdsnd/wing-photovault/issues/72) | D7 D8 D9 D10a | recoverと各操作の中断復旧を統合する | 再試行で処理を二重適用せず、判定不能な場合は保留し、未解決のまま移行できないことを確認する。 |
| [D11a #73](https://github.com/yshdsnd/wing-photovault/issues/73) | D2 | 独立したwingpv-migrateと変換試験基盤を先行作成する | 整合したスナップショット、WAL、空き容量、未完了操作、既存出力を検査する。入力不変、別ファイル出力、進捗、異常報告を検証する。 D3〜D10の各PRで対象の変換と照合を追加できる。未完成の出力は切替対象にしない。 |
| [D11b #74](https://github.com/yshdsnd/wing-photovault/issues/74) | D6 D7 D8 D9 D10b D11a | 全件照合・切替・復帰を製品化する | 公開ID、所属、評価、補正、ファイル、退避、履歴、外部キーを全件照合する。不一致・中断時は元DBを維持し、新規出力で再試行する。 切替前後の中断、別プロセスの更新、書き込み再開前の復帰をテストする。再開後は自動復帰を禁止し、両DBを保全する。 |
| [D12 #75](https://github.com/yshdsnd/wing-photovault/issues/75) | D11b | CLI・Mini UI・Agentの統合と旧経路の除去を確認する | 製品本体にv10用SQL・自動変換・1003用接続経路が残っていない。旧設定での誤起動、JSON出力、進捗、終了コードを確認する。 E工程向けに実機・実画像・実DB検証の手順、未検証事項、切替中止条件を引き渡す。 |

**E工程への引き渡し**　合成DB・一時ファイル・専用コピーで検証し、B10の比較結果と製品経路の実測を区別する。変換・切替中は書き込みを停止し、直前に両世代と未完了操作を再検査する。切替後の読み取り検証を経て明示的に書き込みを再開する。自動復帰は再開前かつ両世代の不変を確認できた場合だけ許可する。再開後は両DBを保全し、差分を確認する。

<a id="5-5-e工程--統合試験と移行判断計画"></a>

### 5-5. E工程 — 旧版との機能比較と利用判断

- E1〜E3 で新規 DB から主要機能・性能・実画像処理を比較し、E4〜E6 で媒体保護、障害復旧、DB 復元と再構築を確認した。
- [E7 判定と手順](history/e7-readiness.md) では Windows ローカル環境での新規利用を可とし、一般配布は [実機確認 #113](https://github.com/yshdsnd/wing-photovault/issues/113) の結果を踏まえて再判定する。
- 旧 DB の変換は全件走査を短縮する任意の手段。変換の成否は機能試験の合否に含めない。D11b の切替条件は変換経路にのみ適用する。

---

## Phase 6: 常駐バックグラウンド運用・自動化（仕様検討中 / Proposed）

> **基本設計方針（2026-12 更新）**:
> - Phase 5 で整備したデータ管理基盤の上に載せる **ジョブ実行・自動運用基盤** として構築し、Phase 7 の高速ビジュアル UI へ接続する。Core の大規模リファクタリングは繰り返さず、既存の CLI・安全確認機構・操作ジャーナル（`journal_history` / `journal_pending`）・ホスト別接続判定（`mount_probe`）を再利用する。
> - **既定は全コマンドフォアグラウンド**（最小驚き原則）とし、`-b` / `--background` または `[jobs].default_background` でオプトイン切替可能にする（`-n`・`--format json|jsonl`・非 TTY 時は設定を無視して常に FG）。常駐プロセスなしでも従来の CLI 単独動作を維持する。
> - **ジョブ台帳（`jobs`）と操作ジャーナルの責務分離**: ジョブ単位の実行状態・キュー・優先度・進捗・一時停止/中断要求はジョブ台帳が担い、個別ファイル操作の検証・復旧・監査証跡は既存の `journal_history` / `journal_pending` が担う。状態遷移では `Paused` と `Interrupted`、`Failed` と `Blocked`（未接続等）を区別する。
> - 旧計画の「6-0: `scan` 時の外部リネーム・フォルダ移動の自動追従」は、Phase 5（Schema v11 の `asset_contents` および PR #184〜#186 の移動追従・`missing` 判定）で日常運用に必要な安全要件を満たしたため完了扱いとする。

### 工程一覧

| ID | 工程 | 主な内容 | 優先度 |
|---|---|---|---|
| **6-0** | アーキテクチャ設計（ADR） | 常駐モデル（CLI デタッチ vs 常駐マネージャー＋CLI ワーカー）、ジョブ台帳の DB 配置（専用 DB 分離 vs Schema v12 昇格）、通信方式（CLI+JSON → ローカル IPC への段階進化）、状態遷移、リソース管理モデルを確定する | 最優先 |
| **6-1** | ジョブ台帳＆構造化進捗 | `jobs` 台帳と `wingpv jobs`（一覧・進捗・速度・ETA・`--format json`・`--follow`）、CLI 共通の構造化進捗イベント、同一ストレージ競合の Fail-Closed ガードを実装。フォアグラウンド実行も台帳へ記録し外部から監視可能にする | 高 |
| **6-2** | 実行・リソース管理 | ワーカー実行、キュー上限（`[performance].max_queued_jobs`）、優先度、物理デバイス・読み書き・DB 更新を考慮したリソース調停を実装する | 高 |
| **6-3** | バックグラウンド実行 | `-b` / `--background`、`-f` / `--foreground`、`[jobs].default_background`、起動時のカード抜去注意メッセージを実装する | 高 |
| **6-4** | Mini UI・常駐監視 | `wingpv-mini-ui` を拡張し（UI/Core 分離原則を維持、`--mini-ui-protocol` を更新）、実行中／待機中／完了ジョブのプログレスバー・速度・ETA・安全な協調制御（`child.kill()` からの移行）、タスクトレイ常駐バッジ、完了・失敗時の OS 標準通知（ヘッドレス自動スキップ）、二重起動防止を実装する | 高 |
| **6-5** | 中断・復旧・再開 | ファイル／バッチ境界での安全な `pause` / `resume` / `cancel`（既存の `PauseGate` を横展開）と、OS ログオン時スタートアップ連携 `wingpv jobs --resume-interrupted` を実装。PID 再利用検知・設定/カタログ/ストレージ識別子の再検査・`journal_history` / `journal_pending` 回復・`mount_probe` オンライン確認後の冪等再開を `scan`/`verify` → `backup` → `move`/`import` の順で段階対応する（カード取り込み系は `manual`、オフラインは `Blocked` 保留の Fail Closed） | 高 |
| **6-6** | 定期実行・時間バジェット・割り込み | 定期実行ポリシー（`scan` / `verify` / `backup` / DB バックアップ / 期限確認）、時間バジェット（`--max-duration` で日次 `verify` を少しずつ消化、`scan` 打ち切り時は `missing` 判定をスキップ）、電源連動（`--ac-power-only`）、スリープ復帰後の自動レジューム、長時間 `verify` / `scan` への `import` / `backup` 協調的割り込み一時停止＆自動再開を実装する | 中 |
| **6-7** | NAS ローカルスキャン SSH キック | SMB ボトルネックを避け、SSH 経由で NAS ローカルの `wingpv` / `wingpv-agent` を起動〜自動 `manifest import` 連携。`wingpv-agent` への構造化進捗出力追加、公開鍵認証・ホスト鍵検証（`StrictHostKeyChecking=yes` / `BatchMode=yes`）・最小権限・コマンドインジェクション対策を必須とする | 中 |
| **6-8** | 統合試験・性能評価 | ストレージ切断・プロセス強制終了の障害注入、競合試験、実データ性能確認、Phase 7 接続要件（検索応答維持・GUI 終了後もジョブ継続）を検証する | 高 |

### 完了条件案（目標）

数値は実測に基づいて調整する。

- **応答性・性能**: ジョブ投入応答 100ms 以下（事前検査・プロセス起動時間を除く）、進捗更新 0.5〜1 秒間隔、常駐アイドル時の CPU 負荷ほぼゼロ、バックグラウンド実行時も Phase 5 の通常検索性能を維持。
- **安全性・互換性**: 一時停止は安全な処理境界で停止、異常終了時は原本保全と安全な復旧、ストレージ切断時は Fail Closed、GUI 終了・再起動が実行中ジョブへ影響しないこと、既存 CLI の動作・終了コードとの互換性維持。

### Phase 6 の対象外（スコープ境界）

当面は Windows を主対象とし、FreeBSD NAS 連携を維持する（macOS / Linux への可搬性は設計上確保するが、全 OS 向けネイティブ常駐サービス実装は完了条件に含めない）。本格的な写真ブラウザー、サムネイルキャッシュの本実装、ファイルシステムのリアルタイム監視、Live Photos ペアリング（[#42](https://github.com/yshdsnd/wing-photovault/issues/42)）、EXIF 一括補正 CLI / GUI、高度な時差検索は Phase 6 の本線には含めない。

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
