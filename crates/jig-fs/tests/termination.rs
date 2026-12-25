//! The wait for the signal that stops the server. A process of its own: it signals itself.

use std::sync::mpsc;
use std::time::Duration;

#[test]
fn the_wait_ends_with_the_signal_and_not_before() {
    jig_fs::catch_termination().unwrap();
    let (woke, woken) = mpsc::channel();
    std::thread::spawn(move || {
        jig_fs::wait_for_termination();
        let _ = woke.send(());
    });
    assert!(woken.recv_timeout(Duration::from_millis(200)).is_err());
    let sent = std::process::Command::new("kill")
        .args(["-HUP", &std::process::id().to_string()])
        .status()
        .unwrap();
    assert!(sent.success());
    woken.recv_timeout(Duration::from_secs(10)).unwrap();
}
