use crate::utils::TimeRange;
use prost::Message;
use pyo3::prelude::*;
use pyroscope_python_memalloc as memalloc;

#[derive(Clone)]
pub struct Config {
    pub enabled: bool,
    pub enable_mem_domain: bool,
    pub max_nframe: u16,
    pub heap_sample_size: u64,
}

pub fn start(py: Python<'_>, config: &Config) -> Result<(), memalloc::StartError> {
    if !config.enabled {
        return Ok(());
    }
    memalloc::start(
        py,
        memalloc::Config {
            interval: config.heap_sample_size,
            max_frames: config.max_nframe,
            mem_domain: config.enable_mem_domain,
        },
    )
}

pub fn stop(py: Python<'_>) {
    memalloc::stop(py);
}

pub fn dump_pprof(time_range: &TimeRange) -> Option<Vec<u8>> {
    // try_attach skips the snapshot while finalizing on 3.13+ only; on
    // older Pythons the atexit hook is the actual protection.
    let snapshot = Python::try_attach(memalloc::snapshot)??;
    Some(snapshot.into_profile(time_range)?.encode_to_vec())
}
