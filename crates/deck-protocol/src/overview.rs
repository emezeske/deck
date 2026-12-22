//! What one machine is doing now: its agents, its jobs and its load. A
//! client asks every machine while Home shows the overview.
use crate::{
    SurfaceId,
    control::{Job, Session},
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Overview {
    /// Unix seconds on this machine's clock. Measure the times below against
    /// it, since a viewer's clock can differ.
    pub now: u64,
    pub agents: Vec<Agent>,
    /// Running jobs and the ones that just finished, newest first.
    pub jobs: Vec<Job>,
    /// None until the machine has taken its first readings.
    pub load: Option<Load>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Agent {
    pub session: Session,
    /// When it entered its current state, in Unix seconds. Unknown for a
    /// state last reported to a host that did not record the time.
    pub since: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Load {
    /// Percent of all cores, oldest first, one reading every
    /// [`Load::PERIOD`] seconds.
    pub cpu: Vec<u8>,
    /// Percent, as `cpu`. Empty when this machine cannot report it.
    pub gpu: Vec<u8>,
    pub memory: Amount,
    /// The disk that holds the user's home folder.
    pub disk: Amount,
    /// What each session's programs and jobs use here, busiest first.
    pub sessions: Vec<SessionLoad>,
}

impl Load {
    pub const PERIOD: u64 = 2;
    pub const READINGS: usize = 30;
}

/// Bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Amount {
    pub used: u64,
    pub total: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionLoad {
    /// The session's machine, which is not this one for a job another
    /// machine's session started here.
    pub machine: String,
    pub session: SurfaceId,
    /// Percent of all cores.
    pub cpu: u8,
    pub memory: u64,
}
