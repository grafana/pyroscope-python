use crate::encode::pprof::{StringID, StringTable};
use crate::forksafety::LeakableMutex;
use std::sync::Mutex;

static STRING_TABLE: LeakableMutex<StringTable> = LeakableMutex::new();

/// The shared table, for the dump paths that have to materialize it.
///
/// LOCK ORDER: acquire this before any profile-builder lock (such as the one
/// in `crate::memory`), never the reverse. `dump_pprof` needs both at once;
/// interning needs only this one.
pub fn string_table() -> &'static Mutex<StringTable> {
    STRING_TABLE.mutex()
}

/// Interns `s` in the shared table. An empty string, or a poisoned table, gives
/// index 0 (the empty string).
///
/// Takes only this table's lock, and allocates only with the Rust allocator, so
/// the memory profiler's allocator hooks may call it.
pub(crate) fn intern(s: &str) -> StringID {
    if s.is_empty() {
        return StringID::EMPTY;
    }
    match STRING_TABLE.mutex().lock() {
        Ok(mut string_table) => string_table.add(s),
        Err(_) => StringID::EMPTY,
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
        let a = intern("interner::tests::alpha");
        let b = intern("interner::tests::alpha");
        let c = intern("interner::tests::beta");

        assert_eq!(a.index, b.index, "the same string must intern to one index");
        assert_ne!(
            a.index, c.index,
            "distinct strings must get distinct indices"
        );
        assert_ne!(
            a.index, 0,
            "a non-empty string must never collide with \"\""
        );
        assert_eq!(intern("").index, 0);
    }
}
