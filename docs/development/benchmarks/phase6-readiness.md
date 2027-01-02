# Phase 6 統合試験・性能評価レポート (`phase6-readiness.md`)

- **実施日**: 2027-01-01
- **対象**: Phase 6-8（[ROADMAP.md](../ROADMAP.md)・[ADR 0013](../adr/0013-phase6-job-architecture.md)）
- **測定環境**: Windows x64、`rustc 1.100.0 (0ef1bc386 2026-11-09)`、`release` ビルド（`wingpv.exe`）、合成一時カタログ（2,000 件：`ssd_hot` 1,000 件 + `hdd_archive` 1,000 件）。実写真データは不使用。

## 1. 性能評価結果

各 CLI 呼び出しはプロセス起動・設定読み込み・DB オープン・JSON 出力までを含むエンドツーエンド所要時間（各 20 回測定）。

| 計測項目 | 条件 | p50 | p95 | max | 目標（ROADMAP 案） |
|---|---|---:|---:|---:|---|
| `find --limit 50` | アイドル（常駐なし） | 15.59 ms | 25.37 ms | 26.95 ms | Phase 5 性能維持 |
| `find --limit 50` | バックグラウンド `verify` 実行中 | 14.35 ms | 15.61 ms | 25.16 ms | 劣化なし |
| `stats` | アイドル（常駐なし） | 11.92 ms | 12.72 ms | 13.67 ms | Phase 5 性能維持 |
| `stats` | バックグラウンド `verify` 実行中 | 10.97 ms | 11.91 ms | 17.18 ms | 劣化なし |
| `-b` ジョブ投入応答 | `daemon run` 稼働中（`verify` + `scan` 計 6 回） | 18.51 ms | 31.52 ms | — | 100 ms 以下 |

※ 合成 2,000 件規模のローカル環境での実測値です。バックグラウンド `verify` 稼働中でも `find` / `stats` の応答時間はアイドル時と同等（劣化なし）で、`-b` ジョブ投入（プロセス起動・IPC `Wake` 含む）も p95 31.52 ms で目標 100 ms 以下を満たしました。

### `wingpv benchmark --db-scale 1000` ベースライン

| 指標 | 実測値 |
|---|---:|
| 投入速度（`seed_files_per_sec`） | 63,287 files/s（0.0158 s / 1,000 件） |
| DB サイズ（1,000 件 / 500 アセット） | 1,522,680 bytes（1,522 bytes/file） |
| `status` | 0.44 ms |
| `stats` | 1.70 ms |
| `stats_by_year` | 0.69 ms |
| `gear_history` | 0.85 ms |
| `find_first_page`（100 行） | 0.29 ms |
| `find_next_page`（100 行） | 0.28 ms |
| `find_filtered`（42 行） | 0.57 ms |
| `normalize_lenses_dry_run` / `apply`（125 アセット） | 0.40 ms / 1.38 ms |

## 2. 統合試験・障害注入マトリクス

`crates/wing-photovault-cli/tests/phase6_integration_tests.rs` に以下の 5 試験を追加し、全件通過を確認しました。

| 検証観点 | テスト名 | 結果 |
|---|---|---|
| 強制終了（`kill`）からの安全復旧・誤 `missing` ゼロ | `phase6_8_force_kill_mid_scan_recovers_cleanly_without_false_missing` | PASS |
| ストレージ切断時の Fail Closed `Blocked`・誤 `missing` ゼロ・再接続後再開 | `phase6_8_storage_disconnect_blocks_fail_closed_and_never_marks_missing` | PASS |
| カタログ差し替え（別 `catalog_id` 復元相当）時の再開拒否 | `phase6_8_catalog_restore_blocks_stale_paused_job_resume_fail_closed` | PASS |
| IPC クライアント強制切断・再接続時のジョブ継続（GUI 終了耐性） | `phase6_8_ipc_client_disconnect_and_reconnect_does_not_affect_running_job` | PASS |
| バックグラウンド実行中の `find` / `stats` 応答維持 | `phase6_8_find_and_stats_stay_responsive_while_background_job_runs` | PASS |

あわせて既存の統合試験群（`background_cli_tests` 27 件、`job_scheduler_runner_tests` 15 件、`job_session_concurrency_tests` 10 件、`daemon_ipc_tests` 8 件、`remote_scan_tests` 2 件、実 `wingpv-agent` 連携単体テスト含む）がすべて通過しています。

## 3. 全テストスイート結果

- `cargo clippy --workspace --all-targets -- -D warnings`: 通過（警告 0）
- `cargo clippy --manifest-path tools/wingpv-mini-ui/Cargo.toml --all-targets -- -D warnings`: 通過（警告 0）
- `cargo test --workspace`: **477 passed / 0 failed / 1 ignored**（`e2e_real_corpus`）
- `cargo test --manifest-path tools/wingpv-mini-ui/Cargo.toml`: **45 passed / 0 failed**
- `cargo test --manifest-path tools/wingpv-migrate/Cargo.toml`: **11 passed / 0 failed**（Phase 6-2c で追加された依存関係を `tools/wingpv-migrate/Cargo.lock` へ反映済み）

## 4. 未検証の範囲（リリース前確認）

- 実機 USB / NAS 物理抜去・切断テスト（[Issue #113](https://github.com/yshdsnd/wing-photovault/issues/113)）。
- FreeBSD での SSH 接続は[後続の NAS 実機試験](phase6-nas.md)で確認済み。ASUSTOR 等の他機種は未確認。
- 動画・THM 実写素材での確認および実大規模ライブラリでの長時間負荷測定。
