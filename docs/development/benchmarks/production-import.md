# 実運用カタログの取り込みと差分スキャン

2026-12-19（UTC）の Windows 環境で、旧 DB を新規カタログに取り込み、8媒体を通常の増分モードで走査した。**取り込み53秒、媒体別の走査時間の合計432.473秒、合わせて約8分5秒**。コマンド間の操作時間を除く。実行者の計測でも全体で10分未満だった。全件を読み直す場合の時間は今回測定していない。

## 結果

| 項目 | 件数 |
|---|---:|
| 取り込み後の実在確認待ち | 1,208,386 |
| 再スキャン対象 | 2,715 |
| 走査した物理ファイル | 1,211,106 |
| スキップ | 1,208,386 |
| 追加 | 2,720 |
| 更新・missing・走査エラー | 各0 |

詳細 JSON の `rescan` は `incomplete` が1,087件、`pending_or_retained` が1,628件。追加件数は再スキャン対象より5件多い。集計だけでは個々のファイルの対応は判断できない。

旧 DB の未完了操作は0件、ゴミ箱の記録は1,631件、隔離は0件だった。新 DB のゴミ箱・隔離一覧は空だった。旧記録の所在は詳細 JSON の `retained` で確認する。新 DB の一覧だけでは、保管先に実ファイルが残っているかは分からない。

走査後の `check` では missing、直近の failed/conflict、未完了ジャーナルは各0件。ユニークコンテンツ426,916件のうち未バックアップは4,186件（24.97 GB）。移行前との増減は未確認。バックアップの確認は別途行う。

## PowerShell ログ抜粋

成功した本番実行から進捗の重複行を省き、媒体名を走査順の番号に置き換えた。個別パスを含む詳細 JSON は上記の集計のみ掲載した。媒体別の時間はログの `elapsed_ms` を合算した。

```text
[1/6] 入出力ファイルを確認中  (経過 0 秒)
[2/6] 旧DBの一時コピーを作成し、WALの反映と整合性を確認中  (経過 0 秒)
[3/6] 取り込み対象と保留項目を抽出中  (経過 15 秒)
[4/6] ファイル 1208386 件のデータを登録中  (経過 23 秒)
[5/6] 登録結果を検査しレポートを作成中  (経過 47 秒)
[6/6] 旧DBが変更されていないことを確認中  (経過 50 秒)
インポート完了  実在確認待ち 1208386 件 / 保留 2715 件  (経過 53 秒)

[1/8] mode=incremental scanned=47754 added=0 updated=0 skipped=47754 missing=0 paired=0 hashed=0 B errors=0
[2/8] mode=incremental scanned=43017 added=0 updated=0 skipped=43017 missing=0 paired=0 hashed=0 B errors=0
[3/8] mode=incremental scanned=38976 added=0 updated=0 skipped=38976 missing=0 paired=0 hashed=0 B errors=0
[4/8] mode=incremental scanned=884 added=5 updated=0 skipped=879 missing=0 paired=0 hashed=96.49 MB errors=0
[5/8] mode=incremental scanned=0 added=0 updated=0 skipped=0 missing=0 paired=0 hashed=0 B errors=0
[6/8] mode=incremental scanned=234171 added=2707 updated=0 skipped=231464 missing=0 paired=0 hashed=38.49 GB errors=0
[7/8] mode=incremental scanned=423152 added=4 updated=0 skipped=423148 missing=0 paired=0 hashed=29.75 KB errors=0
[8/8] mode=incremental scanned=423152 added=4 updated=0 skipped=423148 missing=0 paired=0 hashed=29.75 KB errors=0
```
