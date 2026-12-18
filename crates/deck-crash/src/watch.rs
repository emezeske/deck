use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

/// A single atomic increment from the event loop. No I/O runs on the UI thread.
pub struct Pulse(Arc<AtomicU64>);

impl Pulse {
    pub fn tick(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

fn stalled() {
    tracing::warn!("no UI heartbeat for five seconds");
    let result = super::folder().and_then(|root| {
        super::report(
            &root,
            "client",
            std::process::id(),
            "UI heartbeat stalled",
            "No event-loop heartbeat for five seconds. Check the client log for recovery.",
        )
    });
    if let Err(error) = result {
        tracing::error!(%error, "recording missed heartbeat");
    }
}

pub fn watch_ui() -> Pulse {
    let counter = Arc::new(AtomicU64::new(0));
    let weak = Arc::downgrade(&counter);
    let result = std::thread::Builder::new()
        .name("ui-watch".into())
        .spawn(move || {
            let mut last = 0;
            let mut since = Instant::now();
            let mut reported = false;
            let mut sampled = Instant::now();
            loop {
                std::thread::sleep(Duration::from_secs(1));
                let Some(value) = weak.upgrade() else { break };
                let next = value.load(Ordering::Relaxed);
                // A suspended machine can pause both loops for hours.
                if sampled.elapsed() > Duration::from_secs(3) {
                    since = Instant::now();
                }
                sampled = Instant::now();
                if next != last {
                    if reported {
                        tracing::warn!(elapsed = ?since.elapsed(), "UI heartbeat recovered");
                    }
                    last = next;
                    since = Instant::now();
                    reported = false;
                } else if !reported && since.elapsed() >= Duration::from_secs(5) {
                    reported = true;
                    stalled();
                }
            }
        });
    if let Err(error) = result {
        tracing::error!(%error, "starting UI watchdog");
    }
    Pulse(counter)
}
