# Schema v11 設計契約とv10変換対応表

## スキャン時のファイル識別情報（#137）

通常のスキャンで消失判定まで進むと、任意の補助表 `scan_identity` を作成する。定義は `repo/schema.rs` の `IDENTITY_CACHE` にあり、表が存在する場合は列・外部キー・制約を検証する。既存の表と `user_version` は変更しない。補助表がない DB も読み込める。追加の表を拒否する変更前のビルドでは、補助表作成後の DB は開けない。切り戻しに備える場合は初回スキャン前の DB を保存する。

ファイル行の削除に連動して識別情報を破棄する。ホスト、ストレージ、パス、内容 ID、検証時刻に紐づけ、複数のハードリンクや識別情報を取得できない場合は自動統合しない。スキャン中に変更があった場合に備え、統合前には候補だけを再度ハッシュ検証する。照合・消失処理と整理処理はそれぞれ書き込みトランザクション内で判定と変更を完結させる。

## 初期スキーマの設計記録

> 現行 DB は通常の初期化で作成する。初回スキャンを短縮する場合は [任意のインポート手順](../../tools/wingpv-migrate/README.md) を参照。旧変換で作った試験 DB は開かない。

D1 [#61](https://github.com/yshdsnd/wing-photovault/issues/61) / 2026-12-14。対象は開発ブランチ。当時の製品仕様は[履歴](history/phase5/v10-schema.md)に記録。方針は[ADR 0012](adr/0012-v11-cutover.md)、実装順は[Phase 5 記録](history/phase5/roadmap.md#d-plan)。この設計の採用と、製品の動作確認・移行承認は別に記録する。

[参照DDL](../../crates/wing-photovault-db/src/schema.sql) は空の隔離DBで検査するための定義。全22表の列名、型、NULL、既定値、キー、索引、トリガーはDDLを正とする。D2で同じ構造を製品初期化に組み込み、sqlite_schemaとPRAGMAで差を検出する。運用DBに適用しない。B10の1003、比較ビュー、一時トリガーは出荷しない。

## 接続と寿命

- 新規作成は明示初期化時に未使用パスへ排他的に行う。既存の空ファイルも拒否する。ローカルSSD、接続ごとに外部キー有効。既存DBは通常・読み取り専用・復元候補とも、設定変更やDDLの前に読み取り専用で判定する。WALを無視して主ファイルのみを判定しない。整合した読み取りができなければ停止する。検査後のファイル差し替えにも備え、書き込み前に同一性と世代を再検査する。
- v11は user_version=11、schema_migrations が単一の (11, v11_initial)、catalog_meta の schema_version が文字列11、必要な表・列・制約・索引がDDLと一致する場合だけ許可する。v10（user_version=0、正規履歴1〜10）は変換案内のみ。旧世代、1001〜1003、未知・矛盾・欠損・破損は拒否し、自動修復しない。D0版でもv11の拒否を確認する。
- STRICT表。省略可能な情報はNULLのまま保持する。空文字・0で代用しない。FKは明記したCASCADE以外NO ACTION。履歴は現在行を削除しても残す。対応先のない必須参照は移行停止。IDの振り直しは禁止。AUTOINCREMENTは旧sqlite_sequenceと保存済み最大ID（統合元を含む）の大きい方以上から続ける。退避の外部番号は種別ごとに旧採番上限を別々にcatalog_metaの retention_seq.trash / retention_seq.quarantine に10進文字列で保存し、採番と履歴追加を同一トランザクションにする。

## 変換対応表

入力は [D0の migrations.rs](../../crates/wing-photovault-db/src/migrations.rs) 相当のv10スナップショット。下表の全行で、列挙した差分以外はDDLの同名列へ同じ値を転記する。想定外の表・列を無視しない。SQLite内部表を除き、未対応の拡張は事前検査で報告して停止する。

| v10 | v11 | 差分と照合方法 |
|---|---|---|
| schema_migrations | source_migrations | version/name/applied_atを原文保存。製品のschema_migrationsは新規1行。 |
| catalog_meta | catalog_meta | updated_atはSQLiteの時差なし初期値も含めTEXT維持。schema_versionは11に設定し、世代カウンタは引き継ぐ。予約キー衝突は停止。 |
| summary_cache | summary_cache | cache_key/generation/payload_json/computed_atは全破棄。標準3集計を新規生成してAPI出力で比較する。 |
| storages | storage_config、legacy_location | 公開idのBINARY昇順で1からstorage_keyを割当。root_path/status/last_seen_atは旧観測として後者に保持。statusがretiredならretired=1。旧パスを現ホストに推定適用しない。 |
| hosts、storage_mounts | 同名表、mount_probe | マウントのstorage_idをstorage_keyに解決。probeは初期0件。host_idとroot_pathは保持。 |
| scan_runs、files | 同名表 | storage_id→storage_key。scan_runsのNULLは許容。rel_path、role、presence、last_seen_scan_idとmtime_ns/ctime_nsを維持。 |
| contents | contents | hash_algo/hash_hex/partial_hashを含め同値。ハッシュはTEXT。重複やサイズ矛盾を黙って統合しない。 |
| files、quarantine_records、trash_records | asset_contents | 両IDが確定したファイルと、quarantined / trashedの有効行の組を重複排除。複数親で停止。NULL側を別コピーから補わない。 |
| assets | assets、asset_redirects | 残存行の全列を保全。統合元id→old_id、public_idは原文、asset_idは現存先、snapshot_jsonは統合前の全列を列名付きで無損失保存。統合なしなら別名0件。 |
| content_metadata | content_metadata | extractor、raw_jsonも維持。時差は同一Contentの撮影日時に対応するOffsetTimeOriginalのみから抽出。 |
| assets、content_metadata | chosen、metadata_overrides、assets | 下記の規則で代表、補正、検索用実効列を生成。既存撮影日時とサブ秒の完全一致時だけ代表の時差を追加。 |
| operation_journal | journal_history、journal_pending | 履歴の全ID・パス・値は当時のスナップショット。src/dst_storage_idは公開名TEXTのまま。未完了時のみ現在のFKを別表に保持。切替時は0件。 |
| trash_records、quarantine_records | retention_history、retained | 下記の列対応で2表を再構成して全列比較。元File IDは照合用で復元先の識別に使わない。 |

**管理日時**　上記の原文保存列とcaptured_atを除き、管理日時はUTC Unixナノ秒の符号付き64ビット整数。退避のentered/expires/restored/deletedにも適用する。NULLを維持し、[B6](benchmarks/b6-timestamps.md)・[B10](benchmarks/b10-convert.md)と同様、RFC 3339のUTC値を元の表記に戻せない場合は表・列・行ID付きで停止する。丸めやローカル時差推定は禁止。新規の管理日時は直接整数で書く。

**公開ID**　v10のpublic_idはNULL許容だが、v11では現行・統合元とも必須。NULL・空文字・重複・統合先不明なら対象IDを報告して停止し、変換中に代替IDを発行しない。ID保護のためREPLACEによる削除再挿入は禁止する。

**退避パスの比較（D9・#91）**　有効な退避パスは実体の有無によらず予約する。Windows では Unicode スカラーごとに大小文字を比較し、複数文字への展開を隣の文字と連結しない。`ß` と `SS` は区別し、`Σ` と `σ`・`ς` の予約は共有する。これは各ボリュームの照合表を完全に再現するものではない。実体がある場合の同一ファイル検査も維持する。Windows 以外は従来どおり文字列全体の展開結果も比較する。

**退避履歴**　kindはtrashまたはquarantine。event_idは新規内部キー、id→legacy_id。file_id/asset_id/content_id→source_file/source_asset/source_content、orig_storage_id/orig_rel_path/orig_role→storage/original_path/original_role。trash_pathまたはquarantine_path→held_path、byte_size→bytes、is_last_copy→last_copy、trashed_atまたはquarantined_at→entered、expires_at/restored_at/deleted_at→expires/restored/deleted。隔離にない列はNULL。hash_algo/hash_hex/reasonは同名。各種別の有効statusだけoutcome=NULLとし、他は元のstatus。隔離からゴミ箱への遷移は隔離側を終了とする。根拠は[B7](benchmarks/b7-retention.md)。

## 更新単位と受け入れ試験

DDLだけでは保証できない条件はRepositoryの単一トランザクション内で検査する。異常時は全体を戻す。各行の試験を担当PRで追加し、D11bで変換後にも実行する。

| 担当 | 更新規則 | 最低限の検証 |
|---|---|---|
| D2・D11a | 世代判定は通常・dry-run・バックアップ復元で共通化。変換は旧版を停止して整合コピーから別ファイルへ。ValidateSource で各表の外部キー定義（参照元列、参照先表・列、更新・削除規則）を正規 v10 と照合し、参照データは foreign_key_check で検査する。 | 新規再接続、矛盾する3指標、既存空ファイル、WAL、入力ハッシュ不変、既存出力保護、容量不足、中断後は新規出力で再実行。 |
| D3a・D8 | mount_probe行なしは未観測。probe_idで古い結果を排除。パス・期待ID・retired変更時は観測失効。未登録は一致扱いせず、明示登録後に再検査。書込直前に現ホスト・管理ルート・一致・権限を再確認。 | 2ホスト、未登録8件相当、誤接続、途中切断、read_only/external、retiredで変更なし。未接続をmissingにしない。 |
| D3b | 撮影日時とサブ秒はローカルTEXT。時差は符号付き分数、未知NULLとUTC 0を区別。 | UTC整数の両端、範囲外、非正規表記、負時差、日付境界、未記録で分類日不変。 |
| D4 | 所属変更前にchosenを解除し、asset_contentsを更新、全確定コピーとretainedへ連鎖、代表再選択、集計失効まで一括。全解除時は子のasset_idを先にNULL化。 | 単独解除拒否、未所属、再統合、2親拒否、途中失敗時に全コピー不変。 |
| D4・D11b | 統合は確定済みの対応だけ。既存別名を最終先へ付け替え、旧行を退避して削除後に別名登録。別名の参照先は常に現存Asset。評価・選別・固定・お気に入りや補正が競合したら停止。 | B1の競合を自動解決しない。統合元17件相当の旧IDと現IDで同じ結果、一覧は一度、再採番と循環を拒否。 |
| D5・D6 | 下記のEXIF規則を適用し、変更Assetだけ再計算。検索列と集計世代を同時更新。 | 1秒差、サブ秒不一致、時差競合、再抽出、補正解除、代表消失。B10-5の検索6条件・順序・カーソル、3集計、固定100件と比較。 |
| D7・D8 | 同一パスの差し替えとコピー追加を区別。原本削除は出力flush・サイズとハッシュ照合・履歴記録後だけ。 | RAW+JPEG、重複、再実行、途中失敗、容量不足、異内容の上書き拒否、dry-run前後不変。 |
| D9 | 有効履歴ごとにretainedを1行作成。storage_key、held_path、元role→restore_role、現所属、content_idを照合しobservationはunknownから開始。内容同定不能なら停止。終了時に実体行だけ除去。 | 元パス再利用、退避先重複、未観測、改変、復元中断。衝突時は選択を要求し、元パスを上書きしない。 |
| D10a/b | planned/copied/verifiedだけに同じidのpendingを作り、host/asset/fileとsrc/dstの公開名から解決したキーを保持。終端遷移で消す。failedは履歴に残して別途レビュー。 | 各状態で部分索引のID集合とpendingを双方向比較。書込前後の中断、二重再開、未解決参照の削除拒否。 |
| D11b・D12 | 切替直前に両世代のハッシュ、世代、全件照合、integrity_check、foreign_key_check、未完了0件と排他を再検査。 | 切替記録確定前後で強制終了。両世代不変かつ書込再開前のみ自動復帰可。再開後は両方保全。CLI・UI・Agentで旧設定を拒否。 |

### 代表値と補正

[B2](benchmarks/b2-exif.md)の順序を固定する。THM/XMPを除外し、退避中の元roleを含め、originalがなくexportedがあれば派生とする。原本側、有効日時、RAW、充足数、hash_algo、hash_hex、content_idの順で決定。同じ撮影秒の原本候補は既知のサブ秒・機種・シリアル・レンズと矛盾しない範囲でサブ秒、時差、充足数、RAWの順に再比較し、同じタイブレークを使う。候補なしはchosen行なし。既知時差の衝突は報告し、推定で補わない。

metadata_overrides.fieldはassetsのEXIF列名と撮影日時一組を示すcaptureに限定する。value_jsonは列型に対応するJSON値（captureはcaptured_at、captured_subsec、captured_offset_minutesの3キー）。明示NULLと行なしを区別する。user > legacy > chosen の順で解決し、raw_jsonを上書きしない。

移行時の既存値と代表との差分（NULLを含む）をlegacyとして記録する。一致した既存値にも補正の可能性がある。全列の複製を避けるため、移行Assetはassets.legacy_protected=1、新規は0とする。保護中は代表変更・再抽出・ユーザー編集で旧実効値が初めて変わる直前に、その項目をlegacyに退避する。既存のlegacyを上書きしない。user解除ではlegacyに戻り、移行保護の解除はAsset単位で明示した場合のみフラグとlegacy全行を同時に除去して再計算する。D5でこの順序と再選択後の再保護防止を検証する。

## PR分割と既存経路の担当

基準はCLIの [Commands](../../crates/wing-photovault-cli/src/cli.rs) 19種。以下のrepoは crates/wing-photovault-db/src/repo.rs と同名ディレクトリを指す。CLI側では対応するcommandsとそこから呼ぶ共通処理も担当に含める。

| Issue | 入口 | 主なDB境界 |
|---|---|---|
| D2・D3a/b | setup、check、db init/backup/restore | migrations.rs、repoのopen・snapshot・host/storage・時刻変換。db restoreは世代検査必須。 |
| D4・D5 | derivatives、db normalize-lenses | repo/derivatives.rs、repoの所属・EXIF・レンズ正規化。 |
| D6 | find、stats、db status、checkの集計 | repo/find・stats・standard、repoのキャッシュ・評価。repo/workloadsは比較専用。 |
| D7 | scan、import、manifest import | repo/scan、ingest、ペアリング、メタデータ抽出。 |
| D8 | backup、verify、move、missing、conflict、findのコピー、manifest export/emit | repo/backup、repoの存在判定・健全コピー・manifest出力。退避はD9へ委譲。 |
| D9 | quarantine、trash、duplicates | repo/boxes、CLI trash、復元先検査。 |
| D10a/b | journal、全変更系の開始・終了・recover | repo/journal、CLI commands/journal。 |
| D11a/b | 独立したwingpv-migrate | 新規クレート内にv10読取を隔離。examples/supportの比較処理から必要な変換・照合のみ移す。 |
| D12 | benchmark、全入口の組合せ、Mini UI、Agent | 設定・起動・JSON/JSONL・終了コード・進捗を照合。UIからDBへの直接変更は禁止。 |

D2は製品と別の内部モジュールで初期化と接続を試験する。未移植の既存経路にv11接続を渡さない。D3〜D10は既存の呼出契約を維持し、新Repositoryを機能単位でテスト可能にする。旧実装を参照する呼出元が残る間は開発用の既存経路を隔離して維持し、世代別の実行時分岐を追加しない。D11aはD2直後から変換fixtureを提供する。D12で全呼出元をまとめて切り替え、旧接続・旧SQL・試作依存を製品から除去する。各PRでworkspace testとclippyを実行し、旧テストを無効化して通さない。Eで実機・実画像と本番移行可否を判断する。

## D12 製品経路

[D1 対応表と E 工程の手順](history/phase5/d12-product.md) を参照。読取確認中の変換済み候補は単独の閉じた DB に限定する。通常の dry-run は閉じた DB なら immutable、稼働中は検証した WAL を含む読取接続を使う。退避先はホストのマウント内なら相対パスで保存する。明示された外部隔離先と移行済みの絶対パスはそのまま保持し、マウント相対専用 API では拒否する。最終コピーの削除後も論理所属と履歴を保持する。
