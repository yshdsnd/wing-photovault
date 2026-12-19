# バックアップと復元

|保存するもの|使うコマンド|戻せるもの|
|---|---|---|
|写真・動画のファイル|`backup`|撮影データそのもの|
|カタログ|`db backup`|登録内容、評価、お気に入り、固定、関連付け、操作履歴|
|設定ファイル|`wing-photovault.toml` を別途コピー|媒体 ID、フォルダ、カタログの場所、レンズ名の設定など|

写真のコピーとカタログのスナップショットは両方保存します。元のディスクが故障しても取り出せる場所を選んでください。

以下は PowerShell の例です。パスと媒体 ID は自分の環境に置き換え、各コマンドの結果を確認してから次へ進みます。

## 写真を別の媒体にコピーする

[導入ガイド](GUIDE.md) に従って管理対象のバックアップ先を設定します。ここでは媒体 ID を `bak` とします。

```powershell
$cfg = 'C:\PhotoVault\wing-photovault.toml'
wingpv --config $cfg check
wingpv --config $cfg backup --to bak -n
```

コピー先、件数、空き容量を確認してから実行します。

```powershell
wingpv --config $cfg backup --to bak --yes
wingpv --config $cfg verify bak
wingpv --config $cfg find --unbacked
```

未同期が残ったら接続と容量を確認します。同じ場所に内容の異なるファイルがあれば上書きせず、両方を確認してください。バックアップから写真を戻す場合は [CLI リファレンス](CLI.md) の `backup --restore` で対象を指定し、まず `-n` で復元先を確認します。

## カタログと設定を保存する

写真フォルダの外に保存用ディレクトリを用意します。毎回新しいファイル名を使い、同じ時点の DB と設定を組にして保管します。

```powershell
$stamp = Get-Date -Format yyyyMMdd-HHmmss
$snap = "D:\VaultCopies\library-$stamp.db"
$saved = "D:\VaultCopies\library-$stamp.toml"
wingpv --config $cfg db backup $snap
if ($LASTEXITCODE -eq 0) { Copy-Item -LiteralPath $cfg -Destination $saved }
```

両ファイルが保存されたことを確認します。復元時には `$snap` と `$saved` に、戻したい時点の実際のファイル名を指定します。

## カタログを戻す

1. Mini UI、同期処理など DB を使うプログラムを閉じます。現在の DB と設定、バックアップ後の変更を別に保全します。
2. 保存した設定内の DB パスと媒体のルートを確認します。別の場所で復元を試す場合は、設定を上書きせず `wingpv --config $cfg db restore $snap --to 'C:\PhotoVault\check.db' -n` のように未使用のパスを指定します。
3. 元の場所に設定と DB を戻す場合は、以下で復元元と復元先を確認します。

```powershell
wingpv --config $cfg db restore $snap --config-from $saved -n
```

4. 表示内容が正しく、検査が成功したら同じコマンドから `-n` を外して実行します。WAL・SHM などの補助ファイルが原因で拒否された場合、手で削除せずに接続と DB の状態を確認してください。
5. `check` と `find` で登録内容を確認し、正しい媒体を接続して `scan` で写真の追加分を反映します。スナップショット作成後の評価変更などは自動では戻りません。

## カタログがない場合

別の設定と新しい DB パスを用意し、[初回登録](GUIDE.md#first) と同じ手順で写真を再スキャンできます。パス、サイズ、画像から読める撮影日時は再取得できます。評価やお気に入り、手動の関連付け、退避履歴などは写真から再現できません。

## 処理が途中で止まった場合

- 媒体 ID と接続先を確認し、`journal -l` と `journal --recover -n` で未完了の処理を確認します。処理が保留された場合は、コピー元とコピー先を照合します。出所の分からない一時ファイルは残してください。
- 容量不足や接続断を解消してから再試行します。未接続のドライブや未走査の範囲を、ファイルが消失した証拠に使わないでください。
- ゴミ箱と隔離先は `trash -l` と `quarantine -l` で確認します。履歴がない場合は各媒体のルート直下の `.wing-photovault-trash`、`.wing-photovault-quarantine`、隔離専用の媒体、操作時に指定した退避先を確認します。通常の写真フォルダとして登録しないでください。
