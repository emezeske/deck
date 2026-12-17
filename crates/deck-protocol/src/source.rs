//! A cursor belongs to a single paired connection. Dropping it cancels the walk.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Query {
    pub project: String,
    pub text: String,
    pub case: bool,
    pub word: bool,
    pub regex: bool,
    pub include: String,
    pub exclude: String,
    pub ignored: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hit {
    pub path: String,
    pub line: u32,
    pub column: u32,
    pub text: String,
    pub start: usize,
    pub end: usize,
    pub before: String,
    pub after: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Page {
    pub hits: Vec<Hit>,
    pub more: bool,
    pub skipped: usize,
}
