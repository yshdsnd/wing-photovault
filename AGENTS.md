# WING PhotoVault — AI Agent Entry Point (`AGENTS.md`)

Common entry point for AI coding and operations agents (Antigravity, Claude Code, Codex, Gemini CLI, etc.).

## 1. Choose Your Role

### A. Operating a User's Photo Library via `wingpv`
If the user asks to **inspect, search, ingest, back up, verify, or organize photos** using the `wingpv` CLI:

- Read **[docs/AI_OPERATOR_GUIDE.md](docs/AI_OPERATOR_GUIDE.md)** first.
- If the user has a personal vault folder with its own `AGENTS.md` / `GEMINI.md` next to `wing-photovault.toml`, follow the storage names and preferences defined there.
- Template for personal photo vault folders: **[docs/templates/USER_VAULT_AGENTS.md](docs/templates/USER_VAULT_AGENTS.md)**.

### B. Developing WING PhotoVault Itself
If the user asks to **modify Rust source code, DB schema, CLI commands, Mini UI, or docs**:

- Read **[GEMINI.md](GEMINI.md)** (non-negotiable safety invariants, coding & security rules).
- Read **[docs/development/STATUS.md](docs/development/STATUS.md)** (current status and next tasks) and **[docs/development/ROADMAP.md](docs/development/ROADMAP.md)** (Phase 6–8 plans). Consult [docs/development/history/STATUS-HISTORY.md](docs/development/history/STATUS-HISTORY.md) only when historical details are needed.
- Reference **[docs/development/WING-PhotoVault-spec.md](docs/development/WING-PhotoVault-spec.md)**, **[docs/CLI.md](docs/CLI.md)**, and **[docs/development/schema-v11.md](docs/development/schema-v11.md)** as canonical specs.

## 2. Universal Non-Negotiable Safety Rules

1. **Never lose originals**: Never run raw `rm`, `del`, or `mv` on user photo directories. Always use `wingpv` commands.
2. **Dry-run before mutation**: Preview every mutating operation (`import`, `backup`, `move`, `trash`, `conflict --resolve`, `derivatives --link/--unlink`, `duplicates --quarantine`, `quarantine --restore/--trash`, `journal --recover/--resolve-failed/--cleanup-tmp`, `missing --prune`, `db backup/restore/normalize-lenses`, `find --copy-to`) with `-n` / `--dry-run` first.
3. **Never touch `read_only` or `external` backups**: Respect Fail-Closed refusals; never try to work around them.
4. **Never edit SQLite DB directly**: All state transitions must go through `wingpv` so the operation journal and invariants remain intact.
