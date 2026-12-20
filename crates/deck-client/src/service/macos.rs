//! Only the installed supervisor lives outside the replaceable application.
use anyhow::Context as _;
use deck_protocol::paths;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

pub(super) fn launch_target(
    root: &Path,
    executable: PathBuf,
    argument: Option<&str>,
) -> anyhow::Result<PathBuf> {
    if root != paths::default_state_dir()? {
        return Ok(executable);
    }
    let client = paths::macos_app()?.join("Contents/MacOS/deck-client");
    let supervisor = paths::macos_supervisor(root).join("Contents/MacOS/deck-client");
    match route(&executable, argument, &client, &supervisor) {
        Route::Direct => Ok(executable),
        Route::Supervise => Ok(client),
        // A Finder launch or an existing login registration must not leave
        // a supervisor running out of the bundle the next update will delete.
        Route::Delegate => {
            Err(Command::new(&supervisor).arg("--service").exec()).with_context(|| {
                format!(
                    "starting {} (run cargo xtask install)",
                    supervisor.display()
                )
            })
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
enum Route {
    Direct,
    Supervise,
    Delegate,
}

fn route(executable: &Path, argument: Option<&str>, client: &Path, supervisor: &Path) -> Route {
    if !matches!(argument, None | Some("--service")) {
        return Route::Direct;
    }
    // The service, including its rollback handler, always acts on the
    // public app. Never look for a host in the private service bundle.
    if executable == supervisor {
        return Route::Supervise;
    }
    if executable == client {
        return Route::Delegate;
    }
    Route::Direct
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_private_bundle_supervises_the_installed_client() {
        let client = Path::new("/Applications/Deck.app/Contents/MacOS/deck-client");
        let supervisor = Path::new("/support/Deck Supervisor.app/Contents/MacOS/deck-client");
        let dev = Path::new("/dev/target/debug/deck-client");
        for argument in [None, Some("--service")] {
            assert_eq!(route(client, argument, client, supervisor), Route::Delegate);
            assert_eq!(
                route(supervisor, argument, client, supervisor),
                Route::Supervise
            );
            assert_eq!(route(dev, argument, client, supervisor), Route::Direct);
        }
        for argument in ["--managed", "127.0.0.1:7712"] {
            assert_eq!(
                route(client, Some(argument), client, supervisor),
                Route::Direct
            );
        }
    }
}
