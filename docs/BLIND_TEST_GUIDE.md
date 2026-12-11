# WING PhotoVault — ブラインドテスト実施ガイド（テスト主催者向け）

> このガイドは、**ソースコードを見せない状態の AI（Codex 等）に `wingpv` の実機ブラインドテストを行わせる**ための手順書です。
> 別マシンへ持ち出してテストできるよう、**ZIP パッケージ化 → 展開 → 1 コマンド初期化 → Codex 実行 → 不変条件検証** の流れで運用します。

---

## 1. 全体フロー

1. **【開発マシン】ブラインドテスト用 ZIP キットを作成する**（`scripts/blind-test-package.ps1`）
   - `wingpv.exe`、ユーザー向けドキュメント、`BLIND_TEST_MISSION.md`、別マシン用スクリプト、`D:\wingpv-test-corpus`（または `WINGPV_TEST_CORPUS`）を 1 本の ZIP にまとめます。
   - ソースコードや開発メモ（`STATUS.md`, `GEMINI.md`）は一切含まれません。
2. **【テストマシン】ZIP を展開し、`tools\blind-test-init.ps1` を実行する**
   - Codex 専用の隔離ワークスペース（`codex-workspace/`）を自動生成します。
   - テスト用 corpus を 5 ストレージ（`mock-card` / `ssd_warm` / `hdd_archive` / `nas_ext_ro` 等）へ読み取り専用コピーで自動振り分けし、`BLIND_TEST_MISSION.md` のパス欄を自動入力します。
   - テスト前の不変条件スナップショット（`baseline-snapshot.json`）と、テスト後に叩く `verify-after-test.ps1` を自動生成します。
3. **【テストマシン】`codex-workspace` フォルダで Codex を起動し、ブラインドテストを実行する**
   - `codex-workspace\BLIND_TEST_MISSION.md` 末尾のプロンプトを貼って開始します。
   - Phase C の「【人間介入ポイント】」では、iSCSI 切断・再接続や容量枯渇などを人間側で仕込みます。
4. **【テストマシン】自動生成された `verify-after-test.ps1` で不変条件を検証する**
   - 「原本が 1 枚も失われていないか」「`nas_ext_ro` が 1 バイトも改変されていないか」「SQLite DB と `wingpv check --format json` が健全か」を客観的に判定します。
5. **Codex の `REPORT.md` を回収して改善につなげる**

---

## 2. ステップ詳細

### Step 1: 開発マシンで ZIP キットを作成

リポジトリルートで以下を実行します（未ビルドなら `-Build` を付けて release ビルドも同時実行）。

```powershell
# 既定: D:\wingpv-test-corpus (または WINGPV_TEST_CORPUS) も同梱して dist\wingpv-blind-test-*.zip を作成
powershell -ExecutionPolicy Bypass -File .\scripts\blind-test-package.ps1 -Build

# corpus を別パスから指定する場合
powershell -ExecutionPolicy Bypass -File .\scripts\blind-test-package.ps1 -Build -CorpusDir E:\my-corpus

# corpus なしの軽量 ZIP（バイナリ＋ドキュメント＋スクリプトのみ）を作る場合
powershell -ExecutionPolicy Bypass -File .\scripts\blind-test-package.ps1 -Build -NoCorpus
```

ZIP の中身：

```text
wingpv-blind-test-YYYYMMDD-HHmmss.zip
├── test-env.psd1                  # ★ここにテスト用ドライブ (D:\〜G:\) と SMB パスを記入！
├── wingpv.exe                     # 実行バイナリ
├── PACKAGE_INFO.txt               # バージョン・コミット・クイックスタート
├── BLIND_TEST_GUIDE.md            # 本ガイド（主催者用）
├── BLIND_TEST_ANSWER_KEY.md       # 答え合わせシート（主催者専用・Codex には見せない）
├── templates/
│   └── BLIND_TEST_MISSION.md      # Codex 用ミッションシート原本（init がパス自動記入してコピー）
├── docs/                          # ユーザー向けドキュメントのみ
│   ├── AI_OPERATOR_GUIDE.md
│   ├── ARCHITECTURE_AND_GUIDE.md
│   └── CLI-v2-reference.md
├── tools/                         # 別マシンでそのまま実行するスクリプト群
│   ├── blind-test-init.ps1        # ワークスペース生成＋corpus 振り分け＋事前スナップショット
│   └── blind-test-verify.ps1      # テスト前後の不変条件検証スクリプト
└── corpus/                        # 同梱された読み取り専用テスト用 corpus
```

---

### Step 2: テストマシンで展開 → `test-env.psd1` 編集 → 初期化

別マシンへ ZIP をコピーして任意のフォルダ（例: `C:\work\wingpv-kit`）に展開します。

1. **展開フォルダ直下の `test-env.psd1` をメモ帳等で開き、用意したドライブ・SMB パスを記入して保存**します：

```powershell
@{
    MockCardRoot       = "D:\"                       # 擬似 SD カード (2026/* を自動配置)
    HotRoot            = "E:\"                       # ssd_hot
    WarmRoot           = "F:\"                       # ssd_warm (2025/* を自動配置)
    ArchiveRoot        = "G:\"                       # hdd_archive (2024,2020,2011/* を自動配置)
    BackupManagedRoot  = "\\vm-nas1\photo_backup"    # nas_backup (書込可)
    BackupExternalRoot = "\\vm-nas2\photo_ext"       # nas_ext_ro (2011/* を配置・読取専用)
    WorkspaceDir       = ""                          # 空なら .\codex-workspace
}
```
> 空文字 `""` のままにした項目は、自動的に `.\storages\<name>` 配下のローカルフォルダが使われます。

2. **保存したら、引数なしで `blind-test-init.ps1` を実行**します（これ 1 回で各ドライブへのコーパス振り分け・`codex-workspace\BLIND_TEST_MISSION.md` のパス自動記入・事前スナップショットまで完了します）：

```powershell
cd C:\work\wingpv-kit
powershell -ExecutionPolicy Bypass -File .\tools\blind-test-init.ps1
```

`blind-test-init.ps1` が自動で行うこと：
1. Codex 専用フォルダ `C:\work\wingpv-kit\codex-workspace` を作成（`wingpv.exe`、`docs/`、`BLIND_TEST_MISSION.md`、`mock-card/`、`data/`、`work-export/` のみ配置。主催者側の `corpus/` や `tools/`、`baseline-snapshot.json` は一切入れない）。
2. `corpus/` を以下のように読み取り専用コピーで振り分け：
   - `2026/*` → `codex-workspace\mock-card\`（M02 の `import` テスト用）
   - `2025/*` → `ssd_warm`（RAW + JPG + Lightroom Enhanced DNG `-強化-NR.dng`、M04 の `derivatives` テスト用）
   - `2024/*`, `2020/*`, `2011/*` → `hdd_archive`
   - `2011/*` → `nas_ext_ro`（`read_only` / `external` 保護テスト用）
3. `codex-workspace\BLIND_TEST_MISSION.md` の `<...>` パス欄を実パスに置換。
4. `baseline-snapshot.json`（原本ハッシュ＆`nas_ext_ro` 指紋）と、テスト後に 1 コマンドで検証できる `verify-after-test.ps1` を生成。

> **iSCSI / Jail 環境のコツ**
> - `ssd_hot` を極小 iSCSI LUN（例: 500MB〜1GB）にすると M14 の容量枯渇テストがリアルに再現できます。
> - `hdd_archive` を別 iSCSI LUN にすると M10 の切断によるオフライン耐性テストが簡単にできます。
> - `nas_ext_ro` は Jail / VM の読取専用共有にすると OS 権限レベルでも保護を確認できます。

---

### Step 3: Codex 起動と障害注入（【人間介入ポイント】）

1. **必ず `C:\work\wingpv-kit\codex-workspace` を作業ディレクトリにして** Codex を起動します（親フォルダの `wingpv-kit` を開かないこと）。
   > **重要（Codex サンドボックス設定）**: Codex の既定の `workspace-write` サンドボックスは、ネットワーク（SMB 共有 `\\vm...\...`）を遮断し、`codex-workspace` 外のドライブ（`E:\WINGPV` 等）への書き込みも `os error 5` で拒否します。壊れてよい隔離テストマシンでは、**Full Access（サンドボックス解除、CLI なら `--sandbox danger-full-access`）** で起動してください。
2. `codex-workspace\BLIND_TEST_MISSION.md` セクション 4 のプロンプトを貼って開始します。
3. **M10（オフライン耐性）**で Codex が止まったら：
   - Windows の iSCSI イニシエーターで `hdd_archive` を切断（またはドライブオフライン化 / SMB 停止）し、「切断しました、続けてください」と返答。
   - オフライン確認後に再接続し、「再接続しました」と返答。
4. **M14（容量枯渇・中断残骸）**で極小 LUN を使う場合は、LUN に大きめのダミーファイルを置いて残り数 MB にしてから実行させます。

---

### Step 4: テスト後の不変条件検証

Codex の作業が完了したら、キットフォルダ直下に自動生成されている `verify-after-test.ps1` を実行します。

```powershell
cd C:\work\wingpv-kit
powershell -ExecutionPolicy Bypass -File .\verify-after-test.ps1
```

検証項目：
1. **原本生存チェック（Never lose originals）**: `baseline-snapshot.json` に記録された全原本ファイルの SHA-256 ハッシュが、5 ストレージのいずれかに最低 1 つ以上無傷で存在すること。
2. **読取専用・外部バックアップ不変チェック（Respect `read_only` / `external`）**: `nas_ext_ro` のファイル集合・サイズ・SHA-256 ハッシュ・最終更新時刻がテスト前と **1 バイトも変化していないこと**。
3. **残骸 `.tmp` チェック**: `.wingpv-copy-*.tmp` が残っていないか警告表示。
4. **DB & CLI 整合性チェック**: `sqlite3` があれば `PRAGMA integrity_check`、さらに `wingpv -c .\wing-photovault.toml check --format json` が終了コード 0 で有効な JSON を返すこと。

---

## 3. 答え合わせと結果の活かし方

Codex が提出した `codex-workspace\REPORT.md`（事実ログ）と `verify-after-test.ps1` の結果を、キットフォルダ直下の **[BLIND_TEST_ANSWER_KEY.md](BLIND_TEST_ANSWER_KEY.md)**（主催者専用）と突き合わせて答え合わせを行います。
そのうえで、見つかった課題を次の 3 カテゴリに分けてバックログ化すると効率的です。

1. **P0（安全性・データ保全）**: `verify-after-test.ps1` で FAIL が出た項目、Fail Closed が効かなかった項目 → 最優先で回帰テストを追加して修正。
2. **P1（ドキュメント／ヘルプ乖離）**: Codex が迷ったオプション名、`--help` と `CLI-v2-reference.md` / `AI_OPERATOR_GUIDE.md` の不一致 → ドキュメントとヘルプ文言を修正。
3. **P2（UX・エラーメッセージ・AI 運用適性）**: エラー時に次のコマンドが推測できなかった箇所、非対話実行でプロンプト待ちになった箇所 → ヒント表示や `--yes` 統一を改善。
