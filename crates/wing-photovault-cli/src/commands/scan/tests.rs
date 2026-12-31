use super::*;

#[test]
fn should_run_reconcile_scan_skips_when_truncated_or_deadline_reached() {
    assert!(should_run_reconcile_scan(false, false, false));
    assert!(!should_run_reconcile_scan(true, false, false));
    assert!(!should_run_reconcile_scan(false, true, false));
    assert!(!should_run_reconcile_scan(false, false, true));
    assert!(!should_run_reconcile_scan(true, true, true));
}
