use crate::encode::pprof::{StringID, StringTable};
use crate::forksafety::LeakableMutex;
use std::sync::{Mutex, MutexGuard};

static STRING_TABLE: LeakableMutex<StringTable> = LeakableMutex::new();

/// The shared table, for the dump paths that have to materialize it.
///
/// LOCK ORDER: acquire this before any profile-builder lock (such as the one
/// in `crate::memory`), never the reverse. `dump_pprof` needs both at once;
/// interning needs only this one.
pub fn string_table() -> &'static Mutex<StringTable> {
    STRING_TABLE.mutex()
}

/// The shared table, locked to intern a batch of strings: the memory profiler
/// interns two per frame of a sampled stack, and takes the lock once per
/// stack.
///
/// Holds only this table's lock, and allocates only with the Rust allocator,
/// so the memory profiler's allocator hooks may use it. The lock order of
/// [`string_table`] applies: never lock it while holding a profile-builder
/// lock.
pub(crate) struct Interner {
    /// `None` if the table is poisoned.
    table: Option<MutexGuard<'static, StringTable>>,
}

impl Interner {
    /// Locks the shared table.
    pub(crate) fn lock() -> Self {
        Self {
            table: STRING_TABLE.mutex().lock().ok(),
        }
    }

    /// Interns `s`. An empty string, or a poisoned table, gives index 0 (the
    /// empty string).
    pub(crate) fn intern(&mut self, s: &str) -> StringID {
        match &mut self.table {
            Some(table) if !s.is_empty() => table.add(s),
            _ => StringID::EMPTY,
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intern_dedupes_strings_and_maps_empty_to_zero() {
        let mut strings = Interner::lock();
        let a = strings.intern("interner::tests::alpha");
        let b = strings.intern("interner::tests::alpha");
        let c = strings.intern("interner::tests::beta");
        let empty = strings.intern("");
        drop(strings);
        // A later lock sees the same table.
        let again = Interner::lock().intern("interner::tests::alpha");

        assert_eq!(a.index, b.index, "the same string must intern to one index");
        assert_ne!(
            a.index, c.index,
            "distinct strings must get distinct indices"
        );
        assert_ne!(
            a.index, 0,
            "a non-empty string must never collide with \"\""
        );
        assert_eq!(empty.index, 0);
        assert_eq!(again.index, a.index);
    }
}
