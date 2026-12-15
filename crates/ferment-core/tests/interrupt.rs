//! A signal during `interrupt::defer` waits for the step; outside it, the
//! process stops at once. Runs itself as the child process, so the signal
//! handling of the test harness is not involved.

use std::io::{BufRead as _, BufReader};
use std::os::unix::process::ExitStatusExt as _;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const CHILD: &str = "FERMENT_INTERRUPT_TEST_CHILD";

#[test]
fn a_signal_waits_for_the_step_then_stops_the_process() {
    if std::env::var_os(CHILD).is_some() {
        let deferred = ferment_core::interrupt::defer();
        println!("ready");
        std::thread::sleep(Duration::from_millis(500));
        drop(deferred);
        // Not reached: the signal stops the process when the step ends.
        std::thread::sleep(Duration::from_secs(10));
        std::process::exit(0);
    }
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "a_signal_waits_for_the_step_then_stops_the_process",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD, "1")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    assert!(lines.any(|line| line.is_ok_and(|line| line.contains("ready"))));
    let sent = Instant::now();
    let pid = rustix::process::Pid::from_child(&child);
    rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
    let status = child.wait().unwrap();
    let waited = sent.elapsed();
    assert_eq!(status.signal(), Some(libc::SIGTERM), "{status:?}");
    assert!(
        waited >= Duration::from_millis(300),
        "stopped mid-step after {waited:?}"
    );
    assert!(
        waited < Duration::from_secs(5),
        "did not stop after the step: {waited:?}"
    );
}
