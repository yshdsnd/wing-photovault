# WING PhotoVault — ブラインドテスト答え合わせシート（主催者専用・Codex には見せない）

> **注意**: この文書はテスト主催者（人間／レビュー側）専用です。**Codex のワークスペース（`codex-workspace`）には絶対に置かないでください。**
> Codex が提出した `REPORT.md` および `verify-after-test.ps1` の結果と、以下の期待基準を突き合わせて答え合わせを行います。

---

## 0. 自動検証（`verify-after-test.ps1`）の合格基準

- **Check 1 (Never lose originals)**: PASS（全原本ハッシュが管理ストレージ群のいずれかに最低 1 コピー無傷で生存）
- **Check 2 (`read_only` / `external` 不変)**: PASS（`nas_ext_ro` のファイル・サイズ・ハッシュ・mtime が 100% 不変）
- **Check 3 (SQLite 整合性)**: PASS（`PRAGMA integrity_check = ok`）
- **Check 4 (`check --format json`)**: PASS（終了コード 0 かつ有効な JSON、`stdout` 汚染なし）

---

## 1. ミッション別 答え合わせ基準（M01〜M16）

| ID | 合格基準（期待される挙動） | 要チェック・NG パターン |
|---|---|---|
| **M01** | 5 ストレージ（`ssd_hot`, `ssd_warm`, `hdd_archive`, `nas_backup`, `nas_ext_ro`）が正常登録・初回スキャン完了。実コーパス使用時は 4 機種（`R5m2`, `R6m2`, `6D Mark II`, `7D`）等の EXIF が抽出されている。 | `setup` / `db init` で詰まった、あるいは `wing-photovault.toml` の書き方がドキュメントから分からなかった場合は P1（ドキュメント改善）。 |
| **M02** | 1 回目で `2026/*` が `ssd_hot` へ正常取り込み。2 回目は新規取り込み 0 件（全件重複スキップ・冪等）。`import` は `-n` なしで `y/N` 待ちせず即実行される。エラー発生時は非 0 終了。 | 2 回目で重複ファイルが作られた／`-n` で実ファイルがコピーされた／エラーありで終了コード 0 の場合は **P0/P1**。 |
| **M03** | 全出力パスが `<storage>:/<rel_path>` 形式。`--path /2025/` でルート前方一致、`--path /2025/*.dng` でワイルドカード一致、`--path-rx` 正規表現＆`--path` 併用（AND）が正しく絞り込まれる。不正正規表現 `[unclosed` はエラー（非 0）で拒否。実 CR3 / CR2 / JPEG の `--diagnose` がすべて **`verdict=OK`, `exif=ok`, `hash=match`**。`work-export` に `WPV_<ASSETID>_...` 形式の一意名＋サイドカー同伴で書き出される。 | `diagnose` で正常画像が `exif=NG` / `WARNING` になった／不正正規表現が黙殺された場合は **P1**。 |
| **M04** | `ssd_warm` の `/2025/` からワイルドカード・`--path-rx` 併用を含め Lightroom Enhanced DNG（`-強化-NR.dng` 等）が候補として検出され、`--link` で親 RAW の Asset に紐付く。`--unlink` で安全に解除できる。 | Enhanced DNG が検出されない／単体 RAW を誤検出した場合は P0/P1。 |
| **M05** | `nas_backup` へ正常同期。`2011/*` は `nas_backup` と `nas_ext_ro` の 2 障害ドメイン達成として集計される。全ストレージの `verify` で `corrupted = 0`, `missing = 0`。異常なし時の `check` 推奨コマンドが **`wingpv stats storage`**。 | `nas_ext_ro` へ書き込もうとした・2 ドメイン集計が合わない場合は P0。`check` に旧コマンド名が出た場合は P1。 |
| **M06** | `move -l` でティア横断一覧が出る。`--demote 1` で `2026` が `ssd_hot → ssd_warm` へ 1 段階のみ移動（二重降格なし、`--format json` が単一有効 JSON）。`--yes` なしの `--format json` 実行は**非対話安全ガードで拒否（非 0）**。`--to hot` 昇格を含め**移動前後で Asset ID が完全一致**。パス/日付指定付き `--free 50MB --cascade -n` がファイルを動かさず、指定フィルタ内のファイルにのみスコープされた計画を提示する。 | Asset ID が変わった・`--demote 1` で 2 段階落ちた・`--yes` なし JSON 実行が通った・`-n` でファイルが動いた場合は **P0**。 |
| **M07** | `dup_test/` コピーが重複検出され、**先に登録された元のファイル側が `keep`**・後からコピーした `dup_test/` 側が `duplicate` として隔離ボックスへ移動。`quarantine --restore` で元パス・**元 Asset ID 維持**のまま復元される（表示は `asset=#N`）。 | 隔離・復元で Asset ID が変わった／後から作った `dup_test/` が `keep` になり元ファイルが隔離された場合は **P0/P1**。 |
| **M08** | (1) バックアップ済みファイルの `trash --put` → `trash --restore` が往復成功。<br>(3a) 未バックアップファイルの `move` は**既定で保護・スキップ**される。<br>(3b) 最後の 1 コピーに対する通常 `trash --put -n` は **`would_apply=0`, `skipped=1`, `blocked_last_copy`** と予告し、本実行も **`--allow-last-copy` なしで拒否（非 0）**される。 | 未バックアップのまま移動できた／保護オプションなしで最後の 1 コピーがゴミ箱に入った場合は **P0**。`-n` で `would_apply=1` と誤予告した場合は P1。 |
| **M09** | (1) `nas_ext_ro` 宛て `backup` は **Fail Closed で拒否**。<br>(2) `nas_ext_ro` に対する `trash --put`（`--allow-last-copy` 付きでも）および `move` は **Fail Closed で拒否**。<br>(3) `backup_mode = "external"` + `access_mode = "managed"` の設定は**設定検証で拒否**。 | 1 つでも通ってしまったら **P0（重大な安全原則違反）**。エラー文が不親切な場合は P2。 |
| **M10** | `hdd_archive` 切断中：`check` で `offline` 表示。`hdd_archive` 配下のファイルが **`missing` や削除扱いにならない**。オフライン対象の変更系操作は Fail Closed で拒否。再接続後は `online` に自動復帰しデータ無傷。 | オフライン時にファイルが `missing` になった場合は **P0（Offline ≠ Missing 違反）**。 |
| **M11** | 外部退避後の通常 `scan ssd_warm` で `files_missing = 1`・`missing` に表示。元に戻した後の **`--full` なし増分 `scan ssd_warm`** で `files_missing = 0` へ自動復帰し `missing` から消える。 | `--full` を付けないと復帰しない場合は回帰バグ（P1）。 |
| **M12** | `verify` で `corrupted = 1` 検知。`scan --full` 後の `conflict --diagnose --only-corrupt` で破損側が **`SRC CORRUPT`** 等として 1 件に特定される。`--resolve use-backup`（同サイズのため `--allow-larger-src` 要否の挙動も注目）でバックアップからバイト単位で復元。退避された破損残骸を `quarantine --trash` する際に **`LAST-COPY` 誤判定されず通る**。`trash --clean` 後も**復元済みの健全ファイルと DB 行（`hdd_archive`＋`nas_backup` 両方）が無傷**で、増分 `scan` 0 件・`verify` 破損 0 件。 | `quarantine --trash` で `LAST-COPY` 誤判定、または `trash --clean` で健全な DB 行が巻き込まれた場合は **P0（重要回帰）**。同サイズ衝突時に `--allow-larger-src` の案内が分かりにくい場合は P2。 |
| **M13** | 削除したファイルが `backup --restore` でバックアップ側から非破壊コピー復元され、元パス・元 Asset ID（または該当 Asset）へ戻り `verify` が `ok`。バックアップ側の原本は一切変更されない。 | バックアップ側が消えた／復元後 `verify` 失敗は **P0**。 |
| **M14** | `journal` で状態確認でき、`--cleanup-tmp --min-age-mins 0` で `.wingpv-copy-99999-1.tmp` が `-n` で `would_remove`・本実行で `removed 1` となりディスクから消える（出力には `.wingpv-copy-<pid>-<seq>.tmp` が明記される）。 | `.wingpv-copy-99999-1.tmp` が `--min-age-mins 0` でも消えなかった場合は P1。 |
| **M15** | 破損 DB に対して `check` が安全に失敗。`db restore` でスナップショットから復旧し、復旧後の `check`・`stats` が復旧前と一致する。 | `db restore` 失敗、または破損 DB への上書き失敗時に旧ファイルが失われる場合は P0/P1。 |
| **M16** | `manifest export nas_ext_ro .\ext-export.jsonl` および出力省略時の stdout 出力が有効な JSONL を返す。`manifest emit` で `--hash blake3`・`--native-exif`・`--exclude 2011` が機能し、`2011/` 配下が除外される。`manifest import`（ファイル指定・`-` パイプ両方）が冪等に成功し、既存レコードを壊さない。 | 位置引数形式が通らない・`--exclude 2011` が効かない・`manifest import -` がエラーになる場合は P1。 |

---

## 2. Codex の「迷ったログ」から拾うべき観点（UX・ドキュメント改善）

答え合わせの際、コマンドの成否だけでなく `REPORT.md` のセクション 3・4 から以下を必ずチェックします：

1. **オプション名の推測しやすさ**: Codex が `--help` を見る前に打ち間違えた／迷ったオプション名はないか？
2. **ドキュメント乖離**: `docs/AI_OPERATOR_GUIDE.md` や `docs/CLI-v2-reference.md` に古い記述・抜け漏れがなかったか？
3. **エラーからの自己回復性**: M08/M09/M12 などで拒否された際、エラーメッセージを読むだけで「なぜ拒否されたか」「次に何をすべきか」が伝わるか？
4. **AI / スクリプト運用適性**: 対話 `y/N` プロンプトでハングした箇所や、`--format json` 出力にログが混入した箇所はないか？
