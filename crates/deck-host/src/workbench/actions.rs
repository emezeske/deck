//! Resolve .deck on the owning machine. Opening a registered checkout
//! discovers missing choices and reuses them while inputs match. A submitted
//! revision covers the config, declared inputs and current menu values.
use super::{Host, jobs, projects, read, save, transfer};
use anyhow::{Context as _, bail, ensure};
use deck_protocol::{
    SurfaceKind,
    actions::{Action, Bar, Choice, Invocation, Request, Selector},
    control::{Checkout, Reply, valid_name},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(40);

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Config {
    version: u8,
    #[serde(default)]
    worktree: Worktree,
    #[serde(default)]
    ports: BTreeMap<String, u16>,
    #[serde(default)]
    inputs: Vec<String>,
    #[serde(default)]
    select: BTreeMap<String, Menu>,
    #[serde(default)]
    action: BTreeMap<String, Definition>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Worktree {
    copy: Vec<String>,
    windows: Platform,
    macos: Platform,
    linux: Platform,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Platform {
    copy: Vec<String>,
}

/// Only the local primary supplies these paths. Keep the copied bytes
/// out of action discovery, job arguments and peer messages.
pub(super) fn worktree_files(primary: &Path) -> anyhow::Result<Vec<String>> {
    let Some(bytes) = definition(primary)? else {
        return Ok(Vec::new());
    };
    let config: Config = toml::from_str(std::str::from_utf8(&bytes)?)?;
    ensure!(config.version == 1, "unsupported .deck version");
    let files = config.worktree;
    let platform = match std::env::consts::OS {
        "windows" => files.windows,
        "macos" => files.macos,
        "linux" => files.linux,
        other => bail!("unsupported worktree platform {other}"),
    };
    Ok(files.copy.into_iter().chain(platform.copy).collect())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Menu {
    #[serde(default)]
    choices: Vec<String>,
    #[serde(default)]
    discover: Vec<String>,
    default: Option<String>,
    #[serde(default)]
    prefer_latest: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Definition {
    label: String,
    shortcut: Option<String>,
    #[serde(default)]
    locks: Vec<String>,
    #[serde(default)]
    shared_locks: Vec<String>,
    argv: Vec<String>,
    timeout_seconds: u64,
    #[serde(default)]
    confirm: bool,
    #[serde(default)]
    configure: bool,
    #[serde(default)]
    launch: Vec<String>,
    #[serde(default)]
    terminal: bool,
}

#[derive(Serialize, Deserialize, Default)]
struct Preferences {
    // Old preferences stored the same hash with the cached discovery results.
    #[serde(alias = "trusted")]
    discovered: Option<String>,
    configured: Option<String>,
    values: BTreeMap<String, String>,
    menus: BTreeMap<String, Vec<Choice>>,
}

fn definition(root: &Path) -> anyhow::Result<Option<Vec<u8>>> {
    let directory = cap_std::fs::Dir::open_ambient_dir(root, cap_std::ambient_authority())?;
    let path = if projects::deck_directory(&directory)? {
        ".deck/actions.toml"
    } else {
        ".deck"
    };
    Ok(transfer::bounded_contents(&directory, path, 1 << 20)?.map(|(bytes, _)| bytes))
}

pub(super) fn ports(root: &Path) -> anyhow::Result<BTreeMap<String, u16>> {
    let Some(bytes) = definition(root)? else {
        return Ok(BTreeMap::new());
    };
    #[derive(Deserialize)]
    struct Services {
        version: Option<u8>,
        #[serde(default)]
        ports: BTreeMap<String, u16>,
    }
    let services = toml::from_str::<Services>(std::str::from_utf8(&bytes)?)?;
    ensure!(
        services.ports.is_empty() || services.version == Some(1),
        "unsupported .deck service version"
    );
    Ok(services.ports)
}

fn load(root: &Path) -> anyhow::Result<(Config, String)> {
    let Some(bytes) = definition(root)? else {
        return Ok((Config::default(), blake3::hash(b"no actions").to_string()));
    };
    let config: Config = toml::from_str(std::str::from_utf8(&bytes)?)?;
    ensure!(config.version == 1, "unsupported .deck version");
    super::ports::validate(&config.ports)?;
    for item in config.action.values() {
        item.resources().validate()?;
        ensure!(
            !item.terminal || item.resources().is_empty(),
            "use deck lock in interactive commands"
        );
    }
    let directory = cap_std::fs::Dir::open_ambient_dir(root, cap_std::ambient_authority())?;
    ensure!(
        config.action.len() <= 32 && config.select.len() <= 16 && config.inputs.len() <= 32,
        "too many actions, selectors or inputs"
    );
    let mut hash = blake3::Hasher::new();
    // Registration can move a project UUID to another working directory.
    // Cached choices and requests pending on another client belong to this checkout.
    hash.update(blake3::hash(root.as_os_str().as_encoded_bytes()).as_bytes());
    hash.update(&blake3::hash(&bytes).as_bytes()[..]);
    for file in &config.inputs {
        let (input, _) = transfer::bounded_contents(&directory, file, 1 << 20)?
            .with_context(|| format!("missing project input {file}"))?;
        hash.update(blake3::hash(&input).as_bytes());
    }
    Ok((config, hash.finalize().to_string()))
}

fn validate(choices: &[Choice]) -> anyhow::Result<()> {
    ensure!(choices.len() <= 2048, "too many choices");
    let mut seen = BTreeSet::new();
    for choice in choices {
        ensure!(
            seen.insert(&choice.value)
                && !choice.value.is_empty()
                && choice.value.len() <= 512
                && (1..=128).contains(&choice.label.len())
                && !choice
                    .value
                    .chars()
                    .chain(choice.label.chars())
                    .any(char::is_control),
            "invalid or duplicate menu value"
        );
    }
    Ok(())
}

fn expand(arguments: &[String], controls: &Bar) -> anyhow::Result<Vec<String>> {
    let mut argv = Vec::new();
    for arg in arguments {
        if let Some(name) = arg.strip_prefix("${").and_then(|s| s.strip_suffix('}')) {
            let Some(value) = &controls
                .selectors
                .get(name)
                .with_context(|| format!("unknown selector {name}"))?
                .selected
            else {
                argv.clear();
                break;
            };
            argv.push(value.clone());
        } else {
            ensure!(!arg.contains("${"), "a selector must fill a whole argument");
            argv.push(arg.clone());
        }
    }

    Ok(argv)
}

fn discover(
    root: &Path,
    config: &Config,
    hash: &str,
    stop: &dyn jobs::Stop,
) -> anyhow::Result<BTreeMap<String, Vec<Choice>>> {
    let mut menus = BTreeMap::new();
    let mut remaining = DISCOVERY_TIMEOUT;
    for (key, menu) in &config.select {
        let Some((program, args)) = menu.discover.split_first() else {
            continue;
        };
        let start = Instant::now();
        ensure!(remaining.as_secs() > 0, "discovery timeout");
        let output = jobs::capture_until_stopped(
            Command::new(program)
                .args(args)
                .current_dir(dunce::simplified(root)),
            remaining.as_secs().min(15),
            stop,
        )?;
        remaining = remaining.saturating_sub(start.elapsed());
        ensure!(output.len() <= 256 * 1024, "menu exceeds 256 KiB");
        let choices: Vec<Choice> =
            serde_json::from_slice(&output).with_context(|| format!("reading {key} choices"))?;
        validate(&choices)?;
        menus.insert(key.clone(), choices);
    }
    ensure!(
        load(root)?.1 == hash,
        "project configuration changed during discovery"
    );

    Ok(menus)
}

// Compare numeric components so Clang 20 and SDK 14.10 sort after 9 and 14.9.
// Equal versions keep the discovery order, including kits without versions.
fn version(label: &str) -> Vec<u64> {
    label
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|part| part.parse().ok())
        .collect()
}

impl Config {
    fn needs_discovery(&self, hash: &str, prefs: &Preferences) -> bool {
        self.select.iter().any(|(key, menu)| {
            !menu.discover.is_empty()
                && (prefs.discovered.as_deref() != Some(hash) || !prefs.menus.contains_key(key))
        })
    }

    fn resolve(&self, hash: &str, prefs: &Preferences) -> anyhow::Result<Bar> {
        let mut controls = Bar::default();
        for (key, menu) in &self.select {
            ensure!(
                valid_name(key) && menu.choices.is_empty() != menu.discover.is_empty(),
                "selector {key} requires choices or discover"
            );
            let choices = if menu.discover.is_empty() {
                menu.choices
                    .iter()
                    .map(|v| Choice {
                        label: v.clone(),
                        value: v.clone(),
                    })
                    .collect()
            } else if prefs.discovered.as_deref() == Some(hash) {
                prefs.menus.get(key).cloned().unwrap_or_default()
            } else {
                Vec::new()
            };
            validate(&choices)?;
            ensure!(
                !menu.prefer_latest || menu.default.is_none(),
                "choose either prefer_latest or default for {key}"
            );
            let selected = prefs
                .values
                .get(key)
                .or(menu.default.as_ref())
                .or_else(|| {
                    if menu.prefer_latest {
                        choices.iter().rev().max_by_key(|c| version(&c.label))
                    } else {
                        choices.first()
                    }
                    .map(|c| &c.value)
                })
                .filter(|value| choices.iter().any(|c| c.value == **value))
                .cloned();
            controls
                .selectors
                .insert(key.clone(), Selector { choices, selected });
        }
        for (key, item) in &self.action {
            if let Some(shortcut) = &item.shortcut {
                let shortcut = shortcut.to_ascii_lowercase();
                let letter = shortcut
                    .strip_prefix("alt+")
                    .filter(|s| s.len() == 1)
                    .and_then(|s| s.chars().next())
                    .filter(char::is_ascii_lowercase)
                    .with_context(|| format!("invalid shortcut for {key}, expected Alt+letter"))?;
                ensure!(
                    !controls.shortcuts.values().any(|&used| used == letter),
                    "duplicate shortcut {shortcut}"
                );
                controls.shortcuts.insert(key.clone(), letter);
            }
            ensure!(
                valid_name(key)
                    && !item.argv.is_empty()
                    && !item.argv[0].is_empty()
                    && !item.label.is_empty()
                    && (!item.terminal || !item.configure)
                    && (item.launch.is_empty()
                        || (!item.terminal && !item.configure && !item.launch[0].is_empty()))
                    && (1..=86400).contains(&item.timeout_seconds),
                "invalid action {key}"
            );
            let mut argv = expand(&item.argv, &controls)?;
            let launch = expand(&item.launch, &controls)?;
            if !item.launch.is_empty() && launch.is_empty() {
                argv.clear();
            }
            controls.actions.insert(
                key.clone(),
                Action {
                    label: item.label.clone(),
                    argv,
                    confirm: item.confirm,
                    configure: item.configure,
                    launch,
                    terminal: item.terminal,
                    timeout_seconds: item.timeout_seconds,
                },
            );
        }
        controls.revision =
            blake3::hash(&serde_json::to_vec(&(hash, &controls.selectors))?).to_string();
        if let Some(configuration) = configuration(hash, &controls)? {
            controls.pending = prefs.configured.as_ref() != Some(&configuration);
        }
        Ok(controls)
    }
}

fn configuration(hash: &str, controls: &Bar) -> anyhow::Result<Option<String>> {
    let arguments: Vec<_> = controls
        .actions
        .values()
        .filter(|a| a.configure)
        .map(|a| &a.argv)
        .collect();
    if arguments.is_empty() {
        return Ok(None);
    }
    Ok(Some(
        blake3::hash(&serde_json::to_vec(&(hash, arguments))?).to_string(),
    ))
}

#[derive(Serialize, Deserialize)]
pub(super) struct Execution {
    pub(super) resources: deck_protocol::resources::Resources,
    pub(super) invocation: Invocation,
    hash: String,
    path: std::path::PathBuf,
    configuration: Option<String>,
}

impl Definition {
    fn resources(&self) -> deck_protocol::resources::Resources {
        deck_protocol::resources::Resources {
            exclusive: self.locks.clone(),
            shared: self.shared_locks.clone(),
        }
    }
}

impl Execution {
    pub(super) fn check(&self, root: &Path) -> anyhow::Result<()> {
        ensure!(
            load(root)?.1 == self.hash,
            "project configuration changed during build"
        );
        Ok(())
    }
    pub(super) fn starting(&self) -> anyhow::Result<()> {
        if self.invocation.action.configure {
            let mut prefs: Preferences = read(&self.path)?;
            prefs.configured = None;
            save(&self.path, &prefs)?;
        }
        Ok(())
    }

    pub(super) fn configured(&self, root: &Path, stop: &dyn jobs::Stop) -> anyhow::Result<()> {
        let _guard = crate::session::try_acquire(&self.path.with_extension("lock"))?
            .context("controls busy after configure, refresh choices")?;
        let (config, hash) = load(root)?;
        ensure!(
            hash == self.hash,
            "project configuration changed during configure"
        );
        let mut prefs: Preferences = read(&self.path)?;
        let controls = config.resolve(&hash, &prefs)?;
        prefs.discover(
            &hash,
            discover(root, &config, &hash, stop)?,
            &config,
            &controls,
        );
        stop.check()?;
        prefs.configured.clone_from(&self.configuration);
        save(&self.path, &prefs)
    }
}

impl Preferences {
    fn discover(
        &mut self,
        hash: &str,
        menus: BTreeMap<String, Vec<Choice>>,
        config: &Config,
        current: &Bar,
    ) {
        // Pin an implicit first choice on initial discovery. Changed inputs
        // invalidate the old menu before the next discovery, so waiting until
        // then could silently switch build targets. Older caches may still
        // have an unpinned selection.
        for (key, choices) in &menus {
            if let Some(menu) = config.select.get(key)
                && !menu.prefer_latest
                && menu.default.is_none()
                && !self.values.contains_key(key)
                && let Some(selected) = current
                    .selectors
                    .get(key)
                    .and_then(|selector| selector.selected.as_ref())
                    .or_else(|| choices.first().map(|choice| &choice.value))
            {
                self.values.insert(key.clone(), selected.clone());
            }
        }
        self.menus = menus;
        self.discovered = Some(hash.to_owned());
    }
}

impl Host {
    pub(super) fn project_action(
        &self,
        item: &Checkout,
        request: Request,
    ) -> anyhow::Result<Reply> {
        let root = Path::new(&item.path);
        let path = self
            .folder
            .join("controls")
            .join(format!("{}.json", item.project.id));
        // Atomic writes let clients read the previous choices during discovery.
        // The detached configure process and a replacement host share this lock.
        let lock = path.with_extension("lock");
        let mut guard = if matches!(request, Request::Read) {
            None
        } else {
            Some(crate::session::try_acquire(&lock)?.context("project controls busy, refresh")?)
        };
        let (config, hash) = load(root)?;
        let mut prefs: Preferences = read(&path)?;
        if guard.is_none() && config.needs_discovery(&hash, &prefs) {
            // Viewers restoring the same project together share one discovery.
            // Never start a second command after waiting out the first one's
            // deadline. The client also needs time to read the branch.
            let deadline = Instant::now() + DISCOVERY_TIMEOUT;
            guard = crate::session::try_acquire(&lock)?;
            let waited = guard.is_none();
            while guard.is_none() {
                ensure!(
                    Instant::now() < deadline,
                    "timed out waiting for project discovery"
                );
                std::thread::sleep(Duration::from_millis(20));
                guard = crate::session::try_acquire(&lock)?;
            }
            prefs = read(&path)?;
            ensure!(
                !waited || !config.needs_discovery(&hash, &prefs),
                "project discovery did not complete, refresh"
            );
        }
        let mut controls = config.resolve(&hash, &prefs)?;
        if let Request::Select { revision, .. } | Request::Run { revision, .. } = &request {
            ensure!(
                revision == &controls.revision,
                "configuration or selection changed, refresh first"
            );
        }
        match request {
            Request::Read if !config.needs_discovery(&hash, &prefs) => {}
            Request::Read | Request::Refresh => {
                let menus = discover(
                    root,
                    &config,
                    &hash,
                    &std::sync::atomic::AtomicBool::new(false),
                )?;
                prefs.discover(&hash, menus, &config, &controls);
                controls = config.resolve(&hash, &prefs)?;
                save(&path, &prefs)?;
            }
            Request::Select { key, value, .. } => {
                ensure!(
                    controls
                        .selectors
                        .get(&key)
                        .is_some_and(|menu| menu.choices.iter().any(|c| c.value == value)),
                    "choice unavailable"
                );
                prefs.values.insert(key, value);
                controls = config.resolve(&hash, &prefs)?;
                save(&path, &prefs)?;
            }
            Request::Run { key, revision } => {
                let configuration = configuration(&hash, &controls)?;
                let Some(action) = controls.actions.remove(&key) else {
                    bail!("unknown action")
                };
                let (program, args) = action
                    .argv
                    .split_first()
                    .context("choose selector values first")?;
                if action.terminal {
                    return Ok(Reply::Opened(self.open(
                        &SurfaceKind::Terminal {
                            program: Some(program.clone()),
                            arguments: args.to_vec(),
                        },
                        dunce::simplified(root).display().to_string(),
                    )?));
                }
                let resources = config
                    .action
                    .get(&key)
                    .context("missing action definition")?
                    .resources();
                let invocation = Invocation {
                    project: item.project.id.clone(),
                    key,
                    revision,
                    action: action.clone(),
                };
                let _permit = self.job_permit()?;
                return Ok(Reply::Job(self.work.jobs.start(
                    item,
                    &action.argv,
                    action.timeout_seconds,
                    Some((
                        Execution {
                            resources,
                            invocation,
                            hash,
                            path,
                            configuration,
                        },
                        guard.context("missing project controls lock")?,
                    )),
                    None,
                    None,
                )?));
            }
        }
        drop(guard);
        controls.checkout.clone_from(&item.path);
        if root.join(".git").exists() {
            controls.branch = Some(
                projects::text(root, &["rev-parse", "--abbrev-ref", "HEAD"])
                    .or_else(|_| projects::text(root, &["symbolic-ref", "--short", "HEAD"]))?,
            );
        }
        Ok(Reply::Bar(Box::new(controls)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_vocabulary_directory_can_coexist_with_project_actions() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let folder = root.join(".deck");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("dictionary.txt"), "Deck").unwrap();
        assert!(load(&root).unwrap().0.action.is_empty());
        std::fs::write(
            folder.join("actions.toml"),
            "version=1\n[action.run]\nlabel='Run'\nargv=['tool']\ntimeout_seconds=10",
        )
        .unwrap();
        let (config, hash) = load(&root).unwrap();
        assert_eq!(config.action["run"].argv, ["tool"]);
        std::fs::write(folder.join("actions.toml"), "version=1").unwrap();
        assert_ne!(load(&root).unwrap().1, hash);
    }

    #[test]
    fn discovery_does_not_switch_targets_or_reuse_another_checkouts_choices() {
        let first = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        for folder in [&first, &other] {
            std::fs::write(
                folder.path().join(".deck"),
                "version=1\n[select.target]\ndiscover=['list-targets']",
            )
            .unwrap();
        }
        let (config, hash) = load(&first.path().canonicalize().unwrap()).unwrap();
        let choices = |value: &str| {
            BTreeMap::from([(
                "target".into(),
                vec![Choice {
                    value: value.into(),
                    label: value.into(),
                }],
            )])
        };
        let mut prefs = Preferences::default();
        prefs.discover(&hash, choices("first"), &config, &Bar::default());
        let bar = config.resolve(&hash, &prefs).unwrap();
        assert_eq!(bar.selectors["target"].selected.as_deref(), Some("first"));
        let changed = config.resolve("changed", &prefs).unwrap();
        prefs.discover("changed", choices("second"), &config, &changed);
        assert!(
            config.resolve("changed", &prefs).unwrap().selectors["target"]
                .selected
                .is_none()
        );
        let mut prefs: Preferences = serde_json::from_value(serde_json::json!({
            "trusted": hash, "values": {}, "menus": choices("first")
        }))
        .unwrap();
        let legacy = config.resolve(&hash, &prefs).unwrap();
        assert_eq!(legacy, bar);
        prefs.discover(&hash, choices("second"), &config, &legacy);
        assert!(
            config.resolve(&hash, &prefs).unwrap().selectors["target"]
                .selected
                .is_none()
        );
        let (_, moved) = load(&other.path().canonicalize().unwrap()).unwrap();
        let next = config.resolve(&moved, &prefs).unwrap();
        assert!(config.needs_discovery(&moved, &prefs));
        assert_eq!(next.selectors["target"].choices, Vec::<Choice>::new());
        assert_ne!(
            next.revision,
            config.resolve(&hash, &prefs).unwrap().revision
        );
    }

    #[test]
    fn action_shortcuts_are_distinct_alt_letters() {
        for shortcut in ["Alt+B", "b", "Alt+BB", "Alt+1", "Ctrl+B", "Alt+ß"] {
            let config: Config = toml::from_str(&format!(
                r#"version=1
[action.build]
label="Build"
shortcut="alt+b"
argv=["build"]
timeout_seconds=30
[action.test]
label="Test"
shortcut="{shortcut}"
argv=["test"]
timeout_seconds=30"#
            ))
            .unwrap();
            assert!(
                config.resolve("hash", &Preferences::default()).is_err(),
                "{shortcut}"
            );
        }
    }

    #[test]
    fn commands_require_valid_choices_and_revision_tracks_inputs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(root.join("run"), "v1").unwrap();
        std::fs::write(
            root.join(".deck"),
            r#"version=1
inputs=["run"]
[select.target]
choices=["one word","two"]
[action.build]
label="Build"
argv=["tool","${target}"]
timeout_seconds=120"#,
        )
        .unwrap();
        let (config, hash) = load(&root).unwrap();
        let mut prefs = Preferences::default();
        let controls = config.resolve(&hash, &prefs).unwrap();
        assert_eq!(controls.actions["build"].argv, ["tool", "one word"]);
        prefs.values.insert("target".into(), "deleted".into());
        let next = config.resolve(&hash, &prefs).unwrap();
        assert_ne!(next.revision, controls.revision);
        assert_eq!(next.actions["build"].argv, Vec::<String>::new());
        std::fs::write(root.join("run"), "v2").unwrap();
        assert_ne!(hash, load(&root).unwrap().1);
    }
}
