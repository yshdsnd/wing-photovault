# D11b　全件照合、切替、復帰

対象は合成 DB または専用コピー。原本の置換・削除、実運用の切替判断は行わない。D12 で各製品入口を統合し、E で実機検証する。

## 準備と操作

旧版・新版・同期処理を停止し、各 DB が正常終了していることを確認する。DB はローカルディスクの別々のファイルに置く。候補と照合用の再変換、スナップショット、採番用コピーの空き容量を確保する。DB 名、親ディレクトリ、切替記録を他プロセスが変更できない環境で実行する。

```text
wingpv-migrate old.db new.db -n
wingpv-migrate old.db new.db
wingpv-cutover prepare old.db new.db
wingpv-cutover status old.db
wingpv-cutover switch old.db
wingpv-cutover check old.db
wingpv-cutover status old.db
```

変換直後の候補は製品 API で書込接続できない。source_migrations に旧履歴があれば、許可ファイルがなくても書込を拒否する。事前に確定した統合がある場合だけ、両方の変換コマンドと prepare に同じ順で `--merge 103:100` のように旧 ID と最終 ID を指定する。複数指定可。自動推定、循環、中間 ID 経由は禁止。D4 の競合検査と履歴保存を使う。

check 成功後、status の active、世代、読取結果を確認し、書込再開を決定した場合だけ `wingpv-cutover resume old.db` を実行する。再開前に戻す場合は `wingpv-cutover rollback old.db`。元 DB の書込再開は旧版の保全手順で別途判断する。起動時の自動変換・自動再開はない。

## 確定点と中断後の扱い

`old.db.cutover` は参照先・書込可否を決める SQLite 記録。初回は同期済みファイルを新規公開し、以後は BEGIN IMMEDIATE と同期 FULL の単一トランザクションで状態を更新する。参照先の変更と切替の確定は同じコミット。DB のリネームや内容の上書きは行わない。候補側の `new.db.cutover-gate` は元のパスを保持する。いずれも消去・手編集しない。

| 中断位置 | 再起動時の記録 | 参照先 | 製品の v11 書込 | 両 DB と次の操作 |
|---|---|---|---|---|
| prepare 公開前 | なし | 旧設定 v10 | 不可 | 両方保持。残留候補を使わず新規変換 |
| prepare 公開後、switch 確定前 | Prepared | v10 | 不可 | 両方保持。status 確認後に switch |
| switch 確定後、読取中、check 確定前 | ReadOnly | v11 | 不可 | 両方保持。check 再試行か rollback |
| check 確定後、resume 確定前 | Checked | v11 | 不可 | 両方保持。resume か rollback |
| rollback 確定後 | RolledBack | v10 | 不可 | 両方保持。再試行は新候補のみ |
| resume 確定後 | Writable | v11 | 可 | 旧 DB を保全し、新規書込を含む両世代を別途比較。自動復帰不可 |

操作ごとにプロセスを起動し直す。成功時の標準出力は JSON、失敗は標準エラーと非ゼロ終了。status は最後の確定状態を示し、現在の内容の再照合は行わない。記録破損、不明な終了、別名、排他取得失敗、片側だけの更新では推測で操作を続けない。両 DB、切替記録、サイドカーを保全する。切替前の不一致を解消した後は必ず未使用名で再変換し、Prepared または RolledBack なら `wingpv-cutover retry old.db fresh.db` で旧記録を attempts に保存して再準備する。初回記録が存在しない場合は prepare。既存候補を上書きしない。

## 検査の範囲

- D11a は整合する WAL を取り込める。切替対象はクリーンに閉じた DB に限定し、WAL・SHM・rollback journal が残っていれば停止する。手動削除しない。Windows は書込・削除の共有を拒否し、Unix はファイルロックと確定直前の POSIX レコードロックを使う。物理 ID、BLAKE3、世代、両 DB の integrity_check・foreign_key_check、未完了 0 件、D10b の check_migration_readiness を再検査する。
- [対応表](../../schema-v11.md)に従い元の専用スナップショットから照合用 v11 を再生成する。DDL と各表を主キー順に SQLite の型・値で全件比較する。旧 ID と公開 ID は製品 API でも解決する。退避は種別・旧番号順で元の全列を再構成し、日時は可逆な UTC ナノ秒で照合する。旧キャッシュは破棄し、status・stats・coverage を再集計して比較する。採番は候補の別コピーで試し、元の最大 ID と採番上限の双方を超えることを検査する。
- 変換時刻に由来する v11 初期化日時、schema_version と退避採番行の更新日時を除外する。統合時は世代更新日時と、D4 が再計算する統合先 Asset・legacy 補正の更新日時も除外する。値・由来、旧履歴、撮影日時は比較する。再生成は変換コードを共有するため、変換規則そのものは独立した期待値を使う D11a・D4・D9 試験でも検査する。
- D12 は切替記録の読み取りに v11::cutover::Record を使い、旧参照のときは製品を起動しない。読取専用時は open_snapshot_read_only を使う。V11Database::open は変換済み候補の書込を Writable まで拒否する。外部 SQLite ツールや旧版を制御する仕組みではない。
