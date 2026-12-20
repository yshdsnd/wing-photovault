# v11 の利用開始と復旧

2026-12-19　[判定対象 3b14c43](https://github.com/yshdsnd/wing-photovault/commit/3b14c43)（PR #115 統合後）｜比較元 v10 c74e140｜[E工程 #102](https://github.com/yshdsnd/wing-photovault/issues/102)

## 判定

|対象|判断|根拠と適用範囲|
|---|---|---|
|新規 DB からの利用開始|可（検証範囲内）|Windows のローカル媒体で、CLI による静止画の登録・検索・整理・保全、DB 復元と再構築を確認。旧 DB は不要。|
|一般配布|保留|USB の取り違えや NAS 切断時の実機挙動、Mini UI のネイティブ画面での承認と中断が未確認。これらを含む運用の安全性は未判定。|

[手動確認 #113](https://github.com/yshdsnd/wing-photovault/issues/113) の結果を記録し、誤書込・消失・失敗の成功表示などがあれば修正と再試験を行い、対象版と配布範囲を明記して再判定する。動画・THM は実写素材での解析を未確認のため、対応を明示する前に代表素材で日時・所属を確認する。判定だけで main 統合、配布、本番切替は行わない。

## 新しいカタログで始める

1. 旧版がある場合は [v10 保全手順](d0-v10-preservation.md) に従い、旧 CLI・設定・DB を分離して保存する。旧版と同期処理を停止し、旧 DB を残す。未完了の移動・退避があれば実体と履歴を照合する。両版で同じ写真を同時に更新しない。
2. v11 の CLI を指定する。以下は Windows PowerShell の例。設定・DB・スナップショットは写真ルートの外に置く。セットアップで未使用の DB パスと実際の写真ルートを指定する。コマンドは順に一つずつ実行し、失敗したらそこで止める。

```powershell
$cfg = 'C:\PhotoVault-v11\library.toml'
wingpv --config $cfg setup
wingpv --config $cfg db init
wingpv --config $cfg scan
wingpv --config $cfg check
wingpv --config $cfg stats
wingpv --config $cfg find --limit 20
```

3. 空の DB に対する最初の scan で対象を全件登録する。実行結果・件数・代表画像のパス、撮影日時、所属を確認する。未接続の媒体は再接続後に走査する。別媒体、読取失敗、途中打切りは削除の根拠にしない。
4. 日常は同じ設定で `scan` を再実行して差分を反映する。Mini UI を使う場合は v11 の CLI と同じ設定ファイルを選ぶ。設定変更後はプレビューをやり直す。

### 旧 trash・quarantine の所在

旧設定の各ルート直下の `.wing-photovault-trash` と `.wing-photovault-quarantine` を隠し項目も含めて読み取り専用で確認する。隔離専用の `tier = "quarantine"` のルート、過去に `--to` で指定した退避先も旧設定・履歴から確認する。通常の写真ルートとして追加しない。

媒体 ID・ルートからの相対パス・確認状態を手元に記録する。未接続なら既知の場所を未確認とし、正しい媒体を再接続して確認する。新 DB の一覧に出なくても削除・移動する必要はない。旧履歴の完全な移植は不要。

## 写真と DB のバックアップ

**写真のコピーと DB の保存は別の作業。** 写真には別の障害ドメインの管理対象バックアップ先を設定する。下記は ID が `bak` の例。プレビューで対象と空き容量を確認してから実行する。

```powershell
wingpv --config $cfg backup --to bak -n
```

対象と保存先が正しい場合のみ次に進む。

```powershell
wingpv --config $cfg backup --to bak --yes
wingpv --config $cfg verify bak
```

各コマンドが失敗したらそこで止める。競合先を上書きせず、容量・接続を回復してから再試行する。中断後は `journal -l` と `journal --recover -n` で確認し、保留や所有不明の一時ファイルは実体を照合するまで保持する。

### 設定と DB を戻す

別媒体の既存の保存用ディレクトリに、毎回新しい名前で DB スナップショットと同時点の設定を保存する。次の例は DB の保管先を `D:\VaultCopies` とした場合。

```powershell
$stamp = Get-Date -Format yyyyMMdd-HHmmss
$snap = "D:\VaultCopies\library-$stamp.db"
$saved = "D:\VaultCopies\library-$stamp.toml"
wingpv --config $cfg db backup $snap
if ($LASTEXITCODE -eq 0) { Copy-Item -LiteralPath $cfg -Destination $saved }
```

復元前に Mini UI・CLI・同期処理を終了し、現在の DB・設定・更新差分を保全する。過去のスナップショットに戻すと、それ以降の選別変更は自動で反映されない。別名で試す場合は未使用のパスを `--to` で指定し、元の設定を上書きしない。元の場所に設定ごと戻す場合は、保存時の設定が指す DB と復元先が一致することを確認する。

```powershell
wingpv --config $cfg db restore $snap --config-from $saved -n
```

表示された復元元・復元先を確認し、成功時のみ同じコマンドから `-n` を外して実行する。既存の WAL・SHM などで拒否されたら手で消さず接続と DB 状態を確認する。復元後は `check`、`find`、選別情報を確認し、`scan` で復元時点以降のファイルを反映する。

**再構築できる範囲**　空 DB への再スキャンでファイルの所在、サイズ、読み取れる撮影日時は再取得できた。評価・お気に入り・ホット固定は初期値に戻った。手動の関連付けや履歴も復元を前提にせず、必要な場合は DB バックアップを使う。

## 任意の旧 DB 変換

全件スキャンの時間短縮用。[旧比較記録](../../benchmarks/e1-parity.md) は専用コピーでの検証。複数親の THM で停止する例があり、再判定した別コピーでは旧公開 ID 17 件が失われた。実 DB 由来の候補の書込再開は未検証。[#110](https://github.com/yshdsnd/wing-photovault/issues/110) は独立した改善であり、この経路は今回の利用対象外。変換に失敗したら旧 DB と実ファイルを保全し、別の新規 DB で上記の全件スキャンを行う。変換済み DB のゲートを複製したり、更新再開後に旧 DB へ自動復帰したりしない。

## 機能比較と再試験

|工程|旧版との比較・修正後の確認|
|---|---|
|[E1 #103](https://github.com/yshdsnd/wing-photovault/issues/103)|CLI 19コマンドと配下11件の構成が一致。検索・集計・選別コピーは同等。日時がない場合は独立した採番によりページ内順序が変わるが、全ページで同じ13件を取得。|
|[E2 #104](https://github.com/yshdsnd/wing-photovault/issues/104)|2,056件の合成試料で先頭検索は14→15 ms、反復集計は12→15 ms。初回走査は約2%増。本番規模や NAS での時間は未測定。|
|[E3 #105](https://github.com/yshdsnd/wing-photovault/issues/105)|CR2・CR3・JPEG・強化 DNG 計18点で取込後の検索、関連付け、移動、退避・復元、検証を確認。読取失敗時は v11 が非ゼロ終了し、missing への誤登録を防止。|
|[E4 #106](https://github.com/yshdsnd/wing-photovault/issues/106)|媒体 ID 変更時に停止。Agent は既存出力を拒否し、部分失敗を非ゼロで通知。再取込で件数は増えない。PR #112 で Mini UI の確認再利用と起動直後の中断漏れを修正。ヘッドレス描画で実 CLI と連携。|
|[E5 #107](https://github.com/yshdsnd/wing-photovault/issues/107)|PR #114 で DB 容量不足時の履歴重複と部分失敗時の成功終了を修正。強制終了後の再試行で128件を保全。DB 反映前のコピーは再照合し、古い走査の running 表示のみで完了判定しない。|
|[E6 #108](https://github.com/yshdsnd/wing-photovault/issues/108)|PR #115 で復元プレビューが WAL 補助ファイルを生成して本復元を妨げる退行を修正。既存 DB と設定の復元、再走査、CLI と Mini UI の再起動後の検索・更新を確認。|

判定版で次を再実行した。ワークスペース310件成功、通常は除外される2件のうち実画像テスト1件も別途成功。専用コーパスの SHA-256 は E3 開始前と一致。旧 B4・B10-3 スナップショット比較は未実施。Mini UI は12件成功。両方の Clippy が成功した。実画像テストには専用の試料を使う。

```powershell
cargo test --offline --workspace --no-fail-fast
cargo test --offline -p wing-photovault-cli --test e2e_real_corpus -- --ignored
cargo clippy --offline --workspace --all-targets -- -D warnings
cargo test --offline --manifest-path tools/wingpv-mini-ui/Cargo.toml
cargo clippy --offline --manifest-path tools/wingpv-mini-ui/Cargo.toml --all-targets -- -D warnings
```
