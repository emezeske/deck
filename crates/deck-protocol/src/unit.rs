//! Programs in systemd units of their own on Linux. When memory runs out,
//! systemd-oomd or the kernel's OOM killer with systemd's default policy
//! ends the whole unit that used the most. A program inherits the unit of
//! whoever started it, so without this one large build would end Deck,
//! every session and every other job, or even the desktop that started Deck.
//! Elsewhere programs start as usual.
use std::ffi::OsStr;
use std::path::Path;
use std::process::Command;

/// What the system may do with a unit when memory runs out.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Deck itself. systemd-oomd ends it only when nothing else is left, and
    /// losing one process to the kernel, such as a `git`, spares the rest.
    Deck,
    /// Everything that runs under Deck.
    Program,
    /// As `Program`, but one that failed stays loaded until someone resets
    /// it, so that its owner can ask why it ended.
    Inspected,
}

/// A command that runs `program` in the new unit `name`, which must be
/// unique on this machine. The process ID stays the same: `systemd-run`
/// becomes the program once the unit exists.
///
/// `path` and `folder` are the `PATH` and working directory the caller will
/// give the command, `None` for its own. A program they do not lead to is
/// returned without a unit, so that starting it gives the usual error rather
/// than a failed `systemd-run`.
#[must_use]
#[cfg_attr(
    not(target_os = "linux"),
    expect(unused_variables, reason = "only Linux has units")
)]
pub fn command(
    program: impl AsRef<OsStr>,
    path: Option<&OsStr>,
    folder: Option<&Path>,
    name: &str,
    kind: Kind,
) -> Command {
    let program = program.as_ref();
    #[cfg(target_os = "linux")]
    if let Some(command) = linux::command(program, path, folder, name, kind) {
        return command;
    }
    Command::new(program)
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{Command, Kind, OsStr, Path};
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::PathBuf;

    pub(super) fn command(
        program: &OsStr,
        path: Option<&OsStr>,
        folder: Option<&Path>,
        name: &str,
        kind: Kind,
    ) -> Option<Command> {
        // The socket of this user's service manager. A login without one,
        // such as in a container, has no units to put anything in.
        let runtime = std::env::var_os("XDG_RUNTIME_DIR").filter(|path| !path.is_empty())?;
        if !Path::new(&runtime).join("systemd/private").exists() {
            return None;
        }
        let inherited = std::env::var_os("PATH");
        let path = path.or(inherited.as_deref())?;
        find(program, path, folder)?;
        let mut command = Command::new(find(OsStr::new("systemd-run"), path, folder)?);
        command.args([
            "--user",
            "--scope",
            "--quiet",
            // Without this it warns about every argument with a `$`.
            "--expand-environment=no",
            "--unit",
            name,
        ]);
        if kind != Kind::Inspected {
            // The kernel may end a single process, such as one compiler. By
            // default systemd then ends the rest of the unit, which here is
            // an agent or the host itself.
            command.args(["--collect", "--property", "OOMPolicy=continue"]);
        }
        if kind == Kind::Deck {
            command.args(["--property", "ManagedOOMPreference=avoid"]);
        }
        command.arg("--").arg(program);
        Some(command)
    }

    /// Where starting `program` with this `PATH` and folder finds it. Like
    /// `execvp`, it passes over files this user may not run.
    fn find(program: &OsStr, path: &OsStr, folder: Option<&Path>) -> Option<PathBuf> {
        // Joining an absolute path replaces the folder.
        let within = |file: PathBuf| folder.map_or_else(|| file.clone(), |f| f.join(&file));
        if program.as_encoded_bytes().contains(&b'/') {
            return Some(within(PathBuf::from(program))).filter(|file| runnable(file));
        }
        std::env::split_paths(path)
            .map(|directory| within(directory.join(program)))
            .find(|file| runnable(file))
    }

    fn runnable(file: &Path) -> bool {
        let Ok(path) = std::ffi::CString::new(file.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: `path` is a NUL-terminated string that outlives the call,
        // which only reads it.
        file.is_file() && unsafe { libc::access(path.as_ptr(), libc::X_OK) } == 0
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::fs::PermissionsExt as _;

        #[test]
        fn programs_are_found_as_starting_them_would() {
            let root = tempfile::tempdir().unwrap();
            let folder = root.path();
            std::fs::create_dir_all(folder.join("bin/tool")).unwrap();
            std::fs::create_dir(folder.join("more")).unwrap();
            let tool = folder.join("more/tool");
            std::fs::write(&tool, "").unwrap();
            let allow = |mode| {
                std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(mode)).unwrap();
            };
            allow(0o755);
            let path = std::env::join_paths([folder.join("bin"), folder.join("more")]).unwrap();
            let find = |program: &str| find(OsStr::new(program), &path, Some(folder));
            // A folder of that name earlier on the path is passed over.
            assert_eq!(find("tool"), Some(tool.clone()));
            assert_eq!(find("more/tool"), Some(folder.join("more/tool")));
            assert_eq!(find(tool.to_str().unwrap()), Some(tool.clone()));
            assert_eq!(find("missing"), None);
            assert_eq!(find("./tool"), None);
            allow(0o644);
            assert_eq!(find("tool"), None);
            assert_eq!(find("more/tool"), None);
        }
    }
}
