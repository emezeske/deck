use std::process::Command;

/// Development builds need more stack than Windows gives a main thread.
#[test]
fn a_command_runs_within_its_stack() {
    let state = tempfile::tempdir().unwrap();
    let run = |arguments: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_deck"))
            .args(arguments)
            .env("DECK_STATE_DIR", state.path())
            .env("DECK_ADDRESS", "127.0.0.1:1")
            .output()
            .unwrap()
    };
    assert!(run(&["data", "new", "--help"]).status.success());
    // No host answers there, which is an ordinary failure.
    let output = run(&["projects"]);
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.starts_with("deck: "), "{error}");
}
