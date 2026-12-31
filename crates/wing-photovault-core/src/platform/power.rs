//! Duration budget parsing (`--max-duration`) and cross-platform AC power detection
//! (`--ac-power-only`).
//!
//! Strictly safe Rust (`#![forbid(unsafe_code)]`, inherited from crate root), argument arrays
//! only (no shell string concatenation), and Fail Closed on unknown power state.

#[cfg(test)]
mod tests;

#[cfg(any(target_os = "linux", test))]
use std::fs;
#[cfg(any(target_os = "linux", test))]
use std::path::Path;
use std::time::Duration;

/// Maximum supported duration budget (1 year) to prevent `Instant::now() + d` overflow across
/// all target platforms.
const MAX_DURATION_SECS: u64 = 365 * 24 * 3600;

fn finalize_duration(raw: &str, total_secs: u64) -> Result<Duration, String> {
    if total_secs == 0 {
        return Err("duration must be greater than zero".to_string());
    }
    let dur = Duration::from_secs(total_secs);
    if total_secs > MAX_DURATION_SECS || std::time::Instant::now().checked_add(dur).is_none() {
        return Err(format!(
            "duration exceeds supported maximum or overflows system clock: '{raw}'"
        ));
    }
    Ok(dur)
}

/// Parse a positive duration specification such as `"30s"`, `"15m"`, `"2h"`, `"1h30m"`,
/// `"90m30s"`, or plain integer seconds `"120"`.
///
/// Rejects empty strings, zero durations, negative values, unknown units, `u64` overflow, and
/// durations exceeding the supported maximum or overflowing `Instant`.
pub fn parse_duration_spec(raw: &str) -> Result<Duration, String> {
    parse_duration_inner(raw, false)
}

/// Parse a positive periodic schedule interval such as `"30m"`, `"6h"`, `"1d"`, `"7d"`,
/// `"1d12h"`, or plain integer seconds `"3600"`.
///
/// Supports `s`, `m`, `h`, and `d` (`86_400s`), while rejecting empty strings, zero durations,
/// negative values, unknown units, overflow, and intervals above 365 days.
pub fn parse_schedule_interval(raw: &str) -> Result<Duration, String> {
    parse_duration_inner(raw, true)
}

fn parse_duration_inner(raw: &str, allow_days: bool) -> Result<Duration, String> {
    let supported = if allow_days { "s, m, h, d" } else { "s, m, h" };
    let s = raw.trim();
    if s.is_empty() {
        return Err("duration must not be empty (examples: 30s, 15m, 2h, 1h30m)".to_string());
    }
    if s.starts_with('-') {
        return Err(format!("duration must be positive: '{raw}'"));
    }

    // Plain integer seconds (e.g. "120")
    if s.chars().all(|c| c.is_ascii_digit()) {
        let secs = s
            .parse::<u64>()
            .map_err(|_| format!("duration overflows u64 seconds: '{raw}'"))?;
        return finalize_duration(raw, secs);
    }

    let mut total_secs: u64 = 0;
    let mut digits = String::new();
    for ch in s.chars() {
        if ch.is_ascii_digit() {
            digits.push(ch);
            continue;
        }
        if ch.is_ascii_whitespace() {
            continue;
        }
        if digits.is_empty() {
            return Err(format!(
                "invalid duration '{raw}': expected number before unit '{ch}' (supported: {supported})"
            ));
        }
        let val = digits
            .parse::<u64>()
            .map_err(|_| format!("duration overflows u64 seconds: '{raw}'"))?;
        digits.clear();
        let unit_secs: u64 = match ch {
            's' | 'S' => 1,
            'm' | 'M' => 60,
            'h' | 'H' => 3600,
            'd' | 'D' if allow_days => 86_400,
            other => {
                return Err(format!(
                    "unknown duration unit '{other}' in '{raw}' (supported: {supported})"
                ));
            }
        };
        let term = val
            .checked_mul(unit_secs)
            .ok_or_else(|| format!("duration overflows u64 seconds: '{raw}'"))?;
        total_secs = total_secs
            .checked_add(term)
            .ok_or_else(|| format!("duration overflows u64 seconds: '{raw}'"))?;
    }
    if !digits.is_empty() {
        return Err(format!(
            "missing unit suffix for trailing number '{digits}' in '{raw}' (supported: {supported})"
        ));
    }
    finalize_duration(raw, total_secs)
}

/// Detected host power source for `--ac-power-only` scheduling gates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PowerSourceState {
    AcOnline,
    OnBattery,
    Unknown(String),
}

/// Enforce the `--ac-power-only` Fail-Closed gate.
///
/// Returns `Err((error_code, message))` for `OnBattery` (`ON_BATTERY`) and `Unknown`
/// (`POWER_STATE_UNKNOWN`).
pub fn evaluate_ac_power_gate(state: &PowerSourceState) -> Result<(), (&'static str, String)> {
    match state {
        PowerSourceState::AcOnline => Ok(()),
        PowerSourceState::OnBattery => Err((
            "ON_BATTERY",
            "host is running on battery power (--ac-power-only)".to_string(),
        )),
        PowerSourceState::Unknown(reason) => Err((
            "POWER_STATE_UNKNOWN",
            format!("cannot confirm AC power (--ac-power-only, Fail Closed): {reason}"),
        )),
    }
}

/// Parse Windows WMI `Win32_Battery.BatteryStatus` query output.
///
/// - Explicit `NO_BATTERY` sentinel (successful query returning 0 instances) -> `AcOnline`.
/// - Empty output -> `Unknown` (Fail Closed; query failure must never pass as AC online).
/// - `2` (AC/Other), `6`/`7`/`8`/`9` (Charging) -> `AcOnline`.
/// - `1`, `3`, `4`, `5`, `11` (Discharging / battery states) -> `OnBattery`.
#[cfg(any(windows, test))]
pub fn parse_windows_battery_statuses(stdout: &str) -> PowerSourceState {
    let trimmed = stdout.trim();
    if trimmed.eq_ignore_ascii_case("NO_BATTERY") {
        return PowerSourceState::AcOnline;
    }
    if trimmed.is_empty() {
        return PowerSourceState::Unknown("empty power query output".to_string());
    }
    let mut saw_battery = false;
    let mut saw_ac = false;
    for tok in trimmed.split([',', '\r', '\n', ' ']).filter(|s| !s.is_empty()) {
        match tok.parse::<u32>() {
            Ok(2 | 6 | 7 | 8 | 9) => saw_ac = true,
            Ok(1 | 3 | 4 | 5 | 11) => saw_battery = true,
            Ok(other) => {
                return PowerSourceState::Unknown(format!("unrecognized Win32_Battery status {other}"));
            }
            Err(_) => {
                return PowerSourceState::Unknown(format!("unexpected battery status token '{tok}'"));
            }
        }
    }
    if saw_ac {
        PowerSourceState::AcOnline
    } else if saw_battery {
        PowerSourceState::OnBattery
    } else {
        PowerSourceState::Unknown(format!("no parseable battery status in '{trimmed}'"))
    }
}

/// Parse `pmset -g batt` output on macOS.
#[cfg(any(target_os = "macos", test))]
pub fn parse_macos_pmset_batt(stdout: &str) -> PowerSourceState {
    if stdout.contains("AC Power") {
        PowerSourceState::AcOnline
    } else if stdout.contains("Battery Power") {
        PowerSourceState::OnBattery
    } else {
        PowerSourceState::Unknown("pmset output did not report AC Power or Battery Power".to_string())
    }
}

/// Parse Linux `/sys/class/power_supply` directory contents.
#[cfg(any(target_os = "linux", test))]
pub fn parse_linux_power_supply_dir(dir: &Path) -> PowerSourceState {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(err) => {
            return PowerSourceState::Unknown(format!(
                "failed to read '{}': {err}",
                dir.display()
            ));
        }
    };
    let mut saw_battery = false;
    let mut mains_online = false;
    let mut mains_offline = false;
    let mut battery_discharging = false;
    let mut had_read_error: Option<String> = None;
    for entry_res in entries {
        let entry = match entry_res {
            Ok(e) => e,
            Err(err) => {
                if had_read_error.is_none() {
                    had_read_error = Some(format!(
                        "failed to enumerate '{}': {err}",
                        dir.display()
                    ));
                }
                continue;
            }
        };
        let p = entry.path();
        let kind = match fs::read_to_string(p.join("type")) {
            Ok(k) => k.trim().to_string(),
            Err(err) => {
                if had_read_error.is_none() {
                    had_read_error = Some(format!(
                        "failed to read '{}': {err}",
                        p.join("type").display()
                    ));
                }
                continue;
            }
        };
        if kind.eq_ignore_ascii_case("Mains") || kind.eq_ignore_ascii_case("AC") {
            match fs::read_to_string(p.join("online")) {
                Ok(online) => match online.trim() {
                    "1" => mains_online = true,
                    "0" => mains_offline = true,
                    other => {
                        if had_read_error.is_none() {
                            had_read_error = Some(format!(
                                "unexpected online value '{other}' in '{}'",
                                p.join("online").display()
                            ));
                        }
                    }
                },
                Err(err) => {
                    if had_read_error.is_none() {
                        had_read_error = Some(format!(
                            "failed to read '{}': {err}",
                            p.join("online").display()
                        ));
                    }
                }
            }
        } else if kind.eq_ignore_ascii_case("Battery") {
            saw_battery = true;
            match fs::read_to_string(p.join("status")) {
                Ok(status) => {
                    if status.trim().eq_ignore_ascii_case("Discharging") {
                        battery_discharging = true;
                    }
                }
                Err(err) => {
                    if had_read_error.is_none() {
                        had_read_error = Some(format!(
                            "failed to read '{}': {err}",
                            p.join("status").display()
                        ));
                    }
                }
            }
        }
    }
    if mains_online {
        PowerSourceState::AcOnline
    } else if saw_battery && (mains_offline || battery_discharging) {
        PowerSourceState::OnBattery
    } else if mains_offline {
        PowerSourceState::Unknown(
            "mains power supply reported offline without online AC source".to_string(),
        )
    } else if let Some(err) = had_read_error {
        PowerSourceState::Unknown(err)
    } else if !saw_battery {
        PowerSourceState::AcOnline
    } else {
        PowerSourceState::Unknown("battery detected without online mains status".to_string())
    }
}

/// Parse FreeBSD `sysctl -n hw.acpi.acline` output (`1` = AC, `0` = Battery).
#[cfg(any(all(unix, not(target_os = "macos"), not(target_os = "linux")), test))]
pub fn parse_freebsd_acline(stdout: &str) -> PowerSourceState {
    match stdout.trim() {
        "1" => PowerSourceState::AcOnline,
        "0" => PowerSourceState::OnBattery,
        other => PowerSourceState::Unknown(format!("unexpected hw.acpi.acline value '{other}'")),
    }
}

/// Detect the current host power source using least-privilege OS facilities.
pub fn detect_ac_power_state() -> PowerSourceState {
    #[cfg(windows)]
    {
        let out = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "try { $b = @(Get-CimInstance -ClassName Win32_Battery -ErrorAction Stop); if ($b.Count -eq 0) { [Console]::Out.WriteLine('NO_BATTERY') } else { [Console]::Out.WriteLine(($b | ForEach-Object { $_.BatteryStatus }) -join ',') } } catch { [Console]::Error.WriteLine($_.Exception.Message); exit 1 }",
            ])
            .output();
        match out {
            Ok(o) if o.status.success() => {
                parse_windows_battery_statuses(&String::from_utf8_lossy(&o.stdout))
            }
            Ok(o) => PowerSourceState::Unknown(format!(
                "power query exited with status {}",
                o.status
            )),
            Err(err) => PowerSourceState::Unknown(format!("failed to invoke power query: {err}")),
        }
    }

    #[cfg(target_os = "macos")]
    {
        match std::process::Command::new("pmset")
            .args(["-g", "batt"])
            .output()
        {
            Ok(o) if o.status.success() => {
                parse_macos_pmset_batt(&String::from_utf8_lossy(&o.stdout))
            }
            Ok(o) => PowerSourceState::Unknown(format!("pmset exited with status {}", o.status)),
            Err(err) => PowerSourceState::Unknown(format!("failed to invoke pmset: {err}")),
        }
    }

    #[cfg(target_os = "linux")]
    {
        parse_linux_power_supply_dir(Path::new("/sys/class/power_supply"))
    }

    #[cfg(all(unix, not(target_os = "macos"), not(target_os = "linux")))]
    {
        match std::process::Command::new("sysctl")
            .args(["-n", "hw.acpi.acline"])
            .output()
        {
            Ok(o) if o.status.success() => {
                parse_freebsd_acline(&String::from_utf8_lossy(&o.stdout))
            }
            Ok(o) => PowerSourceState::Unknown(format!("sysctl exited with status {}", o.status)),
            Err(err) => PowerSourceState::Unknown(format!("failed to invoke sysctl: {err}")),
        }
    }
}
