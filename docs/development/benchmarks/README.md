# 調査レポート

計測条件、入力規模、対象コミットは各レポートを参照してください。試作や特定の環境での測定値を含みます。

現行 DB の計測には `wingpv benchmark --db-scale 1000` を使います。B 系の設計比較用 example と B4・B10 の比較テストは調査を終えたため撤去しました。再現が必要な場合はコミット `6ff7ade` のコードと手順を参照してください。

### RAW/JPEG のペア判定

DB テスト `pairing_preserves_all_files_and_contents_across_reruns` の合成データでは、旧実装が想定した結合は 2 組、現行実装では 3 組です。現行の判定は親ディレクトリと拡張子を除いたファイル名で候補をまとめます。兄弟フォルダーの RAW と JPEG は別グループになり、同一フォルダーでカメラ機種が異なる場合や撮影日時が欠ける場合も候補になります。このテストでは同一フォルダーの正常なペア、ファイル数とコンテンツ数の維持、再実行時の追加結合がないことを確認します。

|テーマ|調査と計測|
|---|---|
|検索|[検索計測](find-2026-12-12.md) ・ [インデックス](a4-index-review.md) ・ [検索条件](a5-find.md) ・ [検索試作](b3-find.md)|
|集計|[依存関係](a2-summary-dependencies.md) ・ [SQLite 統計](a3-sqlite-stats.md) ・ [全件更新](full-summary-refresh.md)|
|登録と照合|[スキャンと取込](a6-scan-import.md) ・ [ペアリング](a7-pairing.md) ・ [ハッシュ](b4-hash.md) ・ [部分ハッシュ](partial-hash-lookup.md) ・ [メモリ](a8-memory.md)|
|データモデル|[アセットと内容](b1-asset-contents.md) ・ [EXIF](b2-exif.md) ・ [時刻](b6-timestamps.md)|
|媒体・復旧|[媒体 ID](b5-storage-id.md) ・ [接続先](b8-storage.md) ・ [退避履歴](b7-retention.md) ・ [操作履歴](b9-journal.md)|
|変換試作と比較|[変換](b10-convert.md) ・ [負荷試験](b10-workloads.md) ・ [比較記録](e1-parity.md)|
|Phase 6 統合・性能|[Phase 6 準備評価](phase6-readiness.md)|
