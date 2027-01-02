# WING PhotoVault — 開発ロードマップ・これからの予定 (`ROADMAP.md`)

> 本ファイルは、**今後の計画（Phase 6〜8）**を管理します。
> 完了した Phase 5 の計画・完了条件・実績記録は **[history/phase5-roadmap.md](history/phase5/roadmap.md)** に移設しました。
> 現在の進捗・テスト状況・Git 運用ルールは **[docs/development/STATUS.md](STATUS.md)**、全体の正準仕様は **[docs/development/WING-PhotoVault-spec.md](WING-PhotoVault-spec.md)** を参照してください。

---

## Phase 6: 常駐バックグラウンド運用・自動化（完了）

> **基本設計方針（2026-12 更新）**:
> - Phase 5 で整備したデータ管理基盤の上に載せる **ジョブ実行・自動運用基盤** として構築し、Phase 7 の高速ビジュアル UI へ接続する。Core の大規模リファクタリングは繰り返さず、既存の CLI・安全確認機構・操作ジャーナル（`journal_history` / `journal_pending`）・ホスト別接続判定（`mount_probe`）を再利用する。
> - **既定は全コマンドフォアグラウンド**（最小驚き原則）とし、`-b` / `--background` または `[jobs].default_background` でオプトイン切替可能にする（暗黙の `default_background` は TTY 時のみ有効・非 TTY / `--format json|jsonl` 時は既定 FG、明示的な `-b` / `--background` は非 TTY / JSON でも有効、`-n` との併用は拒否）。常駐プロセスなしでも従来の CLI 単独動作を維持する。
> - **ジョブ台帳（`jobs`）と操作ジャーナルの責務分離**: ジョブ単位の実行状態・キュー・優先度・進捗・一時停止/中断要求はジョブ台帳が担い、個別ファイル操作の検証・復旧・監査証跡は既存の `journal_history` / `journal_pending` が担う。状態遷移では `Paused` と `Interrupted`、`Failed` と `Blocked`（未接続等）を区別する。
> - 旧計画の「6-0: `scan` 時の外部リネーム・フォルダ移動の自動追従」は、Phase 5（Schema v11 の `asset_contents` および PR #184〜#186 の移動追従・`missing` 判定）で日常運用に必要な安全要件を満たしたため完了扱いとする。

### 工程一覧

| ID | 工程 | 主な内容 | 優先度 |
|---|---|---|---|
| **6-0** | アーキテクチャ設計（ADR） | **完了**（[ADR 0013](adr/0013-phase6-job-architecture.md)、PR #188）。常駐モデル、専用 `jobs.db` 分離、通信方式の段階進化、状態遷移、Safety Lock / Resource Scheduler 分離を定義 | 完了 |
| **6-1** | ジョブ台帳＆構造化進捗 | **完了**（6-1a〜6-1c、PR #189〜#191）。`jobs.db`、Safety Lock、`wingpv jobs`、構造化進捗イベント、フォアグラウンド CLI への `JobSession`・協調制御統合を実装 | 完了 |
| **6-2** | 実行・リソース管理 | **完了**（6-2a〜6-2c、PR #192, #193, #195）。ワーカー採用実行、キュー上限・同時実行上限、優先度・物理デバイス / `[[storages]].io_group` 読み書き調停、常駐マネージャー＋ローカル IPC を実装 | 完了 |
| **6-3** | バックグラウンド実行 | **完了**（6-3）。`-b` / `--background`、`-f` / `--foreground`、`[jobs].default_background`（TTY+text 時のみ有効）、常駐マネージャー起動連携／単独ワーカー起動、起動時のカード抜去注意メッセージを実装 | 完了 |
| **6-4** | Mini UI・常駐監視 | **完了**（6-4a PR #198 / 6-4b PR #199）。`wingpv-mini-ui` を拡張し（UI/Core 分離原則を維持、`--mini-ui-protocol=2` へ更新）、ジョブ監視・プログレスバー・速度・ETA・安全な協調制御・バックグラウンド投入（6-4a）、タスクトレイ常駐バッジ・OS 標準通知・二重起動防止（6-4b）を実装 | 高 |
| **6-5** | 中断・復旧・再開 | **完了**（6-5a PR #200 / 6-5b PR #201）。ファイル／バッチ境界での安全な `pause` / `resume` / `cancel` と、`wingpv jobs --resume-interrupted` / `daemon run --resume-interrupted`（`op_group_id` 限定ジャーナル復旧・`scan`/`verify`/`backup` 自動再開・Fail Closed 検証）（6-5a）、OS ログオン時スタートアップ連携（`daemon autostart`）・Mini UI 復旧導線・`docs/CLI.md` 整備（6-5b）を実装 | 高 |
| **6-6** | 定期実行・時間バジェット・割り込み | **完了**（6-6a PR #202 / 6-6b PR #203 / 6-6c PR #204）。`--max-duration`（`scan` 打ち切り時は `missing` 判定をスキップ、`verify` は残分から継続）・`--ac-power-only`（Fail Closed 電源連動）（6-6a）、定期実行ポリシー・`jobs.db` v2 スケジュール履歴・スリープ復帰集約（6-6b）、協調的割り込み強化・E2E・ドキュメント（6-6c）を実装 | 完了 |
| **6-7** | NAS ローカルスキャン SSH キック | **完了**（PR #205）。`[[storages]].remote_scan` 設定検証と強化 OpenSSH ビルダー（`BatchMode=yes` / `StrictHostKeyChecking=yes` / `ClearAllForwardings=yes` / POSIX クォート / 引数配列）、`wingpv-agent --progress-format jsonl` 構造化進捗、`wingpv manifest remote-scan`（`JobSession` 統合・`-n` プレビュー・受信確認 ACK・Fail Closed 取込）を実装 | 完了 |
| **6-8** | 統合試験・性能評価 | **完了**（PR #206）。[NAS 実機試験](benchmarks/phase6-nas.md)で実写 1 万件の SMB / SSH 一致と 10 万件の SSH 取込（拒否 0）を確認。全件未変更時の SMB 一時停止は要調査。強制終了復旧・ストレージ切断 Fail Closed・カタログ差し替え再開拒否・IPC 切断再接続・並行検索応答性（[phase6-readiness.md](benchmarks/phase6-readiness.md)）を検証し、[ADR 0013](adr/0013-phase6-job-architecture.md) を `Accepted` 化 | 完了 |

### 6-1 / 6-2 / 6-4 詳細分割

#### 6-1（完了）
| ID | 状態 | 主な内容 |
|---|---|---|
| **6-1a** | 完了（PR #189） | OS Safety Lock（`SafetyLockDir`）、専用ジョブ台帳（`jobs.db`）、`catalog_meta.catalog_id` |
| **6-1b** | 完了（PR #190） | 構造化進捗イベント（`JobEvent`）、`[jobs]` 設定、`wingpv jobs` CLI |
| **6-1c** | 完了（PR #191） | フォアグラウンド CLI（`scan` / `verify` / `backup` / `move` / `archive-evict` / `import` / `db restore`）への `JobSession`・協調制御・競合テスト統合 |

#### 6-2（完了）
| ID | 状態 | 主な内容 |
|---|---|---|
| **6-2a** | 完了（PR #192） | `[jobs].max_concurrent_jobs`・`[[storages]].io_group` 設定拡張、純粋リソーススケジューラ（優先度・デバイス / `io_group` 調停・協調プリエンプション・`Paused(Preempted)` 自動再キュー判定）、キュー上限・再キュー台帳 API |
| **6-2b** | 完了（PR #193） | 既存 `Queued` ジョブをワーカーが引き継ぐ採用実行（`--job-id`）、キュー実行ディスパッチャ（`wingpv jobs run`、ワーカー起動時の事前再検証・`Paused(Preempted)` 再キュー実行・`max_queued_jobs` / `max_concurrent_jobs` 適用）、実プロセスによる並行・プリエンプション統合試験 |
| **6-2c** | 完了（PR #195） | 常駐ジョブマネージャー（`wingpv daemon run/status/stop/watch`）、二重起動防止（`LockResource::Daemon`）、アイドル時低負荷待機（`Condvar` + `Wake`）、ローカル IPC（Windows Named Pipe / Unix Domain Socket、現ユーザー限定 ACL、スナップショット分割＋差分購読） |

#### 6-4（完了）
| ID | 状態 | 主な内容 |
|---|---|---|
| **6-4a** | 完了（PR #198） | `--mini-ui-protocol=2`（stderr での `job_id` 通知）、`JobsMonitor`（ローカル IPC 購読＋CLI ポーリングフォールバック）、ジョブ監視ビュー（プログレスバー・速度・ETA・状態遷移履歴）、安全な協調制御（`pause` / `resume` / `cancel`、強制終了フォールバック）、`import` / `backup` / `verify` / `scan` の `-b` 投入 |
| **6-4b** | 完了（PR #199） | タスクトレイ常駐バッジ（Windows / macOS、閉じる時にトレイへ格納・GUI 終了時もジョブ継続）、完了・失敗・保留・中断時の OS 標準通知（CI / ヘッドレス / テスト自動スキップ・上限付き単一ワーカー・集約通知）、Mini UI 二重起動防止（OS 排他ファイルロック） |

#### 6-5（完了）
| ID | 状態 | 主な内容 |
|---|---|---|
| **6-5a** | 完了（PR #200） | `op_group_id` 限定 `recover_journal`、`wingpv jobs --resume-interrupted`（`-n` / `--no-dispatch` 対応）、`wingpv daemon run --resume-interrupted`（Stage 1: `scan` / `verify` / `backup` の Fail Closed 自動復旧・再キュー、`import` / `move` / `manual`・停止要求・ジャーナル不整合は `Blocked` 保留） |
| **6-5b** | 完了（PR #201） | OS ログオン時スタートアップ連携（`wingpv daemon autostart status/install/uninstall`、Windows `HKCU\...\Run` / macOS LaunchAgent / Linux・FreeBSD XDG autostart）、Mini UI からのワンクリック復旧導線（一括プレビュー＆実行・多重実行防止）、`docs/CLI.md` 整備 |

#### 6-6（完了）
| ID | 状態 | 主な内容 |
|---|---|---|
| **6-6a** | 完了（PR #202） | `parse_duration_spec`・クロスプラットフォーム AC 電源検知（`wing-photovault-core`）、`scan` / `verify` への `--max-duration`（`scan` 打ち切り時は `missing` 判定スキップ・`verify` は `truncated_by_budget` 報告・試行履歴ベース進行・有界トップ N）、`scan` / `verify` / `backup` への `--ac-power-only`（Fail Closed `ON_BATTERY` / `POWER_STATE_UNKNOWN`） |
| **6-6b** | 完了（PR #203） | 定期実行ポリシー（`[schedule]` 設定・`parse_schedule_interval`・`jobs.db` v2 `schedule_runs` 移行・多重起動防止・オフライン/スリープ復帰時の未実行分 1 回集約・連続失敗上限停止・`daemon run` 自動評価・`wingpv schedule status/tick/reset` CLI） |
| **6-6c** | 完了（PR #204） | 長時間 `verify` / `scan` / `backup` のクールダウン待機・パイプライン待機・チャンク境界における協調的割り込み強化（`sleep_interruptible_cooldown`・`PauseGate` / `BackupDispatchGate` 競合修正・`flush_batches` 失敗時チャネル切断）、`daemon` 経由の割り込み・自動再開・非競合並行実行 E2E テスト、`docs/CLI.md` 整備 |

### 完了条件案（目標）

数値は実測に基づいて調整する。

- **応答性・性能**: ジョブ投入応答 100ms 以下（事前検査・プロセス起動時間を除く）、進捗更新 0.5〜1 秒間隔、常駐アイドル時の CPU 負荷ほぼゼロ、バックグラウンド実行時も Phase 5 の通常検索性能を維持。
- **安全性・互換性**: 一時停止は安全な処理境界で停止、異常終了時は原本保全と安全な復旧、ストレージ切断時は Fail Closed、GUI 終了・再起動が実行中ジョブへ影響しないこと、既存 CLI の動作・終了コードとの互換性維持。

### Phase 6 の対象外（スコープ境界）

当面は Windows を主対象とし、FreeBSD NAS 連携を維持する（macOS / Linux への可搬性は設計上確保するが、全 OS 向けネイティブ常駐サービス実装は完了条件に含めない）。本格的な写真ブラウザー、サムネイルキャッシュの本実装、ファイルシステムのリアルタイム監視、Live Photos ペアリング（[#42](https://github.com/yshdsnd/wing-photovault/issues/42)）、EXIF 一括補正 CLI / GUI、高度な時差検索は Phase 6 の本線には含めない。

---

## Phase 7: 写真ブラウザー・ビジュアル選別 UI・配布整備（将来検討 / Proposed）

- サムネイル生成＆仮想スクロール対応の高速写真ブラウザー UI
- `derivatives` のビジュアル比較プレビュー（RAW 埋め込みプレビュー vs 候補）・確信度フィルタ・別物除外マーク＆`derivatives --unlink` UI 連携
- 連写グルーピング（`groups`）・評価（`rate`）・タグ・重複ビジュアル比較
- マルチターゲット静的ビルド配布

---

## Phase 8: 外部サービス連携・AI 発展機能（将来検討 / Proposed）

- Google フォト縮小 JPEG 連携（`upload-gphotos`）
- 外部現像／AI ツール連携（Photoshop ACR / Canon DPP / NNIP・Upscaling Tool 等、実機確認のうえ検討）
- 類似画像・ピント・ブレ判定
- iOS PhotoKit コンパニオン連携
