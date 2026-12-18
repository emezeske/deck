//! Opt-in native crash tests. Each child gets disposable state. Keep the
//! deliberate failures out of the ordinary test suite and installed binaries.
use anyhow::{Result, ensure};
use std::time::{Duration, Instant};

fn verify(case: &str) -> Result<()> {
    let state = tempfile::tempdir()?;
    let mut command = std::process::Command::new(std::env::current_exe()?);
    #[cfg(windows)]
    if case == "clean" {
        let long = state.path().join("long temp ".repeat(9) + "folder");
        std::fs::create_dir(&long)?;
        command.env("TMP", long).env("LOCALAPPDATA", state.path());
    }
    let mut child = command
        .arg(case)
        .env("DECK_STATE_DIR", state.path())
        .env_remove("DECK_TEST_REPORTS")
        .stderr(std::process::Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() > deadline {
            child.kill()?;
            anyhow::bail!("timed out in {case}");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    ensure!(
        status.success() == matches!(case, "clean" | "worker" | "hang"),
        "{case}: {status}"
    );
    #[cfg(target_os = "macos")]
    if matches!(case, "abort" | "signal") {
        use std::os::unix::process::ExitStatusExt as _;
        ensure!(status.signal() == Some(libc::SIGABRT), "{case}: {status}");
    }
    // The monitor can report an unexpected exit after the child exits.
    // Wait for its verdict even on the clean path.
    while !state.path().join("monitor-finished").try_exists()? {
        ensure!(
            Instant::now() < deadline,
            "monitor did not finish in {case}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    let mut reports = Vec::new();
    for entry in std::fs::read_dir(state.path().join("crashes"))? {
        let path = entry?.path();
        if path.extension().is_some_and(|s| s == "txt") {
            reports.push(path);
        }
    }
    if case == "clean" {
        ensure!(reports.is_empty(), "clean shutdown reported a failure");
        return Ok(());
    }
    let [file] = reports.as_slice() else {
        anyhow::bail!("expected one report from {case}, found {}", reports.len());
    };
    let text = std::fs::read_to_string(file)?;
    match case {
        "hang" => ensure!(text.starts_with("UI heartbeat stalled"), "{text}"),
        "panic" | "worker" => {
            ensure!(
                text.starts_with("Rust panic")
                    && text.contains("probe.rs:")
                    && text.contains("Stack\n"),
                "{text}"
            );
            if case == "worker" {
                ensure!(text.contains("probe-worker"), "{text}");
            }
            let id = file
                .file_stem()
                .expect("a report has a file stem")
                .to_string_lossy();
            let stack = deck_protocol::diagnostics::Request::Report {
                id: id.into_owned(),
                stack: true,
            }
            .at(state.path())?;
            ensure!(
                stack.contains("probe::") && !stack.contains("payload"),
                "missing or misplaced panic stack"
            );
        }
        // Windows implements Rust abort with fast-fail, bypassing SEH.
        "abort" if cfg!(windows) => ensure!(text.starts_with("Unexpected exit"), "{text}"),
        _ => {
            let dump = minidump::Minidump::read_path(file.with_extension("dmp"))?;
            dump.get_stream::<minidump::MinidumpException<'_>>()?;
            ensure!(text.contains("probe::"), "{text}");
            if case != "overflow" {
                ensure!(text.contains("probe.rs:"), "{text}");
            }
        }
    }
    Ok(())
}

#[inline(never)]
fn native_fault() {
    // SAFETY: Execute a synchronous hardware trap in this disposable
    // process. No memory is accessed and the instruction cannot return.
    #[cfg(target_arch = "x86_64")]
    unsafe {
        std::arch::asm!("ud2", options(noreturn));
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: Same isolated trap on Apple Silicon.
    unsafe {
        std::arch::asm!("brk #0", options(noreturn));
    }
}

#[inline(never)]
fn recurse(depth: usize) -> usize {
    if depth == 0 {
        return 0;
    }
    let data = std::hint::black_box([0_u8; 4096]);
    let result = recurse(depth - 1);
    std::hint::black_box(&data);
    result + 1
}

fn main() -> anyhow::Result<()> {
    if std::env::args_os().len() == 1 {
        for case in [
            "clean",
            "panic",
            "worker",
            "access",
            "fault",
            "overflow",
            "abort",
            "hang",
            #[cfg(target_os = "macos")]
            "signal",
        ] {
            let start = Instant::now();
            verify(case)?;
            std::io::Write::write_fmt(
                &mut std::io::stdout(),
                format_args!("{case} passed in {:?}\n", start.elapsed()),
            )?;
        }
        return Ok(());
    }
    anyhow::ensure!(
        std::env::var_os("DECK_STATE_DIR").is_some(),
        "probe needs isolated state"
    );
    if deck_crash::monitor_mode("probe") {
        std::fs::write(
            deck_protocol::paths::state_dir()?.join("monitor-finished"),
            [],
        )?;
        return Ok(());
    }
    let _guard = deck_crash::start("probe")?;
    match std::env::args().nth(1).as_deref() {
        Some("fault") => native_fault(),
        Some("overflow") => {
            let _failure = std::thread::Builder::new()
                .name("probe-overflow".into())
                .stack_size(256 * 1024)
                .spawn(|| recurse(100_000))?
                .join();
        }
        Some("hang") => {
            let pulse = deck_crash::watch_ui();
            std::thread::sleep(std::time::Duration::from_secs(6));
            pulse.tick();
        }
        Some("access") => {
            // SAFETY: A load from the unmapped null page in the sacrificial process.
            #[cfg(target_arch = "x86_64")]
            unsafe {
                std::arch::asm!("mov rax, [rax]",inout("rax") 0_usize => _);
            }
            // SAFETY: Equivalent load on Apple Silicon.
            #[cfg(target_arch = "aarch64")]
            unsafe {
                std::arch::asm!("ldr x0, [x0]",inout("x0") 0_usize => _);
            }
        }
        Some("panic") => panic!("test panic\nStack\npayload {}", "x".repeat(150_000)),
        Some("abort") => std::process::abort(),
        #[cfg(target_os = "macos")]
        Some("signal") => {
            // SAFETY: Deliver a valid signal to the disposable process itself.
            unsafe { libc::raise(libc::SIGABRT) };
        }
        Some("worker") => {
            let _failed = std::thread::Builder::new()
                .name("probe-worker".into())
                .spawn(|| panic!("test worker panic"))?
                .join();
        }
        _ => {}
    }
    Ok(())
}
