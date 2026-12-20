use anyhow::{Context as _, ensure};
use deck_protocol::{
    paths,
    resources::{self, Resources},
};
use std::{process::Command, time::Duration};

#[derive(clap::Args)]
pub(super) struct Lock {
    /// Exclusive resources, acquired together.
    names: Vec<String>,
    /// Also request shared access to this resource. Repeatable.
    #[arg(long)]
    shared: Vec<String>,
    /// Maximum seconds to wait for acquisition.
    #[arg(long, default_value_t=60, value_parser=clap::value_parser!(u64).range(1..=86400))]
    timeout: u64,
    #[arg(last = true, required = true)]
    command: Vec<String>,
}

impl Lock {
    pub(super) fn run(self) -> anyhow::Result<u8> {
        ensure!(
            std::env::var_os("DECK_LOCKED").is_none(),
            "nested locks are unsafe, request all resources together"
        );
        let (program, args) = self.command.split_first().context("missing command")?;
        let ticket = resources::acquire(
            &paths::host_dir()?.join("resources"),
            &Resources {
                exclusive: self.names,
                shared: self.shared,
            },
            program,
            Duration::from_secs(self.timeout),
            || Ok(()),
        )?;
        let mut command = Command::new(program);
        command.args(args).env("DECK_LOCKED", "1");
        resources::protect(&ticket)?;
        execute(&mut command).with_context(|| format!("running {program}"))
    }
}

#[cfg(unix)]
fn execute(command: &mut Command) -> anyhow::Result<u8> {
    use std::os::unix::process::CommandExt as _;
    Err(command.exec().into())
}

#[cfg(windows)]
fn execute(command: &mut Command) -> anyhow::Result<u8> {
    let mut child = command.spawn()?;
    let start = std::time::Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status
                .code()
                .and_then(|c| u8::try_from(c).ok())
                .unwrap_or(1));
        }
        if start.elapsed() >= Duration::from_hours(24) {
            child.kill()?;
            anyhow::bail!("command exceeded 24 hours");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub(super) fn list(json: bool) -> anyhow::Result<u8> {
    let items = resources::list(&paths::host_dir()?.join("resources"))?;
    let lines = items
        .iter()
        .map(|item| {
            let status = if item.waiting { "waiting" } else { "holding" };
            let names = item
                .resources
                .exclusive
                .iter()
                .cloned()
                .chain(
                    item.resources
                        .shared
                        .iter()
                        .map(|n| format!("{n} (shared)")),
                )
                .collect::<Vec<_>>();
            format!(
                "{}  {}  {status}  {}",
                item.pid,
                item.label,
                names.join(", ")
            )
        })
        .collect::<Vec<_>>();
    super::emit(json, &items, lines.join("\n"))?;
    Ok(0)
}
