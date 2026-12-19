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
