# WING PhotoVault — 開発ロードマップ・これからの予定 (`ROADMAP.md`)

> 本ファイルは、**これから設計・実装する予定（Phase 5〜7）**を管理します。
> 現在の実装済み機能・テスト状況・実データベンチマーク・Git 運用ルールは **[docs/STATUS.md](STATUS.md)** を参照してください。
> 全体の正準仕様は **[docs/WING-PhotoVault-spec.md](WING-PhotoVault-spec.md)** にあります。

---

## Phase 5: 常駐バックグラウンド運用・自動化（仕様検討中 / Proposed）

> **基本設計メモ（2026-12 議論反映）**:
> - CLI のみで裏ジョブを走らせると存在を忘れやすいため、**ジョブ台帳（`background_jobs`）→ GUI ジョブモニター＆タスクトレイ常駐 → バックグラウンド起動（`-b` / 設定オプトイン）**の順に整備する。
> - 既定は全コマンドフォアグラウンド（最小驚き原則）とし、`-b` / `--background` または `[jobs].default_background` でオプトイン切替可能にする（`-n`・`--format json|jsonl`・非 TTY 時は設定を無視して常に FG）。

### 5-0. `scan` 時の外部リネーム・フォルダ移動の自動追従（独立枠）
- エクスプローラー等での外部リネーム／同ストレージ内フォルダ移動に対し、`scan` 完了時に同一ストレージ内で「消えた旧パス（`missing`）」と「増えた新パス（`present`）」の `content_id` 一致を検知して Asset ID 維持のまま自動統合（不要な `missing` 残存を解消）。

### 5-1. ジョブ台帳＆可視化コア（CLI + DB Schema v11）
- `background_jobs` テーブルと `wingpv jobs`（一覧・進捗・速度・ETA・`--format json`・`--follow`・安全な `pause`/`resume`/`cancel`）を実装。
- フォアグラウンド実行中でも進捗・対象ストレージ・PID を `background_jobs` へ記録し、別ターミナルや GUI から監視可能にしつつ同一ストレージの重複書き込み競合を自動キューイング／ガード（`[performance].max_queued_jobs` 上限）。

### 5-2. タスクトレイ常駐の監視・運用コンソール UI（`wingpv-mini-ui` 拡張）
- UI/Core 分離原則を維持（`wingpv jobs --format json` のみ参照、SQLite 非直接アクセス）。
- 実行中／待機中／完了ジョブのプログレスバー・転送速度・ETA・一時停止／キャンセル操作、タスクトレイ常駐バッジ、完了・失敗時の OS 標準トースト通知（Windows / macOS / Linux、ヘッドレス自動スキップ）。

### 5-3. バックグラウンド起動・再起動自動再開・割り込み・時間バジェット
- `-b` / `--background`、`-f` / `--foreground`、`[jobs].default_background`、起動時のカード抜去注意メッセージ。
- OS ログオン時スタートアップ連携 `wingpv jobs --resume-interrupted`（PID 不在ジョブの `operation_journal` 回復＋オンライン確認後の冪等自動再開；カード取り込み系は `manual`、オフラインは保留の Fail Closed）。
- 長時間 `verify` / `scan` 実行中への `import` / `backup` 協調的割り込み一時停止＆自動再開。
- 時間バジェット（`--max-duration` で日次 `verify` を少しずつ消化）・電源連動（`--ac-power-only`）・スリープ復帰後の自動レジューム。

### 5-4. Windows 側からの NAS ローカルスキャン SSH キック＆進捗モニター
- SMB ボトルネックを避け、SSH 経由で NAS ローカル `wingpv` / `wingpv-agent`（~90 MB/s）を起動〜自動 `manifest import`（鍵認証・ホスト鍵検証・最小権限・コマンドインジェクション対策必須）。

---

## Phase 6: 写真ブラウザー・ビジュアル選別 UI・配布整備（将来検討 / Proposed）

- サムネイル生成＆仮想スクロール対応の高速写真ブラウザー UI
- `derivatives` のビジュアル比較プレビュー（RAW 埋め込みプレビュー vs 候補）・確信度フィルタ・別物除外マーク＆`derivatives --unlink` UI 連携
- 連写グルーピング（`groups`）・評価（`rate`）・タグ・重複ビジュアル比較
- マルチターゲット静的ビルド配布

---

## Phase 7: 外部サービス連携・AI 発展機能（将来検討 / Proposed）

- Google フォト縮小 JPEG 連携（`upload-gphotos`）
- 外部現像／AI ツール連携（Photoshop ACR / Canon DPP / NNIP・Upscaling Tool 等、実機確認のうえ検討）
- 類似画像・ピント・ブレ判定
- iOS PhotoKit コンパニオン連携
