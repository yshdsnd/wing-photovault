# My PhotoVault — AI Agent Instructions (Template)

> **Usage / 使い方**:
> Copy this file next to your `wing-photovault.toml` as **`AGENTS.md`** (and/or **`GEMINI.md`**) and customize the values in `<>`.
> このファイルを自分の `wing-photovault.toml` と同じフォルダに **`AGENTS.md`**（または **`GEMINI.md`**）としてコピーし、`<>` 内を自分の環境に合わせて書き換えてください。

---

## 1. Vault Configuration / 環境設定

- **CLI Binary / 実行ファイル**: `wingpv` (e.g. `C:\tools\wingpv.exe` or `wingpv` in `PATH`)
- **Config File / 設定ファイル**: `./wing-photovault.toml`
- **Operator Playbook / 操作規約**: Follow `docs/AI_OPERATOR_GUIDE.md` in the WING PhotoVault repository.

### My Storages / 自分のストレージ構成

| Storage ID | Role / 役割 | Failure Domain | Notes / 備考 |
|---|---|---|---|
| `<pc_hot>` | Primary import & editing (SSD) | `pc-local` | Default `--to` for `import` |
| `<ext_hdd_archive>` | Offline archive (External HDD) | `ext-hdd-01` | Protected by `.wing-volume-id` |
| `<nas_backup_eagle>` | Managed Backup (FreeBSD NAS) | `nas-eagle` | Default `--to` for `backup` |
| `<nas_backup_saturn>` | External Backup (32-bit ARM NAS) | `nas-saturn` | **READ-ONLY**; scan via `wingpv-agent` + `manifest import` |
| `<local_quarantine>` | Duplicate/conflict quarantine folder | `pc-local` | Default `--quarantine-dir` for `duplicates --quarantine` / `conflict` |

---

## 2. Personal Preferences / 運用ルール・好み

- **Language / 応答言語**: Respond concisely in Japanese (or English as requested).
- **Confirmation Policy / 確認ルール**:
  - Read-only commands (`check`, `db status`, `stats`, `find`, `duplicates`, `conflict`, `derivatives`, `journal`, `missing`, `quarantine`): Run immediately without asking.
  - `import` & `backup`: Run `-n` (`--dry-run`) first; show counts & total size before executing.
  - `trash --put`, `trash --delete`, `trash --clean`, `move`, `conflict --resolve`, `duplicates --quarantine`, `quarantine --restore`: **Always** run `-n` (`--dry-run`) first and wait for explicit confirmation.
- **After Import / 取り込み後の提案**:
  - After a successful `import` into `<pc_hot>`, check `find --unbacked` and offer to run `backup --to <nas_backup_eagle>`.
- **Never / 禁止事項**:
  - Never run raw `rm`/`del`/`mv` on photo folders.
  - Never modify the SQLite database directly.
  - Never attempt to write to `<nas_backup_saturn>` or any `read_only` / `external` storage.
