# ADR 0013 — Phase 6 ジョブ実行基盤・常駐マネージャー・専用ジョブ台帳の設計

- **Status**: Proposed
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

- 最終形態として、キュー・リソース調停・優先度・協調割り込み・定期実行・IPC 通知を統括する **常駐ジョブマネージャー（仮称 `wingpvd`）** を導入し、実処理は **既存の `wingpv` CLI をワーカープロセスとして起動** する。
- ただし一括実装は避け、以下の段階導入を採る。
  - **6-1（CLI 単独段階）**: 常駐マネージャーなしで、CLI 単独＋ジョブ台帳＋構造化進捗＋同一ストレージ書き込み競合の Fail-Closed 拒否を先に稼働させる。
  - **6-2 以降（常駐段階）**: 6-1 の台帳と進捗プロトコルをそのまま活かし、常駐マネージャー・キュー・リソース調停・ローカル IPC・定期実行を上に載せる。
- 常駐マネージャーが起動していない場合でも、従来の `wingpv` CLI は単独で完結して動作する。既定は全コマンドフォアグラウンドとし、`-b` / `--background` または `[jobs].default_background` でオプトイン切替する（`-n`・`--format json|jsonl`・非 TTY 時は常にフォアグラウンド）。

### 2. ジョブ台帳（`jobs`）の配置：専用ローカル SQLite（`jobs.db`）へ分離

- ジョブ台帳はカタログ DB（Schema v11）へ組み込まず、**独立したローカル SQLite WAL DB**（既定はカタログ DB と同じディレクトリの `wing-photovault-jobs.db`、設定で変更可）に分離する。
- ジョブ台帳は `STRICT` 表・UTC ナノ秒整数時刻など v11 と同じ基本規約に従う。
- **操作ジャーナルとの責務分離**:
  - **ジョブ台帳（`jobs.db`）**: ジョブ単位の実行条件・状態・キュー・優先度・宣言リソース・進捗サマリ・一時停止/中断要求・PID/生存トークンを管理する。
  - **操作ジャーナル（カタログ DB の `journal_history` / `journal_pending`）**: 個別ファイル操作の検証・復旧・監査証跡を担う。
  - 両者は `op_group_id`（および `catalog_path` / `host_id`）で 1:N に論理紐付けする。
- 高頻度な瞬間進捗（速度・ETA）はメモリ／ストリームで扱い、`jobs.db` への永続化は状態遷移・チェックポイント・一定間隔（1〜2 秒程度）に絞る。

### 3. 状態遷移と Fail-Closed 復旧契約

以下の 11 状態を定義し、意図的な停止と異常終了、エラーと実行保留を明確に区別する。

```mermaid
stateDiagram-v2
    [*] --> Queued
    Queued --> Running
    Queued --> Cancelled
    Running --> Completed
    Running --> Failed
    Running --> Pausing
    Pausing --> Paused
    Paused --> Queued
    Paused --> Cancelled
    Running --> Cancelling
    Cancelling --> Cancelled
    Running --> Interrupted
    Interrupted --> Recovering
    Recovering --> Queued
    Recovering --> Blocked
    Blocked --> Queued
    Blocked --> Cancelled
```

- **`Paused` 理由の区別**: `pause_reason` として `user`（手動停止）と `preempted`（高優先度ジョブによる一時退避）を区別する。高優先度ジョブ完了後に自動再開してよいのは `preempted` のみとし、`user` 停止は自動再開しない。
- **`Failed` と `Blocked` の区別**: NAS 未接続・ボリューム不一致・設定変更・未解決ジャーナル残存など環境条件による保留は `Blocked` とし、処理エラーの `Failed` と分ける。
- **生存確認（PID 再利用対策）**: PID 単体での生存判定は行わず、ジョブ起動ごとの `worker_token`（UUID）と **OS 排他ファイルロック**（プロセス終了時に OS が自動解放）を組み合わせて異常終了（`Interrupted`）を検知する。
- **再起動・中断後の再開条件（Fail Closed）**:
  - 自動再開（`wingpv jobs --resume-interrupted`）は `scan` / `verify` → `backup` → `move` / `import` の順に段階解放する（カード取り込み系は常に `resume_policy = manual`）。
  - 再開前に **(a) 設定ファイルと対象カタログパスの不変確認、(b) `mount_probe` / `volume_id` の一致確認、(c) 当該 `op_group_id` の `journal_pending` 安全解消** を必須とし、1 つでも満たさない場合は `Blocked` に留める。

### 4. 優先度・排他制御・リソース調停（読み取り非ブロック＋デバイス競合時のみ割り込み）

操作を以下の優先度クラスで扱う。

| クラス | 対象例 | 扱い |
|---|---|---|
| **即時・非ブロック（最優先）** | `find` / `stats` / `check` / `jobs`（および Phase 7 の一覧・検索表示） | キューにも排他ロックにも入れず常に即時実行する |
| **`high`（対話・即時書込）** | 手動 `import`、手動 `backup` / `move` / `restore` | 低優先度ジョブより優先（必要に応じて `--priority` で上書き可） |
| **`normal`（通常）** | 手動 `scan` / `verify` 等 | 通常キューで調停 |
| **`low`（自動・裏作業）** | 定期自動 `scan` / `verify` / `backup`、時間バジェット付き日次 `verify` | 高優先度と競合時に譲歩・一時退避対象 |

- **読み取り操作の応答性保護**:
  - 進捗書き込みを `jobs.db` へ分離したうえで、カタログ DB へ書き込む長時間ジョブは **短いトランザクション（小バッチ）** を維持する。
  - `stats` のキャッシュ再生成など軽量な書き込みが必要な場合も、バックグラウンドジョブのバッチ境界で即座に通せるようにし、Phase 5 の検索・集計目標（通常検索 100ms 以下・キャッシュ命中 1ms 未満）をバックグラウンド実行中も維持する。
- **デバイス競合時のみ協調割り込み（Preemption）**:
  - 各ジョブは宣言リソース（`read_storages` / `write_storages` / `db_write` / `priority` / `preemptible`）を持つ。基本単位は `storage_key` とし、同一 HDD の別パーティションや同一 NAS の別共有を束ねる任意の **`io_group`** を設定できる余地を残す。
  - **非競合（別デバイス）**: 例として `hdd_archive_f` で `verify` 実行中に SD カード → `nvme_hot` へ `import` が来た場合、ストレージ I/O が被らないため **そのまま並行実行** する。
  - **競合（同一デバイス）かつ実行中が中断可能（`scan` / `verify` 等）**: 高優先度ジョブ投入時に、マネージャーが低優先度ジョブへ `pause(reason = preempted)` を要求し、安全なファイル／バッチ境界で退避させて高優先度ジョブを実行する。完了後に `preempted` ジョブを自動で `Queued` へ戻す。
  - **同優先度または中断不可ジョブとの競合**: 割り込まず `Queued` で待機する（キュー上限 `[performance].max_queued_jobs` 超過時は Fail Closed で拒否）。
  - **6-1（CLI 単独段階）**: キュー待機と割り込みはまだ入れず、同一ストレージへの書き込み競合を Fail-Closed で即拒否する。

### 5. 進捗・制御・UI 連携プロトコル（段階進化）

- **構造化進捗イベント**: `scan` / `verify` / `backup` / `move` / `import`（および 6-7 の `wingpv-agent`）で共通の JSONL 進捗イベント（`schema_version`, `job_id`, `op`, `phase`, `storage_id`, `done`, `total`, `bytes_done`, `rate_bps`, `eta_secs`, `ts_ns`）を定義する。`stdout` の構造化出力を汚さないよう専用チャネルで出力する。
- **協調停止（`pause` / `resume` / `cancel`）**: `jobs.db` の `control_request`（`none` / `pause` / `cancel`）をワーカーがファイル／バッチ境界で監視し、既存の `PauseGate` 機構を横展開して安全に停止する。これにより常駐マネージャー不在時でも協調停止が機能し、`wingpv-mini-ui` のキャンセルも `child.kill()` 主体から協調停止主体へ移行できる（タイムアウト時のみ強制終了）。
- **通信方式の段階進化**:
  - **初期（6-1 / 6-4 初期）**: `wingpv jobs --format json` と `--mini-ui-protocol` 拡張で UI 連携する（UI/Core 分離原則を維持）。
  - **常駐化後（6-2 / 6-4 本格〜Phase 7）**: ローカル IPC（Windows Named Pipe / Unix Domain Socket）を追加する。ADR 0007 に従い **TCP ネットワークリスナーは開かず**、現ユーザー限定 ACL で保護する。

## 代替案

### 代替案 A: 常駐マネージャーを設けず、すべて CLI デタッチ＋DB ポーリングで完結する
- **見送り理由**: キューの順番制御、デバイス競合時の協調割り込み・自動復帰、定期実行、および Phase 7 GUI への低負荷イベント通知を分散プロセス同士のポーリングで実現すると、競合状態と保守コストが急増する。

### 代替案 B: カタログ DB を Schema v12 へ昇格し、`jobs` テーブルを同一 DB に格納する
- **見送り理由**: v11 の厳密 DDL 検証に対するインプレース昇格経路の追加が必要になるうえ、進捗更新のたびにカタログ DB の WAL と書き込みロックを消費し、Phase 5 で達成した検索・集計応答性を損なうリスクが高い。また `db backup` / `db restore` にホスト固有の一時状態（PID や実行中進捗）が混入する。

### 代替案 C: ジョブ実行中は `find` / `stats` もキューに入れる、または全ジョブを一律停止する
- **見送り理由**: 読み取り操作を待たせると Phase 5 の高速化と Phase 7 の体験価値を損なう。また別デバイス上の無関係なジョブまで一律停止すると、NVMe 取り込みと HDD 検証の自然な並行性を失う。

## 理由

- 既存の `wingpv` CLI をワーカーとして再利用することで、Phase 5 で検証済みの安全性（原本保全・媒体識別・ジャーナル復旧）を二重実装せずに済む。
- `jobs.db` 分離＋短いカタログ書き込みトランザクションにより、データ保全と UI 応答性を両立できる。
- 6-1 でまず CLI 単独＋台帳＋競合ガードを動かす段階導入により、常駐マネージャー完成前でも早期に実用価値と検証を得られる。

## 影響・未確定事項（6-1 以降で詰める点）

- `jobs.db` の具体的な DDL・保持期間（完了ジョブの自動パージ方針）・スキーマ世代判定の詳細は **6-1** で確定する。
- `wingpvd` のバイナリ構成（独立バイナリにするか `wingpv daemon` サブコマンドにするか）と Windows ログオン時起動・二重起動防止の詳細は **6-2 / 6-4** で確定する。
- ローカル IPC のフレーム形式・認証（Windows Named Pipe DACL / Unix Domain Socket パーミッション）の詳細は **6-2** の設計時に追記し、実測検証後に本 ADR の Status を `Accepted` へ更新する。
