use std::time::{Duration, Instant};

#[test]
fn a_supervisor_startup_error_reaches_the_service_log() {
    let state = tempfile::tempdir().unwrap();
    // Refuse the first write after the supervisor has initialized its log.
    std::fs::create_dir_all(state.path().join("host/service.pid")).unwrap();
    let mut service = std::process::Command::new(env!("CARGO_BIN_EXE_deck-client"))
        .arg("--service")
        .env("DECK_STATE_DIR", state.path())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = service.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            service.kill().unwrap();
            service.wait().unwrap();
            panic!("supervisor did not exit on startup failure");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let log = std::fs::read_to_string(state.path().join("service/service.log")).unwrap();
    assert!(log.contains("service.pid"), "{status}: {log}");
    assert_eq!(status.code(), Some(1));
}
