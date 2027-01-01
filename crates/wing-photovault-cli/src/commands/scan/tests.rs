use super::*;

#[test]
fn should_run_reconcile_scan_skips_when_truncated_or_deadline_reached() {
    assert!(should_run_reconcile_scan(false, false, false));
    assert!(!should_run_reconcile_scan(true, false, false));
    assert!(!should_run_reconcile_scan(false, true, false));
    assert!(!should_run_reconcile_scan(false, false, true));
    assert!(!should_run_reconcile_scan(true, true, true));
}

#[test]
fn pause_gate_stop_never_loses_wakeup_under_contention() {
    let workers = 4;
    for _ in 0..250 {
        let gate = Arc::new(PauseGate::new());
        let barrier = Arc::new(std::sync::Barrier::new(workers + 1));
        gate.pause();

        let (done_tx, done_rx) = mpsc::channel();
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                let g = Arc::clone(&gate);
                let b = Arc::clone(&barrier);
                let tx = done_tx.clone();
                thread::spawn(move || {
                    b.wait();
                    let res = g.wait_if_paused();
                    let _ = tx.send(res);
                })
            })
            .collect();
        drop(done_tx);

        barrier.wait();
        gate.stop();

        for i in 0..workers {
            let res = done_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap_or_else(|err| panic!("worker {i} missed stop notification: {err}"));
            assert!(!res, "stopped PauseGate must return false");
        }
        for h in handles {
            h.join().expect("worker thread join");
        }
    }
}
