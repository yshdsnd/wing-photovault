# 開発者向け資料

操作方法は [導入ガイド](../GUIDE.md)、コマンドの仕様は [CLI リファレンス](../CLI.md) にまとめています。

## 実装を確認する

- [開発状況とテスト手順](STATUS.md) ・ [ロードマップ](ROADMAP.md)
- [F工程の作業一覧・共通化の判断基準・回帰確認](refactoring.md)
- [移行ツールの保守方針と使い方](../../tools/wingpv-migrate/README.md) ・ [実運用DBの移行結果](benchmarks/production-import.md)
- [製品仕様と設計案](WING-PhotoVault-spec.md)
- [カタログ設計](schema-v11.md) ・ [実装が読み込む SQLite 定義](../../crates/wing-photovault-db/src/schema.sql)
- [設計判断の記録（ADR）](adr/README.md)

## 調査と検証

|目的|資料|
|---|---|
|検索・集計・スキャンの計測方法を調べる|[調査レポート一覧](benchmarks/README.md)|
|操作テストを準備する|[実施ガイド](testing/BLIND_TEST_GUIDE.md) ・ [出題テンプレート](testing/templates/BLIND_TEST_MISSION.md) ・ [採点資料](testing/BLIND_TEST_ANSWER_KEY.md)|
|障害時の状態遷移を調べる|[中断復旧の検証表](history/phase5/d10b-recovery-matrix.md)|
|リファクタリング後の検証範囲を確認する|[製品の入口一覧](history/phase5/d12-product.md) ・ [統合試験結果](history/phase5/e7-readiness.md) ・ [0.3.0 の回帰試験](history/phase5/r7-regression.md)|

## 過去の開発記録

当時の判断と再現条件を残しています。履歴中のコマンド、ブランチ名、試験結果は記録時点のものです。

- [開発履歴](history/status-history.md) ・ [Phase 5 完了記録](history/phase5/roadmap.md) ・ [統合試験までの進捗](history/phase5/status.md)
- [旧カタログの仕様](history/phase5/v10-schema.md) ・ [保全手順](history/phase5/d0-v10-preservation.md)
- [変換試験](history/phase5/d11a-migration-matrix.md) ・ [切替と復帰](history/phase5/d11b-cutover.md) ・ [実 DB コピーの比較](benchmarks/e1-parity.md)
