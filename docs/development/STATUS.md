# 開発状況

## 現在のフェーズ

Phase 5（大規模性能改善・Schema v11・[F工程リファクタリング](history/phase5/f23-review.md)・外部移動追従と `missing` 判定）を完了し、[ロードマップ](ROADMAP.md) の **Phase 6（常駐バックグラウンド運用・自動化）** を進めている。Phase 6-0〜6-6b（ADR 0013、ジョブ台帳 `jobs.db` v2・Safety Lock・`wingpv jobs`・フォアグラウンド協調制御・スケジューラ／キュー実行・常駐マネージャー＋ローカル IPC・`-b`/`-f` バックグラウンド実行・Mini UI ライブジョブ監視／協調制御／タスクトレイ常駐バッジ／OS 標準通知／二重起動防止・中断復旧／自動再開・OS ログオン時自動起動・時間バジェット／AC 電源連動・定期実行）を完了し、6-6c（協調的割り込み強化・E2E・ドキュメント整備）を実施中。次は Phase 6-7（NAS ローカルスキャン SSH キック）を進める。

## リリース前の確認

[実機での手動確認 #113](https://github.com/yshdsnd/wing-photovault/issues/113) は一旦保留し、リリース前に USB と NAS の切断、Mini UI の設定切替と中断を確認する。動画と THM の実写素材での検証も残っている。

## 検証範囲

実運用で基本動作を確認した。[旧 DB の取り込みと8媒体の差分スキャン](benchmarks/production-import.md) は合計約8分5秒。

[F23 の評価](history/phase5/f23-review.md) で F1〜F22 の重複削減・責務分割と全構成の回帰試験（本体 268 件、Mini UI 19 件、移行ツール 11 件）を確認した。あわせて同一ストレージ内の外部移動追従と `missing` のコピー有無・整理判定（PR #184〜#186）を追加した。

[0.3.0 の回帰試験](history/phase5/r7-regression.md) で本体の独立ビルドと合成データでの日常操作を確認した。

Windows のローカル媒体で静止画の登録・検索・整理・バックアップ・復元を確認した。一般配布の判断は実機確認後に見直す。[統合試験の記録](history/phase5/e7-readiness.md) に環境と未検証の範囲を記載している。

## 開発とテスト

<a id="d-git"></a>

- 最新の `main` から作業ブランチを切り、`main` 宛てに PR を作る。直接 push しない。
- 今後の設計・実装は [ロードマップ](ROADMAP.md) の Phase 6 に沿って進める。共通化・責務分割の判断基準と回帰確認は [refactoring.md](refactoring.md) を参照する。
- [AGENTS.md](../../AGENTS.md)・[GEMINI.md](../../GEMINI.md) に従う。実データを使った試験では専用コピーに限定し、写真や個人情報を公開しない。
- PR には変更の理由、確認した正常系と拒否系、未検証の範囲を記す。統合後に関連 Issue を確認する。

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

Mini UI は独立したパッケージ。CLI の起動時には通常実行・プレビュー・バックグラウンド確認のいずれも `--mini-ui-protocol=2` を渡す（CLI 側は後方互換のため `1` / `2` を受理する）。CLI がこのオプションや値に対応していなければ引数解析で停止する。実 CLI を呼び出すテストがあるため、先に CLI をビルドする。

```sh
cargo build --bin wingpv
cargo test --manifest-path tools/wingpv-mini-ui/Cargo.toml
cargo clippy --manifest-path tools/wingpv-mini-ui/Cargo.toml --all-targets -- -D warnings
```

[移行ツール](../../tools/wingpv-migrate/README.md) も独立したパッケージ。変更時は `cargo test --locked --manifest-path tools/wingpv-migrate/Cargo.toml` を別途実行する。

### Rust のテスト配置

本体・ツールともに単体テストと専用の補助関数は子モジュールの別ファイルに置く。実装側には次の宣言を残す。

```rust
#[cfg(test)]
mod tests;
```

- `src/foo.rs` の単体テストは `src/foo/tests.rs` に置く。`lib.rs`、`main.rs`、`mod.rs` の場合は同じディレクトリの `tests.rs` に置く。
- 既存の `context_tests` などはモジュール名と同名のファイルを使う。非公開項目は `super` 経由で参照し、テストのために公開範囲を広げない。
- 結合テストは各クレート直下の `tests/` に置く。

## 文書の更新

利用者向けには現在の操作と制約を記載する。設計や将来案は [開発者向け資料](README.md)、計測値は [調査レポート](benchmarks/README.md)、完了した作業の詳細は [履歴](history/phase5/status.md) に分ける。
