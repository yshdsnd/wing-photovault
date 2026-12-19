# E1　v10 と v11 の製品比較（#103）

**移行判定は保留**。B4 の元データは複数親を検出して変換を停止した。別コピーの親を再判定した場合の比較結果と区別する。旧公開 ID の保全は [#110](https://github.com/yshdsnd/wing-photovault/issues/110) で追跡する。

## 入力と再現条件

Windows、release、v10-preserved（c74e140）、develop/v11（7583e41）。[B4 の独立コピー](b4-hash.md) をさらに複製した。B4 は SQLite オンラインバックアップで取得した過去のスナップショットで、当時の同期停止は証明できない。今回の複製時は wingpv プロセス、入力 WAL・SHM・journal なし。実運用の DB や写真は使用していない。試験先の空き約 1.81 TB。生の設定、個別 ID、画像パスをリポジトリに含めない。

1. 閉じた base.db を二重に複製する。1,216,090,112 bytes、SHA-256 の先頭 12 桁は 60350779D8FE。複製前後と試験後の全桁が一致。元の補助ファイル増加なし。user_version 0、schema_migrations 最大 10、integrity_check は ok、外部キー違反 0。journal は committed 64,837、resolved 4,887、rolled_back 2、未完了 0。
2. 未加工の複製で wingpv-migrate old.db new.db -n を実行。THM 1 Content の 3 コピーで異なる親を検出し、convert_domains で停止。出力非公開。Windows の相対出力先は空き容量取得に失敗していたため、修正前の実 DB 試験には絶対パスを使用した。
3. **検証専用の別複製**で [B1](b1-asset-contents.md) の手順を再現する。保全版の crates/wing-photovault-db/examples/support/video.rs の prepare_video_trial を呼び出す。plan.matches の derivative_asset_id と target_asset_id をローカルに記録し、リンク前後で照合する。未所属のうち 7 件を再判定し、3 件を保留。v2v 候補 17 件を試験適用。17 件とも統合元が消え、対応先が現存。映像の同一性は未確認。この操作を本番移行に使用しない。
4. 再判定後の閉じたコピーで wingpv-migrate -n と別名変換を順に行い、[D11b](../history/d11b-cutover.md) の prepare、switch で全件再照合する。入力 BLAKE3 の先頭 12 桁は bacf931aa433、予行・本実行で一致。変換先 924,454,912 bytes、BLAKE3 の先頭 12 桁は 48e319568fe2。10 ドメイン検証成功。実 DB 由来の候補では resume しない。比較用の旧 CLI はさらに別コピーに向ける。設定は試験用ホストと各 DB の絶対パス、native EXIF のみ。実媒体へのマウントは設定しない。

### 独立照合

閉じた試験コピーを SQLite の immutable 読取で比較。行数と ID ごとの次の項目を NULL を区別して検査。D11b の再変換照合と独立に実施した。

| 表 | 再判定後 v10 と v11 の各件数 | 差分 | 比較キー・項目 |
|---|---:|---:|---|
| assets | 219,611 | 0 | ID、公開 ID、撮影日時・サブ秒、評価、選別、お気に入り、固定 |
| contents | 428,540 | 0 | ID、ハッシュ方式・値、サイズ |
| files | 1,211,794 | 0 | ID、所属、Content、ストレージ ID、相対パス、role、presence、mtime_ns、サイズ |
| journal | 69,726 | 0 | ID、種別、状態、Asset・File、期待・実測ハッシュ |
| trash | 2,319 | 0 | 種別・旧番号、状態、元相対パス、ハッシュ |
| quarantine | 2,322 | 0 | 同上 |

候補の integrity_check は ok、外部キー違反・pending は 0。**未加工の v10 に戻って比較すると 219,628 公開 ID 中 17 件が候補の assets にない**。今回は変換前に v10 側で失われており、移行ツールに統合指定を渡していない。

## 合成データでの製品比較

保全版と新版を別ツリーでビルドする。両方の CLI と新版の移行・切替ツールを使う。Node.js 24 で実行した。

```powershell
git worktree add --detach ../e1-v10 v10-preserved
cargo build --release --manifest-path ../e1-v10/Cargo.toml -p wing-photovault-cli
cargo build --release -p wing-photovault-cli --bins
cargo build --release --manifest-path tools/wingpv-migrate/Cargo.toml
node tools/e1-compare.mjs ../e1-v10/target/release/wingpv.exe target/release tools/wingpv-migrate/target/release
```

試験先は毎回新しい一時ディレクトリ。hot、warm、managed backup の複製を使い、旧 CLI でのみ最初の 13 件を登録してから移行する。独立に初回スキャンすると並列処理で採番順が異なるため、同じ入力 DB から ID とページを比較する。切替後の書込再開はこの合成 DB に限定。結果 OK。以下の「成功」は終了コードと JSON の解析成功を指し、値を比較した項目は明記した。

| 入口 | 確認内容と結果 |
|---|---|
| setup | 対話 UI のため自動比較対象外。分離した TOML を生成。実画面での設定変更は E4 |
| db init、status、check | 新規・既存、読取段階での更新拒否、世代 10/11、ストレージ ID 順・件数・容量を確認。check 成功 |
| db backup、restore | 予行と実行。旧版の復元成功。変換済みスナップショットは [D12](../history/d12-product.md) の許可継承禁止により新版で拒否。復元手段は E6 |
| db normalize-lenses、missing | 正規化予行、欠落一覧・削除予行成功。実画像での補正値は E3 |
| find | 7 件＋6 件で 13 ID、重複なし。ホスト別 full_path 以外の全フィールド、順序、終端 NULL、JSONL、対象 0 件一致 |
| stats、storage、gear、photos | 各 JSON 成功。標準集計のストレージ順を v10 の ID 順に修正。バックアップ網羅率の表示優先順は別契約 |
| import、scan、backup、verify、move | カードからの取込、再走査、バックアップ、照合、別媒体への移動。各予行対応操作は予行後に実行、移動先の内容を確認 |
| derivatives、duplicates、conflict、quarantine | 一覧・派生候補の JSON 成功。実画像でのリンクの妥当性は E3。競合解消・退避の更新は workspace の e2e_comprehensive で別途検査 |
| trash、journal | 退避・復元の予行と実行、復元内容一致。履歴一覧・復旧予行成功。割込み復旧は E5 |
| manifest export、emit、import | JSONL 解析成功。正常 1 行＋不正 1 行で終了 1、stderr と rejected 1 件を確認。最終 status の媒体別件数と容量一致 |
| benchmark | --db-scale 20 の JSON 成功。速度・容量の評価は E2 |
| Mini UI、Agent | CLI 以外の入口。実画面と別端末は E4。今回は実行対象外 |


## 実 DB 由来の読取比較結果

prepare と switch は両方成功、世代 20581、ReadOnly、writable=false を確認。旧版と比較したのは再判定後の入力とその変換結果。新版の修正前後で同じ候補を使用した。試験用設定の db_path をそれぞれのファイルに向け、各 CLI に --config と --format json を指定。JSON は配列順とフィールドの値・型を比較した。実 DB 由来の比較では各コマンドの終了コードは修正後すべて 0。

| 操作 | 修正前の差と再比較 |
|---|---|
| find --limit 7 --page-info と --cursor による次ページ、該当なし、--format jsonl で 5 件 | 先頭・次の各 7 件とカーソル、0 件、JSONL の各行が一致。次カーソルは stderr |
| db status、stats、stats gear、stats photos、stats storage、check | ストレージの優先度順を ID 順に修正。カメラ 46・レンズ 60 件を旧版の各上位 30 件に戻し同数時の順序も再比較。世代、設定パス、ホスト別の観測情報だけが異なる |
| バックアップ集計 | present 1,211,101 ファイル、28,232,168,530,147 bytes。対象 Content 426,911、バックアップあり 422,730、2 ドメイン以上 422,730 で一致 |
| missing -l --limit 5、missing --prune -n --limit 2 | 旧版は 693 件保護。新版で隔離終了後の 690 件が削除候補になったため、一覧・予行・確定の全てで隔離履歴を保護。再比較は両版とも候補 0、保護 693。実データの削除なし |
| trash -l、quarantine -l | マウント未設定のホストで一覧がエラーになっていた。既存の絶対パスを表示専用に読み出し、ゴミ箱の先頭 50 件と集計、隔離 3 件が一致。実体操作用のマウント検査は維持 |
| journal -l --limit 5、db normalize-lenses -n、db backup -n | 履歴 5 件と正規化予行は一致。バックアップ予行は入力・出力パスのみ異なる |

[スキーマのストレージ分離](../schema-v11.md) により過去のルートや観測を流用しない。試験ホストでは 8 ストレージすべて unobserved。実画像、実媒体での障害、実運用の旧公開 ID 解決はこの結果で保証しない。試験用コピー内の操作と本番の切替判断を分離する。
