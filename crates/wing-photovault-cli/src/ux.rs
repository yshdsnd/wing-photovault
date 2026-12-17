//! User-friendly interactive setup wizard (`wingpv setup`), one-screen health check
//! (`wingpv check`), and shared interactive confirmation helpers for `backup` / `import`.

use std::collections::BTreeMap;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Serialize;
use wing_photovault_core::config::{Config, StorageConfig, UiLang};
use wing_photovault_core::config_edit::{
    save_config_safely, suggest_failure_domain, suggest_storage_id, StoragePurpose,
};
use wing_photovault_core::model::{BackupMode, MediaType, StorageTier};
use wing_photovault_core::platform::{
    detect_candidate_drives, looks_like_network_path, resolve_default_config_path,
};
use wing_photovault_db::{Database, JournalFilter};

use crate::cli::OutputFormat;
use crate::common::{human_bytes, load_config_or_default, start_spinner};

// ============================================================================
// Localized CLI help & --help-expert support
// ============================================================================

const BASIC_SUBCOMMANDS: &[&str] = &["setup", "check", "import", "backup", "find"];

/// Pre-scan `std::env::args_os()` to detect `--config`, `--lang`, and `--help-expert`
/// before clap parses arguments, so `--help` and `--help-expert` can be localized cleanly.
pub struct CliBootstrap {
    pub lang: UiLang,
    pub help_expert: bool,
}

pub fn bootstrap_cli_help() -> CliBootstrap {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|s| s.to_string_lossy().into_owned())
        .collect();

    let mut cli_config: Option<PathBuf> = None;
    let mut cli_lang: Option<String> = None;
    let mut help_expert = false;

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "--help-expert" {
            help_expert = true;
        } else if a == "--config" {
            if let Some(next) = args.get(i + 1) {
                cli_config = Some(PathBuf::from(next));
                i += 1;
            }
        } else if let Some(val) = a.strip_prefix("--config=") {
            cli_config = Some(PathBuf::from(val));
        } else if a == "--lang" {
            if let Some(next) = args.get(i + 1) {
                cli_lang = Some(next.clone());
                i += 1;
            }
        } else if let Some(val) = a.strip_prefix("--lang=") {
            cli_lang = Some(val.to_string());
        }
        i += 1;
    }

    let config_path = resolve_default_config_path(cli_config.as_deref());
    let config_lang = Config::load(&config_path).ok().map(|c| c.general.lang);
    let lang = UiLang::resolve(cli_lang.as_deref(), config_lang.as_deref());
    CliBootstrap { lang, help_expert }
}

/// Apply consistent English or Japanese descriptions to the clap `Command` tree,
/// hiding expert subcommands unless `show_expert` is `true`.
pub fn localize_cli_command(
    mut cmd: clap::Command,
    lang: UiLang,
    show_expert: bool,
) -> clap::Command {
    cmd = match lang {
        UiLang::Ja => cmd
            .about("WING PhotoVault CLI — 高速・安全な写真アセット管理ツール")
            .disable_help_flag(true)
            .disable_version_flag(true)
            .disable_help_subcommand(true)
            .arg(
                clap::Arg::new("help")
                    .short('h')
                    .long("help")
                    .action(clap::ArgAction::Help)
                    .global(true)
                    .help("ヘルプを表示（各コマンドの詳細は `wingpv <コマンド> --help`）"),
            )
            .arg(
                clap::Arg::new("version")
                    .short('v')
                    .short_alias('V')
                    .long("version")
                    .action(clap::ArgAction::Version)
                    .help("バージョンを表示"),
            )
            .after_help(if show_expert {
                "各コマンドの詳細オプション確認: wingpv <コマンド> --help（例: wingpv find --help）\n言語切り替え: --lang <auto|en|ja> または設定ファイル [general].lang\n基本コマンドのみ表示: wingpv --help"
            } else {
                "各コマンドの詳細オプション確認: wingpv <コマンド> --help（例: wingpv find --help）\n上級者・スクリプト向けコマンドもすべて表示: wingpv --help-expert\n言語切り替え: --lang <auto|en|ja> または設定ファイル [general].lang"
            }),
        UiLang::En => cmd
            .about("WING PhotoVault CLI — fast, safe photo asset indexing and management")
            .disable_help_flag(true)
            .disable_version_flag(true)
            .disable_help_subcommand(true)
            .arg(
                clap::Arg::new("help")
                    .short('h')
                    .long("help")
                    .action(clap::ArgAction::Help)
                    .global(true)
                    .help("Print help (use `wingpv <COMMAND> --help` for subcommand options)"),
            )
            .arg(
                clap::Arg::new("version")
                    .short('v')
                    .short_alias('V')
                    .long("version")
                    .action(clap::ArgAction::Version)
                    .help("Print version"),
            )
            .after_help(if show_expert {
                "Subcommand options: wingpv <COMMAND> --help (e.g. wingpv find --help)\nLanguage: --lang <auto|en|ja> or [general].lang in wing-photovault.toml\nShow basic commands only: wingpv --help"
            } else {
                "Subcommand options: wingpv <COMMAND> --help (e.g. wingpv find --help)\nShow all expert & scripting commands: wingpv --help-expert\nLanguage: --lang <auto|en|ja> or [general].lang in wing-photovault.toml"
            }),
    };

    // Localize global root options
    cmd = cmd.mut_args(|arg| {
        let id = arg.get_id().as_str().to_string();
        if let Some(h) = localized_global_arg_help(&id, lang) {
            arg.help(h)
        } else {
            arg
        }
    });

    cmd = cmd.mut_subcommands(|sub| {
        let name = sub.get_name().to_string();
        let is_basic = BASIC_SUBCOMMANDS.contains(&name.as_str());
        let about = localized_subcommand_about(&name, lang);
        let mut s = if let Some(text) = about {
            sub.about(text)
        } else {
            sub
        };
        s = s.mut_args(|arg| {
            let id = arg.get_id().as_str().to_string();
            if let Some(h) = localized_subcommand_arg_help(&name, &id, lang) {
                arg.help(h)
            } else {
                arg
            }
        });
        s = s.mut_subcommands(|nested| {
            let nested_key = format!("{} {}", name, nested.get_name());
            let mut ns = if let Some(text) = localized_subcommand_about(&nested_key, lang) {
                nested.about(text)
            } else {
                nested
            };
            ns = ns.mut_args(|arg| {
                let id = arg.get_id().as_str().to_string();
                if let Some(h) = localized_subcommand_arg_help(&nested_key, &id, lang)
                    .or_else(|| localized_subcommand_arg_help(&name, &id, lang))
                {
                    arg.help(h)
                } else {
                    arg
                }
            });
            ns
        });
        if !is_basic && !show_expert {
            s = s.hide(true);
        }
        s
    });

    cmd
}

fn localized_global_arg_help(arg_id: &str, lang: UiLang) -> Option<&'static str> {
    match (arg_id, lang) {
        ("_version", UiLang::Ja) => Some("バージョンとビルド時の Git コミットハッシュを表示"),
        ("_version", UiLang::En) => Some("Print version and build git commit hash"),
        ("require_v11", UiLang::Ja) => Some("Mini UI から v11 専用 CLI を指定する"),
        ("config", UiLang::Ja) => Some("TOML 設定ファイルのパス"),
        ("config", UiLang::En) => Some("Path to TOML configuration file"),
        ("format", UiLang::Ja) => Some("出力形式（text / json / jsonl）"),
        ("format", UiLang::En) => Some("Output format (text / json / jsonl)"),
        ("lang", UiLang::Ja) => Some("表示言語の上書き（auto / en / ja・jp）"),
        ("lang", UiLang::En) => Some("Display language override (auto / en / ja)"),
        ("help_expert", UiLang::Ja) => Some("上級者・スクリプト向けを含む全コマンドのヘルプを表示"),
        ("help_expert", UiLang::En) => Some("Show help including all expert & scripting subcommands"),
        ("verbose", UiLang::Ja) => Some("詳細ログを stderr に出力"),
        ("verbose", UiLang::En) => Some("Enable verbose logging on stderr"),
        ("quiet", UiLang::Ja) => Some("進捗・情報ログを抑制"),
        ("quiet", UiLang::En) => Some("Suppress informational logs on stderr"),
        ("no_pager", UiLang::Ja) => Some("対話ページャー表示を無効化（パイプ・JSON 出力時は自動で無効）"),
        ("no_pager", UiLang::En) => Some("Disable interactive pager (automatically disabled for pipes/JSON)"),
        ("no_color", UiLang::Ja) => Some("ANSI カラー表示を無効化（NO_COLOR・パイプ・JSON 出力時も自動で無効）"),
        ("no_color", UiLang::En) => Some("Disable ANSI color output (also respects NO_COLOR and pipes/JSON)"),
        _ => None,
    }
}

fn localized_subcommand_arg_help(sub: &str, arg_id: &str, lang: UiLang) -> Option<&'static str> {
    match (sub, arg_id, lang) {
        // check
        ("check", "details", UiLang::Ja) => Some("各ストレージのルートパスや未バックアップ内訳をすべて表示"),
        ("check", "details", UiLang::En) => Some("Show full storage root paths and complete unbacked breakdown"),
        ("check", "no_cache", UiLang::Ja) => Some("事前集計キャッシュを使わず DB から再計算する"),
        ("check", "no_cache", UiLang::En) => Some("Bypass summary cache and recompute directly from database"),

        // import
        ("import", "source", UiLang::Ja) => Some("取り込み元のカードまたはフォルダ（例: L:\\DCIM）"),
        ("import", "source", UiLang::En) => Some("Source card or folder to import from (e.g. L:\\DCIM)"),
        ("import", "to", UiLang::Ja) => Some("取り込み先ストレージ ID（省略時は最優先のオンライン hot を自動選択）"),
        ("import", "to", UiLang::En) => Some("Destination storage ID (defaults to highest-priority online hot storage)"),
        ("import", "event", UiLang::Ja) => Some("日付フォルダ末尾に付けるイベント名（例: vacation -> 2026_08_15_vacation）"),
        ("import", "event", UiLang::En) => Some("Optional event suffix appended to date folder (e.g. vacation)"),
        ("import", "layout", UiLang::Ja) => Some("日付フォルダ構成（YYYY/YYYY_MM_DD [既定] / YYYY/MM/YYYY_MM_DD / YYYY-MM-DD / flat）"),
        ("import", "layout", UiLang::En) => Some("Date folder layout (YYYY/YYYY_MM_DD [default] / YYYY/MM/YYYY_MM_DD / YYYY-MM-DD / flat)"),
        ("import", "no_camera_dir", UiLang::Ja) => Some("カメラ側サブフォルダ（100EOSR5 等）を維持せず日付フォルダ直下へ配置"),
        ("import", "no_camera_dir", UiLang::En) => Some("Do not preserve camera subfolder (e.g. 100EOSR5) under the date folder"),
        ("import", "no_sidecars", UiLang::Ja) => Some("カード内のサイドカー（.xmp, .thm）を除外（既定: 同梱）"),
        ("import", "no_sidecars", UiLang::En) => Some("Skip sidecar files (.xmp, .thm) from the card (default: included)"),
        ("import", "workers", UiLang::Ja) => Some("並列処理ワーカー数を上書き（例: CFexpress なら 8、SD なら 2〜4）"),
        ("import", "workers", UiLang::En) => Some("Override parallel I/O worker count (e.g. 8 for CFexpress, 2-4 for SD)"),
        ("import", "yes", UiLang::Ja) => Some("確認プロンプトを省略して実行"),
        ("import", "yes", UiLang::En) => Some("Skip confirmation prompt and execute immediately"),
        ("import", "dry_run", UiLang::Ja) => Some("プレビューのみ表示して終了（ファイル・DB 非変更）"),
        ("import", "dry_run", UiLang::En) => Some("Preview only without copying files or modifying the database"),

        // backup
        ("backup", "to", UiLang::Ja) => Some("同期先を特定の Managed Backup ストレージ ID に限定"),
        ("backup", "to", UiLang::En) => Some("Restrict sync to a single Managed Backup storage ID"),
        ("backup", "from", UiLang::Ja) => Some("同期元を特定のストレージ ID に限定"),
        ("backup", "from", UiLang::En) => Some("Restrict source files to a single storage ID"),
        ("backup", "skip_exported", UiLang::Ja) => Some("親 Asset のオリジナルがバックアップ済みの派生 JPEG（role=exported）を除外"),
        ("backup", "skip_exported", UiLang::En) => Some("Skip exported derivative JPEGs when parent Asset original is already backed up"),
        ("backup", "no_sidecars", UiLang::Ja) => Some("サイドカーファイル（.xmp, .thm）を同期対象から除外（既定: 同梱）"),
        ("backup", "no_sidecars", UiLang::En) => Some("Skip sidecar files (.xmp, .thm) during backup sync (default: included)"),
        ("backup", "limit", UiLang::Ja) => Some("今回の実行で同期するユニークコンテンツの最大件数（0 で無制限）"),
        ("backup", "limit", UiLang::En) => Some("Maximum number of unique contents to sync in this run (0 = unlimited)"),
        ("backup", "target", UiLang::Ja) => Some("優先バックアップ対象（`<storage>` または `<storage>:<パス/パターン>`、ワイルドカード `*`/`?` 可。例: `ssd_hot_j:2026/*Tsuiki*`）"),
        ("backup", "target", UiLang::En) => Some("Optional priority backup target (`<storage>` or `<storage>:<path/glob>`, supports `*`/`?`)"),
        ("backup", "path_contains", UiLang::Ja) => Some("相対パスに対する部分一致またはワイルドカード（`*`, `?`）絞り込み（先頭 `/` でルート固定、例: `Tsuiki`, `/2026/*.CR3`）"),
        ("backup", "path_contains", UiLang::En) => Some("Case-insensitive substring or wildcard (`*`, `?`) filter against relative path (leading `/` anchors to root)"),
        ("backup", "path_regex", UiLang::Ja) => Some("相対パスに対する正規表現絞り込み（大文字小文字無視、`(?-i)` で区別）"),
        ("backup", "path_regex", UiLang::En) => Some("Case-insensitive regex filter against relative path (override case with `(?-i)`)"),
        ("backup", "restore", UiLang::Ja) => Some("バックアップから `--to <DST|hot|warm|archive>` へ元パス・Asset ID 維持で非破壊コピー復元（`<BACKUP[:path]>`、日付指定時は省略可）"),
        ("backup", "restore", UiLang::En) => Some("Restore files from backup (`<BACKUP[:path]>`, optional with date filter) to `--to <DST|hot|warm|archive>` preserving paths and Asset IDs"),
        ("backup", "date", UiLang::Ja) => Some("`--restore` 時の撮影日絞り込み（`YYYY`, `YYYY-MM`, `YYYY-MM-DD`）"),
        ("backup", "since", UiLang::Ja) => Some("`--restore` 時の撮影日下限（`YYYY`, `YYYY-MM`, `YYYY-MM-DD`）"),
        ("backup", "until", UiLang::Ja) => Some("`--restore` 時の撮影日上限（`YYYY`, `YYYY-MM`, `YYYY-MM-DD`）"),
        ("backup", "cooldown_every", UiLang::Ja) => Some("N 件同期ごとに `--cooldown-secs` 秒休止（HDD 発熱対策）"),
        ("backup", "cooldown_every", UiLang::En) => Some("Pause for `--cooldown-secs` after every N synced files"),
        ("backup", "cooldown_secs", UiLang::Ja) => Some("クールダウン休止の秒数"),
        ("backup", "cooldown_secs", UiLang::En) => Some("Cooldown sleep duration in seconds"),
        ("backup", "yes", UiLang::Ja) => Some("確認プロンプトを省略して実行（スケジュール実行向け）"),
        ("backup", "yes", UiLang::En) => Some("Skip confirmation prompt (for scheduled runs)"),
        ("backup", "dry_run", UiLang::Ja) => Some("プレビューのみ表示して終了（ファイル・DB 非変更）"),
        ("backup", "dry_run", UiLang::En) => Some("Preview only without copying files or modifying the database"),

        // find
        ("find", "storage", UiLang::Ja) => Some("ストレージ ID で絞り込み"),
        ("find", "storage", UiLang::En) => Some("Filter by storage ID"),
        ("find", "target", UiLang::Ja) => Some("検索対象ターゲット（`<storage>` または `<storage>:<相対パス>`、例: `hdd_archive_f:2017/`）"),
        ("find", "target", UiLang::En) => Some("Optional target in `<storage>` or `<storage>:<rel_path>` format (e.g. `hdd_archive_f:2017/`)"),
        ("find", "ext", UiLang::Ja) => Some("フォーマット／拡張子で絞り込み（例: cr3, jpeg）"),
        ("find", "ext", UiLang::En) => Some("Filter by file format / extension (e.g. cr3, jpeg)"),
        ("find", "camera", UiLang::Ja) => Some("カメラ機種名の部分一致"),
        ("find", "camera", UiLang::En) => Some("Case-insensitive substring match against camera model"),
        ("find", "lens", UiLang::Ja) => Some("レンズ名の部分一致"),
        ("find", "lens", UiLang::En) => Some("Case-insensitive substring match against lens model"),
        ("find", "year", UiLang::Ja) => Some("撮影年（EXIF captured_at）で絞り込み（例: 2025）"),
        ("find", "year", UiLang::En) => Some("Filter by capture year (e.g. 2025)"),
        ("find", "since", UiLang::Ja) => Some("撮影日時の下限（YYYY / YYYY-MM / YYYY-MM-DD）"),
        ("find", "since", UiLang::En) => Some("Capture date lower bound (YYYY / YYYY-MM / YYYY-MM-DD)"),
        ("find", "until", UiLang::Ja) => Some("撮影日時の上限（YYYY / YYYY-MM / YYYY-MM-DD）"),
        ("find", "until", UiLang::En) => Some("Capture date upper bound (YYYY / YYYY-MM / YYYY-MM-DD)"),
        ("find", "min_focal", UiLang::Ja) => Some("最小焦点距離（mm、例: 500）"),
        ("find", "max_focal", UiLang::Ja) => Some("最大焦点距離（mm）"),
        ("find", "min_iso", UiLang::Ja) => Some("最小 ISO 感度（例: 3200）"),
        ("find", "max_iso", UiLang::Ja) => Some("最大 ISO 感度"),
        ("find", "min_f", UiLang::Ja) => Some("最小絞り F 値（例: 2.8）"),
        ("find", "max_f", UiLang::Ja) => Some("最大絞り F 値（例: 5.6）"),
        ("find", "path", UiLang::Ja) => Some("相対パスの部分一致・ワイルドカード（`*`/`?`、先頭 `/` でルート前方一致、大文字小文字無視）"),
        ("find", "path_regex", UiLang::Ja) => Some("相対パスの正規表現フィルタ（既定で大文字小文字無視、`(?-i)` で区別可、別名 `--path-rx`）"),
        ("find", "asset_id", UiLang::Ja) => Some("論理 asset_id による完全一致フィルタ"),
        ("find", "file_id", UiLang::Ja) => Some("カタログ file_id（`find` 一覧の `#12345`）による完全一致フィルタ"),
        ("find", "role", UiLang::Ja) => Some("ファイル役割で絞り込み（original / backup / exported / sidecar）"),
        ("find", "presence", UiLang::Ja) => Some("存在状態で絞り込み（present / missing / corrupted / all）"),
        ("find", "unbacked", UiLang::Ja) => Some("バックアップ未完了のファイルのみ表示"),
        ("find", "on_storages", UiLang::Ja) => Some("同一コンテンツが指定ストレージにも存在するファイルに絞り込み（複数指定可）"),
        ("find", "not_on_storages", UiLang::Ja) => Some("同一コンテンツが指定ストレージに存在しないファイルに絞り込み（複数指定可）"),
        ("find", "added_since", UiLang::Ja) => Some("指定時刻以降にカタログへ新規登録されたファイルのみ表示（例: `10m`, `24h`, `7d`, `2026-12-07`、登録が新しい順）"),
        ("find", "updated_since", UiLang::Ja) => Some("指定時刻以降にカタログ情報が更新されたファイルのみ表示（例: `10m`, `24h`, `7d`, `2026-12-07`、更新が新しい順）"),
        ("find", "limit", UiLang::Ja) => Some("最大表示件数"),
        ("find", "limit", UiLang::En) => Some("Maximum number of results to return"),
        ("find", "cursor", UiLang::Ja) => Some("次ページ取得用のキーセットカーソル（`v1:<file_id>:<captured_at>`）"),
        ("find", "page_info", UiLang::Ja) => Some("`--format json` 時に `{ items, has_more, next_cursor }` 形式で出力"),
        ("find", "details", UiLang::Ja) => Some("ヒットした各ファイルの詳細情報（正確なバイト数・ハッシュ・解像度・他ストレージ所在一覧）を表示"),
        ("find", "diagnose", UiLang::Ja) => Some("ヒットした実ファイルを読み取り専用で検査（ゼロ埋め・フォーマット構造・EXIF・ハッシュ照合）"),
        ("find", "full_path", UiLang::Ja) => Some("一覧表示のパスを `<storage>:/<rel_path>` ではなく OS 実フルパスで表示"),
        ("find", "copy_to", UiLang::Ja) => Some("該当ファイルを指定フォルダへハッシュ検証付きで非破壊コピー"),
        ("find", "with_companions", UiLang::Ja) => Some("`--copy-to` 時にペアの RAW/JPEG と .xmp/.thm サイドカーも同梱コピー"),
        ("find", "flat", UiLang::Ja) => Some("`--copy-to` 時にサブフォルダを作らず `<copy-to>/<ファイル名>` に直接配置"),
        ("find", "unique_names", UiLang::Ja) => Some("`--copy-to` 時に `<PREFIX>_<ASSETID>_<元ファイル名>` 形式で連番衝突を防ぎ、RAW/JPEG/XMP ペア維持＆現像後 `derivatives --link` 100% 逆引きに対応"),
        ("find", "name_prefix", UiLang::Ja) => Some("`--unique-names` のファイル名プレフィックスを指定（既定: `WPV`、単体指定時は自動でユニーク命名を有効化）"),
        ("find", "dry_run", UiLang::Ja) => Some("`--copy-to` のコピー予定のみプレビュー（ファイル非作成）"),

        // db init
        ("db init", "write_config", UiLang::Ja) => Some("設定ファイルが存在しない場合にサンプル設定を作成"),

        // scan
        ("scan", "target", UiLang::Ja) => Some("スキャン対象のストレージ ID（例: `hdd_archive_f`、省略時は全ストレージ）"),
        ("scan", "storage", UiLang::Ja) => Some("特定のストレージ ID のみスキャン"),
        ("scan", "full", UiLang::Ja) => Some("未変更ファイルも含めて全件再ハッシュ・EXIF 再抽出"),
        ("scan", "export_jsonl", UiLang::Ja) => Some("スキャン結果を JSONL 形式で stdout に出力（NAS 連携向け）"),
        ("scan", "cooldown_every", UiLang::Ja) => Some("N 件処理ごとにクールダウン休止（0 で無効、HDD 発熱対策）"),
        ("scan", "cooldown_secs", UiLang::Ja) => Some("`--cooldown-every` 発火時の休止秒数"),
        ("scan", "max_files", UiLang::Ja) => Some("今回の実行で処理する新規・変更ファイルの最大件数"),

        // manifest export
        ("manifest export", "storage_pos", UiLang::Ja) => Some("エクスポート対象のストレージ ID（位置引数）"),
        ("manifest export", "output_pos", UiLang::Ja) => Some("出力 JSONL ファイルパス（位置引数、省略時は stdout）"),
        ("manifest export", "storage", UiLang::Ja) => Some("エクスポート対象のストレージ ID（フラグ形式・互換用）"),
        ("manifest export", "output", UiLang::Ja) => Some("出力 JSONL ファイルパス（省略時は stdout）"),

        // manifest emit
        ("manifest emit", "source", UiLang::Ja) => Some("スキャン対象ディレクトリ（読み取り専用）"),
        ("manifest emit", "storage", UiLang::Ja) => Some("JSONL に書き込むストレージ ID（例: nas_backup_1）"),
        ("manifest emit", "output", UiLang::Ja) => Some("出力 JSONL ファイルパス（省略時は stdout）"),
        ("manifest emit", "hash", UiLang::Ja) => Some("ハッシュアルゴリズム指定（`blake3` または `sha256`、省略時は設定値）"),
        ("manifest emit", "native_exif", UiLang::Ja) => Some("純 Rust ネイティブ EXIF 抽出（JPEG/CR2/CR3/CRW-THM）も行う"),
        ("manifest emit", "cooldown_every", UiLang::Ja) => Some("N 件処理ごとに `--cooldown-secs` 秒休止"),
        ("manifest emit", "cooldown_secs", UiLang::Ja) => Some("クールダウン休止の秒数"),
        ("manifest emit", "max_files", UiLang::Ja) => Some("指定件数出力したら停止"),
        ("manifest emit", "state_cache", UiLang::Ja) => Some("未変更ファイルをスキップするための軽量 TSV 状態キャッシュファイル"),
        ("manifest emit", "changed_since", UiLang::Ja) => Some("`max(ctime, mtime)` が指定時刻より古いファイルをスキップ（O(1) RAM、例: `24h` / `7d` / `2026-12-01`）"),
        ("manifest emit", "exclude", UiLang::Ja) => Some("除外する相対パス／ディレクトリ（複数指定可、例: `--exclude Export`）"),

        // manifest import
        ("manifest import", "input", UiLang::Ja) => Some("取り込む JSONL マニフェストファイルのパス（`-` で標準入力）"),
        ("manifest import", "storage", UiLang::Ja) => Some("マニフェスト内の storage_id を設定済みストレージ ID で上書き"),

        // db normalize-lenses
        ("db normalize-lenses", "dry_run", UiLang::Ja) => Some("DB を変更せずに変更予定のみプレビュー"),

        // derivatives
        ("derivatives", "target", UiLang::Ja) => Some("対象ターゲット（`<storage>` または `<storage>:<フォルダ/ファイル前方一致>`、例: `hdd_archive_f:2017/`）"),
        ("derivatives", "path_contains", UiLang::Ja) => Some("相対パスの部分一致・ワイルドカード（`*`/`?`、先頭 `/` でルート前方一致、大文字小文字無視）"),
        ("derivatives", "path_regex", UiLang::Ja) => Some("相対パスの正規表現フィルタ（既定で大文字小文字無視、`(?-i)` で区別可、別名 `--path-rx`）"),
        ("derivatives", "list", UiLang::Ja) => Some("現在紐付け済みの派生ファイル（JPEG / Enhanced DNG、role=exported）一覧を表示（既定の読み取り専用動作）"),
        ("derivatives", "candidates", UiLang::Ja) => Some("未紐付けの派生ファイル（JPEG / Enhanced DNG）一致候補をプレビュー（DB 非変更）"),
        ("derivatives", "link", UiLang::Ja) => Some("派生ファイル（JPEG / Enhanced DNG / 動画）を元アセットへ紐付け適用（`-n/--dry-run` で事前確認可）"),
        ("derivatives", "unlink", UiLang::Ja) => Some("紐付け済みの派生ファイルを独立した original アセットへ戻す（DB のみ変更、`<storage>:<パス>` または `--file-id` 必須）"),
        ("derivatives", "file_id", UiLang::Ja) => Some("`--unlink` 対象のファイル ID（位置引数 `<storage>:<パス>` の代替）"),
        ("derivatives", "all_copies", UiLang::Ja) => Some("`--unlink` 時、同一コンテンツの全コピーをまとめて新アセットへ移す（複数コピー存在時は必須）"),
        ("derivatives", "raw_only", UiLang::Ja) => Some("RAW を持つ元アセットへの紐付けのみ行う（JPEG 同士・動画同士はスキップ）"),
        ("derivatives", "min_confidence", UiLang::Ja) => Some("紐付け対象とする最小確証度（high / medium / low）"),
        ("derivatives", "confidence", UiLang::Ja) => Some("特定の確証度ランクのみ抽出・適用（例: `--candidates --confidence low`）"),
        ("derivatives", "evidence", UiLang::Ja) => Some("一致根拠（By Evidence 表記）の部分一致フィルタ（例: \"j2j:\", \"no-serial\"）"),
        ("derivatives", "year", UiLang::Ja) => Some("撮影年（EXIF captured_at）で絞り込み（例: 2006）"),
        ("derivatives", "since", UiLang::Ja) => Some("撮影日時の下限（YYYY / YYYY-MM / YYYY-MM-DD）"),
        ("derivatives", "until", UiLang::Ja) => Some("撮影日時の上限（YYYY / YYYY-MM / YYYY-MM-DD）"),
        ("derivatives", "limit", UiLang::Ja) => Some("表示する件数／サンプル件数（0 で全件）"),
        ("derivatives", "dry_run", UiLang::Ja) => Some("DB を変更せずに紐付け／解除予定のみプレビュー"),

        // stats (common options shared across storage / gear / photos)
        ("stats", "percent", UiLang::Ja) => Some("バックアップ率・フォーマット・カメラ・レンズの割合（%）を表示"),
        ("stats", "year", UiLang::Ja) => Some("4 桁の撮影年で集計を絞り込み（例: 2025）"),
        ("stats", "camera", UiLang::Ja) => Some("カメラ機種名の部分一致で集計を絞り込み"),
        ("stats", "lens", UiLang::Ja) => Some("レンズ名の部分一致で集計を絞り込み"),
        ("stats", "no_cache", UiLang::Ja) => Some("集計キャッシュを使わず DB から再計算する"),

        // stats storage
        ("stats storage", "by_domain", UiLang::Ja) => Some("バックアップ障害ドメイン別の内訳を表示"),
        ("stats storage", "by_format", UiLang::Ja) => Some("ファイル形式別（cr3 / jpeg / mp4 等）の内訳を表示"),
        ("stats storage", "coverage", UiLang::Ja) => Some("ストレージ横断の分布・ローカル重複・未バックアップマトリクスを表示"),
        ("stats storage", "coverage_metric", UiLang::Ja) => Some("`--export-svg` の帯幅基準を指定（`assets` [既定] または `bytes`）"),
        ("stats storage", "export_svg", UiLang::Ja) => Some("ストレージ横断分布の帯グラフ（リボン図）SVG を指定パスへ出力"),

        // stats gear
        ("stats gear", "history", UiLang::Ja) => Some("カメラ・レンズ別の使用期間タイムラインを表示"),
        ("stats gear", "cost", UiLang::Ja) => Some("`[stats.camera_prices]` / `[stats.lens_prices]` から 1 ショット単価を算出"),
        ("stats gear", "split_extenders", UiLang::Ja) => Some("レンズ＋テレコン表記を分離して親レンズ・テレコン双方を集計"),
        ("stats gear", "export_svg", UiLang::Ja) => Some("ダークテーマの機材タイムライン SVG を指定パスへ出力"),
        ("stats gear", "min_shots", UiLang::Ja) => Some("`--export-svg` に含める最小ショット数"),
        ("stats gear", "exclude_camera", UiLang::Ja) => Some("`--export-svg` から除外するカメラ機種名（複数指定可）"),

        // stats photos
        ("stats photos", "by_year", UiLang::Ja) => Some("年別の撮影枚数・撮影日数・最多カメラ／レンズを表示"),
        ("stats photos", "focal", UiLang::Ja) => Some("焦点距離分布ヒストグラムと頻出焦点距離（mm）を表示"),
        ("stats photos", "focal_35mm", UiLang::Ja) => Some("35mm 換算焦点距離分布を表示"),

        // duplicates
        ("duplicates", "target", UiLang::Ja) => Some("重複検索対象（`<storage>` または `<storage>:<フォルダ前方一致>`、例: `hdd_archive_f:2017/`）"),
        ("duplicates", "path", UiLang::Ja) => Some("相対パスの部分一致・ワイルドカード（`*`/`?`、先頭 `/` でルート前方一致、大文字小文字無視）"),
        ("duplicates", "path_regex", UiLang::Ja) => Some("相対パスの正規表現フィルタ（既定で大文字小文字無視、`(?-i)` で区別可、別名 `--path-rx`）"),
        ("duplicates", "list", UiLang::Ja) => Some("重複グループ一覧を表示（既定の読み取り専用動作）"),
        ("duplicates", "quarantine", UiLang::Ja) => Some("冗長な管理対象重複コピーを安全に隔離ボックスへ移動（バックアップ・最後の 1 コピーは絶対保護）"),
        ("duplicates", "quarantine_dir", UiLang::Ja) => Some("`--quarantine` 時の隔離先ディレクトリを上書き（省略時は `tier = \"quarantine\"` または `.wing-photovault-quarantine/` を使用）"),
        ("duplicates", "include_backups", UiLang::Ja) => Some("読み取り専用／バックアップストレージ内の重複も含める（保護マーク付き・一覧表示のみ）"),
        ("duplicates", "include_sidecars", UiLang::Ja) => Some("サイドカーファイル（.xmp, .thm）も含める（一覧表示のみ）"),
        ("duplicates", "min_bytes", UiLang::Ja) => Some("対象とする単一ファイルの最小サイズ（バイト、例: 1048576 = 1 MB）"),
        ("duplicates", "limit", UiLang::Ja) => Some("表示または隔離処理する重複グループの最大数（0 で無制限）"),
        ("duplicates", "dry_run", UiLang::Ja) => Some("`--quarantine` 時にファイル移動や DB 更新を行わず予定のみプレビュー"),

        // verify
        ("verify", "target", UiLang::Ja) => Some("検証対象のストレージ ID（例: `hdd_archive_f`、省略時はオンライン全ストレージ）"),
        ("verify", "storage", UiLang::Ja) => Some("検証対象を特定のストレージ ID に限定（省略時はオンライン全ストレージ）"),
        ("verify", "older_than_days", UiLang::Ja) => Some("未検証または最終検証から N 日以上経過したファイルのみ検証"),
        ("verify", "limit", UiLang::Ja) => Some("ストレージあたりの最大検証ファイル数（0 で無制限）"),
        ("verify", "cooldown_every", UiLang::Ja) => Some("N 件検証ごとに `--cooldown-secs` 秒休止（HDD 発熱対策）"),
        ("verify", "cooldown_secs", UiLang::Ja) => Some("クールダウン休止の秒数"),
        ("verify", "dry_run", UiLang::Ja) => Some("ハッシュ検証のみ行い DB・ジャーナルは更新しない"),

        // journal
        ("journal", "target", UiLang::Ja) => Some("`--cleanup-tmp` 対象の書き込み可能ストレージ ID（例: `hdd_archive_f`）"),
        ("journal", "list", UiLang::Ja) => Some("操作ジャーナル一覧と failed 診断を表示（既定の読み取り専用動作）"),
        ("journal", "op_type", UiLang::Ja) => Some("操作種別で絞り込み（copy / ingest / backup / quarantine / restore / verify 等）"),
        ("journal", "state", UiLang::Ja) => Some("状態で絞り込み（planned / copied / verified / committed / failed / resolved / ignored / rolled_back）"),
        ("journal", "incomplete", UiLang::Ja) => Some("未完了エントリのみ表示（committed / failed / resolved / ignored / rolled_back 以外）"),
        ("journal", "recover", UiLang::Ja) => Some("未完了ジャーナルエントリを安全に整合解消"),
        ("journal", "resolve_failed", UiLang::Ja) => Some("すでに DB 上で解消済みの failed ジャーナルを自動で resolved へ遷移（履歴は保持）"),
        ("journal", "ack_ids", UiLang::Ja) => Some("対処済みの failed ジャーナルを resolved へ遷移（例: 12 / 10-20 / 10,12,15-18 / group:<op_group_id>）"),
        ("journal", "ignore_ids", UiLang::Ja) => Some("解消不要の failed ジャーナルを ignored へ遷移（例: 12 / 10-20 / group:<op_group_id>・履歴は保持）"),
        ("journal", "reason", UiLang::Ja) => Some("`--ack` / `--ignore` 時にジャーナルへ記録するメモ・理由"),
        ("journal", "cleanup_tmp", UiLang::Ja) => Some("オンライン管理ストレージ上の古い中断一時ファイル（.wingpv-copy-*.tmp）を安全に掃除"),
        ("journal", "min_age_mins", UiLang::Ja) => Some("中断一時ファイルを削除対象とする最小経過分数（実行中ジョブ保護）"),
        ("journal", "limit", UiLang::Ja) => Some("表示または解消する最大エントリ数（一覧は既定 50、解消は既定無制限・0 で無制限）"),
        ("journal", "dry_run", UiLang::Ja) => Some("DB 更新や一時ファイル削除を行わず解消予定のみプレビュー"),

        // quarantine
        ("quarantine", "list", UiLang::Ja) => Some("現在隔離中のファイル一覧を表示（既定の読み取り専用動作）"),
        ("quarantine", "restore", UiLang::Ja) => Some("指定した隔離レコード ID（単一・範囲 `1-5`・カンマ可）を元パス・元 Asset ID で復元"),
        ("quarantine", "restore_all", UiLang::Ja) => Some("現在隔離中の全レコードを元パスへ復元"),
        ("quarantine", "trash", UiLang::Ja) => Some("確認済みの不要な隔離レコード ID（単一・範囲 `1-5`・カンマ可）をゴミ箱（trash）へ移動"),
        ("quarantine", "trash_all", UiLang::Ja) => Some("現在隔離中の全レコードをゴミ箱（trash）へ移動"),
        ("quarantine", "to", UiLang::Ja) => Some("復元先の別フォルダまたは別名パス（Vault 内は `storage:相対パス`、Vault 外はローカルパス、`--restore`/`--restore-all` と併用）"),
        ("quarantine", "rename_on_conflict", UiLang::Ja) => Some("復元先に既存ファイルがある場合に `_restored` / `_restored_2` … を自動付与して衝突回避"),
        ("quarantine", "allow_last_copy", UiLang::Ja) => Some("他に健全コピーがない最後の 1 コピーをゴミ箱へ移動することを許可（警告付き）"),
        ("quarantine", "yes", UiLang::Ja) => Some("対話的な y/N 確認プロンプトを省略"),
        ("quarantine", "limit", UiLang::Ja) => Some("一覧表示する最大隔離レコード数（0 で無制限）"),
        ("quarantine", "dry_run", UiLang::Ja) => Some("ファイル移動や DB 更新を行わず復元／ゴミ箱移動予定のみプレビュー"),

        // benchmark
        ("benchmark", "path", UiLang::Ja) => Some("ベンチマーク対象ディレクトリ（読み取り専用）"),
        ("benchmark", "limit", UiLang::Ja) => Some("処理する最大ファイル数（ディレクトリ測定モード）"),
        ("benchmark", "with_exiftool", UiLang::Ja) => Some("比較用に ExifTool CLI も測定する"),
        ("benchmark", "db_scale", UiLang::Ja) => Some("一時合成 DB（N 件、例: 100000）でクエリ・集計性能を測定"),

        // missing
        ("missing", "target", UiLang::Ja) => Some("対象ターゲット（`<storage>` または `<storage>:<フォルダ/ファイル前方一致>`、例: `hdd_archive_f:2017/`）"),
        ("missing", "path_contains", UiLang::Ja) => Some("相対パスの部分一致・ワイルドカード（`*`/`?`、先頭 `/` でルート前方一致、大文字小文字無視）"),
        ("missing", "path_regex", UiLang::Ja) => Some("相対パスの正規表現フィルタ（既定で大文字小文字無視、`(?-i)` で区別可、別名 `--path-rx`）"),
        ("missing", "list", UiLang::Ja) => Some("`presence = 'missing'` レコード一覧を表示（既定の読み取り専用動作）"),
        ("missing", "prune", UiLang::Ja) => Some("確認済みの不要な `missing` レコードを DB から安全削除（実ファイル非操作）"),
        ("missing", "limit", UiLang::Ja) => Some("一覧表示の最大件数（既定 50）または `--prune` 時の最大削除件数（既定無制限、`0` で無制限）"),
        ("missing", "dry_run", UiLang::Ja) => Some("`--prune` 時に DB を変更せず対象レコードのみプレビュー"),

        // db backup
        ("db backup", "output", UiLang::Ja) => Some("スナップショット出力先の .db パス（省略時は標準バックアップフォルダへ日時付きで保存）"),
        ("db backup", "keep", UiLang::Ja) => Some("同一フォルダ内に残す最新世代数（0 で自動ローテーション無効）"),
        ("db backup", "mirror", UiLang::Ja) => Some("別障害ドメインの管理対象ストレージ（.wing-photovault-meta/）へ DB＋設定を自動ミラー"),
        ("db backup", "mirror_storage", UiLang::Ja) => Some("ミラー先の管理対象ストレージ ID を明示指定（read_only/external は拒否）"),
        ("db backup", "dry_run", UiLang::Ja) => Some("ファイルを作成・削除せず出力先・ミラー先・ローテーション予定のみプレビュー"),

        // db restore
        ("db restore", "backup_db", UiLang::Ja) => Some("復元元となる SQLite スナップショット .db ファイルのパス"),
        ("db restore", "to", UiLang::Ja) => Some("復元先の DB パス（省略時は設定ファイルの general.db_path）"),
        ("db restore", "config_from", UiLang::Ja) => Some("同時に復元する wing-photovault.toml のパス（任意）"),
        ("db restore", "dry_run", UiLang::Ja) => Some("整合性検証と復元予定のみ確認（既存 DB・設定は非変更）"),

        // trash
        ("trash", "target", UiLang::Ja) => Some("`--put` 対象ファイル（`<storage>:<相対パス>` 形式、例: `ssd_hot_j:2026/2026_12_01/IMG_0099.CR3`）"),
        ("trash", "list", UiLang::Ja) => Some("ゴミ箱内のファイル一覧を表示（既定の読み取り専用動作・期限超過と LAST COPY を通知）"),
        ("trash", "put", UiLang::Ja) => Some("指定した管理対象ファイルを同一ストレージ内の `.wing-photovault-trash/` へ O(1) リネーム移動"),
        ("trash", "restore", UiLang::Ja) => Some("指定したゴミ箱レコード ID（単一・範囲 `1-3,7` 可）を元パス・元 Asset ID で復元"),
        ("trash", "restore_all", UiLang::Ja) => Some("ゴミ箱内の全ファイルを元パスへ復元"),
        ("trash", "quarantine", UiLang::Ja) => Some("指定したゴミ箱レコード ID（単一・範囲 `1-3,7` 可）を隔離ボックス（quarantine）へ戻す"),
        ("trash", "quarantine_all", UiLang::Ja) => Some("ゴミ箱内の全ファイルを隔離ボックス（quarantine）へ戻す"),
        ("trash", "to", UiLang::Ja) => Some("復元先の別フォルダまたは別名パス（Vault 内は `storage:相対パス`、Vault 外はローカルパス、`--restore`/`--restore-all` と併用）"),
        ("trash", "rename_on_conflict", UiLang::Ja) => Some("復元先に既存ファイルがある場合に `_restored` / `_restored_2` … を自動付与して衝突回避"),
        ("trash", "delete", UiLang::Ja) => Some("指定したゴミ箱レコード ID（単一・範囲 `1-3,7` 可）をディスクと DB から個別に完全削除"),
        ("trash", "clean", UiLang::Ja) => Some("ゴミ箱を空にして完全削除＋孤児 DB 掃除（`--expired` 併用で期限超過分のみ削除）"),
        ("trash", "expired", UiLang::Ja) => Some("`--list` / `--clean` の対象を保持期限（`[trash].retention_days`）超過分のみに限定"),
        ("trash", "file_ids", UiLang::Ja) => Some("`--put` 対象のファイル ID（複数指定可）"),
        ("trash", "asset_ids", UiLang::Ja) => Some("`--put` 対象のアセット ID（書き込み可能・非バックアップ上のファイルのみ対象、複数指定可）"),
        ("trash", "storage", UiLang::Ja) => Some("ストレージ ID（`--path` 指定時は必須、`--asset-id` 指定時は絞り込み用）"),
        ("trash", "path", UiLang::Ja) => Some("`--storage` 内の `--put` 対象相対パス（完全一致）"),
        ("trash", "allow_last_copy", UiLang::Ja) => Some("カタログ内で最後の 1 コピーとなるファイルをゴミ箱へ移動することを許可（警告付き）"),
        ("trash", "limit", UiLang::Ja) => Some("一覧表示する最大ゴミ箱レコード数（0 で無制限）"),
        ("trash", "yes", UiLang::Ja) => Some("対話的な y/N 確認プロンプトを省略"),
        ("trash", "dry_run", UiLang::Ja) => Some("実ファイルや DB を変更せず実行予定と LAST COPY 警告のみプレビュー"),

        // move
        ("move", "src_target", UiLang::Ja) => Some("移動元ターゲット（`<storage>` または `<storage>:<フォルダ>`、例: `ssd_hot_j:2024/`）"),
        ("move", "dst_storage", UiLang::Ja) => Some("移動先の書き込み可能ストレージ ID（例: `hdd_archive_f`、`--list-folders` 時は省略可）"),
        ("move", "from", UiLang::Ja) => Some("移動元の書き込み可能ストレージ ID（例: ssd_hot_j）"),
        ("move", "to", UiLang::Ja) => Some("移動先の書き込み可能ストレージ ID またはティア名（`hot` / `warm` / `archive`、ティア指定時は優先度・空き容量の高いドライブを自動選択）"),
        ("move", "demote", UiLang::Ja) => Some("1〜2 段階下のティアへ自動降格（`1`: hot→warm / warm→archive、`2`: hot→archive）"),
        ("move", "list_folders", UiLang::Ja) => Some("ティア横断（未指定時）または指定ストレージのフォルダ一覧を古い順・容量・バックアップ率付きで表示"),
        ("move", "path_prefix", UiLang::Ja) => Some("移動対象を特定の相対フォルダ配下に限定（例: 2025/2025_08_15）"),
        ("move", "year", UiLang::Ja) => Some("移動／一覧対象を 4 桁の撮影年で絞り込み（例: 2025）"),
        ("move", "date", UiLang::Ja) => Some("移動／一覧対象を特定の撮影日で絞り込み（`YYYY`, `YYYY-MM`, `YYYY-MM-DD`）"),
        ("move", "since", UiLang::Ja) => Some("撮影日の下限（`YYYY`, `YYYY-MM`, `YYYY-MM-DD`）"),
        ("move", "until", UiLang::Ja) => Some("撮影日の上限（`YYYY`, `YYYY-MM`, `YYYY-MM-DD`）"),
        ("move", "older_than_days", UiLang::Ja) => Some("最新撮影日が N 日以上前のフォルダのみを対象にする"),
        ("move", "free", UiLang::Ja) => Some("指定容量（例: `1TB`, `500GB`, `200GiB`）が空くまで古いフォルダを自動選定（移動先省略時は自動カスケード順送り）"),
        ("move", "free_gb", UiLang::Ja) => Some("移動元から指定 GB 以上空くまで古い対象フォルダを自動選定（Hot 空き容量確保モード）"),
        ("move", "cascade", UiLang::Ja) => Some("`--free` 確保時に下流ティアが空いていなければ `HOT→WARM→ARCHIVE` 順送りを自動計画・実行"),
        ("move", "evict_backed_archive", UiLang::Ja) => Some("`--cascade` で ARCHIVE 溢れ時、バックアップ済みの古い ARCHIVE フォルダをローカルから解放することを許可"),
        ("move", "allow_unbacked", UiLang::Ja) => Some("未バックアップのファイルも移動対象に含める（既定: 安全のため未バックアップはスキップ）"),
        ("move", "include_pinned", UiLang::Ja) => Some("`hot_pinned`（Hot 固定）アセットも移動対象に含める（既定: Pin 固定を保護）"),
        ("move", "workers", UiLang::Ja) => Some("並列コピーワーカー数を上書き（既定: 移動元・移動先の小さい方）"),
        ("move", "yes", UiLang::Ja) => Some("確認プロンプトを省略して実行"),
        ("move", "dry_run", UiLang::Ja) => Some("実ファイル移動や DB 更新を行わず対象フォルダと容量シミュレーションのみプレビュー"),

        // conflict
        ("conflict", "target", UiLang::Ja) => Some("対象ターゲット（`<storage>` または `<storage>:<相対パス/フォルダ/>`、例: `hdd_archive_f:2017/`）"),
        ("conflict", "list", UiLang::Ja) => Some("管理対象ストレージ間の同パス・内容違い衝突一覧を表示（既定の読み取り専用動作）"),
        ("conflict", "diagnose", UiLang::Ja) => Some("衝突ペアの実ファイルを読み取り専用で検査（ゼロ埋め・構造・EXIF・先頭不一致オフセット）し破損判定を表示"),
        ("conflict", "only_corrupt", UiLang::Ja) => Some("`--diagnose` / `--resolve` の対象を `SRC CORRUPT` 判定の衝突のみに限定"),
        ("conflict", "resolve", UiLang::Ja) => Some("衝突を解決（`use-backup`=隔離＋原本差し替え / `rename`=別名リネーム / `quarantine`=元を隔離 / `trash`=元をゴミ箱移動）"),
        ("conflict", "journal_id", UiLang::Ja) => Some("対象とする失敗ジャーナル ID（対象ストレージ・パス・バックアップ先を自動補完）"),
        ("conflict", "backup", UiLang::Ja) => Some("原本を保持しているバックアップ先ストレージ ID（一意に決まる場合は省略可）"),
        ("conflict", "suffix", UiLang::Ja) => Some("`--resolve rename` 時に拡張子直前へ付与する接尾辞（既定: `_conflict`）"),
        ("conflict", "quarantine_dir", UiLang::Ja) => Some("`--resolve use-backup` 時の元ファイル退避先ディレクトリ（既定: 設定済みの `tier = \"quarantine\"`）"),
        ("conflict", "allow_larger_src", UiLang::Ja) => Some("一括 `use-backup` 時に `src >= dst` のファイルも置換対象に含める（既定: 安全のためスキップ）"),
        ("conflict", "allow_last_copy", UiLang::Ja) => Some("`--resolve trash` 時に他コピーが存在しない衝突元ファイルのゴミ箱移動を許可（警告付き）"),
        ("conflict", "limit", UiLang::Ja) => Some("一覧または一括モードのテキスト出力に表示するサンプル件数（0 で全件）"),
        ("conflict", "dry_run", UiLang::Ja) => Some("実ファイルや DB を変更せずに解決プランのみプレビュー"),
        ("conflict", "yes", UiLang::Ja) => Some("確認プロンプトを省略して実行"),

        _ => None,
    }
}

fn localized_subcommand_about(name: &str, lang: UiLang) -> Option<&'static str> {
    match (name, lang) {
        // Basic 5 commands
        ("setup", UiLang::Ja) => Some("対話式の設定ウィザード（初回作成・既存 toml のコメント保持差分編集）"),
        ("setup", UiLang::En) => Some("Interactive setup wizard (create config or diff-edit preserving comments)"),
        ("check", UiLang::Ja) => Some("全体の状態・バックアップ達成率・注意項目を 1 画面で確認（読み取り専用）"),
        ("check", UiLang::En) => Some("One-screen health check of storages, backup coverage, and recommended actions"),
        ("import", UiLang::Ja) => Some("SD/CFexpress カードからおすすめ設定で安全に取り込む"),
        ("import", UiLang::En) => Some("Safely import photos from SD/CFexpress card with recommended defaults"),
        ("backup", UiLang::Ja) => Some("設定済みの Managed Backup 先へ未バックアップ分をまとめて同期"),
        ("backup", UiLang::En) => Some("Sync unbacked photos to all online Managed Backup storages"),
        ("find", UiLang::Ja) => Some("カメラ・レンズ・日時・未バックアップ・missing 等の条件で写真を検索・抽出"),
        ("find", UiLang::En) => Some("Search and filter cataloged photos (camera, lens, dates, unbacked, presence)"),

        // Expert / scripting commands
        ("scan", UiLang::Ja) => Some("[上級] ストレージを非破壊スキャンしてインデックス DB を更新"),
        ("scan", UiLang::En) => Some("[expert] Non-destructively scan storages and update the index database"),
        ("db", UiLang::Ja) => Some("[上級] SQLite DB 保守サブコマンド（init / status / backup / restore / normalize-lenses）"),
        ("db", UiLang::En) => Some("[expert] SQLite database maintenance (init / status / backup / restore / normalize-lenses)"),
        ("db init", UiLang::Ja) => Some("SQLite DB を初期化し設定済みストレージを登録"),
        ("db init", UiLang::En) => Some("Initialize SQLite database and register configured storages"),
        ("db status", UiLang::Ja) => Some("DB スキーマ・件数・ストレージ一覧を表示"),
        ("db status", UiLang::En) => Some("Show database schema, counts, and storage status"),
        ("db backup", UiLang::Ja) => Some("SQLite VACUUM INTO で WAL 整合スナップショットを作成（別障害ドメイン自動ミラー対応）"),
        ("db backup", UiLang::En) => Some("Create a WAL-consistent SQLite snapshot via VACUUM INTO (with optional separate-domain mirror)"),
        ("db restore", UiLang::Ja) => Some("スナップショット DB（および任意で設定ファイル）を整合性検証付きで安全復元"),
        ("db restore", UiLang::En) => Some("Safely restore SQLite database (and optional config) from a verified snapshot"),
        ("db normalize-lenses", UiLang::Ja) => Some("既存 DB のレンズ表記へ [exif.lens_aliases] を再適用"),
        ("db normalize-lenses", UiLang::En) => Some("Re-apply [exif.lens_aliases] to existing database records"),
        ("manifest", UiLang::Ja) => Some("[上級] JSONL マニフェスト連携（export / emit / import）"),
        ("manifest", UiLang::En) => Some("[expert] Portable JSONL manifest operations (export / emit / import)"),
        ("manifest export", UiLang::Ja) => Some("既存 DB から指定ストレージの JSONL マニフェストを書き出す"),
        ("manifest export", UiLang::En) => Some("Export cataloged records of a storage as JSONL manifest"),
        ("manifest emit", UiLang::Ja) => Some("DB を使わずディレクトリを直接スキャンして JSONL マニフェスト出力"),
        ("manifest emit", UiLang::En) => Some("Emit JSONL manifest directly from a directory without SQLite"),
        ("manifest import", UiLang::Ja) => Some("リモート NAS / wingpv-agent 由来の JSONL マニフェストを取り込む"),
        ("manifest import", UiLang::En) => Some("Import JSONL manifest from remote NAS scan or wingpv-agent"),
        ("derivatives", UiLang::Ja) => Some("[上級] 派生ファイル（JPEG / Enhanced DNG / 動画）の一覧・候補確認・紐付け・紐付け解除"),
        ("derivatives", UiLang::En) => Some("[expert] List, preview, link, or unlink exported/enhanced derivatives (JPEG / DNG / Video)"),
        ("stats", UiLang::Ja) => Some("[上級] 全体統計およびジャンル別集計（storage / gear / photos）"),
        ("stats", UiLang::En) => Some("[expert] Overall statistics and grouped subcommands (storage / gear / photos)"),
        ("stats storage", UiLang::Ja) => Some("ストレージ・障害ドメイン・形式・網羅マトリクス・リボン図 SVG"),
        ("stats storage", UiLang::En) => Some("Storage, backup domain, file format, coverage matrix, and ribbon SVG"),
        ("stats gear", UiLang::Ja) => Some("カメラ・レンズ・テレコン分離・機材年表・1 ショット単価・タイムライン SVG"),
        ("stats gear", UiLang::En) => Some("Camera, lens, extender split, gear history, cost per shot, and timeline SVG"),
        ("stats photos", UiLang::Ja) => Some("年別撮影枚数・活動日数・焦点距離分布（実測／35mm 換算）"),
        ("stats photos", UiLang::En) => Some("Yearly counts, active shooting days, and focal-length (actual & 35mm) distributions"),
        ("duplicates", UiLang::Ja) => Some("[上級] 同一ハッシュの重複ファイル検出・安全な隔離移動"),
        ("duplicates", UiLang::En) => Some("[expert] Detect duplicate files sharing identical content hash and optionally quarantine redundant copies"),
        ("verify", UiLang::Ja) => Some("[上級] ディスク実体のハッシュ再計算によるビットロット・欠損検証"),
        ("verify", UiLang::En) => Some("[expert] Verify file integrity on disk by recomputing content hashes"),
        ("journal", UiLang::Ja) => Some("[上級] 操作ジャーナルの閲覧・failed 解消・未完了ジョブ整合・中断 .tmp 掃除"),
        ("journal", UiLang::En) => Some("[expert] Inspect operation journal, reconcile incomplete/failed entries, and clean stale .tmp files"),
        ("quarantine", UiLang::Ja) => Some("[上級] 隔離ボックス内ファイルの一覧・安全復元・ゴミ箱送り（`--trash`）"),
        ("quarantine", UiLang::En) => Some("[expert] List quarantined files, restore them preserving Asset ID, or move to trash"),
        ("missing", UiLang::Ja) => Some("[上級] `presence = 'missing'` レコードの一覧確認および DB からの安全削除（実ファイル非操作）"),
        ("missing", UiLang::En) => Some("[expert] List or safely prune confirmed-unwanted missing rows from DB (never touches disk)"),
        ("conflict", UiLang::Ja) => Some("[上級] 同パス・内容違い衝突の一覧確認および 1 コマンド解決（原本差し替え／安全リネーム）"),
        ("conflict", UiLang::En) => Some("[expert] List and resolve same-path content conflicts in 1 command (use-backup or safe rename)"),
        ("trash", UiLang::Ja) => Some("[上級] 同一ストレージ内ゴミ箱（`.wing-photovault-trash/`）への安全な退避・復元・期限管理・完全削除"),
        ("trash", UiLang::En) => Some("[expert] Reversible same-volume trash (`--put`, `--list`, `--restore`, `--delete`, `--clean`)"),
        ("move", UiLang::Ja) => Some("[上級] イベント／フォルダ単位で Hot ↔ Warm ↔ Archive 階層移動・古いデータ自動退避（Asset ID 維持・検証付き）"),
        ("move", UiLang::En) => Some("[expert] Verified Hot/Warm/Archive tier migration & oldest-first space freeing preserving Asset IDs"),
        ("benchmark", UiLang::Ja) => Some("[上級] ハッシュ・EXIF・大規模 DB クエリの性能測定"),
        ("benchmark", UiLang::En) => Some("[expert] Benchmark hashing, EXIF extraction, or large-scale DB queries"),
        _ => None,
    }
}

// ============================================================================
// Interactive prompt helpers
// ============================================================================

pub fn confirm_yes_no(prompt: &str) -> Result<bool> {
    if !io::stdin().is_terminal() {
        anyhow::bail!(
            "非対話環境のため確認プロンプトを表示できません（確認を省略する場合は --yes を指定してください）"
        );
    }
    eprint!("{prompt} [y/N]: ");
    io::stderr().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let trimmed = line.trim().to_ascii_lowercase();
    Ok(matches!(trimmed.as_str(), "y" | "yes"))
}

fn prompt_line(prompt: &str, default: Option<&str>) -> Result<String> {
    match default {
        Some(d) if !d.is_empty() => print!("{prompt} [{d}]: "),
        _ => print!("{prompt}: "),
    }
    io::stdout().flush()?;
    let mut line = String::new();
    let n = io::stdin().read_line(&mut line)?;
    if n == 0 {
        anyhow::bail!("入力が中断されました (EOF)");
    }
    let trimmed = line.trim();
    if trimmed.is_empty() {
        Ok(default.unwrap_or("").to_string())
    } else {
        Ok(trimmed.to_string())
    }
}

fn prompt_choice(prompt: &str, max: usize, default: Option<usize>) -> Result<usize> {
    loop {
        let def_str = default.map(|d| d.to_string());
        let raw = prompt_line(prompt, def_str.as_deref())?;
        if let Ok(v) = raw.parse::<usize>() {
            if (1..=max).contains(&v) {
                return Ok(v);
            }
        }
        println!("  1〜{max} の番号を入力してください。");
    }
}

// ============================================================================
// A-1. `wingpv setup` — interactive configuration wizard
// ============================================================================

pub fn cmd_setup(config_path: &Path) -> Result<()> {
    if !io::stdin().is_terminal() {
        anyhow::bail!("wingpv setup は対話端末 (TTY) から実行してください。");
    }

    println!("============================================================");
    println!("  WING PhotoVault 設定ウィザード (wingpv setup)");
    println!("  設定ファイル: {}", config_path.display());
    println!("============================================================\n");

    let (existing_toml, original_cfg, mut working_cfg) = if config_path.exists() {
        let raw = std::fs::read_to_string(config_path)
            .with_context(|| format!("設定ファイルの読み込みに失敗: {}", config_path.display()))?;
        let cfg = Config::load(config_path)
            .with_context(|| format!("既存設定の検証に失敗: {}", config_path.display()))?;
        println!("既存の設定ファイルを読み込みました（コメントや lens_aliases は保持されます）。\n");
        (Some(raw), Some(cfg.clone()), cfg)
    } else {
        println!("設定ファイルがまだ無いため、新規作成モードで開始します。\n");
        let mut cfg = Config::default();
        wizard_edit_host_and_db(&mut cfg)?;
        println!("\nまず最初のストレージを 1 つ登録しましょう。");
        if let Some(st) = wizard_add_storage(&cfg)? {
            cfg.storages.push(st);
        }
        (None, None, cfg)
    };

    loop {
        print_storage_summary(&working_cfg);
        println!("メニュー:");
        println!("  1. ストレージを追加");
        println!("  2. ストレージを変更");
        println!("  3. ストレージを削除（設定からの除外のみ）");
        println!("  4. ホスト名・DB パスを変更");
        println!("  5. 保存して終了");
        println!("  6. 変更を破棄して終了");

        match prompt_choice("選択", 6, Some(5))? {
            1 => {
                if let Some(st) = wizard_add_storage(&working_cfg)? {
                    working_cfg.storages.push(st);
                    println!("  → 追加しました。\n");
                }
            }
            2 => {
                if working_cfg.storages.is_empty() {
                    println!("  変更できるストレージがありません。\n");
                    continue;
                }
                let idx = prompt_choice(
                    "変更するストレージ番号",
                    working_cfg.storages.len(),
                    Some(1),
                )? - 1;
                if let Some(updated) = wizard_edit_storage(&working_cfg, idx)? {
                    working_cfg.storages[idx] = updated;
                    println!("  → 更新しました。\n");
                }
            }
            3 => {
                if working_cfg.storages.is_empty() {
                    println!("  削除できるストレージがありません。\n");
                    continue;
                }
                println!("  ※ ここでの削除は設定ファイルから外すだけで、DB の記録や実ファイルには一切触れません。");
                let idx = prompt_choice(
                    "除外するストレージ番号",
                    working_cfg.storages.len(),
                    None,
                )? - 1;
                let removed = working_cfg.storages.remove(idx);
                println!("  → '{}' を設定から除外しました。\n", removed.id);
            }
            4 => {
                wizard_edit_host_and_db(&mut working_cfg)?;
            }
            5 => {
                if let Err(err) = working_cfg.validate() {
                    println!("\n[エラー] 設定に問題があります: {err}");
                    println!("修正してから保存してください。\n");
                    continue;
                }
                print_config_diff(original_cfg.as_ref(), &working_cfg);
                if confirm_yes_no("この内容で保存しますか？")? {
                    if working_cfg.general.db_path.try_exists()? {
                        Database::open_read_only(&working_cfg.general.db_path)?;
                    }
                    let bak =
                        save_config_safely(config_path, existing_toml.as_deref(), &working_cfg)
                            .with_context(|| "設定ファイルの保存に失敗しました")?;
                    println!("\n保存しました: {}", config_path.display());
                    if let Some(bak_path) = bak {
                        println!("バックアップ作成: {}", bak_path.display());
                    }
                    println!("\n次のステップ:");
                    println!("  - 初回またはストレージ追加後: wingpv db init && wingpv scan");
                    println!("  - 全体状況の確認          : wingpv check");
                    return Ok(());
                }
                println!("保存をキャンセルしました。メニューに戻ります。\n");
            }
            6 => {
                println!("変更を破棄して終了しました。");
                return Ok(());
            }
            _ => unreachable!(),
        }
    }
}

fn print_storage_summary(cfg: &Config) {
    println!(
        "現在の設定: host={} ({}) / DB={}",
        cfg.host.id,
        cfg.host.name,
        cfg.general.db_path.display()
    );
    if cfg.storages.is_empty() {
        println!("  （ストレージ未登録）\n");
        return;
    }
    println!("登録ストレージ ({} 件):", cfg.storages.len());
    for (i, s) in cfg.storages.iter().enumerate() {
        let workers = s
            .io_workers
            .map(|w| format!(", workers={w}"))
            .unwrap_or_default();
        let state = if s.root.is_dir() { "online" } else { "offline" };
        println!(
            "  {:>2}. {:<18} [{:<7} / {:<4} / {:<9} / {:<8}{}] ({}) {}",
            i + 1,
            s.id,
            s.tier,
            s.media,
            s.access_mode,
            s.backup_mode,
            workers,
            state,
            s.root.display()
        );
    }
    println!();
}

fn wizard_edit_host_and_db(cfg: &mut Config) -> Result<()> {
    println!("--- ホスト・DB・言語設定 ---");
    let host_id = prompt_line("ホスト ID（英数字・ハイフン推奨）", Some(&cfg.host.id))?;
    let host_name = prompt_line("ホスト表示名", Some(&cfg.host.name))?;
    let db_str = cfg.general.db_path.to_string_lossy().into_owned();
    let db_path = prompt_line("SQLite DB パス", Some(&db_str))?;
    let lang = loop {
        let raw = prompt_line("表示言語 (auto / en / ja)", Some(&cfg.general.lang))?;
        let norm = raw.trim().to_ascii_lowercase();
        if matches!(norm.as_str(), "auto" | "en" | "ja" | "jp") {
            break if norm == "jp" { "ja".to_string() } else { norm };
        }
        println!("  auto, en, ja のいずれかを入力してください。");
    };
    cfg.host.id = host_id;
    cfg.host.name = host_name;
    cfg.general.db_path = PathBuf::from(db_path);
    cfg.general.lang = lang;
    println!();
    Ok(())
}

fn wizard_add_storage(cfg: &Config) -> Result<Option<StorageConfig>> {
    println!("\n--- ストレージ追加 ---");
    let root = prompt_storage_root(None)?;
    let purpose = prompt_storage_purpose(StoragePurpose::WorkingHot)?;
    let media = prompt_media_type(&root, None)?;

    let existing_ids: Vec<String> = cfg.storages.iter().map(|s| s.id.clone()).collect();
    let suggested_id = suggest_storage_id(purpose, media, &root, &existing_ids);
    let id = loop {
        let candidate = prompt_line("ストレージ ID", Some(&suggested_id))?;
        if candidate.is_empty() {
            println!("  ID は空にできません。");
            continue;
        }
        if existing_ids.iter().any(|e| e == &candidate) {
            println!("  ID '{candidate}' は既に使われています。別の名前を指定してください。");
            continue;
        }
        break candidate;
    };

    let (tier, access_mode, backup_mode) = purpose.to_technical();
    let suggested_domain = suggest_failure_domain(&cfg.host.id, media, &root);
    let domain = prompt_line("障害ドメイン (failure_domain)", Some(&suggested_domain))?;
    let io_workers = prompt_nas_io_workers(media, None)?;

    Ok(Some(StorageConfig {
        id,
        root,
        media,
        tier,
        access_mode,
        backup_mode,
        failure_domain: (!domain.trim().is_empty()).then_some(domain),
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: None,
        io_workers,
        exclude_paths: vec![],
    }))
}

fn wizard_edit_storage(cfg: &Config, idx: usize) -> Result<Option<StorageConfig>> {
    let orig = &cfg.storages[idx];
    println!("\n--- ストレージ変更: {} ---", orig.id);
    let root = prompt_storage_root(Some(&orig.root))?;
    let cur_purpose = StoragePurpose::from_storage(orig);
    let purpose = prompt_storage_purpose(cur_purpose)?;
    let media = prompt_media_type(&root, Some(orig.media))?;
    let (tier, access_mode, backup_mode) = purpose.to_technical();

    let cur_domain = orig.failure_domain.as_deref().unwrap_or("");
    let domain = prompt_line("障害ドメイン (failure_domain)", Some(cur_domain))?;
    let io_workers = prompt_nas_io_workers(media, orig.io_workers)?;

    Ok(Some(StorageConfig {
        id: orig.id.clone(),
        root,
        media,
        tier,
        access_mode,
        backup_mode,
        failure_domain: (!domain.trim().is_empty()).then_some(domain),
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: orig.volume_id.clone(),
        priority: orig.priority,
        io_workers,
        exclude_paths: orig.exclude_paths.clone(),
    }))
}

fn prompt_storage_root(current: Option<&Path>) -> Result<PathBuf> {
    let drives = detect_candidate_drives();
    if !drives.is_empty() && current.is_none() {
        println!("検出されたドライブ / マウント候補:");
        for (i, d) in drives.iter().enumerate() {
            println!("  {:>2}. {}", i + 1, d.label);
        }
        println!("  ※ 番号を選ぶか、フォルダパス（例: D:\\Photos や \\\\nas\\photos）を直接入力してください。");
    }

    let cur_str = current.map(|p| p.to_string_lossy().into_owned());
    loop {
        let input = prompt_line("ルートパス（または上の番号）", cur_str.as_deref())?;
        if input.is_empty() {
            println!("  パスを入力してください。");
            continue;
        }
        if current.is_none() {
            if let Ok(num) = input.parse::<usize>() {
                if (1..=drives.len()).contains(&num) {
                    let chosen = drives[num - 1].path.to_string_lossy().into_owned();
                    let refined = prompt_line("写真フォルダのフルパス（必要ならサブフォルダを追記）", Some(&chosen))?;
                    return Ok(PathBuf::from(refined));
                }
            }
        }
        return Ok(PathBuf::from(input));
    }
}

fn prompt_storage_purpose(default_purpose: StoragePurpose) -> Result<StoragePurpose> {
    println!("用途を選択してください:");
    let mut default_idx = 1usize;
    for (i, p) in StoragePurpose::ALL.iter().enumerate() {
        if *p == default_purpose {
            default_idx = i + 1;
        }
        println!("  {}. {}", i + 1, p.label_ja());
    }
    let choice = prompt_choice("用途番号", StoragePurpose::ALL.len(), Some(default_idx))?;
    Ok(StoragePurpose::ALL[choice - 1])
}

fn prompt_media_type(root: &Path, current: Option<MediaType>) -> Result<MediaType> {
    if looks_like_network_path(root) {
        println!("  → ネットワークパスを検出したため media = nas に設定します。");
        return Ok(MediaType::Nas);
    }
    let options = [
        (MediaType::Nvme, "NVMe SSD（高速）"),
        (MediaType::Ssd, "SATA SSD"),
        (MediaType::Hdd, "HDD"),
        (MediaType::Nas, "NAS / ネットワークドライブ"),
        (MediaType::Removable, "USB 外付け / リムーバブル"),
    ];
    let default_idx = current
        .and_then(|cur| options.iter().position(|(m, _)| *m == cur).map(|i| i + 1))
        .unwrap_or(1);
    println!("メディア種別を選択してください:");
    for (i, (_, label)) in options.iter().enumerate() {
        println!("  {}. {}", i + 1, label);
    }
    let choice = prompt_choice("メディア番号", options.len(), Some(default_idx))?;
    Ok(options[choice - 1].0)
}

fn prompt_nas_io_workers(media: MediaType, current: Option<usize>) -> Result<Option<usize>> {
    if media != MediaType::Nas {
        return Ok(current);
    }
    let cur_hint = current
        .map(|w| w.to_string())
        .unwrap_or_else(|| "auto".to_string());
    if confirm_yes_no(&format!(
        "高性能 NAS（ZFS・10GbE 等）向けに個別 I/O 並列度を設定しますか？ (現在: {cur_hint})"
    ))? {
        let def = current.unwrap_or(4).to_string();
        loop {
            let raw = prompt_line("io_workers（1以上の整数、空で auto）", Some(&def))?;
            if raw.eq_ignore_ascii_case("auto") || raw.is_empty() {
                return Ok(None);
            }
            if let Ok(v) = raw.parse::<usize>() {
                if v >= 1 {
                    return Ok(Some(v));
                }
            }
            println!("  1 以上の整数を入力してください。");
        }
    }
    Ok(current)
}

fn print_config_diff(original: Option<&Config>, updated: &Config) {
    println!("\n--- 変更サマリー ---");
    let Some(orig) = original else {
        println!("  [新規作成] ストレージ {} 件", updated.storages.len());
        for s in &updated.storages {
            println!(
                "  + {} ({}, {}, {})",
                s.id,
                s.tier,
                s.media,
                s.root.display()
            );
        }
        println!();
        return;
    };

    if orig.host.id != updated.host.id || orig.host.name != updated.host.name {
        println!(
            "  ~ host: {} ({}) -> {} ({})",
            orig.host.id, orig.host.name, updated.host.id, updated.host.name
        );
    }
    if orig.general.db_path != updated.general.db_path {
        println!(
            "  ~ db_path: {} -> {}",
            orig.general.db_path.display(),
            updated.general.db_path.display()
        );
    }

    let mut any_storage_diff = false;
    for s in &updated.storages {
        match orig.storages.iter().find(|o| o.id == s.id) {
            None => {
                any_storage_diff = true;
                println!("  + 追加: {} ({}, {})", s.id, s.tier, s.root.display());
            }
            Some(o)
                if o.root != s.root
                    || o.media != s.media
                    || o.tier != s.tier
                    || o.access_mode != s.access_mode
                    || o.backup_mode != s.backup_mode
                    || o.failure_domain != s.failure_domain
                    || o.io_workers != s.io_workers =>
            {
                any_storage_diff = true;
                println!("  ~ 変更: {} ({}, {})", s.id, s.tier, s.root.display());
            }
            _ => {}
        }
    }
    for o in &orig.storages {
        if !updated.storages.iter().any(|s| s.id == o.id) {
            any_storage_diff = true;
            println!("  - 除外: {} ({})", o.id, o.root.display());
        }
    }
    if !any_storage_diff && orig.host.id == updated.host.id && orig.host.name == updated.host.name && orig.general.db_path == updated.general.db_path {
        println!("  （変更なし）");
    }
    println!();
}

// ============================================================================
// A-2. `wingpv check` — one-screen health check (read-only, JSON-capable)
// ============================================================================

#[derive(Debug, Clone, Serialize)]
pub struct CheckStorageItem {
    pub storage_id: String,
    pub tier: String,
    pub media_type: String,
    pub access_mode: String,
    pub backup_mode: String,
    pub online: bool,
    pub present_files: i64,
    pub missing_files: i64,
    pub present_bytes: i64,
    pub root_path: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct UnbackedByStorage {
    pub storage_id: String,
    pub contents: u64,
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct RecommendedAction {
    pub command: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckReport {
    pub db_path: String,
    pub total_assets: i64,
    pub total_contents: u64,
    pub total_bytes: u64,
    pub backed_up_contents: u64,
    pub backed_up_percent: f64,
    pub backed_up_2plus_contents: u64,
    pub backed_up_2plus_percent: f64,
    pub unbacked_contents: u64,
    pub unbacked_bytes: u64,
    pub unbacked_by_storage: Vec<UnbackedByStorage>,
    pub missing_files: i64,
    pub recent_failed_journal: usize,
    pub incomplete_journal: usize,
    #[serde(default)]
    pub trash_count: u64,
    #[serde(default)]
    pub trash_bytes: u64,
    #[serde(default)]
    pub trash_expired_count: u64,
    #[serde(default)]
    pub trash_expired_bytes: u64,
    pub storages: Vec<CheckStorageItem>,
    pub recommendations: Vec<RecommendedAction>,
}

#[cfg(test)]
pub fn build_check_report(cfg: &Config, db: &Database) -> Result<CheckReport> {
    build_check_report_with_options(cfg, db, false, true, UiLang::En)
}

pub fn build_check_report_with_options(
    cfg: &Config,
    db: &Database,
    no_cache: bool,
    quiet: bool,
    lang: UiLang,
) -> Result<CheckReport> {
    let sp = start_spinner(
        quiet,
        if lang == UiLang::Ja {
            "カタログ状態を確認中..."
        } else {
            "Checking catalog status..."
        },
    );

    let db_gen = db.catalog_generation().unwrap_or(0);
    let cached_status = if no_cache {
        None
    } else {
        db.read_summary_cache::<wing_photovault_db::StatusReport>("status")?
    };
    let cached_coverage = if no_cache {
        None
    } else {
        db.read_summary_cache::<wing_photovault_db::StorageCoverageReport>("coverage")?
    };

    let mut status = match cached_status {
        Some(s) => s,
        None => {
            sp.set_message(if lang == UiLang::Ja {
                "カタログ統計を集計中..."
            } else {
                "Computing catalog status..."
            });
            let s = db.status_uncached()?;
            if !no_cache {
                Database::try_cache_summary_at_path(&cfg.general.db_path, "status", db_gen, &s);
            }
            s
        }
    };
    db.refresh_storage_observations(&mut status.storages, &cfg.host.id)?;
    let coverage = match cached_coverage {
        Some(c) => c,
        None => {
            sp.set_message(if lang == UiLang::Ja {
                "バックアップ網羅を集計中..."
            } else {
                "Computing backup coverage..."
            });
            let c = db.storage_coverage_matrix_uncached()?;
            if !no_cache {
                Database::try_cache_summary_at_path(&cfg.general.db_path, "coverage", db_gen, &c);
            }
            c
        }
    };

    sp.set_message(if lang == UiLang::Ja {
        "操作ジャーナルの状態を確認中..."
    } else {
        "Checking operation journal..."
    });
    let failed_journal = db.list_journal_entries(&JournalFilter {
        op_type: None,
        state: Some("failed".to_string()),
        incomplete_only: false,
        limit: Some(50),
    })?;
    let incomplete_journal = db.list_journal_entries(&JournalFilter {
        op_type: None,
        state: None,
        incomplete_only: true,
        limit: Some(50),
    })?;

    // Per-storage unbacked breakdown from coverage segments (0 extra SQL queries)
    let mut unbacked_map: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    for seg in &coverage.segments {
        if !seg.has_backup {
            for sid in &seg.storage_ids {
                let entry = unbacked_map.entry(sid.clone()).or_insert((0, 0));
                entry.0 += seg.content_count;
                entry.1 += seg.total_bytes;
            }
        }
    }
    let mut unbacked_by_storage: Vec<UnbackedByStorage> = unbacked_map
        .into_iter()
        .map(|(storage_id, (contents, bytes))| UnbackedByStorage {
            storage_id,
            contents,
            bytes,
        })
        .collect();
    unbacked_by_storage.sort_by_key(|a| std::cmp::Reverse(a.contents));

    let storages: Vec<CheckStorageItem> = status
        .storages
        .iter()
        .map(|row| {
            sp.set_message(if lang == UiLang::Ja {
                format!("ストレージ接続を確認中 ({})...", row.storage_id)
            } else {
                format!("Probing storage ({})...", row.storage_id)
            });
            let cfg_st = cfg.storages.iter().find(|s| s.id == row.storage_id);
            let live_online = cfg_st
                .map(|s| s.root.is_dir())
                .unwrap_or_else(|| Path::new(&row.root_path).is_dir());
            CheckStorageItem {
                storage_id: row.storage_id.clone(),
                tier: row.tier.clone(),
                media_type: row.media_type.clone(),
                access_mode: row.access_mode.clone(),
                backup_mode: row.backup_mode.clone(),
                online: live_online,
                present_files: row.present_files,
                missing_files: row.missing_files,
                present_bytes: row.total_bytes,
                root_path: row.root_path.clone(),
            }
        })
        .collect();
    sp.finish_and_clear();

    let total = coverage.total_contents.max(1) as f64;
    let backed_up_percent = if coverage.total_contents == 0 {
        100.0
    } else {
        (coverage.backed_up_contents as f64 / total) * 100.0
    };
    let backed_up_2plus_percent = if coverage.total_contents == 0 {
        0.0
    } else {
        (coverage.backed_up_2plus_contents as f64 / total) * 100.0
    };

    let mut recommendations = Vec::new();
    let online_managed_backups: Vec<&str> = cfg
        .storages
        .iter()
        .filter(|s| {
            s.tier == StorageTier::Backup
                && s.backup_mode == BackupMode::Managed
                && s.allows_mutation()
                && s.root.is_dir()
        })
        .map(|s| s.id.as_str())
        .collect();

    if coverage.unbacked_contents > 0 {
        if !online_managed_backups.is_empty() {
            recommendations.push(RecommendedAction {
                command: "wingpv backup".to_string(),
                reason: format!(
                    "未バックアップ {} 件 ({}) を {} へ同期",
                    coverage.unbacked_contents,
                    human_bytes(coverage.unbacked_bytes),
                    online_managed_backups.join(", ")
                ),
            });
        } else {
            recommendations.push(RecommendedAction {
                command: "wingpv find --unbacked".to_string(),
                reason: format!(
                    "未バックアップ {} 件 ({}) を確認（オンラインの Managed Backup なし）",
                    coverage.unbacked_contents,
                    human_bytes(coverage.unbacked_bytes)
                ),
            });
        }
    }
    if status.total_missing_files > 0 {
        recommendations.push(RecommendedAction {
            command: "wingpv find --presence missing".to_string(),
            reason: format!(
                "missing {} 件を確認（不要なら wingpv missing --prune -n）",
                status.total_missing_files
            ),
        });
    }
    if !failed_journal.is_empty() {
        recommendations.push(RecommendedAction {
            command: "wingpv journal --state failed".to_string(),
            reason: format!(
                "直近の conflict / エラー {} 件の対処ヒントを確認（解消済み整理: wingpv journal --resolve-failed -n）",
                failed_journal.len()
            ),
        });
    }
    if !incomplete_journal.is_empty() {
        recommendations.push(RecommendedAction {
            command: "wingpv journal --recover -n".to_string(),
            reason: format!(
                "未完了ジャーナル {} 件を確認・安全解消（一覧: wingpv journal --incomplete）",
                incomplete_journal.len()
            ),
        });
    }
    let trash_summary = db.trash_summary(&chrono::Utc::now().to_rfc3339())?;
    if trash_summary.expired_count > 0 {
        recommendations.push(RecommendedAction {
            command: "wingpv trash --clean --expired -n".to_string(),
            reason: format!(
                "保持期限超過のゴミ箱ファイル {} 件（{}）を確認・完全削除",
                trash_summary.expired_count,
                human_bytes(trash_summary.expired_bytes)
            ),
        });
    }
    if recommendations.is_empty() {
        recommendations.push(RecommendedAction {
            command: "wingpv stats storage".to_string(),
            reason: "異常なし — ストレージ横断分布の詳細を見る".to_string(),
        });
    }

    Ok(CheckReport {
        db_path: cfg.general.db_path.to_string_lossy().into_owned(),
        total_assets: status.total_assets,
        total_contents: coverage.total_contents,
        total_bytes: coverage.total_bytes,
        backed_up_contents: coverage.backed_up_contents,
        backed_up_percent,
        backed_up_2plus_contents: coverage.backed_up_2plus_contents,
        backed_up_2plus_percent,
        unbacked_contents: coverage.unbacked_contents,
        unbacked_bytes: coverage.unbacked_bytes,
        unbacked_by_storage,
        missing_files: status.total_missing_files,
        recent_failed_journal: failed_journal.len(),
        incomplete_journal: incomplete_journal.len(),
        trash_count: trash_summary.trashed_count,
        trash_bytes: trash_summary.trashed_bytes,
        trash_expired_count: trash_summary.expired_count,
        trash_expired_bytes: trash_summary.expired_bytes,
        storages,
        recommendations,
    })
}

pub fn cmd_check(
    config_path: &Path,
    details: bool,
    no_cache: bool,
    quiet: bool,
    lang: UiLang,
    format: OutputFormat,
) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    if !cfg.general.db_path.exists() {
        if lang == UiLang::Ja {
            anyhow::bail!(
                "データベースが見つかりません: {}（まず `wingpv setup` または `wingpv db init` を実行してください）",
                cfg.general.db_path.display()
            );
        } else {
            anyhow::bail!(
                "Database does not exist: {} (run `wingpv setup` or `wingpv db init` first)",
                cfg.general.db_path.display()
            );
        }
    }
    let db = Database::open_read_only(&cfg.general.db_path)?.with_host(&cfg.host.id);
    let report = build_check_report_with_options(&cfg, &db, no_cache, quiet, lang)?;

    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&report)?),
        OutputFormat::Jsonl => println!("{}", serde_json::to_string(&report)?),
        OutputFormat::Text => {
            if lang == UiLang::Ja {
                println!("WING PhotoVault ヘルスチェック  (DB: {})", report.db_path);
                println!(
                    "総アセット: {} / ユニークコンテンツ: {} ({})\n",
                    report.total_assets,
                    report.total_contents,
                    human_bytes(report.total_bytes)
                );
                println!("ストレージ");
            } else {
                println!("WING PhotoVault Health Check  (DB: {})", report.db_path);
                println!(
                    "Assets: {} / Unique contents: {} ({})\n",
                    report.total_assets,
                    report.total_contents,
                    human_bytes(report.total_bytes)
                );
                println!("Storages");
            }
            for s in &report.storages {
                let mark = if s.online { "OK" } else { "--" };
                let state = if s.online { "online " } else { "offline" };
                if details {
                    println!(
                        "  [{}] {:<18} {:<7} {} {:>8} files {:>10}  ({})",
                        mark,
                        s.storage_id,
                        s.tier,
                        state,
                        s.present_files,
                        human_bytes(s.present_bytes.max(0) as u64),
                        s.root_path
                    );
                } else {
                    println!(
                        "  [{}] {:<18} {:<7} {} {:>8} files {:>10}",
                        mark,
                        s.storage_id,
                        s.tier,
                        state,
                        s.present_files,
                        human_bytes(s.present_bytes.max(0) as u64),
                    );
                }
            }

            let breakdown: Vec<String> = report
                .unbacked_by_storage
                .iter()
                .take(if details { 20 } else { 4 })
                .map(|u| format!("{} {}", u.storage_id, u.contents))
                .collect();

            if lang == UiLang::Ja {
                println!("\nバックアップ状況");
                println!(
                    "  バックアップ済み   : {:>5.1}%  (2 つ以上の障害ドメイン: {:.1}%)",
                    report.backed_up_percent, report.backed_up_2plus_percent
                );
                if report.unbacked_contents == 0 {
                    println!("  未バックアップ     : 0 件（すべてバックアップ済み）");
                } else {
                    println!(
                        "  未バックアップ     : {} 件 / {}  ({})",
                        report.unbacked_contents,
                        human_bytes(report.unbacked_bytes),
                        breakdown.join(", ")
                    );
                }

                println!("\n注意が必要な項目");
                println!(
                    "  missing            : {} 件{}",
                    report.missing_files,
                    if report.missing_files > 0 {
                        "  -> wingpv find --presence missing"
                    } else {
                        ""
                    }
                );
                println!(
                    "  直近 failed/conflict: {} 件{}",
                    report.recent_failed_journal,
                    if report.recent_failed_journal > 0 {
                        "  -> wingpv journal --state failed"
                    } else {
                        ""
                    }
                );
                println!(
                    "  未完了ジャーナル   : {} 件{}",
                    report.incomplete_journal,
                    if report.incomplete_journal > 0 {
                        "  -> wingpv journal --incomplete"
                    } else {
                        ""
                    }
                );
                if report.trash_count > 0 || report.trash_expired_count > 0 {
                    let exp_note = if report.trash_expired_count > 0 {
                        format!(
                            "（うち保持期限超過 {} 件 / {} -> wingpv trash --clean --expired -n）",
                            report.trash_expired_count,
                            human_bytes(report.trash_expired_bytes)
                        )
                    } else {
                        "  -> wingpv trash".to_string()
                    };
                    println!(
                        "  ゴミ箱 (trash)     : {} 件 ({}){}",
                        report.trash_count,
                        human_bytes(report.trash_bytes),
                        exp_note
                    );
                }

                println!("\nおすすめの次の操作");
            } else {
                println!("\nBackup Coverage");
                println!(
                    "  Backed up          : {:>5.1}%  (2+ failure domains: {:.1}%)",
                    report.backed_up_percent, report.backed_up_2plus_percent
                );
                if report.unbacked_contents == 0 {
                    println!("  Unbacked           : 0 (all backed up)");
                } else {
                    println!(
                        "  Unbacked           : {} files / {}  ({})",
                        report.unbacked_contents,
                        human_bytes(report.unbacked_bytes),
                        breakdown.join(", ")
                    );
                }

                println!("\nAttention Items");
                println!(
                    "  missing            : {}{}",
                    report.missing_files,
                    if report.missing_files > 0 {
                        "  -> wingpv find --presence missing"
                    } else {
                        ""
                    }
                );
                println!(
                    "  recent failed      : {}{}",
                    report.recent_failed_journal,
                    if report.recent_failed_journal > 0 {
                        "  -> wingpv journal --state failed"
                    } else {
                        ""
                    }
                );
                println!(
                    "  incomplete journal : {}{}",
                    report.incomplete_journal,
                    if report.incomplete_journal > 0 {
                        "  -> wingpv journal --incomplete"
                    } else {
                        ""
                    }
                );

                println!("\nRecommended Next Actions");
            }

            for (i, rec) in report.recommendations.iter().enumerate() {
                println!("  {}. {:<32} {}", i + 1, rec.command, rec.reason);
            }
        }
    }
    Ok(())
}

/// Auto-select the best online writable local storage for `wingpv import`
/// (preferring `hot` > `warm` > `archive`, then highest `effective_priority()`).
pub fn select_default_import_target(cfg: &Config) -> Option<&StorageConfig> {
    let mut candidates: Vec<&StorageConfig> = cfg
        .storages
        .iter()
        .filter(|s| {
            s.allows_mutation()
                && matches!(
                    s.tier,
                    StorageTier::Hot | StorageTier::Warm | StorageTier::Archive | StorageTier::Inbox
                )
                && s.root.is_dir()
        })
        .collect();
    candidates.sort_by(|a, b| {
        let tier_rank = |t: StorageTier| match t {
            StorageTier::Hot => 0,
            StorageTier::Warm => 1,
            StorageTier::Inbox => 2,
            StorageTier::Archive => 3,
            _ => 4,
        };
        tier_rank(a.tier)
            .cmp(&tier_rank(b.tier))
            .then_with(|| b.effective_priority().cmp(&a.effective_priority()))
            .then_with(|| a.id.cmp(&b.id))
    });
    candidates.into_iter().next()
}
