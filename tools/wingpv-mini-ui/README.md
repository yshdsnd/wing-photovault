# WING PhotoVault UI (`wingpv-mini-ui`)

Windows 等で WING PhotoVault を直感的に操作できる軽量デスクトップ UI（`egui` / `eframe`）です。

- 本番ワークスペース（`core` / `db` / `cli` / `agent`）からは `Cargo.toml` の `exclude` で分離しているため、FreeBSD NAS 等のヘッドレス環境でのビルドには影響しません。
- **UI/Core 分離原則**: SQLite DB を直接開かず、すべての参照（`wingpv check --format json` 等）および変更操作を `wingpv` CLI の引数配列実行経由で行います。
- **2 段階安全ガード**: 変更を伴う全タスク（カード取り込み・バックアップ・書き出し・重複隔離/復元・派生物紐付け・`prune-missing`・レンズ正規化・破損検証）は「1. プレビュー（`--dry-run`）→ 確認チェック → 2. 本番実行」の 2 段階に統一し、パラメータを変更すると自動で未確認状態に戻ります。
- `#![forbid(unsafe_code)]` 準拠。

## ビルド・起動方法（Windows）

```powershell
# 1. CLI (wingpv.exe) をビルド
cargo build --release

# 2. UI (wingpv-mini-ui.exe) をビルド
cargo build --release --manifest-path tools/wingpv-mini-ui/Cargo.toml

# 起動（ダブルクリック可）
.\tools\wingpv-mini-ui\target\release\wingpv-mini-ui.exe
```

## 主な画面構成

1. **ホーム（ダッシュボード）**: `wingpv check --format json` からライブラリ規模・バックアップ達成率（プログレスバー＋2+ 障害ドメイン率）・未バックアップ内訳・注意項目（`missing` / `failed` / 未完了ジャーナル）・ストレージ一覧・おすすめの次の操作をワンクリック表示
2. **カード取り込み**: `wingpv import`（および詳細 `ingest`）による SD / CFexpress 取り込み（カードは完全読み取り専用・2 段階プレビュー確認付き）
3. **バックアップ**: `wingpv backup`（および詳細 `sync-backup`）による Managed Backup への安全同期（`external` バックアップは保護対象として明示・2 段階プレビュー確認付き）
4. **検索・書き出し**: `wingpv find` による条件検索と `--copy-to` 非破壊検証コピー（2 段階プレビュー確認付き）
5. **整理・保守**: 重複の検出・隔離・復元（`duplicates` / `quarantine` / `restore`）、レタッチ派生物紐付け（`link-derivatives`）、`prune-missing`、レンズ正規化（`normalize-lenses`）、破損検証（`verify`）をすべて 2 段階プレビュー確認付きで実行
6. **設定・ウィザード**: `wing-photovault-core` の `platform.rs` / `config_edit.rs` を共有し、ドライブ自動検出＋用途選択からコメント保持・`.bak` 自動退避付きで `wing-photovault.toml` を作成・差分編集（詳細エディタで全項目・`[exif.lens_aliases]` も編集可能）
7. **上級者向け**: `init` / `scan` / `status` / `stats` / `journal` / `export-manifest` / `import-manifest` の直接実行とリアルタイム出力・中断
