# WING PhotoVault — AI Agent Entry Point (`AGENTS.md`)

> **Bilingual (EN / JA)** — This file is the common entry point for AI coding and operations agents (Antigravity, Claude Code, Codex, Gemini CLI, etc.).
> 本ファイルは、各種 AI エージェント向けの共通エントリーポイントです。目的に応じて以下のドキュメントを参照してください。

---

## 1. Choose Your Role / 役割の選択

### A. Operating a User's Photo Library via `wingpv` / 写真ライブラリの運用・操作を行う場合
If the user is asking you to **inspect, search, ingest, back up, verify, or organize photos** using the `wingpv` CLI:
ユーザーから写真の **検索・統計・取り込み・バックアップ同期・破損検証・重複整理** などの運用操作を依頼された場合：

- Read **[docs/AI_OPERATOR_GUIDE.md](docs/AI_OPERATOR_GUIDE.md)** first.
- If the user has a personal vault folder with its own `AGENTS.md` / `GEMINI.md` next to `wing-photovault.toml`, follow the storage names and preferences defined there.
- Template for personal photo vault folders: **[docs/templates/USER_VAULT_AGENTS.md](docs/templates/USER_VAULT_AGENTS.md)**.

### B. Developing WING PhotoVault Itself / WING PhotoVault 本体を開発する場合
If the user is asking you to **modify Rust source code, DB schema, CLI commands, Mini UI, or docs**:
Rust コード・DB スキーマ・CLI・Mini UI・設計ドキュメントの **開発・修正** を依頼された場合：

- Read **[GEMINI.md](GEMINI.md)** (non-negotiable safety invariants, coding & security rules).
- Read **[docs/development/STATUS.md](docs/development/STATUS.md)** (current status and next tasks) and **[docs/development/ROADMAP.md](docs/development/ROADMAP.md)** (Phase 5–8 plans). Consult [docs/development/history/STATUS-HISTORY.md](docs/development/history/STATUS-HISTORY.md) only when historical details are needed.
- Reference **[docs/development/WING-PhotoVault-spec.md](docs/development/WING-PhotoVault-spec.md)**, **[docs/CLI.md](docs/CLI.md)**, and **[docs/development/schema-v11.md](docs/development/schema-v11.md)** as canonical specs.

---

## 2. Universal Non-Negotiable Safety Rules / 共通の絶対安全原則

1. **Never lose originals / オリジナルを絶対に失わない**: Never run raw `rm`, `del`, or `mv` on user photo directories. Always use `wingpv` commands.
2. **Dry-run before mutation / 変更前は必ず `--dry-run` (`-n`)**: Preview every mutating operation (`import`, `backup`, `move`, `trash`, `conflict --resolve`, `derivatives --link/--unlink`, `duplicates --quarantine`, `quarantine --restore/--trash`, `journal --recover/--resolve-failed/--cleanup-tmp`, `missing --prune`, `db backup/restore/normalize-lenses`, `find --copy-to`) with `-n` / `--dry-run` first.
3. **Never touch `read_only` or `external` backups / 読み取り専用・外部バックアップに手を触れない**: Respect Fail-Closed refusals; never try to work around them.
4. **Never edit SQLite DB directly / SQLite DB を直接書き換えない**: All state transitions must go through `wingpv` so `operation_journal` and invariants remain intact.
