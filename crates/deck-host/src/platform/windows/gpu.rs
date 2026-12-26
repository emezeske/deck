//! GPU load from Windows' own performance counters, which cover every
//! vendor's GPU, unlike the tools that come with a driver.
use anyhow::{Context as _, ensure};
use std::collections::HashMap;
use windows::Win32::System::Performance::{
    PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_VALID_DATA, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE,
    PDH_HCOUNTER, PDH_HQUERY, PDH_MORE_DATA, PdhAddEnglishCounterW, PdhCloseQuery,
    PdhCollectQueryData, PdhGetFormattedCounterArrayW, PdhOpenQueryW,
};
use windows::core::w;

pub(crate) struct GpuMeter {
    query: PDH_HQUERY,
    counter: PDH_HCOUNTER,
}

impl GpuMeter {
    /// Load is a difference between two samples. This takes the first, so
    /// leave some time before `read`.
    pub(crate) fn open() -> anyhow::Result<Self> {
        let mut query = PDH_HQUERY::default();
        // SAFETY: The query is a live out pointer. No data source means the
        // running system.
        check(unsafe { PdhOpenQueryW(None, 0, &raw mut query) })
            .context("opening a performance query")?;
        // Owns the query from here, so an early return closes it.
        let mut meter = Self {
            query,
            counter: PDH_HCOUNTER::default(),
        };
        // The plain function takes the counter's name in the system's language.
        // SAFETY: The query is open and the counter is a live out pointer.
        check(unsafe {
            PdhAddEnglishCounterW(
                meter.query,
                w!(r"\GPU Engine(*)\Utilization Percentage"),
                0,
                &raw mut meter.counter,
            )
        })
        .context("finding the GPU counters")?;
        meter.collect()?;
        Ok(meter)
    }

    fn collect(&self) -> anyhow::Result<()> {
        // SAFETY: The query stays open until this is dropped.
        check(unsafe { PdhCollectQueryData(self.query) }).context("sampling the GPU counters")
    }

    /// The load of the busiest engine since the previous sample, in percent.
    pub(crate) fn read(&self) -> anyhow::Result<f64> {
        const ITEM: usize = size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>();
        self.collect()?;
        let mut items: Vec<PDH_FMT_COUNTERVALUE_ITEM_W> = Vec::new();
        let mut count = 0;
        // The first call only asks for the size.
        for _ in 0..2 {
            let mut bytes = u32::try_from(items.len() * ITEM).context("too many GPU counters")?;
            let buffer = (!items.is_empty()).then_some(items.as_mut_ptr());
            // SAFETY: The buffer is absent or holds `bytes` writable bytes,
            // aligned for its items.
            let status = unsafe {
                PdhGetFormattedCounterArrayW(
                    self.counter,
                    PDH_FMT_DOUBLE,
                    &raw mut bytes,
                    &raw mut count,
                    buffer,
                )
            };
            if status == PDH_MORE_DATA && items.is_empty() {
                // The names follow the items in the same buffer, so this
                // holds more items than `count`.
                items.resize(
                    (bytes as usize).div_ceil(ITEM),
                    PDH_FMT_COUNTERVALUE_ITEM_W::default(),
                );
                continue;
            }
            check(status).context("reading the GPU counters")?;
            break;
        }
        let samples = items.iter().take(count as usize).filter_map(|item| {
            // A process that just started or ended has no valid value.
            if !matches!(
                item.FmtValue.CStatus,
                PDH_CSTATUS_VALID_DATA | PDH_CSTATUS_NEW_DATA
            ) {
                return None;
            }
            // SAFETY: PDH terminated the name, which points into `items`. The
            // value was requested as a double.
            unsafe {
                Some((
                    item.szName.to_string().ok()?,
                    item.FmtValue.Anonymous.doubleValue,
                ))
            }
        });
        busiest_engine(samples).context("no GPU reported its load")
    }
}

impl Drop for GpuMeter {
    fn drop(&mut self) {
        // SAFETY: The query is open and nothing uses it afterward.
        if let Err(error) = check(unsafe { PdhCloseQuery(self.query) }) {
            tracing::warn!("closing the GPU counters: {error:#}");
        }
    }
}

fn check(status: u32) -> anyhow::Result<()> {
    ensure!(status == 0, "Windows performance counter error {status:#x}");
    Ok(())
}

/// Windows counts each process's share of each engine under a name such as
/// `pid_1234_luid_0x0_0xD937_phys_0_eng_0_engtype_3D`. Engines (3D, copy,
/// video) run side by side, so adding them up could pass 100%. Like Task
/// Manager, take the busiest.
fn busiest_engine(samples: impl Iterator<Item = (String, f64)>) -> Option<f64> {
    let mut engines = HashMap::<String, f64>::new();
    for (name, load) in samples {
        let Some((_, engine)) = name.split_once("_luid_") else {
            continue;
        };
        *engines.entry(engine.to_owned()).or_default() += load;
    }
    engines.into_values().max_by(f64::total_cmp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn processes_add_up_on_one_engine_but_engines_do_not() {
        let samples = [
            ("pid_1_luid_0x0_0xD937_phys_0_eng_0_engtype_3D", 30.),
            ("pid_22_luid_0x0_0xD937_phys_0_eng_0_engtype_3D", 25.),
            ("pid_1_luid_0x0_0xD937_phys_0_eng_8_engtype_Copy", 40.),
            ("unexpected", 90.),
            ("pid_1_luid_0x0_0xA19C_phys_0_eng_0_engtype_3D", 50.),
        ];
        let samples = samples.map(|(name, load)| (name.to_owned(), load));
        assert_eq!(busiest_engine(samples.into_iter()), Some(55.));
        assert_eq!(busiest_engine(std::iter::empty()), None);
    }
}
