# 0.3.0 回帰試験（R7 / #124）

Windows で合成データと一時カタログを使った。全6クレートを 0.3.0 に揃えた。SQLite のスキーマと形式識別子は変更していない。

| 対象 | テスト成功 | 確認内容 |
|---|---:|---|
| 本体4クレート | 236 | 登録・差分スキャン、検索、整理、バックアップ、復元、保留中の操作の復旧、最終コピーの保護 |
| 本体のみの別ディレクトリ | 236 | 同じ試験を旧 DB と tools ディレクトリなしで再実行 |
| Mini UI | 12 | 本体の core に依存 |
| wingpv-migrate | 8 | 本体の db を利用。取り込み時の保留と整合性を検査 |

各構成で `cargo build --locked`、`cargo test --locked`、`cargo clippy --locked --all-targets -- -D warnings` が成功した。本体には `--workspace`、各ツールには個別に `--manifest-path tools/<ツール名>/Cargo.toml` を指定する。独立試験では空のディレクトリに Cargo.toml、Cargo.lock、config.example.toml と crates/ の追跡ファイルだけをコピーする。`cargo tree -e normal` で本体からツールへの依存がないことも確認した。

## 合成データでの比較

- `node tools/e1-compare.mjs <旧CLI> <本体のみのtarget/debug>` で新旧それぞれのカタログを作成し、代表操作の結果が一致した。不正な manifest は1件拒否し、終了コード 1 を返すことも確認した。
- `node tools/wingpv-migrate/tests/import-scan.mjs <旧CLI> <現行CLI> <wingpv-migrate>` で2件を取り込み、進捗表示と旧 DB の不変を確認した。現行 CLI の差分スキャンは未変更1件をスキップし、変更1件と追加1件だけをハッシュ計算した（12バイト、エラー0件）。

## 未検証の範囲

実写素材を要する `e2e_real_corpus_full_lifecycle` は本体の両構成で各1件スキップした。実 DB コピーでの性能測定、動画・THM の実写確認、[実機と画面の手動確認 #113](https://github.com/yshdsnd/wing-photovault/issues/113) は今回の対象外。[RAW/JPEG のペア数に関する既知の差](../../benchmarks/README.md) も今回の合成データでは再評価していない。
