# ADR-0011: 外部ツールによるファイル操作の許容（Filesystem-first 原則）

- Status: Accepted
- Date: 2026-12-07

## 背景
写真管理ツールには大きく分けて「すべてのファイル操作（追加・リネーム・移動・削除）を専用アプリ経由に限定する管理型」と「通常のファイルシステム操作を許容し、スキャンでカタログを追従させるインデックス型」がある。
WING PhotoVault は Lightroom Classic・Photoshop・OS 標準エクスプローラー等との併用を前提としているため、利用者が「ちょっとフォルダ名を変えたい」「現像済み JPEG を普通に書き出したい」といった日常操作まで `wingpv` 経由に強制すると強いストレスになる。

## 決定
ローカル管理ストレージ（`hot` / `warm` / `archive`）については **Filesystem-first（ファイルシステムが正）** を原則とし、WING PhotoVault 外からの追加・リネーム・フォルダ移動・削除を制限しない。

1. **外部操作に対するカタログ追従**
   - **追加**: 次回 `wingpv scan`（将来はバックグラウンド自動巡回）で自動登録。既存と同一ハッシュなら同一 `content_id` / `asset_id` に自動合流する。
   - **リネーム・移動**: 新パスが `present`、旧パスが一時 `missing` として記録されるが、`content_id`（内容ハッシュ）が一致するため `asset_id`・評価・タグ・バックアップ済み判定は維持される。旧 `missing` は `wingpv missing --prune` で整理でき、将来的には `scan` 時の自動リネーム追従も検討する。
   - **削除**: 次回 `scan` で即座に DB から消去せず `missing` にマークし、誤削除であれば `wingpv backup --restore` で復元できる猶予を確保する。
2. **`wingpv` 経由を推奨する操作との明確な使い分け**
   - **初回取り込み（`wingpv import`）**: コピーしながら 1 パスで BLAKE3 ハッシュ検証・EXIF 抽出・DB 登録を行うため、手動コピー＋後から `scan` より圧倒的に速く安全であり、強く推奨する。
   - **ドライブ間の移動（`wingpv move`）**: 未バックアップ保護・`hot_pinned` 保護・検証付きコピー後の元削除・即時 DB 更新が効くため推奨する。
3. **例外（バックアップ先の保護）**
   - `tier = "backup"` のストレージは、冗長性および [ADR-0010](0010-canonical-relative-path-namespace.md) の `conflict` 検知の基準となるため、手動で直接編集せず `wingpv backup`（または External Backup 専用の同期仕組み）のみから更新する。

## 代替案
1. **すべてのファイル操作を `wingpv` 経由に厳格限定する（専用管理ライブラリ方式）**:
   - カタログとディスクのズレは起きにくいが、日常のリネームや外部現像ソフトからの書き出しが極端に不便になり、個人向け OSS 写真管理としての実用性を損なう。

## 理由
- [ADR-0003](0003-asset-content-file-storage-model.md)（`Asset` / `Content` / `File` 分離）と [ADR-0009](0009-no-virtual-filesystem.md)（仮想 FS 非採用）により、外部操作されてもハッシュ経由で論理資産の同一性を維持できる構造になっている。
- 「普段の整理は自由、ただし初回取り込み（`import`）と階層移動（`move`）・バックアップ（`backup`）は `wingpv` を使うと安全で速い」という使い分けが最も自然で長く運用しやすい。

## 影響
- 導入ガイド（[../ARCHITECTURE_AND_GUIDE.md](../ARCHITECTURE_AND_GUIDE.md)）の冒頭に、ADR-0010（共通相対パス空間）と本 ADR（Filesystem-first 原則）を利用者向けの基本前提として明記する。
- Phase 5 以降の自動バックグラウンド `scan` および同一ストレージ内リネーム自動追従により、外部操作時のタイムラグや `missing` 掃除の手間をさらに縮小する。
