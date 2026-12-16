# WING PhotoVault — 開発状況

2026-12-17 更新 · **Phase 5、D9・D10a・D11aまで完了** · 運用版は v10、開発版は `develop/v11`

## 次の作業

1. **[D10b #72](https://github.com/yshdsnd/wing-photovault/issues/72)**　recover と D7〜D9 各操作の中断復旧を統合する。
2. **[D11b #74](https://github.com/yshdsnd/wing-photovault/issues/74)**　D10b 完了後、D9 退避変換を含む v10→v11 全件照合・切替・復帰を仕上げる。
3. **[D12 #75](https://github.com/yshdsnd/wing-photovault/issues/75)**　D11b 完了後、CLI・Mini UI・Agent の v11 統合と旧経路の除去を確認する。

[親 Issue #59](https://github.com/yshdsnd/wing-photovault/issues/59) · [依存関係と完了条件](ROADMAP.md#d-plan) · [v11 設計契約](schema-v11.md) · [ADR 0012](adr/0012-v11-cutover.md)

## 現在地

| 工程 | 状態・引き継ぎ |
|---|---|
| A〜C | v10 性能改善、B10-5 までの移行試作、責務分割と個別改善が完了。試作形式 1003 は製品に接続しない。 |
| D0〜D2 | v10 保全、v11 設計、明示初期化と世代判定が完了。未移植の製品経路には v11 接続を渡さない。 |
| D3a・D3b | D3a（[PR #80](https://github.com/yshdsnd/wing-photovault/pull/80)）・D3b（[PR #82](https://github.com/yshdsnd/wing-photovault/pull/82)）統合済み。ホスト単位観測・時刻契約を実装。 |
| D4〜D9・D10a・D11a | D4〜D7（[PR #87](https://github.com/yshdsnd/wing-photovault/pull/87)）・D8（[PR #88](https://github.com/yshdsnd/wing-photovault/pull/88)）・D9（[PR #89](https://github.com/yshdsnd/wing-photovault/pull/89)）・D10a（[PR #86](https://github.com/yshdsnd/wing-photovault/pull/86)）統合済み。D11a（#73）で独立クレート `wing-photovault-migrate`（`wingpv-migrate` CLI・WAL 整合スナップショット・排他出力・D2〜D8/D10a 変換照合・D9 Fail-Closed ゲート・[棚卸し表](d11a-migration-matrix.md)）を実装。 |
| E | 統合試験・正式移行は未着手。本体は v11 専用とし、v10 は変換ツールで別ファイルに移す。自動移行は行わない。 |

Phase 1〜4.5 の Core・Agent、SQLite、CLI 19 コマンド、Mini UI は実装済み。[全体仕様](WING-PhotoVault-spec.md) · [CLI](CLI-v2-reference.md) · [導入ガイド](ARCHITECTURE_AND_GUIDE.md) · [AI 運用](AI_OPERATOR_GUIDE.md)

## 検証状況と注意点

- 応答性を重視し、時間のかかる処理では作業内容・進捗・残り時間の目安を表示する。
- D9・D11a 時点でワークスペース 250 件成功・2 件 ignored、Clippy 成功。実画像 E2E と実 DB 比較は通常テスト対象外。
- B8 の検証元 8 ストレージは期待 ID 未登録。実機での識別・誤接続対策と製品の全読み書き経路は引き続き検証する。未接続を `missing` とみなさない。
- v11 の Mini UI 対応、製品 CLI での切替・復帰、書き込み再開後の差分保全は未検証。再開後の自動復帰は禁止。

<a id="d-git"></a>

## D工程の Git 運用

- 最新の `develop/v11` からトピックを切り、PR の base も `develop/v11` に指定する。直接 push 禁止。E工程で移行を承認するまで `main` は v10。[保全版・復帰手順](v10-preservation.md) に従い、新旧の DB・設定・実行ファイルを分ける。
- [AGENTS.md](../AGENTS.md)・[GEMINI.md](../GEMINI.md) に従い、対象 Issue と前提 PR を確認する。担当・ブランチ・変更範囲を共有し、仕様と ADR を同期する。
- PR 前に `cargo test --workspace` と `cargo clippy --workspace --all-targets -- -D warnings` を実行。UI 変更時は Mini UI もテストする。正常系・拒否系の再現手順、結果、未検証事項を記載し、統合後に Issue の完了を確認する。

## 更新ルール

現在地は該当行を差し替え、次の作業は最大 3 件、各項目は 1〜3 行に保つ。長い経緯は PR、計測値は [benchmarks/](benchmarks/) に記録する。[分割時の履歴](STATUS-HISTORY.md) は過去の実績を調べるときだけ参照する。
