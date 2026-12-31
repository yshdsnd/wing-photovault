use super::*;
use tempfile::tempdir;

#[test]
fn parse_duration_spec_accepts_valid_and_rejects_invalid() {
    assert_eq!(parse_duration_spec("120").unwrap(), Duration::from_secs(120));
    assert_eq!(parse_duration_spec("30s").unwrap(), Duration::from_secs(30));
    assert_eq!(parse_duration_spec("15m").unwrap(), Duration::from_secs(900));
    assert_eq!(parse_duration_spec("2h").unwrap(), Duration::from_secs(7200));
    assert_eq!(
        parse_duration_spec("1h30m").unwrap(),
        Duration::from_secs(5400)
    );
    assert_eq!(
        parse_duration_spec("1h 2m 3s").unwrap(),
        Duration::from_secs(3723)
    );

    assert!(parse_duration_spec("").is_err());
    assert!(parse_duration_spec("0").is_err());
    assert!(parse_duration_spec("0s").is_err());
    assert!(parse_duration_spec("0h0m").is_err());
    assert!(parse_duration_spec("-5s").is_err());
    assert!(parse_duration_spec("10d").is_err());
    assert!(parse_duration_spec("m").is_err());
    assert!(parse_duration_spec("1h30").is_err());
    assert!(parse_duration_spec("999999999999999999999h").is_err());
}

#[test]
fn evaluate_ac_power_gate_enforces_fail_closed() {
    assert!(evaluate_ac_power_gate(&PowerSourceState::AcOnline).is_ok());

    let (code_bat, _) = evaluate_ac_power_gate(&PowerSourceState::OnBattery).unwrap_err();
    assert_eq!(code_bat, "ON_BATTERY");

    let (code_unk, msg_unk) =
        evaluate_ac_power_gate(&PowerSourceState::Unknown("no sensor".into())).unwrap_err();
    assert_eq!(code_unk, "POWER_STATE_UNKNOWN");
    assert!(msg_unk.contains("no sensor"));
}

#[test]
fn platform_power_parsers_cover_all_os_formats() {
    // Windows WMI BatteryStatus
    assert_eq!(parse_windows_battery_statuses(""), PowerSourceState::AcOnline);
    assert_eq!(
        parse_windows_battery_statuses("2\r\n"),
        PowerSourceState::AcOnline
    );
    assert_eq!(
        parse_windows_battery_statuses("1,6"),
        PowerSourceState::AcOnline
    );
    assert_eq!(
        parse_windows_battery_statuses("1"),
        PowerSourceState::OnBattery
    );
    assert!(matches!(
        parse_windows_battery_statuses("99"),
        PowerSourceState::Unknown(_)
    ));

    // macOS pmset
    assert_eq!(
        parse_macos_pmset_batt("Now drawing from 'AC Power'\n -InternalBattery-0"),
        PowerSourceState::AcOnline
    );
    assert_eq!(
        parse_macos_pmset_batt("Now drawing from 'Battery Power'\n -InternalBattery-0"),
        PowerSourceState::OnBattery
    );
    assert!(matches!(
        parse_macos_pmset_batt("unexpected output"),
        PowerSourceState::Unknown(_)
    ));

    // Linux /sys/class/power_supply
    let dir = tempdir().unwrap();
    assert_eq!(
        parse_linux_power_supply_dir(dir.path()),
        PowerSourceState::AcOnline
    );
    let ac = dir.path().join("AC");
    std::fs::create_dir_all(&ac).unwrap();
    std::fs::write(ac.join("type"), "Mains\n").unwrap();
    std::fs::write(ac.join("online"), "0\n").unwrap();
    let bat = dir.path().join("BAT0");
    std::fs::create_dir_all(&bat).unwrap();
    std::fs::write(bat.join("type"), "Battery\n").unwrap();
    std::fs::write(bat.join("status"), "Discharging\n").unwrap();
    assert_eq!(
        parse_linux_power_supply_dir(dir.path()),
        PowerSourceState::OnBattery
    );
    std::fs::write(ac.join("online"), "1\n").unwrap();
    assert_eq!(
        parse_linux_power_supply_dir(dir.path()),
        PowerSourceState::AcOnline
    );

    // FreeBSD sysctl
    assert_eq!(parse_freebsd_acline("1\n"), PowerSourceState::AcOnline);
    assert_eq!(parse_freebsd_acline("0\n"), PowerSourceState::OnBattery);
    assert!(matches!(
        parse_freebsd_acline("?"),
        PowerSourceState::Unknown(_)
    ));
}
