# B4 ハッシュ保存形式と現行DBの容量（2026-12-13）

**判断は保留。** 完全・部分・履歴のハッシュをまとめてBLOBにすると、対象4表と索引で50.25 MiB（現行DB全体の4.33%相当）減った。新規登録は短縮したが、検索の安定した高速化は確認できない。単独でのスキーマ切替は見送り、B5との組み合わせを評価する。採用時は外部の16進表記を維持し、切替前にB10で変換・検証する。

対象は main `abdf1f2`、Schema v10。SQLiteのオンラインバックアップで実DBからDドライブに取得した独立コピーを使用した。アセット219,628件、コンテンツ428,540件、ファイル1,211,794件。過去のA項目とはファイル件数が異なる。

## B4の容量比較

同じ順に行を挿入して再構築し、同じ索引を作成した。対象外の表・索引は複製していない。下表は書き込み試験前のページ数による実測値（MiB）。DB全体の縮小率はこの差分からの推定。

| 対象 | TEXT再構築 | 完全のみ | 全対象 |
|---|---:|---:|---:|
| contents 本体 | 83.86 | 69.66 | 54.23 |
| (hash_algo, hash_hex) 一意索引 | 37.67 | 21.85 | 21.85 |
| operation_journal 本体 | 26.70 | 26.70 | 22.07 |
| quarantine_records 本体 | 0.98 | 0.98 | 0.90 |
| trash_records 本体 | 0.96 | 0.96 | 0.88 |
| 4表と全付属索引の合計 | 169.78 | 139.76 | 119.53 |
| TEXT再構築からの削減 | — | 30.02 | 50.25 |

現行の一意索引は40.29 MiB。TEXT再構築だけで37.67 MiBとなるため、この差はBLOB化の効果から除いた。

- 完全のみは `contents.hash_hex`。全対象はさらに `contents.partial_hash`、操作履歴の `expected_hash` と `actual_hash`、隔離・ゴミ箱の `hash_hex` を含む。
- 全コンテンツがBLAKE3で部分ハッシュも全件に存在した。変更列の非NULL値が小文字64桁の16進表記であることを確認し、32バイトに変換した。各表の件数とID、16進表記に戻した値を含む全列を元の各行と照合した。これは移行ツールではなく、他形式や不正値を含むDBでは処理を止める。
- 1レコードあたり32バイト減っても、ページの充填率や索引の構造によりファイル容量の削減幅は変わる。

## 読み書きの比較

Windows、release、SQLite 3.46.0。各行は5,000件の合計時間（ms）。初回を除く6回の中央値。各回で別の5,000件を使い、3方式の実行順を巡回した。外部からの16進入力を `unhex`、出力を `lower(hex(...))` で処理する時間を含む。

| 条件 | 形式 | 完全一致 | 部分照合 | IDから16進出力 | 重複登録 | 該当なし | 新規登録 |
|---|---|---:|---:|---:|---:|---:|---:|
| D SSD 正順 | TEXT | 40.15 | 98.33 | 29.70 | 55.64 | 37.03 | 424.03 |
| D SSD 正順 | 完全のみ | 38.60 | 102.08 | 32.42 | 62.08 | 37.25 | 341.42 |
| D SSD 正順 | 全対象 | 13.49 | 46.37 | 16.42 | 16.46 | 10.56 | 314.28 |
| D SSD 逆順 | TEXT | 44.91 | 112.04 | 33.84 | 62.13 | 42.23 | 491.83 |
| D SSD 逆順 | 完全のみ | 15.38 | 55.01 | 19.96 | 18.48 | 12.50 | 357.31 |
| D SSD 逆順 | 全対象 | 42.77 | 117.86 | 34.33 | 65.47 | 42.54 | 410.92 |
| メモリ | TEXT | 5.22 | 45.18 | 3.20 | 6.39 | 3.59 | 17.95 |
| メモリ | 完全のみ | 5.30 | 25.76 | 4.03 | 6.56 | 3.86 | 16.30 |
| メモリ | 全対象 | 5.35 | 45.77 | 4.13 | 7.29 | 3.98 | 17.41 |

- 正順はTEXT→完全のみ→全対象、逆順はその逆の順に試作DBを作成した。DドライブはWALとsynchronous=NORMAL。逆順の一部はワークスペース検証と並行した。別途、標準の一時領域でも完全一致の最速が正順で全対象（15.77 ms）、逆順で完全のみ（14.80 ms）に入れ替わった。OSキャッシュは消去していない。メモリ条件でも参照先の files はDドライブにある。
- 完全一致はID、出力はハッシュ文字列を照合。部分照合は下記のサイズ優先SQLを使用し、各回の該当数が3方式で一致した。新規登録用に末尾8桁をゼロ化した合成ハッシュを使い、未登録を確認した。各操作は1トランザクションで、登録はコミットまでを含む。新規行は各回で蓄積する。実ファイルのハッシュ計算やscan全体は含まない。
- 全対象の新規登録はDドライブで約16〜26%短縮。読み取りは作成順による変動が大きく、メモリ上では16進出力や重複登録が遅くなった。BLOB化の採否は容量と実際の取り込み処理を合わせて判断する。

## 別途見つかった部分ハッシュ照合の改善候補

再構築前のコピーを読み取り専用で開き、`has_present_content_size_and_partial` 相当のSQLで同じ20件を照合した。サイズ優先→現行→サイズ優先の順に **0.368 ms → 2,063.442 ms → 0.494 ms**。全件が一致するサンプルで、各件の真偽値を比較した。単発の参考値である。

試作DBの実行計画では、現行JOINは `files` の presence から候補をたどっていた。`CROSS JOIN` で順序を固定した場合は `idx_contents_size` から候補を絞り、`idx_files_presence_content_storage` で存在を確認した。B4と独立して、同一サイズ多数・部分ハッシュNULL・該当なし・欠損のみ・統計更新後を検証する価値がある。本体SQLは変更していない。

## 再測定

閉じた独立スナップショット（WALなし、対象35,000件以上）の絶対パスを指定する。作業先はOSの一時ディレクトリ。SSD比較時は一時ディレクトリを対象ドライブに設定する。入力には読み取り専用で接続し、試作DBは終了時に破棄する。

```powershell
cargo run --release -p wing-photovault-db --example b4 -- $snapshot
cargo run --release -p wing-photovault-db --example b4 -- $snapshot --reverse
cargo run --release -p wing-photovault-db --example b4 -- $snapshot --memory
cargo run --release -p wing-photovault-db --example b4 -- $snapshot --probe
```

出力の方式番号は0がTEXT、1が完全のみ、2が全対象。`ms` の配列順は上の時間表と同じ。ラウンド0を除いて集計する。`size` は種別、所属表、オブジェクト名、容量、ページ内未使用量（バイト）を示す。

## 現行DBの容量

SQLite 3.46.0 の `dbstat` で集計。単位は MiB。総容量は 1,159.754 MiB（4,096 バイト × 296,897 ページ）。テーブル本体 655.33 MiB、索引 504.41 MiB。ほかに空きリストと dbstat 対象外が各1ページある。ページ内の未使用領域 56.675 MiB は各容量の内数であり、すべてを回収できるわけではない。

| テーブル | 本体 | 索引計 | 合計 | うちページ内未使用 |
|---|---:|---:|---:|---:|
| `files` | 331.668 | 401.953 | 733.621 | 26.483 |
| `content_metadata` | 148.371 | 0.000 | 148.371 | 10.308 |
| `contents` | 83.859 | 51.184 | 135.043 | 10.365 |
| `assets` | 62.301 | 38.246 | 100.547 | 3.598 |
| `operation_journal` | 27.016 | 12.469 | 39.484 | 5.510 |
| `trash_records` | 1.000 | 0.379 | 1.379 | 0.208 |
| `quarantine_records` | 1.039 | 0.164 | 1.203 | 0.145 |
| `summary_cache` | 0.020 | 0.004 | 0.023 | 0.011 |
| `scan_runs` | 0.020 | 0.000 | 0.020 | 0.008 |
| `sqlite_schema` | 0.016 | 0.000 | 0.016 | 0.005 |
| `storages` | 0.004 | 0.004 | 0.008 | 0.006 |
| `hosts` | 0.004 | 0.004 | 0.008 | 0.008 |
| `storage_mounts` | 0.004 | 0.004 | 0.008 | 0.007 |
| `catalog_meta` | 0.004 | 0.004 | 0.008 | 0.008 |
| `schema_migrations` | 0.004 | 0.000 | 0.004 | 0.003 |
| `sqlite_sequence` | 0.004 | 0.000 | 0.004 | 0.004 |

### 索引別の内訳

| 索引 | テーブル | 容量 | うちページ内未使用 |
|---|---|---:|---:|
| `idx_files_presence_rel_path_storage_content` | `files` | 80.230 | 1.897 |
| `idx_files_last_verified` | `files` | 70.223 | 1.031 |
| `sqlite_autoindex_files_1` | `files` | 65.859 | 1.342 |
| `idx_files_storage_presence_stem` | `files` | 49.898 | 2.324 |
| `idx_files_presence_content_storage` | `files` | 42.469 | 0.850 |
| `sqlite_autoindex_contents_1` | `contents` | 40.293 | 7.103 |
| `idx_files_storage_presence` | `files` | 37.449 | 0.374 |
| `idx_files_stem_ext` | `files` | 27.313 | 1.778 |
| `idx_files_asset_id` | `files` | 14.570 | 0.879 |
| `idx_files_content_id` | `files` | 13.941 | 0.158 |
| `idx_assets_camera_lens` | `assets` | 11.148 | 0.249 |
| `idx_assets_public_id` | `assets` | 9.594 | 0.172 |
| `idx_assets_captured_id` | `assets` | 7.133 | 0.511 |
| `idx_assets_captured_at` | `assets` | 6.152 | 0.340 |
| `idx_contents_size` | `contents` | 5.762 | 0.596 |
| `idx_op_journal_state` | `operation_journal` | 5.461 | 1.911 |
| `idx_contents_format` | `contents` | 5.129 | 0.042 |
| `idx_op_journal_type_created` | `operation_journal` | 4.922 | 1.547 |
| `idx_assets_rating_pick` | `assets` | 4.219 | 0.049 |
| `idx_op_journal_group` | `operation_journal` | 2.086 | 0.151 |
| `idx_trash_status` | `trash_records` | 0.195 | 0.083 |
| `idx_trash_expires` | `trash_records` | 0.145 | 0.031 |
| `idx_quarantine_status` | `quarantine_records` | 0.129 | 0.016 |
| `idx_trash_file_id` | `trash_records` | 0.039 | 0.017 |
| `idx_quarantine_file_id` | `quarantine_records` | 0.035 | 0.011 |
| `sqlite_autoindex_storages_1` | `storages` | 0.004 | 0.004 |
| `sqlite_autoindex_hosts_1` | `hosts` | 0.004 | 0.004 |
| `sqlite_autoindex_storage_mounts_1` | `storage_mounts` | 0.004 | 0.004 |
| `sqlite_autoindex_catalog_meta_1` | `catalog_meta` | 0.004 | 0.004 |
| `sqlite_autoindex_summary_cache_1` | `summary_cache` | 0.004 | 0.004 |
