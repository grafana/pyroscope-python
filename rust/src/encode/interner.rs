use crate::encode::pprof::StringTable;
use crate::forksafety::LeakableMutex;
use std::sync::Mutex;

static STRING_TABLE: LeakableMutex<StringTable> = LeakableMutex::new();

/// The shared table, for the dump paths that have to materialize it.
///
/// LOCK ORDER: acquire this before any profile-builder lock (such as the one
/// in `crate::memory`), never the reverse. `dump_pprof` needs both at once;
/// the memory profiler's interning needs only this one.
pub fn string_table() -> &'static Mutex<StringTable> {
    STRING_TABLE.mutex()
}

pub fn clear() {
    let mut st = STRING_TABLE
        .mutex()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *st = StringTable::new();
}

pub fn postfork_child() {
    #[cfg(not(miri))]
    STRING_TABLE.leak_and_reset();
    #[cfg(miri)]
    let _ = STRING_TABLE.leak_and_reset();
}
