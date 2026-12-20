# F工程 — 重複処理の共通化と責務分割

同じ仕様の修正を一か所で済ませ、操作ごとの安全条件を追跡しやすくする。DB スキーマ、公開 API、CLI 引数・出力、実ファイルへの作用を維持する。原則として最新の `main` から 1 Issue ごとに PR を作る。作業範囲と終了条件は各 Issue で管理する。

## 共通化と分割の判断

1. 呼び出し元ごとに入力、戻り値、失敗時の扱い、DB・ファイルへの副作用を比較する。違いが仕様か不明なら、現在の挙動をテストで記録してから判断する。
2. 同じ処理は責務を持つモジュールに集める。例えばストレージ ID の検索 SQL を共有し、未登録時に `None` を返すかエラーにするかは用途別に残す。既存トランザクションから使う処理にはその接続を渡す。
3. ファイル転送ではコピー結果の検証を共有できる。コピー元の削除可否、最終コピーの扱い、復旧の確定条件は操作ごとに判断する。未知のハッシュ名など、現在の解釈が異なる入力は共通化のついでに挙動を変えない。
4. 親には入口と処理順を残し、まとまった機能を Rust 標準の子モジュールへ移す。必要な範囲だけ `pub(super)` などで共有する。[単体テストの配置規約](STATUS.md#rust-のテスト配置) に従い、テストのための公開 API を追加しない。
5. 機械的な移動と関数内部の書き換えは別々にレビューできるようにする。特に削除や障害復旧では、大きな関数分割と安全条件の変更を同じ PR に含めない。仕様変更が必要なら別 Issue に切り出す。

ファイルが 800 行、関数が 200 行を超えたら、変更時に独立した責務がないか確認する。1,000 行超のファイルと 300 行超の関数は優先的に調べる。SQL・引数定義・画面配置など、分割すると理解しにくくなる箇所はそのまま残せる。F23 では行数とともに、重複する修正箇所とモジュール間の相互参照がどう変わったかを確認する。

## 回帰確認

変更前のコミットと変更後で同じ合成データを使い、書き込みを伴うケースは同じ初期状態の別コピーで実行する。対象の正常系と拒否系を選び、既存テストで区別できない挙動には先にテストを追加する。

| 変更対象 | 比較する結果 |
|---|---|
| CLI・Mini UI | 引数、確認・キャンセル、終了コード、標準出力の JSON と標準エラーの分離、予行後の DB・ファイル状態 |
| スキャン・検索・集計 | 新規・変更・未変更・未接続の扱い、候補の順序と件数、キャッシュ有無、手動補正と代表値 |
| コピー・移動・保管 | 正常完了に加え、別媒体、衝突、検証失敗、中断時の原本・既存ファイル・一時ファイルの内容と所在 |
| ジャーナル・復旧 | [復旧試験表](history/phase5/d10b-recovery-matrix.md) の該当ケースで履歴、保留状態、再実行時の結果、確定直前の再検証 |

[本体とツールの実行手順](STATUS.md#d-git) に従い、本体のテストと Clippy を実行する。変更の影響が及ぶ独立ツールも個別に実行する。Mini UI の前に CLI をビルドする。テストの移動時は `cargo test --workspace -- --list` などで名前と件数を照合する。移行ツールの Clippy は次のコマンドで確認できる。

```sh
cargo clippy --locked --manifest-path tools/wingpv-migrate/Cargo.toml --all-targets -- -D warnings
```

PR には共通化した処理、残した差異、確認したケースと結果、未確認範囲を記す。F1 開始時の Windows 環境（`4088d85`）では本体 236 件、Mini UI 12 件、移行ツール 11 件が成功し、全構成の Clippy が通った。実写素材が必要な本体テスト 1 件はスキップした。テストの追加・統合による件数の変化は理由を確認する。[実機の切断・中断試験 #113](https://github.com/yshdsnd/wing-photovault/issues/113) はリリース前に行う。

## 作業一覧

[F23 の評価結果](history/phase5/f23-review.md) に、F1 からの変化、残った共通化候補、回帰試験と未確認範囲をまとめた。

### 共通化の基準と定型処理

- [F1 / #138](https://github.com/yshdsnd/wing-photovault/issues/138) リファクタリング方針・開発規約・回帰確認方法を整理する
- [F2 / #139](https://github.com/yshdsnd/wing-photovault/issues/139) DBの時刻・ストレージID解決・SQLエスケープを共通化する
- [F3 / #140](https://github.com/yshdsnd/wing-photovault/issues/140) メタデータ登録SQLとDB行の変換を共通化する
- [F4 / #141](https://github.com/yshdsnd/wing-photovault/issues/141) CoreのSVGエスケープと表示処理を共通化する
- [F5 / #142](https://github.com/yshdsnd/wing-photovault/issues/142) CLIのDB初期化・結果表示・集計処理を共通化する

### CLI・Mini UI・Core の責務分割

- [F6 / #143](https://github.com/yshdsnd/wing-photovault/issues/143) CLIのUX・多言語化・初期設定・診断を分割する
- [F7 / #144](https://github.com/yshdsnd/wing-photovault/issues/144) CLIの競合診断・一覧・個別解決・一括解決を整理する
- [F8 / #145](https://github.com/yshdsnd/wing-photovault/issues/145) CLIの統計・検索・表示処理を分割する
- [F9 / #146](https://github.com/yshdsnd/wing-photovault/issues/146) Mini UIを画面別に分割し共通UI部品を整理する
- [F10 / #147](https://github.com/yshdsnd/wing-photovault/issues/147) Mini UIのコマンド生成・実行管理・ログ処理を分割する
- [F11 / #148](https://github.com/yshdsnd/wing-photovault/issues/148) Coreのメタデータ抽出処理を分割する

### DB の管理・検索・判定

- [F12 / #149](https://github.com/yshdsnd/wing-photovault/issues/149) DBの検索・集計・キャッシュ・評価更新を分割する
- [F13 / #150](https://github.com/yshdsnd/wing-photovault/issues/150) DBのストレージ管理・媒体識別・パス検証を整理する
- [F14 / #151](https://github.com/yshdsnd/wing-photovault/issues/151) DBのスキャン・メタデータ管理を分割する
- [F15 / #152](https://github.com/yshdsnd/wing-photovault/issues/152) 派生ファイル候補の判定を段階別に分割する

### ファイル操作とデータ保全

- [F16 / #153](https://github.com/yshdsnd/wing-photovault/issues/153) ジャーナル記録の構築と状態遷移を共通化する
- [F17 / #154](https://github.com/yshdsnd/wing-photovault/issues/154) 安全なファイル操作と一時ファイル管理を共通化する
- [F18 / #155](https://github.com/yshdsnd/wing-photovault/issues/155) DBのバックアップ・移動・検証処理を分割する
- [F19 / #156](https://github.com/yshdsnd/wing-photovault/issues/156) DBのゴミ箱・隔離・復元・完全削除処理を分割する
- [F20 / #157](https://github.com/yshdsnd/wing-photovault/issues/157) CLIのゴミ箱・隔離操作を共通化して分割する
- [F21 / #158](https://github.com/yshdsnd/wing-photovault/issues/158) CLIのバックアップ・取り込み・移動処理を整理する
- [F22 / #159](https://github.com/yshdsnd/wing-photovault/issues/159) 障害復旧の観測・計画・事前確認・実行を分割する

### 全体確認

- [F23 / #160](https://github.com/yshdsnd/wing-photovault/issues/160) F工程の重複・巨大関数・依存関係と回帰結果を再評価する
