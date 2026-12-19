# B9 操作履歴と未完了操作の参照

2026-12-13。v10のまま未完了一覧を高速化する場合は部分索引を推奨する。B10で参照の寿命を変更する場合は、操作時点のIDを保存し、処理中だけ現行データを外部キーで保護する案を推奨する。

## 実DBコピーの調査

B4の閉じたスナップショットを一時コピーして検証した。操作69,726件中、committed 64,837件、resolved 4,887件、rolled_back 2件。未完了とfailedはいずれも0件。旧表と新履歴は全列を双方向のEXCEPTで比較して差分0件。外部キー違反0件。

File IDが残る47,732件中、同じハッシュ方式で期待値と現在のContentが異なるものが6,512件（backup 4,884件、quarantine_to_trash 1,628件）。これは過去の操作と現在のカタログの比較であり、ファイル破損や操作失敗を示すものではない。[現行リポジトリ](../../../crates/wing-photovault-db/src/repo.rs)は統合・削除に伴い過去の参照IDも変更またはNULL化する。移行で保全できる範囲は移行時点の値までとなる。

## 検証方法と結果

```powershell
cargo run --release --offline -p wing-photovault-db --example b9 -- D:/WING-PhotoVault-benchmark/b4-abdf1f2/base.db
cargo test --offline -p wing-photovault-db --example b9
```

[試験コード](../../../crates/wing-photovault-db/examples/b9.rs)で未完了IDを降順に最大100件取得。各方式の初回を除く10回の中央値。結果のID列は全方式で一致した。

| 方式 | 中央値 | 表・索引の容量 |
|---|---:|---:|
| v10 | 16.76025 ms | 41,402,368 bytes |
| v10＋部分索引 | 0.00090 ms | 現行に4,096 bytes追加 |
| 履歴＋未完了専用表 | 0.00090 ms | 37,347,328 bytes |

空の一覧での測定であり、実際の回復時間や多数の未完了操作を含む場合の性能は未測定。新表は再構築で空き領域も変わるため容量差を設計だけの効果とみなさない。部分索引の条件は現行の incomplete_only と合わせる。

```sql
CREATE INDEX idx_journal_incomplete ON operation_journal(id DESC)
WHERE state NOT IN ('committed','failed','rolled_back','resolved','ignored');
```

## 回復手順と切替条件

1. [試作SQL](../../../crates/wing-photovault-db/examples/support/journal.sql)は journal_history に全件を保存し、journal_pending に未完了の現行参照を持つ。終了時は参照を解放する。failed は別途確認対象として残し、再実行は新しい操作IDを使う。未知の状態は未完了として保留する。
2. [現行recover](../../../crates/wing-photovault-cli/src/commands/journal.rs)は未完了操作の宛先をカタログで確認し、実行時に rolled_back と理由を記録する。これはディスク上の変更を元に戻した証明にはならない。切替前には書き込みを停止し、件数制限なしで全件を確認する。
3. journal_review は宛先・ハッシュ方式・ハッシュ・サイズ・存在状態を比較する。一致しても自動完了しない。B8の接続先を再確認し、操作種別ごとに元・宛先・一時ファイル、B7の退避先と実ファイルを照合する。移動の場合は元と宛先の両方に残る可能性もある。競合・情報不足・未接続時は上書きや削除を行わず保留する。
4. B10では未完了が1件でもあれば切替を止める。failed の確認・解決経路も維持する。試作は読取判定と状態遷移の検証まで。実際の回復、並行更新、所属変更時の現行参照の付け替え、切替直前の再確認は製品化前に検証する。

合成テストで処理中の削除防止、終了後の履歴保持、採番の継続、未知状態の保留、宛先の不一致・欠損・情報不足を確認した。
