//! Language selection and localized clap help for basic and expert commands.

use std::path::PathBuf;

use wing_photovault_core::config::{Config, UiLang};
use wing_photovault_core::platform::resolve_default_config_path;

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
            ns = ns.mut_subcommands(|leaf| {
                let leaf_key = format!("{} {}", nested_key, leaf.get_name());
                let mut ls = if let Some(text) = localized_subcommand_about(&leaf_key, lang) {
                    leaf.about(text)
                } else {
                    leaf
                };
                ls = ls.mut_args(|arg| {
                    let id = arg.get_id().as_str().to_string();
                    if let Some(h) = localized_subcommand_arg_help(&leaf_key, &id, lang)
                        .or_else(|| localized_subcommand_arg_help(&nested_key, &id, lang))
                        .or_else(|| localized_subcommand_arg_help(&name, &id, lang))
                    {
                        arg.help(h)
                    } else {
                        arg
                    }
                });
                ls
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
        ("mini_ui_protocol", UiLang::Ja) => Some("Mini UI の通信仕様を指定する"),
        ("adopt_job_id", UiLang::Ja) => Some("内部ワーカー用: jobs.db 上の既存 queued ジョブを引き継ぐ"),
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
        ("background", UiLang::Ja) => Some("対象コマンドをバックグラウンドジョブとして投入（job_id を返却、-n と併用不可）"),
        ("background", UiLang::En) => Some("Submit eligible command to run in the background (returns job_id; incompatible with -n)"),
        ("foreground", UiLang::Ja) => Some("[jobs].default_background 設定時でもフォアグラウンド実行を強制"),
        ("foreground", UiLang::En) => Some("Force foreground execution even when [jobs].default_background is true"),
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
        ("backup", "ac_power_only", UiLang::Ja) => Some("AC 電源接続時のみ実行（バッテリー駆動・状態不明時は Fail Closed で保留）"),
        ("backup", "ac_power_only", UiLang::En) => Some("Require AC power (Fail Closed on battery or unknown power state)"),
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
        ("scan", "max_duration", UiLang::Ja) => Some("時間バジェット上限（例: `30s`, `15m`, `1h30m`。超過時は missing 判定をスキップして安全終了）"),
        ("scan", "max_duration", UiLang::En) => Some("Stop scanning cleanly after this time budget (skips missing marking)"),
        ("scan", "ac_power_only", UiLang::Ja) => Some("AC 電源接続時のみ実行（バッテリー駆動・状態不明時は Fail Closed で保留）"),
        ("scan", "ac_power_only", UiLang::En) => Some("Require AC power (Fail Closed on battery or unknown power state)"),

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
        ("manifest emit", "wait_cache_ack", UiLang::Ja) => Some("EOF センチネル送信後に標準入力で `ACK` を受信した場合のみ `--state-cache` を保存"),
        ("manifest emit", "wait_cache_ack", UiLang::En) => Some("Emit EOF sentinel and wait for `ACK` on stdin before saving `--state-cache`"),

        // manifest import
        ("manifest import", "input", UiLang::Ja) => Some("取り込む JSONL マニフェストファイルのパス（`-` で標準入力）"),
        ("manifest import", "storage", UiLang::Ja) => Some("マニフェスト内の storage_id を設定済みストレージ ID で上書き"),

        // manifest remote-scan
        ("manifest remote-scan", "storage", UiLang::Ja) => Some("`[[storages]].remote_scan` を設定済みのストレージ ID"),
        ("manifest remote-scan", "storage", UiLang::En) => Some("Configured storage ID with `[[storages]].remote_scan` settings"),
        ("manifest remote-scan", "dry_run", UiLang::Ja) => Some("SSH 接続や DB 変更を行わず、実行予定の強化 SSH コマンドのみ表示"),
        ("manifest remote-scan", "dry_run", UiLang::En) => Some("Preview hardened SSH command without connecting or modifying the database"),
        ("manifest remote-scan", "max_files", UiLang::Ja) => Some("リモート側スキャンの `--max-files` を上書き"),
        ("manifest remote-scan", "max_files", UiLang::En) => Some("Override `--max-files` on the remote scanner"),
        ("manifest remote-scan", "changed_since", UiLang::Ja) => Some("リモート側スキャンの `--changed-since` を上書き（例: `24h` / `7d` / `2026-12-01`）"),
        ("manifest remote-scan", "changed_since", UiLang::En) => Some("Override `--changed-since` on the remote scanner"),
        ("manifest remote-scan", "cooldown_every", UiLang::Ja) => Some("リモート側スキャンの `--cooldown-every` を上書き"),
        ("manifest remote-scan", "cooldown_every", UiLang::En) => Some("Override `--cooldown-every` on the remote scanner"),
        ("manifest remote-scan", "cooldown_secs", UiLang::Ja) => Some("リモート側スキャンの `--cooldown-secs` を上書き"),
        ("manifest remote-scan", "cooldown_secs", UiLang::En) => Some("Override `--cooldown-secs` on the remote scanner"),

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
        ("verify", "max_duration", UiLang::Ja) => Some("時間バジェット上限（例: `30s`, `15m`, `1h30m`。超過時は安全終了し次回残分から継続）"),
        ("verify", "max_duration", UiLang::En) => Some("Stop verifying cleanly after this time budget"),
        ("verify", "ac_power_only", UiLang::Ja) => Some("AC 電源接続時のみ実行（バッテリー駆動・状態不明時は Fail Closed で保留）"),
        ("verify", "ac_power_only", UiLang::En) => Some("Require AC power (Fail Closed on battery or unknown power state)"),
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
        ("missing", "status", UiLang::Ja) => Some("状態で絞り込み（known, unverified, lost, eligible, protected）。カンマ区切り・複数指定可。いずれかに一致する行を表示・整理"),
        ("missing", "include_unverified", UiLang::Ja) => Some("別コピーの確認が不十分な行も対象にする（保管履歴・処理中の保護は維持）"),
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

        // jobs
        ("jobs", "all", UiLang::Ja) => Some("完了・キャンセル・失敗済みのジョブも含めて一覧表示"),
        ("jobs", "all_catalogs", UiLang::Ja) => Some("同じ jobs.db 内の他カタログのジョブも含めて表示（既定: 現在のカタログのみ）"),
        ("jobs", "state", UiLang::Ja) => Some("ジョブ状態で絞り込み（カンマ区切りまたは複数回指定可、例: `running,paused`）"),
        ("jobs", "limit", UiLang::Ja) => Some("最大表示件数（0 で全件）"),
        ("jobs", "detect_interrupted", UiLang::Ja) => Some("現在カタログ・ホストの試行ロックを検査し、異常終了した実行中ジョブを `interrupted` へ更新してから一覧表示"),
        ("jobs", "resume_interrupted", UiLang::Ja) => Some("`op_group_id` 単位の未完了ジャーナルを安全に復旧し、再開可能な中断ジョブを再キュー投入"),
        ("jobs", "dry_run", UiLang::Ja) => Some("jobs.db やカタログ DB を変更せずに `--resume-interrupted` の判定結果のみプレビュー"),
        ("jobs", "no_dispatch", UiLang::Ja) => Some("`--resume-interrupted` 時にディスパッチャーや daemon を起動せず再キュー投入のみ実施"),
        ("jobs show", "job_id", UiLang::Ja) => Some("詳細を表示するジョブ ID"),
        ("jobs follow", "job_id", UiLang::Ja) => Some("進捗・状態変化を追従するジョブ ID"),
        ("jobs follow", "interval_ms", UiLang::Ja) => Some("ポーリング間隔（ミリ秒、50〜10000）"),
        ("jobs pause", "job_id", UiLang::Ja) => Some("一時停止を要求するジョブ ID"),
        ("jobs resume", "job_id", UiLang::Ja) => Some("再開（再キュー投入）するジョブ ID"),
        ("jobs cancel", "job_id", UiLang::Ja) => Some("キャンセルを要求するジョブ ID"),
        ("jobs purge", "older_than_days", UiLang::Ja) => Some("指定日数より前に完了・キャンセルされたジョブを削除（既定: `[jobs].retention_days`）"),
        ("jobs purge", "keep", UiLang::Ja) => Some("直近の完了・キャンセル済みジョブを最低 N 件残す（既定: `[jobs].keep_recent`）"),
        ("jobs purge", "all_catalogs", UiLang::Ja) => Some("同じ jobs.db 内の他カタログの完了・キャンセル済みジョブも削除対象に含める（既定: 現在のカタログのみ）"),
        ("jobs purge", "dry_run", UiLang::Ja) => Some("jobs.db を変更せずに削除対象件数のみプレビュー"),
        ("jobs run", "once", UiLang::Ja) => Some("キュー全体を消化せず 1 tick 分のみスケジュール実行"),
        ("jobs run", "interval_ms", UiLang::Ja) => Some("実行中ワーカーの監視ポーリング間隔（ミリ秒、50〜5000）"),
        ("daemon run", "interval_ms", UiLang::Ja) => Some("稼働中のスケジュール監視間隔（ミリ秒、50〜5000）"),
        ("daemon run", "idle_interval_ms", UiLang::Ja) => Some("アイドル時の低負荷待機間隔（ミリ秒、100〜30000）"),
        ("daemon run", "idle_exit_secs", UiLang::Ja) => Some("購読者なし・アイドル継続 N 秒後に自動終了（0 = 常駐継続）"),
        ("daemon run", "resume_interrupted", UiLang::Ja) => Some("起動・ディスパッチ開始前に再開可能な中断ジョブを安全に復旧・再キュー投入"),
        ("daemon stop", "timeout_ms", UiLang::Ja) => Some("停止完了を待機する最大時間（ミリ秒）"),
        ("daemon autostart status", "entry_id", UiLang::Ja) => Some("設定ファイル消失時などに対象の entry_id を直接指定して確認"),
        ("daemon autostart install", "dry_run", UiLang::Ja) => Some("OS 設定を変更せず登録予定の内容をプレビュー"),
        ("daemon autostart install", "no_resume_interrupted", UiLang::Ja) => Some("ログオン時起動コマンドから `--resume-interrupted` を外す"),
        ("daemon autostart uninstall", "dry_run", UiLang::Ja) => Some("OS 設定を変更せず削除対象をプレビュー"),
        ("daemon autostart uninstall", "entry_id", UiLang::Ja) => Some("設定ファイル消失・破損時に対象の entry_id を直接指定して削除"),
        ("schedule tick", "dry_run", UiLang::Ja) => Some("jobs.db を変更せずに投入予定の定期タスクのみプレビュー"),
        ("schedule tick", "no_dispatch", UiLang::Ja) => Some("常駐マネージャーへの通知や単独ディスパッチャ起動を行わずキュー投入のみ行う"),
        ("schedule reset", "task_id", UiLang::Ja) => Some("`[[schedule.tasks]].id` で定義された対象タスク ID"),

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
        ("manifest remote-scan", UiLang::Ja) => Some("SSH 経由で NAS ローカルスキャンを起動し JSONL をストリーミング取込"),
        ("manifest remote-scan", UiLang::En) => Some("Run NAS local manifest scan over hardened SSH and import streamed JSONL"),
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
        ("jobs", UiLang::Ja) => Some("[上級] ジョブ台帳（jobs.db）の一覧・詳細・追従・一時停止・再開・キャンセル・履歴整理"),
        ("jobs", UiLang::En) => Some("[expert] Inspect, monitor, and control jobs recorded in jobs.db"),
        ("jobs show", UiLang::Ja) => Some("指定ジョブの詳細・リソース宣言・試行履歴を表示"),
        ("jobs show", UiLang::En) => Some("Show detailed status, resources, and attempt history for a job"),
        ("jobs follow", UiLang::Ja) => Some("ジョブの状態と進捗変化を終了・停止までリアルタイム追従表示"),
        ("jobs follow", UiLang::En) => Some("Follow a job's state and progress updates until it pauses, blocks, or finishes"),
        ("jobs pause", UiLang::Ja) => Some("実行中ジョブへ安全なバッチ境界での一時停止を要求"),
        ("jobs pause", UiLang::En) => Some("Request a cooperative pause at the next safe batch boundary"),
        ("jobs resume", UiLang::Ja) => Some("`paused` / `blocked` のジョブを `queued` へ戻して再開可能にする"),
        ("jobs resume", UiLang::En) => Some("Re-queue a paused or blocked job so it can be resumed"),
        ("jobs cancel", UiLang::Ja) => Some("待機中・実行中・一時停止中・保留中ジョブのキャンセルを要求"),
        ("jobs cancel", UiLang::En) => Some("Request cancellation of a queued, running, pausing, paused, or blocked job"),
        ("jobs purge", UiLang::Ja) => Some("古い完了・キャンセル済みジョブ履歴を安全に整理（`failed`/`blocked` は保護）"),
        ("jobs purge", UiLang::En) => Some("Purge old completed/cancelled job records (never purges failed or blocked)"),
        ("jobs run", UiLang::Ja) => Some("優先度・同時実行上限・デバイス/io_group 調停に従って待機ジョブをディスパッチ実行"),
        ("jobs run", UiLang::En) => Some("Dispatch queued jobs according to priority, concurrency, and device/io_group rules"),
        ("daemon", UiLang::Ja) => Some("[上級] 常駐ジョブマネージャー（二重起動防止・低負荷待機・ローカル IPC）"),
        ("daemon", UiLang::En) => Some("[expert] Resident job manager with single-instance guard and Local IPC"),
        ("daemon run", UiLang::Ja) => Some("常駐ジョブマネージャーを起動し、キュー実行とローカル IPC 配信を行う"),
        ("daemon run", UiLang::En) => Some("Run the resident job manager loop with single-instance lock and Local IPC"),
        ("daemon status", UiLang::Ja) => Some("ローカル IPC 経由で常駐マネージャーの稼働状況を確認"),
        ("daemon status", UiLang::En) => Some("Query the running daemon status over Local IPC"),
        ("daemon stop", UiLang::Ja) => Some("ローカル IPC 経由で常駐マネージャーへ安全な停止を要求"),
        ("daemon stop", UiLang::En) => Some("Request graceful shutdown of the running daemon over Local IPC"),
        ("daemon watch", UiLang::Ja) => Some("ローカル IPC でジョブスナップショットと差分イベントを購読表示"),
        ("daemon watch", UiLang::En) => Some("Subscribe to daemon snapshot and live delta job events over Local IPC"),
        ("daemon autostart", UiLang::Ja) => Some("現在の設定向けの OS ログオン時自動起動を管理"),
        ("daemon autostart", UiLang::En) => Some("Manage per-user OS logon autostart for `wingpv daemon run`"),
        ("daemon autostart status", UiLang::Ja) => Some("OS ログオン時自動起動の登録状態を確認"),
        ("daemon autostart status", UiLang::En) => Some("Show whether OS logon autostart is installed for this config"),
        ("daemon autostart install", UiLang::Ja) => Some("OS ログオン時自動起動を登録（既定で `--resume-interrupted` 付き）"),
        ("daemon autostart install", UiLang::En) => Some("Register per-user OS logon autostart (`wingpv daemon run --resume-interrupted`)"),
        ("daemon autostart uninstall", UiLang::Ja) => Some("OS ログオン時自動起動の登録を削除"),
        ("daemon autostart uninstall", UiLang::En) => Some("Remove per-user OS logon autostart for this config"),
        ("schedule", UiLang::Ja) => Some("[上級] `[schedule]` で定義した定期実行タスクの確認・評価・失敗回数リセット"),
        ("schedule", UiLang::En) => Some("[expert] Inspect and trigger periodic scheduled tasks defined in `[schedule]`"),
        ("schedule status", UiLang::Ja) => Some("定期実行タスクの設定と実行履歴・次回予定を表示（読み取り専用）"),
        ("schedule status", UiLang::En) => Some("Show configured periodic tasks and their persisted run state (read-only)"),
        ("schedule tick", UiLang::Ja) => Some("期限到来の定期タスクを評価し、各タスク最大 1 件をキュー投入"),
        ("schedule tick", UiLang::En) => Some("Evaluate due periodic tasks and enqueue at most one job per task"),
        ("schedule reset", UiLang::Ja) => Some("連続失敗により停止した定期タスクの失敗カウンタを 0 にリセット"),
        ("schedule reset", UiLang::En) => Some("Reset consecutive failure count for a scheduled task"),
        _ => None,
    }
}
