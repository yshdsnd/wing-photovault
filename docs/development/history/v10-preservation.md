# WING PhotoVault v10 運用版の保全・分離・復帰手順（D0 / Issue #60）

- 対象工程: Phase 5-D（D0: [Issue #60](https://github.com/yshdsnd/wing-photovault/issues/60) / 親 [Issue #59](https://github.com/yshdsnd/wing-photovault/issues/59)）
- 目的: Schema v10 での日常運用を保全し、v11 開発・検証環境および試作形式（1001〜1003）との誤接続を防ぐ。

---

## 1. 二層の誤接続防止方針

既に配布・インストール済みの旧 v10 バイナリには本修正が届かないため、**① ソフトウェア側の世代拒否ガード** と **② バイナリ・設定・DB 名の物理分離** の二層で保護する。

### 1.1 v10 バイナリの世代判定ガード（D0 追加）

`wing-photovault-db` の `Database::open` / `Database::open_read_only` / `run_migrations` は、`PRAGMA journal_mode = WAL` などの接続設定変更や DDL 実行の**前**に、読み取り専用プレフライト検査（`-wal`/`-shm`/`-journal` が存在しない単独ファイルでは `immutable=1`）で以下を検証する。

- **受理する DB（既存 v10 動作を維持）**:
  - `PRAGMA user_version = 0` かつ `schema_migrations` テーブルに整数 `version`（`1..=10`）が 1 件以上存在し、`catalog_meta` に v10 範囲外の `schema_version` がないもの。
  - 新規作成（`Database::open` / `open_in_memory` / `run_migrations`）時のみ、ユーザーテーブル・ビューが 0 件の空 DB を受理して v10 へ初期化する（`open_read_only` は空 DB も拒否する）。
- **接続設定変更・DDL の前に拒否する DB（入力バイト不変・補助ファイル未生成）**:
  - `user_version = 11`（Schema v11）
  - `user_version = 1001..=1003`（B10 試作形式）
  - その他 `user_version != 0`（未知世代）
  - `schema_migrations` が存在しない既存テーブル付き DB（v11 または別アプリの SQLite DB）
  - `schema_migrations` に `version` 列がない（例: B10 の `source_version`）、行が空、`version < 1`、`version > 10`、または非整数を含む DB
  - `catalog_meta` の `key = 'schema_version'` が `1..=10` の整数以外である DB

### 1.2 新旧の配置分離規約（既配布 v10 バイナリ保護）

| 項目 | v10 運用版（保全対象・変更しない） | v11 開発・検証版（厳格分離） |
|---|---|---|
| 実行ファイル（Windows） | `%LOCALAPPDATA%\WING-PhotoVault\bin\wingpv.exe` / `wingpv-mini-ui.exe` | リポジトリ `target\release\` または `%LOCALAPPDATA%\WING-PhotoVault-v11\bin\` |
| 設定ファイル（Windows） | `%LOCALAPPDATA%\WING-PhotoVault\config\wing-photovault.toml` | `%LOCALAPPDATA%\WING-PhotoVault-v11\config\wing-photovault-v11.toml`（または作業用 `wing-photovault-v11.toml`） |
| カタログ DB（Windows） | `%LOCALAPPDATA%\WING-PhotoVault\data\wing-photovault.db` | `%LOCALAPPDATA%\WING-PhotoVault-v11\data\wing-photovault-v11.db` |
| 保全アーカイブ（推奨） | `%LOCALAPPDATA%\WING-PhotoVault\v10-preserved\` | — |
| 実行ファイル（Unix） | `~/.local/bin/wingpv`（または既定配置） | リポジトリ `target/release/` または `~/.local/share/wing-photovault-v11/bin/` |
| 設定 / DB（Unix） | `~/.local/share/wing-photovault/wing-photovault.toml` / `wing-photovault.db` | `~/.local/share/wing-photovault-v11/wing-photovault-v11.toml` / `wing-photovault-v11.db` |

> [!IMPORTANT]
> v11 検証時は必ず明示的に `--config <v11-config>` を指定し、`WINGPV_CONFIG` やカレントディレクトリの `wing-photovault.toml` を v10 と共有しない。

---

## 2. 保全する版の記録（コミット・タグ・ブランチ分岐）

- 2026-12-14 に PR #77 マージ後の c74e140 を起点に 10-preserved と develop/v11 を作成・push済み。以下は作成時の手順。タグを再作成しない。

- **D0 分岐元の `main` コミット**: `de61926`（`docs/development/STATUS.md`・`docs/development/ROADMAP.md` 更新後）
- **D0 PR マージ後に実施・記録する手順**:
  1. `main` へ D0 PR をマージ後、ローカルの `main` を `git pull origin main` で最新化する。
  2. 保全タグを付与して push する（例: `v10-preserved`）：
     ```powershell
     git checkout main
     git pull origin main
     git tag -a v10-preserved -m "Preserved Schema v10 stable release (D0 / Issue #60)"
     git push origin v10-preserved
     ```
  3. 同一コミットから D1〜D12 の統合先ブランチ `develop/v11` を作成して push する：
     ```powershell
     git checkout -b develop/v11 main
     git push -u origin develop/v11
     ```
  4. E 工程で本番切替を承認するまで、`main` は v10 安定版を維持する。

---

## 3. v10 バイナリ・設定・DB の保全手順（Windows PowerShell 例）

本番 DB・設定を保全する際は、稼働中プロセスがないことを確認してから WAL 整合スナップショットとチェックサムを取得する。

```powershell
# 1. 稼働中の wingpv / wingpv-mini-ui がないことを確認
Get-Process -Name wingpv, wingpv-mini-ui -ErrorAction SilentlyContinue

# 2. 保全先ディレクトリを作成
$AppRoot   = Join-Path $env:LOCALAPPDATA "WING-PhotoVault"
$Preserve  = Join-Path $AppRoot "v10-preserved"
$ProdCli   = Join-Path $AppRoot "bin\wingpv.exe"
$ProdUi    = Join-Path $AppRoot "bin\wingpv-mini-ui.exe"
$ProdCfg   = Join-Path $AppRoot "config\wing-photovault.toml"
$SnapPath  = Join-Path $Preserve "wing-photovault-v10-preserved.db"
New-Item -ItemType Directory -Force -Path $Preserve | Out-Null

# 3. WAL 整合スナップショットを取得（PRAGMA integrity_check 込み）
& $ProdCli --config $ProdCfg db backup $SnapPath

# 4. バイナリと設定を保全先へコピー
Copy-Item -Force $ProdCli (Join-Path $Preserve "wingpv.exe")
if (Test-Path $ProdUi) {
    Copy-Item -Force $ProdUi (Join-Path $Preserve "wingpv-mini-ui.exe")
}
Copy-Item -Force $ProdCfg (Join-Path $Preserve "wing-photovault.toml")

# 5. SHA-256 チェックサム台帳を記録
Get-FileHash -Algorithm SHA256 (Get-ChildItem -File $Preserve | Select-Object -ExpandProperty FullName) |
    Format-Table -AutoSize | Out-File -Encoding UTF8 (Join-Path $Preserve "SHA256SUMS.txt")
```

---

## 4. v10 の起動手順

v10 環境を起動する際は、必ず v10 用のバイナリと設定を明示する。

```powershell
$AppRoot = Join-Path $env:LOCALAPPDATA "WING-PhotoVault"
& (Join-Path $AppRoot "bin\wingpv.exe") --config (Join-Path $AppRoot "config\wing-photovault.toml") db status
& (Join-Path $AppRoot "bin\wingpv.exe") --config (Join-Path $AppRoot "config\wing-photovault.toml") check
```

---

## 5. v10 への復帰手順

> [!WARNING]
> v11 側で書き込みを再開した後は、自動復帰を行わず両世代の DB を保全して差分を確認する（[ROADMAP.md §5-4 / §5-5](phase5-roadmap.md#d-plan)）。

```powershell
# 1. 稼働中の全 wingpv / wingpv-mini-ui プロセスを停止
Get-Process -Name wingpv, wingpv-mini-ui -ErrorAction SilentlyContinue

# 2. チェックサムを照合
$AppRoot  = Join-Path $env:LOCALAPPDATA "WING-PhotoVault"
$Preserve = Join-Path $AppRoot "v10-preserved"
Get-FileHash -Algorithm SHA256 (Get-ChildItem -File $Preserve -Exclude "SHA256SUMS.txt" | Select-Object -ExpandProperty FullName)
Get-Content (Join-Path $Preserve "SHA256SUMS.txt")

# 3. 保全バイナリと設定を復元
Copy-Item -Force (Join-Path $Preserve "wingpv.exe") (Join-Path $AppRoot "bin\wingpv.exe")
if (Test-Path (Join-Path $Preserve "wingpv-mini-ui.exe")) {
    Copy-Item -Force (Join-Path $Preserve "wingpv-mini-ui.exe") (Join-Path $AppRoot "bin\wingpv-mini-ui.exe")
}
Copy-Item -Force (Join-Path $Preserve "wing-photovault.toml") (Join-Path $AppRoot "config\wing-photovault.toml")

# 4. DB スナップショット復帰の事前確認（--dry-run）
$ProdCli  = Join-Path $AppRoot "bin\wingpv.exe"
$ProdCfg  = Join-Path $AppRoot "config\wing-photovault.toml"
$SnapPath = Join-Path $Preserve "wing-photovault-v10-preserved.db"
& $ProdCli --config $ProdCfg db restore $SnapPath --dry-run

# 5. 問題なければ本適用し、v10 稼働を確認
& $ProdCli --config $ProdCfg db restore $SnapPath
& $ProdCli --config $ProdCfg db status
```

---

## 6. 専用コピーでの確認結果（2026-12-14）

実 DB・本番設定・実写真には一切触れず、一時ディレクトリ上の専用コピー（`wingpv.exe` + 合成 v10 DB・設定）で以下を確認した。

1. **正常系（v10 保全・起動・復帰）**:
   - `wingpv --config <copy>/wing-photovault.toml db init` → `db backup <snap>` → SHA-256 記録 → 別 DB パスへの `db restore <snap> --dry-run`（宛先未作成を確認）→ `db restore <snap>` → `db status --format json` で `schema_version = 10` を確認。
2. **拒否系・入力不変（v11 相当・1003・未知世代）**:
   - スナップショットコピーの SQLite ヘッダ `user_version` を `11`（v11 相当）および `1003`（B10 試作）に変更し、`db status`（読み取り専用）および `db init`（読み書き）を実行。
   - いずれも終了コード `1`（`Unsupported database schema`）で拒否され、対象ファイルの SHA-256 は実行前後で完全一致し、`-wal` / `-shm` / `-journal` 補助ファイルも 0 件であることを確認。
   - 加えて単体テスト（`crates/wing-photovault-db/src/migrations.rs`、`crates/wing-photovault-cli/src/tests.rs`）にて、DELETE モード・閉じた WAL モード・稼働中 WAL モード、`schema_migrations` version=11 / 列欠落 / 空 / 不正値、`catalog_meta` `schema_version=11`、未知テーブル DB、直接 `run_migrations` 呼び出しのすべてで DDL・PRAGMA 変更前の拒否と入力不変を検証済み。
