//! Interactive line input, menu choices and confirmation.

use std::io::{self, IsTerminal, Write};

use anyhow::Result;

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

pub(super) fn prompt_line(prompt: &str, default: Option<&str>) -> Result<String> {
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

pub(super) fn prompt_choice(prompt: &str, max: usize, default: Option<usize>) -> Result<usize> {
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
