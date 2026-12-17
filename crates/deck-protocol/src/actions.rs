//! Host-resolved controls. The client submits ids and the exact revision
//! it displayed. No command line crosses back from a status bar.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    Read,
    Discover(String),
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
    pub discover: Vec<String>,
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
    pub templates: BTreeMap<String, Vec<String>>,
    pub launches: BTreeMap<String, Vec<String>>,
    pub pending: bool,
    pub trusted: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Invocation {
    pub key: String,
    pub action: Action,
    pub project: String,
    pub revision: String,
}
