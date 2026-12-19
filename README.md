# WING PhotoVault

PC、外付けドライブ、NAS に分散した写真や動画を、一つのカタログで検索・整理するツールです。RAW と同時記録の JPEG をまとめて扱い、どの媒体にコピーがあるか、バックアップが不足している写真はどれかを確認できます。

## 最初の写真フォルダを登録する

`wingpv` を用意し、設定ファイルを保存するフォルダで次のコマンドを順に実行します。最初は写真をコピーした小さなフォルダで試せます。

```sh
wingpv -c wing-photovault.toml setup
wingpv -c wing-photovault.toml db init
wingpv -c wing-photovault.toml scan
wingpv -c wing-photovault.toml find --limit 20
```

`setup` でカタログの保存先と写真フォルダを指定します。`db init` は初回のみです。写真を追加したら `scan` を再実行します。スキャンで写真のコピーは作成されません。

[Mini UI](tools/wingpv-mini-ui/README.md) では、同じ設定を使ってカードからの取り込み、検索、バックアップを画面から操作できます。

## 目的別ガイド

|やりたいこと|読むページ|
|---|---|
|写真フォルダを登録し、外付けドライブや NAS を追加する|[導入と日常操作](docs/GUIDE.md)|
|写真とカタログを保存し、障害から復旧する|[バックアップと復元](docs/RECOVERY.md)|
|コマンドやオプション、終了コードを調べる|[CLI リファレンス](docs/CLI.md)|
|FreeBSD NAS 上でスキャンする|[NAS と PC の連携](docs/nas-local-scan-freebsd.md)|
|AI エージェントから操作する|[操作ガイド](docs/AI_OPERATOR_GUIDE.md)・[設定テンプレート](docs/templates/USER_VAULT_AGENTS.md)|

## ソースからビルドする

Rust と Cargo を用意し、リポジトリのルートで実行します。

```sh
cargo build --release --bin wingpv
```

実行ファイルは `target/release` に生成されます。Windows では `wingpv.exe` を使います。上の例では実行ファイルのあるフォルダに PATH が通っていることを前提にしています。

[開発者向け資料](docs/development/README.md) · [BSD 2-Clause License](LICENSE)
