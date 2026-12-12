//! Shared terminal UI helpers: ANSI styling, terminal size detection, and
//! Windows-native interactive paging (`Space` next page, `Enter` next line, `q` quit).
//!
//! Safety & automation guarantees:
//! - Automatically disables BOTH color and pager when stdout is piped/redirected
//!   (`!stdout().is_terminal()`), when `--format json|jsonl` is active, or when
//!   `--no-color` / `NO_COLOR` / `--no-pager` is set.
//! - Pager also requires `stdin().is_terminal()` so non-interactive scripts/CI never hang.
//! - Handles `BrokenPipe` cleanly when downstream pipes (`| Select-Object -First ...`, `| head`) close early.

use std::io::{self, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};

use console::{measure_text_width, Key, Style, Term};

use crate::cli::OutputFormat;

static COLOR_ENABLED: AtomicBool = AtomicBool::new(false);
static PAGER_ENABLED: AtomicBool = AtomicBool::new(false);

/// Initialize global terminal UI settings from CLI flags and actual TTY state.
pub(crate) fn init(format: OutputFormat, no_color: bool, no_pager: bool) {
    let stdout_tty = io::stdout().is_terminal();
    let stdin_tty = io::stdin().is_terminal();
    let (color, pager) = compute_ui_flags(
        format,
        no_color,
        no_pager,
        stdout_tty,
        stdin_tty,
        std::env::var_os("NO_COLOR").is_some(),
    );
    COLOR_ENABLED.store(color, Ordering::Relaxed);
    PAGER_ENABLED.store(pager, Ordering::Relaxed);
    console::set_colors_enabled(color);
    console::set_colors_enabled_stderr(color);
}

pub(crate) fn compute_ui_flags(
    format: OutputFormat,
    no_color: bool,
    no_pager: bool,
    stdout_tty: bool,
    stdin_tty: bool,
    env_no_color: bool,
) -> (bool, bool) {
    let text_mode = matches!(format, OutputFormat::Text);
    let color = text_mode && stdout_tty && !no_color && !env_no_color;
    let pager = text_mode && stdout_tty && stdin_tty && !no_pager;
    (color, pager)
}

pub(crate) fn color_enabled() -> bool {
    COLOR_ENABLED.load(Ordering::Relaxed)
}

pub(crate) fn pager_enabled() -> bool {
    PAGER_ENABLED.load(Ordering::Relaxed)
}

pub(crate) fn terminal_size() -> (usize, usize) {
    let (rows, cols) = Term::stdout().size();
    let h = if rows >= 8 { rows as usize } else { 24 };
    let w = if cols >= 40 { cols as usize } else { 100 };
    (h, w)
}

pub(crate) fn header(text: &str) -> String {
    if !color_enabled() {
        return text.to_string();
    }
    Style::new().cyan().bold().apply_to(text).to_string()
}

pub(crate) fn section(text: &str) -> String {
    if !color_enabled() {
        return text.to_string();
    }
    Style::new().bold().apply_to(text).to_string()
}

pub(crate) fn path(text: &str) -> String {
    if !color_enabled() {
        return text.to_string();
    }
    Style::new().bold().apply_to(text).to_string()
}

pub(crate) fn dim(text: &str) -> String {
    if !color_enabled() {
        return text.to_string();
    }
    Style::new().dim().apply_to(text).to_string()
}

pub(crate) fn accent(text: &str) -> String {
    if !color_enabled() {
        return text.to_string();
    }
    Style::new().cyan().apply_to(text).to_string()
}

pub(crate) fn ok(text: &str) -> String {
    if !color_enabled() {
        return text.to_string();
    }
    Style::new().green().bold().apply_to(text).to_string()
}

pub(crate) fn warn(text: &str) -> String {
    if !color_enabled() {
        return text.to_string();
    }
    Style::new().yellow().bold().apply_to(text).to_string()
}

pub(crate) fn err(text: &str) -> String {
    if !color_enabled() {
        return text.to_string();
    }
    Style::new().red().bold().apply_to(text).to_string()
}

/// Format a bracketed status badge `[label]` with semantic coloring when ANSI color is active.
pub(crate) fn badge(label: &str) -> String {
    badge_padded(label, 0)
}

/// Format a bracketed status badge `[label     ]` padded to `min_width` inside the brackets.
pub(crate) fn badge_padded(label: &str, min_width: usize) -> String {
    let inner = if min_width > 0 {
        format!("{label:<min_width$}")
    } else {
        label.to_string()
    };
    let bracketed = format!("[{inner}]");
    if !color_enabled() {
        return bracketed;
    }
    let lower = label.trim().to_ascii_lowercase();
    let style = if lower.contains("corrupt")
        || lower.contains("error")
        || lower.contains("failed")
        || lower.contains("conflict")
        || lower.contains("mismatch")
        || lower.contains("missing")
        || lower.contains("offline")
        || lower.contains("unreadable")
        || lower.contains("last-copy")
        || lower == "!"
    {
        Style::new().red().bold()
    } else if lower.starts_with("would")
        || lower.contains("skip")
        || lower.contains("warn")
        || lower.contains("dry-run")
        || lower == "src<bak"
        || lower == "src>=bak"
        || lower == "planned"
        || lower == "differing"
    {
        Style::new().yellow().bold()
    } else if lower == "ok"
        || lower == "copied"
        || lower == "restored"
        || lower == "deleted"
        || lower == "quarantined"
        || lower == "trashed"
        || lower == "moved"
        || lower == "resolved"
        || lower == "committed"
        || lower == "linked"
        || lower == "verified"
    {
        Style::new().green().bold()
    } else if lower == "keep" || lower == "protected" || lower == "backup" {
        Style::new().cyan().bold()
    } else if lower == "duplicate" || lower == "high" || lower == "medium" {
        Style::new().magenta().bold()
    } else {
        Style::new().bold()
    };
    style.apply_to(bracketed).to_string()
}

/// Interactive line-oriented pager that writes to stdout and prompts on stderr
/// whenever a full screen of lines has been emitted (only when `pager_enabled()`).
pub(crate) struct Pager {
    enabled: bool,
    term_width: usize,
    page_rows: usize,
    lines_since_pause: usize,
    aborted: bool,
}

impl Pager {
    pub(crate) fn new() -> Self {
        let enabled = pager_enabled();
        let (h, w) = if enabled {
            terminal_size()
        } else {
            (24, 100)
        };
        Self {
            enabled,
            term_width: w.max(40),
            page_rows: h.saturating_sub(2).max(5),
            lines_since_pause: 0,
            aborted: false,
        }
    }

    pub(crate) fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Emit one or more lines (splits on `\n`). Returns `Ok(false)` if the user pressed `q`
    /// or stdout's downstream pipe closed (`BrokenPipe`).
    pub(crate) fn line(&mut self, text: impl AsRef<str>) -> io::Result<bool> {
        if self.aborted {
            return Ok(false);
        }
        let raw = text.as_ref();
        let mut stdout = io::stdout().lock();
        for seg in raw.split('\n') {
            if self.enabled && self.lines_since_pause >= self.page_rows {
                drop(stdout);
                if !self.pause_screen()? {
                    self.aborted = true;
                    return Ok(false);
                }
                stdout = io::stdout().lock();
            }
            match writeln!(stdout, "{seg}") {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {
                    self.aborted = true;
                    return Ok(false);
                }
                Err(e) => return Err(e),
            }
            if self.enabled {
                let vis = measure_text_width(seg).max(1);
                let wrapped = vis.div_ceil(self.term_width);
                self.lines_since_pause += wrapped;
            }
        }
        Ok(true)
    }

    pub(crate) fn blank(&mut self) -> io::Result<bool> {
        self.line("")
    }

    fn pause_screen(&mut self) -> io::Result<bool> {
        let term = Term::stderr();
        let prompt = "-- Space: 次のページ | Enter: 1行進む | q: 終了 --";
        let styled = if color_enabled() {
            Style::new().reverse().apply_to(prompt).to_string()
        } else {
            prompt.to_string()
        };
        let _ = write!(io::stderr(), "{styled}");
        let _ = io::stderr().flush();

        let keep_going = loop {
            match term.read_key() {
                Ok(Key::Char(' ')) | Ok(Key::PageDown) | Ok(Key::Char('n')) => {
                    self.lines_since_pause = 0;
                    break true;
                }
                Ok(Key::Enter) | Ok(Key::ArrowDown) | Ok(Key::Char('j')) => {
                    self.lines_since_pause = self.page_rows.saturating_sub(1);
                    break true;
                }
                Ok(Key::Char('q')) | Ok(Key::Char('Q')) | Ok(Key::Escape) => {
                    break false;
                }
                Ok(_) => continue,
                Err(_) => break false,
            }
        };
        let _ = term.clear_line();
        let _ = write!(io::stderr(), "\r");
        let _ = io::stderr().flush();
        Ok(keep_going)
    }

    /// Prompt the user to fetch the next cursor page (used by `wingpv find`).
    /// Returns `Ok(true)` if the user wants to load the next page, `Ok(false)` to stop.
    pub(crate) fn prompt_next_cursor_page(&mut self, shown_total: usize) -> io::Result<bool> {
        if !self.enabled || self.aborted {
            return Ok(false);
        }
        let term = Term::stderr();
        let prompt = format!(
            "-- Space/Enter: 次のページを読み込む | q: 終了  (表示済み: {shown_total}件 / さらに結果あり) --"
        );
        let styled = if color_enabled() {
            Style::new().cyan().reverse().apply_to(&prompt).to_string()
        } else {
            prompt
        };
        let _ = write!(io::stderr(), "{styled}");
        let _ = io::stderr().flush();

        let load_next = loop {
            match term.read_key() {
                Ok(Key::Char(' '))
                | Ok(Key::Enter)
                | Ok(Key::PageDown)
                | Ok(Key::Char('n'))
                | Ok(Key::ArrowDown) => {
                    self.lines_since_pause = 0;
                    break true;
                }
                Ok(Key::Char('q')) | Ok(Key::Char('Q')) | Ok(Key::Escape) => {
                    break false;
                }
                Ok(_) => continue,
                Err(_) => break false,
            }
        };
        let _ = term.clear_line();
        let _ = write!(io::stderr(), "\r");
        let _ = io::stderr().flush();
        Ok(load_next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_ui_flags_auto_disables_for_pipes_json_and_explicit_flags() {
        // Interactive TTY + Text -> both ON
        assert_eq!(
            compute_ui_flags(OutputFormat::Text, false, false, true, true, false),
            (true, true)
        );
        // Piped/redirected stdout -> both OFF
        assert_eq!(
            compute_ui_flags(OutputFormat::Text, false, false, false, true, false),
            (false, false)
        );
        // Non-interactive stdin (e.g. redirected input) -> pager OFF, color ON
        assert_eq!(
            compute_ui_flags(OutputFormat::Text, false, false, true, false, false),
            (true, false)
        );
        // Batch formats (JSON / JSONL) -> both OFF even on TTY
        assert_eq!(
            compute_ui_flags(OutputFormat::Json, false, false, true, true, false),
            (false, false)
        );
        assert_eq!(
            compute_ui_flags(OutputFormat::Jsonl, false, false, true, true, false),
            (false, false)
        );
        // Explicit --no-color / NO_COLOR / --no-pager
        assert_eq!(
            compute_ui_flags(OutputFormat::Text, true, false, true, true, false),
            (false, true)
        );
        assert_eq!(
            compute_ui_flags(OutputFormat::Text, false, false, true, true, true),
            (false, true)
        );
        assert_eq!(
            compute_ui_flags(OutputFormat::Text, false, true, true, true, false),
            (true, false)
        );
    }
}
