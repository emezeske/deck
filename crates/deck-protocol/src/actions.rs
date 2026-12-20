//! Host-resolved controls. The client submits ids and the exact revision
//! it displayed. No command line crosses back from a status bar.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    Read,
    /// Refresh choices even when the cached inputs still match.
    Refresh,
    Select {
        revision: String,
        key: String,
        value: String,
    },
    Run {
        revision: String,
        key: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choice {
    pub value: String,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Selector {
    pub choices: Vec<Choice>,
    pub selected: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Action {
    pub label: String,
    pub argv: Vec<String>,
    #[serde(default)]
    pub configure: bool,
    #[serde(default)]
    pub launch: Vec<String>,
    pub confirm: bool,
    pub terminal: bool,
    pub timeout_seconds: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bar {
    pub checkout: String,
    pub revision: String,
    pub branch: Option<String>,
    pub selectors: BTreeMap<String, Selector>,
    pub actions: BTreeMap<String, Action>,
    pub pending: bool,
    /// Action key to lowercase Alt-letter. Shortcuts belong to the window,
    /// not to saved job invocations.
    pub shortcuts: BTreeMap<String, char>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Invocation {
    pub key: String,
    pub action: Action,
    pub project: String,
    pub revision: String,
}
