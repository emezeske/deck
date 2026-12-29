//! Assignments are durable preferences, not socket leases. The service
//! must bind the exact assigned port and propagate a real bind failure.
use super::{actions, projects::Registry, read, save};
use anyhow::{Context as _, ensure};
use deck_protocol::control::Checkout;
use std::{
    collections::{BTreeMap, BTreeSet},
    net::TcpListener,
    path::Path,
    time::Duration,
};

type Ports = BTreeMap<String, u16>;

pub(super) fn validate(ports: &Ports) -> anyhow::Result<()> {
    let mut names = BTreeSet::new();
    let mut values = BTreeSet::new();
    ensure!(
        ports.len() <= 32
            && ports.iter().all(|(name, port)| {
                deck_protocol::control::valid_name(name)
                    && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    && names.insert(name.to_ascii_uppercase())
                    && *port >= 1024
                    && values.insert(*port)
            }),
        "expected distinct service names (letters, digits, underscores) and TCP ports above 1023"
    );
    Ok(())
}

pub(super) fn assigned(host: &Path, checkout: &Checkout) -> anyhow::Result<Ports> {
    let defaults = actions::ports(Path::new(&checkout.path))?;
    if defaults.is_empty() && !host.join("ports/assignments.json").try_exists()? {
        return Ok(defaults);
    }
    validate(&defaults)?;
    let folder = host.join("ports");
    let _guard = deck_protocol::resources::gate(&folder, Duration::from_secs(2))?;
    let path = folder.join("assignments.json");
    let mut all: BTreeMap<String, BTreeMap<String, (u16, u16)>> = read(&path)?;
    let mut occupied = BTreeSet::new();
    for (id, ports) in &all {
        if id != &checkout.project.id {
            occupied.extend(ports.values().map(|(_, value)| *value));
        }
    }
    let current = all.entry(checkout.project.id.clone()).or_default();
    let mut result = Ports::new();
    let previous = current.clone();
    current.retain(|name, _| defaults.contains_key(name));
    for (name, preferred) in &defaults {
        if let Some((old, port)) = current.get(name)
            && old == preferred
            && occupied.insert(*port)
        {
            result.insert(name.clone(), *port);
        }
    }
    for (name, preferred) in &defaults {
        if result.contains_key(name) {
            continue;
        }
        let port = if checkout.project.task().is_none() && !occupied.contains(preferred) {
            *preferred
        } else {
            (1..=1024_u32)
                .map(|step| 1024 + (u32::from(*preferred) - 1024 + step) % 64512)
                .filter_map(|p| u16::try_from(p).ok())
                .find(|p| {
                    !occupied.contains(p)
                        && !defaults.values().any(|v| v == p)
                        && TcpListener::bind(("127.0.0.1", *p)).is_ok()
                })
                .with_context(|| format!("no free TCP port for {name}"))?
        };
        occupied.insert(port);
        current.insert(name.clone(), (*preferred, port));
        result.insert(name.clone(), port);
    }
    if *current != previous {
        save(&path, &all)?;
    }
    Ok(result)
}

pub(super) fn verify_after_wait(checkout: &Checkout) -> anyhow::Result<()> {
    let folder = deck_protocol::paths::host_dir()?;
    let registry: Registry = read(&folder.join("projects.json"))?;
    ensure!(
        registry.projects.contains(checkout),
        "checkout changed while waiting"
    );
    super::projects::verify(checkout)
}

pub(crate) fn environment(checkout: &Checkout) -> anyhow::Result<BTreeMap<String, String>> {
    let folder = deck_protocol::paths::host_dir()?;
    let mut entries = BTreeMap::new();
    entries.insert(
        "DECK_CHECKOUT".into(),
        dunce::simplified(Path::new(&checkout.path))
            .display()
            .to_string(),
    );
    entries.insert(
        "DECK_SECONDARY".into(),
        u8::from(checkout.project.task().is_some()).to_string(),
    );
    // Deleting a cache whole needs one that no other checkout uses.
    entries.insert(
        "UV_CACHE_DIR".into(),
        super::data::uv_cache(checkout).display().to_string(),
    );
    for (name, port) in assigned(&folder, checkout)? {
        entries.insert(
            format!("DECK_PORT_{}", name.to_ascii_uppercase()),
            port.to_string(),
        );
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use deck_protocol::control::Project;
    #[test]
    fn sibling_services_have_stable_disjoint_ports_even_when_created_first() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join(".deck"),
            "version=1\n[ports]\nnext=3000\nworker=8787",
        )
        .unwrap();
        let checkout = |name: &str| Checkout {
            path: root.path().display().to_string(),
            project: Project {
                name: name.into(),
                id: name.into(),
                remote: None,
                worktree: name.into(),
            },
        };
        let ports = |name| assigned(root.path(), &checkout(name)).unwrap();
        let first = ports("demo/one");
        let second = ports("demo/two");
        let primary = ports("demo");
        assert_eq!(primary["next"], 3000);
        assert_eq!(first, ports("demo/one"));
        assert_eq!(
            [first, second, primary]
                .into_iter()
                .flat_map(Ports::into_values)
                .collect::<BTreeSet<_>>()
                .len(),
            6
        );
        assert!(validate(&Ports::from([("web".into(), 3000), ("WEB".into(), 3001)])).is_err());
        for table in ["worker=3000", "next=3000\nworker=2999", ""] {
            std::fs::write(
                root.path().join(".deck"),
                format!("version=1\n[ports]\n{table}"),
            )
            .unwrap();
            let updated = ports("demo/one");
            assert_eq!(updated.len(), table.lines().count());
            assert_eq!(
                updated.values().collect::<BTreeSet<_>>().len(),
                updated.len()
            );
        }
    }
}
