# ADR 0013 — Phase 6 ジョブ実行基盤・常駐マネージャー・専用ジョブ台帳の設計

- **Status**: Accepted (2027-01-01)
- **Date**: 2026-12-22
- **関連**: [ROADMAP.md（Phase 6）](../ROADMAP.md)、[WING-PhotoVault-spec.md](../WING-PhotoVault-spec.md)、[schema-v11.md](../schema-v11.md)、[ADR 0002](0002-ui-core-separation.md)、[ADR 0004](0004-local-sqlite-catalog.md)、[ADR 0007](0007-security-by-design.md)、[ADR 0008](0008-performance-and-scalability.md)

## 背景

Phase 5 で Schema v11 データ基盤、検索・集計の高速化、操作ジャーナル（`journal_history` / `journal_pending`）、ホスト別接続判定（`mount_probe`）、および F 工程のリファクタリングを完了した。

Phase 6 では、長時間コマンド（`scan` / `verify` / `backup` / `move` / `import` / NAS リモートスキャン）を安全にバックグラウンド実行・監視・中断再開・定期実行できる基盤を構築する。その際、以下の制約を同時に満たす必要がある。

1. **既存資産と安全不変条件の維持**: Core の大規模再設計を避け、既存の CLI・安全確認機構・操作ジャーナル・v11 厳密スキーマ検証をそのまま活かす。
2. **Phase 5 の検索・集計性能の保護**: バックグラウンドジョブの進捗更新や書き込みが、`find` / `stats` / `check` や将来の Phase 7 写真ブラウザーの応答性を阻害してはならない。
3. **既存 CLI の互換性と可搬性**: 全コマンド既定フォアグラウンド（最小驚き原則）とし、常駐プロセスが存在しない環境（FreeBSD やヘッドレス環境を含む）でも従来の CLI 単独動作を維持する。

## 決定（提案）

### 1. 実行・常駐モデル：常駐マネージャー前提の段階導入（CLI 単独動作維持）

- **基本原則**: **常駐マネージャーは処理の効率化・調停を担うものであり、データ安全性の唯一の根拠にしない。** マネージャーが停止・異常終了しても、ユーザーが CLI を直接起動しても、Core とワーカー側の安全契約によってデータ保全を維持する。
- 最終形態として、キュー・リソース調停・優先度・協調割り込み・定期実行・IPC 通知を統括する **常駐ジョブマネージャー（仮称 `wingpvd`）** を導入し、実処理は **既存の `wingpv` CLI をワーカープロセスとして起動** する。
- 一括実装は避け、以下の段階導入を採る。
  - **6-1（CLI 単独段階）**: 常駐マネージャーなしで、CLI 単独＋ジョブ台帳＋構造化進捗＋安全性排他ロック（Safety Lock）を先に稼働させる。
  - **6-2 以降（常駐段階）**: 6-1 の台帳・排他機構・進捗プロトコルをそのまま活かし、常駐マネージャー・キュー・リソース調停・ローカル IPC・定期実行を上に載せる。
- **フォアグラウンド／バックグラウンド切替と対話確認の契約**:
  - 既定は全コマンドフォアグラウンドとする。
  - 設定による暗黙のバックグラウンド（`[jobs].default_background`）は **TTY 時のみ有効** とし、非 TTY・`--format json|jsonl` 時は既定フォアグラウンドとする。
  - **明示的な `-b` / `--background`** は、GUI や外部スクリプトからジョブ登録 JSON（`job_id`・`state` 等）を受け取れるよう **非 TTY・`--format json` でも有効** とする。
  - `--dry-run`（`-n`）と `-b` / `--background` の併用はエラーとして拒否する。
  - バックグラウンドワーカーは **対話入力を禁止** し、バックグラウンドであることを理由に暗黙的に `--yes` 相当の自動承認を行わない。承認されていない破壊的・競合解決操作が必要になった場合は `Blocked` へ遷移して停止する。

### 2. ジョブ台帳（`jobs`）の配置：専用ローカル SQLite（`jobs.db`）へ分離

- ジョブ台帳はカタログ DB（Schema v11）へ組み込まず、**独立したローカル SQLite WAL DB**（既定はカタログ DB と同じディレクトリの `wing-photovault-jobs.db`、設定で変更可）に分離する。
- ジョブ台帳は `STRICT` 表・UTC ナノ秒整数時刻など v11 と同じ基本規約に従う。
- **操作ジャーナルとの責務分離およびクラッシュ整合性**:
  - **ジョブ台帳（`jobs.db`）**: ジョブ単位の実行条件・状態・試行単位（`attempt_id`）・キュー・優先度・宣言リソース・進捗サマリ・一時停止/中断要求・生存情報を管理する。
  - **操作ジャーナル（カタログ DB の `journal_history` / `journal_pending`）**: 個別ファイル操作の検証・復旧・監査証跡を担う。
  - 両者は `op_group_id`（および `catalog_path` / `host_id`）で 1:N に論理紐付けする。
  - 2 DB は単一トランザクションで更新できないため、**ファイル操作の完了・復旧についてはカタログ DB の操作ジャーナルを正（Source of Truth）とし、`jobs.db` の状態・進捗は再構築・補正可能な情報として扱う**。
  - `job_id`（論理ジョブ）と `attempt_id`（実行試行）を分離し、再実行時に前回ワーカーの残存情報と混同しないようにする。
- 高頻度な瞬間進捗（速度・ETA）はメモリ／ストリームで扱い、`jobs.db` への永続化は状態遷移・チェックポイント・一定間隔（1〜2 秒程度）に絞る。

### 3. 状態遷移と Fail-Closed 復旧契約

以下の 11 状態を定義し、意図的な停止と異常終了、エラーと実行保留、起動・停止中のクラッシュ遷移を明確に区別する。

```mermaid
stateDiagram-v2
    [*] --> Queued
    Queued --> Running
    Queued --> Blocked
    Queued --> Cancelled
    Running --> Completed
    Running --> Failed
    Running --> Blocked
    Running --> Pausing
    Running --> Cancelling
    Running --> Interrupted
    Pausing --> Paused
    Pausing --> Completed
    Pausing --> Cancelling
    Pausing --> Interrupted
    Paused --> Queued
    Paused --> Cancelled
    Cancelling --> Cancelled
    Cancelling --> Interrupted
    Interrupted --> Recovering
    Recovering --> Queued
    Recovering --> Blocked
    Recovering --> Interrupted
    Blocked --> Queued
    Blocked --> Cancelled
```

- **起動遷移（`Queued → Running`）の所有権**: ジョブ取得・必須ロック確保・ワーカー起動・初期化の途中で常駐マネージャーが異常終了した場合でも二重起動や宙吊りを防ぐため、起動中の所有権（`attempt_id` / 起動中状態）を明確に管理する。
- **`Paused` 状態の安全契約と理由の区別**:
  - `pause_reason` として `user`（手動停止）と `preempted`（高優先度ジョブによる一時退避）を区別する。高優先度ジョブ完了後に自動再開してよいのは `preempted` のみとし、`user` 停止は自動再開しない。
  - `Paused` への遷移完了条件として、**(a) 実行中の不可分なファイル操作が完了している、(b) 未完了のカタログ DB トランザクションがない、(c) 再開位置または安全に再実行可能なチェックポイントが記録されている、(d) 競合するストレージの必須ロック・リソースを解放している、(e) 再開時に対象ストレージと実行条件を再検証する** ことを契約とする。
  - 6-1 ではプロセス内の協調停止から始めてよいが、将来的にチェックポイント保存を伴うプロセス終了型 `Paused`（メモリ・ファイルハンドル・OS ロック完全解放）へ発展可能な設計とする。
- **`Failed` と `Blocked` の区別**: NAS 未接続・ボリューム不一致・設定変更・未解決ジャーナル残存・未承認確認など環境・前提条件による保留は `Blocked` とし、処理エラーの `Failed` と分ける。
- **生存確認（3 層の分離）**:
  - **実行主体の識別**: `worker_token` / `attempt_id`
  - **実行主体の存在**: **OS 排他ファイルロック**（プロセス終了時に OS が自動解放。PID 再利用による誤判定を防止）
  - **処理の進行状況**: `heartbeat` / 進捗タイムスタンプ（NAS I/O ハング等の警告・異常検知に利用。ロックを無視して別ワーカーを起動しない）
- **再起動・中断後の再開条件（Fail Closed）**:
  - 自動再開（`wingpv jobs --resume-interrupted`）は `scan` / `verify` → `backup` → `move` / `import` の順に段階解放する（カード取り込み系は常に `resume_policy = manual`）。
  - 再開前に **(a) 設定ファイルと対象カタログの同一性確認（パスだけでなくカタログ復元・差し替えも検知）、(b) `mount_probe` / `volume_id` の一致確認、(c) 当該 `op_group_id` の `journal_pending` 安全解消** を必須とし、1 つでも満たさない場合は `Blocked` に留める。

### 4. 安全性の排他（Safety Lock）と性能調停（Resource Scheduler）の分離

競合制御を **「データ整合性を守る必須排他」** と **「性能・応答性を最適化するリソース調停」** に明確に分離する。

#### 4.1 安全性の排他（Safety Lock — 優先度に関係なく必須・CLI 単独でも強制）
- 同一ストレージへの書き込み同士だけでなく、`verify` vs `move`、`backup` vs `move`/`delete`、`scan` vs `import`/`prune`、任意の DB 更新 vs `db restore` など、データ整合性を損なう組み合わせを操作ごとの必須ロックとして定義する。
- **TOCTOU・デッドロック防止**:
  - 常駐マネージャーの事前判定だけを安全性の根拠にせず、**実際のワーカー（CLI 本体）が処理開始前に共通の必須ロックを取得**する（マネージャー経由・単独 CLI 直接実行の両方で同一の排他機構を使用）。
  - 複数リソースのロックは一定の正規順序で取得し、すべて取得できなければ変更処理を開始しない。
  - 異なる設定ファイルや別配置の `jobs.db` から同一カタログ・同一ストレージを操作した場合でも安全性を破らないよう、必須ロックはカタログ／ストレージに結び付いた共通機構とし、`jobs.db` の配置に過度に依存しない設計とする（6-1 で確定）。

#### 4.2 優先度と性能調停（Resource Scheduler — 6-2 以降）
操作を以下の優先度クラスで扱う。

| クラス | 対象例 | 扱い |
|---|---|---|
| **即時・非ブロック（最優先）** | `find` / `stats` / `check` / `jobs`（および Phase 7 の一覧・検索表示） | ジョブキューに入れず即時実行する |
| **`high`（対話・即時書込）** | 手動 `import`、手動 `backup` / `move` / `restore` | 低優先度ジョブより優先（必要に応じて `--priority` で上書き可） |
| **`normal`（通常）** | 手動 `scan` / `verify` 等 | 通常キューで調停 |
| **`low`（自動・裏作業）** | 定期自動 `scan` / `verify` / `backup`、時間バジェット付き日次 `verify` | 高優先度と競合時に譲歩・一時退避対象 |

- **読み取り操作の応答性保護**:
  - `find` / `stats` / `check` / `jobs` はジョブキューによって待たせない。
  - ただし SQLite WAL のみでは複数ワーカー間の書き込み競合・`stats` キャッシュ再生成・CPU/SSD 帯域飽和を防げないため、`jobs.db` 分離に加えて、長時間ジョブのカタログ DB 更新を **短いトランザクション（小バッチ）** に抑え、6-1 以降で複数ジョブ動作中の p95/p99 レイテンシを継続計測する。
- **デバイス競合時のみ協調割り込み（Preemption）**:
  - 各ジョブは性能調停用のリソース宣言（`read_storages` / `write_storages` / `db_write` / `priority` / `preemptible`）を持つ。基本単位は `storage_key` とし、同一 HDD の別パーティションや同一 NAS の別共有を束ねる任意の **`io_group`** を設定できる余地を残す。
  - **非競合（別デバイス）**: 例として `hdd_archive_f` で `verify` 実行中に SD カード → `nvme_hot` へ `import` が来た場合、Safety Lock に反せずストレージ I/O も被らないため **そのまま並行実行** する。
  - **競合（同一デバイス）かつ実行中が中断可能（`scan` / `verify` 等）**: 高優先度ジョブ投入時に、マネージャーが低優先度ジョブへ `pause(reason = preempted)` を要求し、`Paused` の安全契約（リソース解放含む）を満たしたうえで高優先度ジョブを実行する。完了後にキュー全体とリソース状況を再評価して `preempted` ジョブを `Queued` へ戻す。
  - **同優先度または中断不可ジョブとの競合**: 割り込まず `Queued` で待機する（キュー上限 `[performance].max_queued_jobs` 超過時は Fail Closed で拒否）。

### 5. 進捗・制御・UI 連携プロトコル（段階進化）

- **構造化進捗イベント**: `scan` / `verify` / `backup` / `move` / `import`（および 6-7 の `wingpv-agent`）で共通の JSONL イベント形式を定義する（`stdout` のコマンド結果 JSON を汚さないよう専用チャネルで出力）。
- **協調停止（`pause` / `resume` / `cancel`）**: `jobs.db` の `control_request`（`none` / `pause` / `cancel`）をワーカーがファイル／バッチ境界で監視し、既存の `PauseGate` 機構を横展開して安全に停止する。これにより常駐マネージャー不在時でも協調停止が機能し、`wingpv-mini-ui` のキャンセルも `child.kill()` 主体から協調停止主体へ移行できる（タイムアウト時のみ強制終了）。
- **通信方式の段階進化**:
  - **初期（6-1 / 6-4 初期）**: `wingpv jobs --format json` と `--mini-ui-protocol` 拡張で UI 連携する（UI/Core 分離原則を維持）。
  - **常駐化後（6-2 / 6-4 本格〜Phase 7）**: ローカル IPC（Windows Named Pipe / Unix Domain Socket）を追加し、**現在状態のスナップショット取得＋差分イベント購読** の組み合わせで GUI の途中接続・再接続に対応する。ADR 0007 に従い **TCP ネットワークリスナーは開かず**、現ユーザー限定 ACL で保護する。

## 代替案

### 代替案 A: 常駐マネージャーを設けず、すべて CLI デタッチ＋DB ポーリングで完結する
- **見送り理由**: キューの順番制御、デバイス競合時の協調割り込み・自動復帰、定期実行、および Phase 7 GUI への低負荷イベント通知を分散プロセス同士のポーリングで実現すると、競合状態と保守コストが急増する。

### 代替案 B: カタログ DB を Schema v12 へ昇格し、`jobs` テーブルを同一 DB に格納する
- **見送り理由**: v11 の厳密 DDL 検証に対するインプレース昇格経路の追加が必要になるうえ、進捗更新のたびにカタログ DB の WAL と書き込みロックを消費し、Phase 5 で達成した検索・集計応答性を損なうリスクが高い。またカタログ復元時に過去の実行中ジョブまで巻き戻るなど、ライフサイクルの不一致が生じる。

### 代替案 C: ジョブ実行中は `find` / `stats` もキューに入れる、または全ジョブを一律停止する
- **見送り理由**: 読み取り操作を待たせると Phase 5 の高速化と Phase 7 の体験価値を損なう。また別デバイス上の無関係なジョブまで一律停止すると、NVMe 取り込みと HDD 検証の自然な並行性を失う。

## 理由

- 既存の `wingpv` CLI をワーカーとして再利用し、排他ロックもワーカー側で強制することで、Phase 5 で検証済みの安全性（原本保全・媒体識別・ジャーナル復旧）を二重実装せず TOCTOU も防げる。
- `jobs.db` 分離＋操作ジャーナルを正とする復旧契約により、データ保全と UI 応答性を両立できる。
- 6-1 でまず CLI 単独＋台帳＋Safety Lock を動かす段階導入により、常駐マネージャー完成前でも早期に実用価値と検証を得られる。

## 影響・未確定事項（6-1 以降で詰める点）

- **6-1（ジョブ台帳＆構造化進捗）**:
  - `jobs.db` の詳細 DDL、完了ジョブの保持期間・パージ方針、スキーマ世代判定、および `jobs.db` 配置に依存しない Safety Lock 機構の具体設計。
  - `attempt_id`、`heartbeat` タイムスタンプ、およびカタログ同一性（パス以外の識別子・世代情報等、Schema v12 昇格を要しない方法）の検証仕様。
  - JSONL イベントの詳細スキーマ（`event_type`, `event_seq`, `attempt_id`, `bytes_total`, `error_code`, `unit` 等の拡張フィールド）。
  - 複数ジョブ実行中の `find` / `stats`（p95 / p99 含む）性能回帰ベンチマーク。
- **6-2 / 6-4（常駐マネージャー・リソース調停・UI 連携）**:
  - `wingpvd` のバイナリ構成（独立バイナリ vs `wingpv daemon` サブコマンド）、Windows ログオン時起動、二重起動防止。
  - ローカル IPC のフレーム形式・認証（Windows Named Pipe DACL / Unix Domain Socket パーミッション）と、GUI 再接続時のスナップショット＋差分購読プロトコル。
  - CPU リソース調停（最大同時実行ジョブ数、ワーカーごとのスレッド上限、バックグラウンド OS プロセス優先度）および Preemption の飢餓・スラッシング対策（必要性を実測で確認しながら段階導入）。
- **6-6（定期実行）**:
  - 定期ジョブ定義と実行履歴の分離、多重登録防止、オフライン／PC 停止中の未実行分を 1 回に集約するポリシー、無制限リトライの禁止。
- **6-8（統合試験）**:
  - 排他・強制終了（`kill`）・ストレージ切断・カタログ差し替え後再開拒否・IPC 切断再接続・並行読み取り性能評価を [phase6-readiness.md](../benchmarks/phase6-readiness.md) および `crates/wing-photovault-cli/tests/phase6_integration_tests.rs` で検証完了したため、本 ADR の Status を `Accepted` へ更新した（実機 USB/NAS 抜去や実 NAS SSH 確認は [Issue #113](https://github.com/yshdsnd/wing-photovault/issues/113) で継続確認）。
