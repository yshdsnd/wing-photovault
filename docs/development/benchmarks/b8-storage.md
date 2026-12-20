# B8 ストレージ設定・ホスト別マウント・観測状態

2026-12-13。v10のDBコピーでの設計検証。パスは既存の storage_mounts を正とし、設定とホスト別の最終観測を分ける案を推奨する。

## 調査結果

[DB仕様](../history/phase5/v10-schema.md)ではホスト別パスが優先される。[現行の保存処理](../../../crates/wing-photovault-db/src/repo.rs)はホスト別パスに加えて共通の storages.root_path、status、last_seen_at も更新する。共通列だけからはどのホストの観測か復元できない。同じストレージを別PCから参照した際、共通列を読む処理が別PCのパスや接続状態を使う可能性がある。実データは1ホストなので複数PCでの発生は未確認。

## 再現

B4の閉じたスナップショットを一時コピーして実行する。B1の所属変更は不要。実ドライブへの接続確認や写真の読み書きは行わない。

```powershell
cargo run --release --offline -p wing-photovault-db --example b8 -- D:/WING-PhotoVault-benchmark/b4-abdf1f2/base.db
cargo test --offline -p wing-photovault-db --example b8
```

| 項目 | 結果 |
|---|---:|
| ホスト / ストレージ | 1 / 8 |
| マウント未登録 / 旧パスと相違 | 0 / 0 |
| 旧online / 期待するvolume_id未設定 | 8 / 8 |
| 移行直後の未観測マウント | 8 |
| files / 登録マウントなし | 1,211,794 / 0 |
| 未観測のストレージにある退避レコード | 1,631 |
| 旧storages全列の双方向差分 / 外部キー違反 | 0 / 0 |

[検証プログラム](../../../crates/wing-photovault-db/examples/b8.rs)は移行直後に再構成ビューを旧表と照合する。dbstatの表・索引合計は旧8 KiB、新12 KiB（観測表は空、共通のhostsとstorage_mountsは除外）。速度改善の評価は行っていない。

## 移行と運用の提案

- [試作SQL](../../../crates/wing-photovault-db/examples/support/storage.sql)の storage_config にポリシー・期待する識別子・廃止状態を保持する。旧パス・状態・最終確認時刻は legacy_location に退避する。旧 failed が管理者による利用停止を意味する場合は自動解除せず、B10で意味を確認する。
- パス解決には必ず storage_id と host_id を指定する。未登録時は旧パスへフォールバックしない。mount_probe はホスト別の最新観測だけを持つ。パス変更時は対象ホスト、期待ID・廃止状態の変更時は対象ストレージ全体の観測を破棄する。
- 操作時には接続先を再確認し、今回発行した probe_id とホスト、対象ストレージが一致する結果だけを使う。並行処理では観測開始時のパスと設定を保存直前に再照合し、変更されていれば破棄する。この競合対策と実機観測は未実装。
- [現行の識別処理](../../../crates/wing-photovault-core/src/volume.rs)は .wing-volume-id を使用し、期待ID未設定も許可する。試作では未設定を unconstrained、照合一致を verified と区別する。一律に一致を必須とすると今回の8台すべてが対象外になる。既存運用を維持し、厳格化は識別子登録手順の整備後に判断する。製品化時は空白処理も含めRust側の判定に統一する。
- B7の退避物は未接続や識別失敗だけで missing に変更しない。B9の操作再開時にも以前の観測結果を使い回さない。

合成テストで2ホストの分離、未登録、別の観測ID、パス変更、マーカー欠落・不一致、期待ID変更、廃止と再開を確認した。B10では既存外部キーの付け替え、集計キャッシュへの影響、ホスト別の読み取り経路、変換ツールを検証する。
