use super::*;

#[test]
fn job_card_actions_match_cli_state_machine_and_resumability() {
    let running_resumable = job_card_actions("running", true);
    assert!(running_resumable.can_pause);
    assert!(running_resumable.can_cancel);
    assert!(!running_resumable.can_resume);
    assert!(!running_resumable.show_interrupted_recovery_hint);
    assert!(!running_resumable.show_non_resumable_hint);

    let running_non = job_card_actions("running", false);
    assert!(running_non.can_pause);
    assert!(running_non.can_cancel);
    assert!(running_non.show_non_resumable_hint);

    let pausing = job_card_actions("pausing", true);
    assert!(!pausing.can_pause);
    assert!(pausing.can_cancel);
    assert!(!pausing.can_resume);

    let queued = job_card_actions("queued", true);
    assert!(!queued.can_pause);
    assert!(queued.can_cancel);
    assert!(!queued.can_resume);

    for st in ["paused", "blocked"] {
        let ok = job_card_actions(st, true);
        assert!(!ok.can_pause);
        assert!(ok.can_cancel);
        assert!(ok.can_resume);
        assert!(!ok.show_non_resumable_hint);

        let no = job_card_actions(st, false);
        assert!(!no.can_pause);
        assert!(no.can_cancel);
        assert!(!no.can_resume);
        assert!(no.show_non_resumable_hint);
    }

    let interrupted = job_card_actions("interrupted", true);
    assert!(!interrupted.can_pause);
    assert!(!interrupted.can_cancel);
    assert!(!interrupted.can_resume);
    assert!(interrupted.show_interrupted_recovery_hint);

    for st in ["cancelling", "recovering", "completed", "failed", "cancelled"] {
        let none = job_card_actions(st, true);
        assert!(!none.can_pause);
        assert!(!none.can_cancel);
        assert!(!none.can_resume);
        assert!(!none.show_interrupted_recovery_hint);
        assert!(!none.show_non_resumable_hint);
    }
}
