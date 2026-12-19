# D12　製品入口と E 工程への引き継ぎ

対象は develop/v11。運用版の実行ファイル・設定・DB は [v10 保全手順](v10-preservation.md) に従って分離する。D12 のマージでは運用移行も書込再開も承認しない。

## 接続と呼出先

CLI の Database は repo/product の Catalog。以下の「読取」は open_product_read_only または単独照会用の open_preview、「更新」は V11Database::open を指す。通常起動は既存ファイルに限定する。判定指標は user_version、schema_migrations、catalog_meta.schema_version。必須 DDL も照合する。v10 は wingpv-migrate を案内して停止し、試作 1003、未知世代、指標不一致、空・破損 DB も拒否する。

変換後の候補には [切替記録](d11b-cutover.md) が必要。設定の db_path を候補へ明示的に向ける。Prepared と RolledBack は候補を拒否し、ReadOnly と Checked は独立した閉じた候補を immutable で開く。Writable で初めて更新できる。記録の参照先・実体識別・ゲートを照合する。旧設定から候補への自動転送は行わない。

| D1 の入口 | 呼出先と接続 | 主な確認箇所 |
|---|---|---|
| setup、check、db status、stats、find | setup は既存 DB の保存前検査、他は読取。query と product/reports。集計キャッシュ保存も更新ゲートを通し、ホスト固有の観測は再取得 | d12 の generation_matrix、cli_e2e の end_to_end、stats の summary_cache_loader |
| db init、db backup、db restore | init だけが未使用パスに create_new。既存は更新検査。backup は更新、プレビューは読取。restore は source と既存 target を snapshot として検査、復元前後に整合性確認 | db_backup_mirror_and_restore、generation_matrix、v11_rejects_v10 |
| derivatives、db normalize-lenses | 計画は読取、確定は更新。derivatives、assets、metadata、product/catalog | derivatives_unlink、import_manifest_applies_lens_aliases |
| scan、import、manifest import | 更新。import のプレビューは読取。v11/scan、storage。探索エラー、上限到達時は missing 判定を行わず、完走時も設定・マウントを再確認 | end_to_end_init_scan_incremental_offline、nas_export_and_windows_import、stale_scan |
| backup、verify、move、missing、conflict、find の転送 | product/selection、writes と journal。照会・プレビューは読取、確定は更新。物理操作は CLI の各コマンドと storage_guard | e2e_comprehensive の tier_moves、conflict_resolve、adversarial、issue2_move |
| quarantine、trash、duplicates | 一覧と計画は読取、確定は更新。product/retention と v11/retention で履歴と有効な退避実体を管理 | issue18、issue19、issue20、e2e_issue21、trash_to_quarantine_roundtrip |
| journal、recover | 一覧と計画は読取、確定は更新。v11/journal と recover_journal。照合不能は保留、再起動後の所有不明 tmp は保存 | recover_holds_unverified、two_connections_racing_same_journal_id |
| manifest export、emit、Agent | export は読取。emit と wingpv-agent は DB 接続なし。出力ファイルは排他作成。JSONL は stdout、進捗は stderr | jsonl_progress_and_retry_preserve_output、nas_export_and_windows_import |
| benchmark | ディレクトリ検査は DB 不使用。--db-scale は専用一時 DB に create_new | wingpv --format json benchmark --db-scale 20 |
| Mini UI の設定、通常実行、プレビュー、バックグラウンド check | 設定編集は TOML のみ。runner と check_model が --mini-ui-protocol=1 付きで CLI を起動。実行中の設定保存を止め、設定内容や実行ファイルのパス変更時に確認を無効化。古い check 応答は破棄 | Mini UI の stats_args_parse_and_execute、verifies_two_step_preview_key、d12 の CLI 入口 |

通常依存は cargo tree -e normal で各パッケージを確認する。CLI から core と db、Mini UI と Agent から core を使う。旧 Database と migrations はテストまたは旧比較用の明示的な legacy-benchmarks feature だけでコンパイルする。旧 B 系の該当 example は --features legacy-benchmarks を付け、製品のビルドでは指定しない。独立ツールの検査と製品の接続許可は分離する。

## 検証と制約

1. cargo test --workspace、cargo clippy --workspace --all-targets -- -D warnings、cargo test --manifest-path tools/wingpv-mini-ui/Cargo.toml を実行する。Mini UI 試験の前に同じ版の CLI をビルドしておく。
2. crates/wing-photovault-cli/tests/d12.rs は空の正常 DB、拒否用の各コピー、設定、別接続の切替記録を一時ディレクトリに作る。拒否は終了 1、診断は stderr、DB バイトと関連ファイルを比較する。正規 v10 の閉じたコピーは DB クレートの v11_rejects_v10 でも検査する。
3. 正常・対象ゼロは終了 0。処理途中の拒否では出力済みの JSON を保持し、終了 1 を確認する。manifest の不正行、退避失敗、復旧保留を含め、件数、型、任意項目の null、履歴、再送前後の実体ハッシュを比較する。保留中の操作に成功を表示しない。中断直後は journal と残存ファイルを先に確認する。
4. db restore は停止済みの単独 DB に限る。既存 DB の置換時は同一ファイルシステムに旧実体のハードリンクを残す。変換済み DB のスナップショットには元の書込許可を継承できないため、通常の restore では拒否する。切替記録をコピーして回避しない。元 DB と変換済み DB の両方を保全する。

## E 工程での実機試験

1. 旧版・新版・同期サービスを停止する。専用コピーを作り、DB、設定、画像、退避実体、ボリューム識別子、マウント先、空き容量、ファイル数、BLAKE3 を記録する。原本は試験先へ接続しない。期待 ID 未登録の媒体は現物を照合してから登録する。
2. [D11b](d11b-cutover.md) の dry-run、別名変換、prepare、switch、check を順に実行する。旧版と新版を別設定で起動し、status、check、stats、find、journal、退避一覧、画像とサイドカーの所属、公開 ID、バックアップ網羅率を比較する。時刻の表現差は同じ瞬間に正規化し、差分を全件説明する。
3. 読取確認中に CLI と UI から更新を要求する。旧設定、旧 CLI、実行中の設定差し替え、USB 抜去・別媒体の再接続、NAS 断、コピー中断、容量不足、履歴確定前後の強制終了、古い画面からの再送を専用コピーで試す。再接続後に DB と実体、pending、退避履歴、tmp を比較する。各 dry-run の前後で DB・実体・関連ファイルの差分がないことを確認する。
4. 同じマシン、同一データ・フィルタ、release ビルドでコールド・ウォームを分けて各 3 回以上測る。OS、CPU、RAM、媒体、接続方式、ネットワーク、ファイル数と総バイト、設定と版を記録する。起動、初回・差分 scan、find、stats、backup、verify、復帰の経過時間、ピークメモリ、DB・WAL サイズ、進捗停止時間の中央値と最大値を旧版と比較する。
5. 実 DB・実画像、実画面操作、実電源断、Windows 外の OS、ARM NAS、USB、SMB、ハードリンク非対応媒体、変換後の障害復元は D12 では未検証。自動試験には DB 層単独の割込試験も含まれ、全組合せの実プロセス試験は E に残る。
6. 世代不明、識別不一致、未完了履歴、説明不能な差分、整合性エラー、原本変更、異内容上書き、二重適用、未接続の missing 化、権限迂回、容量不足、復元手順不成立なら切替を中止する。resume 前だけ rollback で旧参照に戻せる。再開後は全書込を止め、両 DB・WAL・設定・切替記録・更新差分・画像と退避物を別々に保全し、再照合と個別の復旧判断まで旧版の書込を再開しない。
