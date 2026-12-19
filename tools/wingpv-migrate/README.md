# 移行ツール

カタログを刷新するときに初回スキャンを短縮する開発用ツール。本体のワークスペースから独立しているため、リポジトリのルートで次のコマンドを実行する。

```sh
cargo build --release --locked --manifest-path tools/wingpv-migrate/Cargo.toml
cargo test --locked --manifest-path tools/wingpv-migrate/Cargo.toml
cargo clippy --locked --manifest-path tools/wingpv-migrate/Cargo.toml --all-targets -- -D warnings
```

既定の出力先は `tools/wingpv-migrate/target/release/`。

## 今後の保守方針

次の DB 刷新時にも `tools/wingpv-migrate` と `wingpv-migrate --import <旧DB> <新DB>` の入口を残す。[実運用での記録](../../docs/development/benchmarks/production-import.md) では約121万件の走査を含めて10分以内に収まった。

- 本体は現行形式だけを扱う。毎回の移行は一度限りとし、次回は対象となる新旧形式に合わせて読み取り・対応付け・登録処理を差し替える。過去の全世代をサポートし続ける必要はない。
- 旧 DB と付随ファイルを保護し、一時コピーから新規 DB に再利用できる情報だけを取り込む。写真などの実ファイルは変更・削除しない。取り込めない分は通常のスキャンで補う。
- 予行、進捗、日本語のサマリー、詳細 JSON を維持する。ゴミ箱・隔離の所在はレポートで追跡できるようにする。

## 新しいカタログの初回スキャンを短縮する

インポートは任意。省略する場合は `db init` の後にそのまま `scan` を実行する。

1. 旧アプリを終了し、旧 DB のパスをそのまま指定する。予行・本番ともに、ツールが一時フォルダーに旧 DB と WAL をコピーし、コピー上で WAL の確定済み更新を反映する。SHM はコピー先で再生成する。元の付随ファイルは削除しない。一時コピーは終了時に破棄するため、実行中は旧 DB と WAL を収める空き容量を確保する。
2. 新しい設定ファイルの `db_path` に未使用のパスを指定する。以下では `fresh.db` を使用する。媒体 ID は旧設定に合わせる。媒体の照合には両方に登録済みのボリューム ID、未登録ならルートパスを使う。
3. CLI と Mini UI が同時に DB を開かない状態で実行する。予行では新 DB の一時コピーを使う。実行結果の JSON には個人のパスが含まれるため、ローカルで保管する。

```sh
wingpv -c fresh.toml db init
wingpv-migrate --import --dry-run old.db fresh.db
wingpv-migrate --import old.db fresh.db
wingpv -c fresh.toml scan
```

完了時に日本語で取り込み件数、再スキャン対象、未完了の操作、ゴミ箱と隔離中の件数、処理時間、詳細レポートの保存先を表示する。予行でも新 DB と同じディレクトリに `import-report-YYYYMMDD-HHMMSS.json` を保存する。同じ名前がある場合は連番を付ける。JSON の `dry_run` が `true` なら予行の結果。`--json` を付けると標準出力にも詳細 JSON を出し、日本語のサマリーを省略する。

実行中は標準エラー出力に全6工程の進捗を表示する。時間がかかる工程では5秒ごとに経過秒数を更新し、完了時に実在確認待ちと保留の件数を表示する。予行でも同様に確認できる。`--no-progress` で進捗だけを非表示にできる。

通常の増分スキャンでパス、サイズ、更新時刻が一致したファイルはハッシュと EXIF を再利用する。変更・新規・保留ファイルは通常どおり読み取る。同じサイズ・更新時刻のまま内容を置き換えた可能性がある媒体では `wingpv -c fresh.toml scan 媒体ID --full` を使う。実在確認だけでは別コピーの削除を許可する根拠にしない。必要なコピーは `verify` で内容を検証する。

| JSON の項目 | 確認する内容 |
|---|---|
| `unconfirmed` | 実在確認待ちのファイル件数。評価・選別・お気に入り・固定は対応が分かるアセットに引き継ぐ。旧公開 ID は引き継がない |
| `scan` / `rescan` | 媒体・理由別の件数と保留パス。媒体の不一致、複数の親候補、ハッシュ不備などを確認する |
| `pending` | 未完了・失敗した操作。自動で再実行しない |
| `retained` | 旧 trash・quarantine の記録上の所在。実在確認、移動、削除は行わない |

すでにデータがある DB への追記はできない。取り込みに失敗したら別の新規 DB でやり直すか、旧 DB を使わずにスキャンする。旧変換で作成した試験 DB は切替の状態にかかわらず利用できない。元の DB は保管したまま、別のパスに新しい DB を作成する。

合成データの再現試験はリポジトリのルートで `node tools/wingpv-migrate/tests/import-scan.mjs 旧CLIのパス 現行CLIのパス wingpv-migrateのパス` を実行する。
