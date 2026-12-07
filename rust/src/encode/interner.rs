use crate::encode::pprof::ffi::FFIInternedString;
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

/// Interns `s` into the shared table. Every failure mode (an empty string, a
/// poisoned lock) yields index 0, the id of the empty string.
pub fn intern(s: &str) -> FFIInternedString {
    if s.is_empty() {
        return StringID::empty_ffi_string();
    }
    match STRING_TABLE.mutex().lock() {
        Ok(mut string_table) => (&string_table.add(s)).into(),
        Err(_) => StringID::empty_ffi_string(),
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
    fn intern_deduplicates_and_reserves_the_empty_id() {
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
