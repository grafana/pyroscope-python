use crate::utils::TimeRange;
use prost::Message;
use pyo3::prelude::*;
use pyroscope_python_memalloc as memalloc;

pub fn dump_pprof(time_range: &TimeRange) -> Option<Vec<u8>> {
    // try_attach skips the snapshot while finalizing on 3.13+ only; on
    // older Pythons the atexit hook is the actual protection.
    let snapshot = Python::try_attach(memalloc::snapshot)??;
    Some(snapshot.into_profile(time_range)?.encode_to_vec())
}
