# 移行ツール

一度限りのカタログ移行に使う開発用ツール。本体のワークスペースから独立しているため、リポジトリのルートで次のコマンドを実行する。

```sh
cargo build --release --locked --manifest-path tools/wingpv-migrate/Cargo.toml
cargo test --locked --manifest-path tools/wingpv-migrate/Cargo.toml
cargo clippy --locked --manifest-path tools/wingpv-migrate/Cargo.toml --all-targets -- -D warnings
```

既定の出力先は `tools/wingpv-migrate/target/release/`。移行には `wingpv-migrate`、切替には `wingpv-cutover` を使う。検証にはアプリを終了してから作成した DB のコピーを使う。

詳細は [移行の仕様](../../docs/development/history/d11a-migration-matrix.md) と [切替手順](../../docs/development/history/d11b-cutover.md) を参照。
