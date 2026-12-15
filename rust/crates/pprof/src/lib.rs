//! Pprof builders, interned strings, shared frame types and protobuf definitions.
//! This crate has no dependency on Python, SDK sessions, transports or samplers.

pub mod proto;
mod time_range;
pub use time_range::TimeRange;

use crate::ffi::FFIInternedString;
use crate::ffi::{FFIFrame, FFISampleValues};
use crate::proto::{Function, Label, Line, Location, Profile, Sample, ValueType};
use hashbrown::Equivalent;
use hashbrown::hash_map::EntryRef;
use std::borrow::Borrow;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
#[repr(C)]
pub enum PprofBuilderType {
    Memory,
}

/// What a `PProfBuilder` is building: the sample types it emits, and the value
/// layout of one accumulated row.
pub trait ProfileKind {
    /// One slot per `sample_type`, in the same order.
    type Values: Copy + AsRef<[i64]> + AsMut<[i64]>;
    /// What `period` is derived from: a sample rate in Hz, a byte interval, ...
    type PeriodConfig: Copy;

    /// Assigns rather than appends, so a dump path may re-set it every window
    /// after `take_profile_and_reset` has emptied the profile.
    fn set_profile_type(
        profile: &mut Profile,
        strings: &mut StringTable,
        period: Self::PeriodConfig,
    );
}

/// A kind whose samples cross the FFI boundary as `FFISampleValues`.
pub trait FfiProfileKind: ProfileKind {
    fn value_slots(values: &FFISampleValues) -> Self::Values;
}

pub struct MemoryProfile;
pub struct PySpyProfile;

pub struct PProfBuilder<K: ProfileKind> {
    profile: Profile,
    functions: HashMap<FunctionMirror, u64>,
    locations: HashMap<LocationMirror, u64>,
    ffi_samples: hashbrown::HashMap<SampleKey, K::Values>,
    ffi_locations_scratch: Vec<u64>,
}

/// A string label of a sample, interned in the profile's [`StringTable`].
#[derive(Hash, PartialEq, Eq, Clone, Debug)]
pub struct StringLabel {
    pub key: StringID,
    pub value: StringID,
}

/// Accumulated samples are keyed by their stack and their labels.
#[derive(Hash, PartialEq, Eq)]
struct SampleKey {
    locations: Vec<u64>,
    labels: Vec<StringLabel>,
}

/// Borrowed [`SampleKey`]: looks up an accumulated sample without allocating.
/// The field types hash like the owned ones.
#[derive(Hash)]
struct SampleKeyRef<'a> {
    locations: &'a [u64],
    labels: &'a [StringLabel],
}

impl Equivalent<SampleKey> for SampleKeyRef<'_> {
    fn equivalent(&self, key: &SampleKey) -> bool {
        self.locations == key.locations.as_slice() && self.labels == key.labels.as_slice()
    }
}

impl From<&SampleKeyRef<'_>> for SampleKey {
    fn from(key: &SampleKeyRef<'_>) -> Self {
        SampleKey {
            locations: key.locations.to_vec(),
            labels: key.labels.to_vec(),
        }
    }
}
#[derive(Hash, PartialEq, Eq, Clone)]
pub struct LocationMirror {
    pub function_id: u64,
    pub line: i64,
}

#[derive(Hash, PartialEq, Eq, Clone)]
pub struct FunctionMirror {
    pub name: StringID,
    pub filename: StringID,
}

impl ProfileKind for MemoryProfile {
    type Values = [i64; 4];
    type PeriodConfig = u64;

    fn set_profile_type(profile: &mut Profile, strings: &mut StringTable, heap_sample_rate: u64) {
        profile.sample_type = vec![
            ValueType {
                r#type: strings.add("alloc_objects").pprof(),
                unit: strings.add("count").pprof(),
            },
            ValueType {
                r#type: strings.add("alloc_space").pprof(),
                unit: strings.add("bytes").pprof(),
            },
            ValueType {
                r#type: strings.add("inuse_objects").pprof(),
                unit: strings.add("count").pprof(),
            },
            ValueType {
                r#type: strings.add("inuse_space").pprof(),
                unit: strings.add("bytes").pprof(),
            },
        ];
        profile.period = heap_sample_rate as i64;
        profile.period_type = Some(ValueType {
            r#type: strings.add("space").pprof(),
            unit: strings.add("bytes").pprof(),
        });
    }
}

impl FfiProfileKind for MemoryProfile {
    fn value_slots(values: &FFISampleValues) -> Self::Values {
        [
            values.alloc_count as i64,
            values.alloc_space as i64,
            values.heap_count as i64,
            values.heap_space as i64,
        ]
    }
}

impl ProfileKind for PySpyProfile {
    type Values = [i64; 1];
    type PeriodConfig = u32;

    fn set_profile_type(profile: &mut Profile, strings: &mut StringTable, sample_rate: u32) {
        profile.sample_type = vec![ValueType {
            r#type: strings.add("cpu").pprof(),
            unit: strings.add("nanoseconds").pprof(),
        }];
        profile.period = 1_000_000_000 / sample_rate as i64;
        profile.period_type = Some(ValueType {
            r#type: strings.add("cpu").pprof(),
            unit: strings.add("nanoseconds").pprof(),
        });
    }
}

impl<K: ProfileKind> Default for PProfBuilder<K> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: ProfileKind> PProfBuilder<K> {
    pub fn new() -> Self {
        PProfBuilder {
            functions: HashMap::new(),
            locations: HashMap::new(),
            ffi_samples: hashbrown::HashMap::new(),
            ffi_locations_scratch: Vec::new(),
            profile: Profile {
                sample_type: vec![],
                sample: vec![],
                mapping: vec![],
                location: vec![],
                function: vec![],
                string_table: vec![],
                drop_frames: 0,
                keep_frames: 0,
                time_nanos: 0,
                duration_nanos: 0,
                period_type: None,
                period: 0,
                comment: vec![],
                default_sample_type: 0,
            },
        }
    }

    /// Finish an owned profile, including an empty profile's type and time metadata.
    pub fn into_profile(mut self, strings: StringTable) -> Profile {
        self.flush_ffi_samples();
        self.profile.string_table = strings.into_pprof_table();
        self.profile
    }

    pub fn set_time_range(&mut self, time_range: &TimeRange) {
        //todo fix casts before April 2262
        let start_time_nanos = time_range.start_time_unix().as_nanos() as u64;
        let duration_nanos = time_range.duration().as_nanos() as u64;
        self.profile.time_nanos = start_time_nanos as i64;
        self.profile.duration_nanos = duration_nanos as i64;
    }

    pub fn set_profile_type(&mut self, strings: &mut StringTable, period: K::PeriodConfig) {
        K::set_profile_type(&mut self.profile, strings, period);
    }

    fn flush_ffi_samples(&mut self) {
        self.profile.sample.reserve(self.ffi_samples.len());
        for (key, value) in self.ffi_samples.drain() {
            self.profile.sample.push(Sample {
                location_id: key.locations,
                value: value.as_ref().to_vec(),
                label: key
                    .labels
                    .iter()
                    .map(|label| Label {
                        key: label.key.pprof(),
                        str: label.value.pprof(),
                        num: 0,
                        num_unit: 0,
                    })
                    .collect(),
            });
        }
    }

    pub fn add_function_mirror(&mut self, fm: FunctionMirror) -> u64 {
        let v = self.functions.get(&fm);
        if let Some(v) = v {
            return *v;
        }
        assert_ne!(self.functions.len(), self.profile.function.len() + 1);
        let id: u64 = self.functions.len() as u64 + 1;
        let f = Function {
            id,
            name: fm.name.pprof(),
            system_name: 0,
            filename: fm.filename.pprof(),
            start_line: 0,
        };
        self.functions.insert(fm, id);
        self.profile.function.push(f);
        id
    }

    pub fn add_location_mirror(&mut self, lm: LocationMirror) -> u64 {
        let v = self.locations.get(&lm);
        if let Some(v) = v {
            return *v;
        }
        assert_ne!(self.locations.len(), self.profile.location.len() + 1);
        let id: u64 = self.locations.len() as u64 + 1;
        let l = Location {
            id,
            mapping_id: 0,
            address: 0,
            line: vec![Line {
                function_id: lm.function_id,
                line: lm.line,
            }],
            is_folded: false,
        };
        self.locations.insert(lm, id);
        self.profile.location.push(l);
        id
    }

    pub fn reset(&mut self) {
        self.profile.sample.clear();
        self.profile.function.clear();
        self.profile.location.clear();
        self.profile.string_table.clear();
        self.profile.time_nanos = 0;
        self.profile.duration_nanos = 0;
        self.locations.clear();
        self.functions.clear();
        self.ffi_samples.clear();
        self.ffi_locations_scratch.clear();
    }
    pub fn take_profile_and_reset(
        &mut self,
        st: &StringTable,
        time_range: &TimeRange,
    ) -> Option<Profile> {
        self.flush_ffi_samples();
        if self.profile.sample.is_empty() {
            self.reset();
            return None;
        }
        self.set_time_range(time_range);
        st.clone_pprof_table(&mut self.profile.string_table);
        let profile = std::mem::take(&mut self.profile);
        self.reset();
        Some(profile)
    }

    /// Accumulate interned frames in leaf-to-root order, copying the location list only
    /// for a previously unseen stack. Callers may reuse their frame storage immediately.
    pub fn add_sample(
        &mut self,
        frames: impl IntoIterator<Item = (FunctionMirror, i64)>,
        sample_values: K::Values,
    ) {
        self.add_labeled_sample(frames, &[], sample_values);
    }

    /// Like [`Self::add_sample`], for a sample with string labels. Samples accumulate only
    /// with samples of the same stack and the same labels in the same order.
    pub fn add_labeled_sample(
        &mut self,
        frames: impl IntoIterator<Item = (FunctionMirror, i64)>,
        labels: &[StringLabel],
        sample_values: K::Values,
    ) {
        let mut location_ids = std::mem::take(&mut self.ffi_locations_scratch);
        location_ids.clear();
        let frames = frames.into_iter();
        location_ids.reserve(frames.size_hint().0);
        for (function, line) in frames {
            let function_id = self.add_function_mirror(function);
            location_ids.push(self.add_location_mirror(LocationMirror { function_id, line }));
        }

        let key = SampleKeyRef {
            locations: &location_ids,
            labels,
        };
        match self.ffi_samples.entry_ref(&key) {
            EntryRef::Occupied(mut entry) => {
                let accumulated = entry.get_mut().as_mut();
                for (accumulated, value) in accumulated.iter_mut().zip(sample_values.as_ref()) {
                    *accumulated = accumulated.saturating_add(*value);
                }
            }
            EntryRef::Vacant(entry) => {
                entry.insert_entry_with_key(SampleKey::from(&key), sample_values);
            }
        }
        self.ffi_locations_scratch = location_ids;
    }
}

impl<K: FfiProfileKind> PProfBuilder<K> {
    pub fn add_ffi_sample(&mut self, frames: &[FFIFrame], values: &FFISampleValues) {
        self.add_sample(
            frames.iter().map(|f| {
                (
                    FunctionMirror {
                        name: (&f.function_name).into(),
                        filename: (&f.file_name).into(),
                    },
                    f.line as i64,
                )
            }),
            K::value_slots(values),
        );
    }
}

impl PProfBuilder<PySpyProfile> {
    pub fn add_stacktrace<'a>(
        &mut self,
        strings: &mut StringTable,
        frames: impl IntoIterator<Item = (&'a str, &'a str, i64)>,
        tags: impl IntoIterator<Item = (&'a str, &'a str)>,
        value: usize,
    ) {
        let mut sample = Sample {
            location_id: vec![],
            value: vec![value as i64 * self.profile.period],
            label: vec![],
        };
        for (name, filename, line) in frames {
            let name = strings.add(name);
            let filename = strings.add(filename);
            let function_id = self.add_function_mirror(FunctionMirror { name, filename });
            let location_id = self.add_location_mirror(LocationMirror { function_id, line });
            sample.location_id.push(location_id);
        }
        for (key, value) in tags {
            sample.label.push(Label {
                key: strings.add(key).pprof(),
                str: strings.add(value).pprof(),
                num: 0,
                num_unit: 0,
            });
        }
        self.profile.sample.push(sample);
    }
}

#[derive(Hash, PartialEq, Eq, Clone, Debug)]
pub struct StringID {
    pub index: u32,
}

impl StringID {
    pub(crate) fn pprof(&self) -> i64 {
        self.index as i64
    }
}

impl StringID {
    pub fn new(vec: &hashbrown::HashMap<StringSetKey, ()>) -> Self {
        let id: usize = vec.len();
        assert!(id < u32::MAX as usize);
        let id: u32 = id as u32;
        Self { index: id }
    }
    pub fn empty_ffi_string() -> FFIInternedString {
        FFIInternedString { index: 0 }
    }
}

impl From<&FFIInternedString> for StringID {
    fn from(value: &FFIInternedString) -> Self {
        Self { index: value.index }
    }
}

impl From<&StringID> for FFIInternedString {
    fn from(value: &StringID) -> Self {
        Self { index: value.index }
    }
}

pub struct StringTable {
    pub set: hashbrown::HashMap<StringSetKey, ()>,
}

pub struct StringSetKey {
    pub str: String,
    pub index: StringID,
}

impl Borrow<str> for StringSetKey {
    fn borrow(&self) -> &str {
        &self.str
    }
}

// impl Borrow<String> for StringSetKey {
//     fn borrow(&self) -> &String {
//         &self.str
//     }
// }

impl Hash for StringSetKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.str.hash(state)
    }
}

impl PartialEq<Self> for StringSetKey {
    fn eq(&self, other: &Self) -> bool {
        self.str == other.str
    }
}

impl Eq for StringSetKey {}

impl Default for StringTable {
    fn default() -> Self {
        Self::new()
    }
}

impl StringTable {
    pub fn new() -> Self {
        let mut s = Self {
            set: hashbrown::HashMap::new(),
        };
        s.add("");
        s
    }

    /// Drop interned strings and invalidate their IDs while retaining table capacity.
    /// The empty string is reinserted at index zero.
    pub fn clear(&mut self) {
        self.set.clear();
        self.add("");
    }

    pub fn add(&mut self, s: &str) -> StringID {
        let next_id = StringID::new(&self.set);
        let k = self.set.entry_ref(s);
        match k {
            EntryRef::Occupied(v) => v.key().index.clone(),
            EntryRef::Vacant(v) => {
                let k = StringSetKey {
                    str: s.to_owned(),
                    index: next_id.clone(),
                };
                v.insert_entry_with_key(k, ());
                next_id
            }
        }
    }

    #[cfg(debug_assertions)]
    pub fn debug_get_ffi(&self, id: &FFIInternedString) -> &str {
        self.set
            .iter()
            .find(|it| it.0.index.index == id.index)
            .map(|it| it.0.str.as_str())
            .unwrap_or("NOT FOUND WTF")
    }

    pub fn memory_size_bytes(&self) -> usize {
        let mut sz: usize = self.set.allocation_size();
        for x in self.set.keys() {
            sz += x.str.len();
        }
        sz
    }

    pub fn into_pprof_table(self) -> Vec<String> {
        let mut v = vec!["".to_string(); self.set.len()];
        for x in self.set.into_keys() {
            let idx = x.index.index as usize;
            v[idx] = x.str;
        }
        v
    }

    pub fn clone_pprof_table(&self, dst: &mut Vec<String>) {
        dst.clear();
        dst.resize(self.set.len(), String::new());
        for x in self.set.keys() {
            let idx = x.index.index as usize;
            dst[idx] = x.str.clone();
        }
    }
}

pub mod ffi {
    use std::ffi::{c_char, c_int};

    #[repr(C)]
    pub struct FFIFrame {
        pub function_name: FFIInternedString,
        pub file_name: FFIInternedString,
        pub line: c_int,
    }

    #[repr(C)]
    pub struct FFIStringView {
        pub data: *const c_char,
        pub len: usize,
    }

    #[repr(C)]
    pub struct FFISampleValues {
        pub alloc_space: usize,
        pub alloc_count: usize,
        pub heap_space: usize,
        pub heap_count: usize,
    }

    #[repr(C)]
    pub struct FFIInternedString {
        pub index: u32,
    }
}

#[cfg(test)]
mod tests {
    use super::ffi::{FFIFrame, FFIInternedString, FFISampleValues};
    use super::{
        FunctionMirror, LocationMirror, MemoryProfile, PProfBuilder, PySpyProfile, StringID,
        StringLabel, StringTable,
    };
    use crate::TimeRange;
    use std::time::{Duration, UNIX_EPOCH};

    fn frame(function_name: u32, file_name: u32, line: i32) -> FFIFrame {
        FFIFrame {
            function_name: FFIInternedString {
                index: function_name,
            },
            file_name: FFIInternedString { index: file_name },
            line,
        }
    }

    fn values(
        heap_space: usize,
        heap_count: usize,
        alloc_space: usize,
        alloc_count: usize,
    ) -> FFISampleValues {
        FFISampleValues {
            heap_space,
            heap_count,
            alloc_space,
            alloc_count,
        }
    }

    #[test]
    fn equal_ffi_stacks_are_accumulated_element_wise() {
        let mut builder = PProfBuilder::<MemoryProfile>::new();
        let frames = [frame(1, 2, 10), frame(3, 4, 20)];

        builder.add_ffi_sample(&frames, &values(0, 0, 100, 2));
        builder.add_ffi_sample(&frames, &values(300, 4, 0, 0));

        assert_eq!(builder.ffi_samples.len(), 1);
        assert!(builder.profile.sample.is_empty());

        builder.flush_ffi_samples();

        assert_eq!(builder.profile.sample.len(), 1);
        assert_eq!(builder.profile.sample[0].value, vec![2, 100, 4, 300]);
    }

    /// take_profile_and_reset mem::takes the profile, so the dump path re-sets
    /// the sample types every window. Assigning rather than pushing them is
    /// what keeps that idempotent.
    #[test]
    fn memory_profile_type_is_idempotent() {
        let mut builder = PProfBuilder::<MemoryProfile>::new();
        let mut strings = StringTable::new();

        builder.set_profile_type(&mut strings, 512 * 1024);
        builder.set_profile_type(&mut strings, 512 * 1024);

        assert_eq!(builder.profile.sample_type.len(), 4);
        assert_eq!(builder.profile.period, 512 * 1024);
    }

    #[test]
    fn samples_accumulate_per_stack_and_label_set() {
        let mut strings = StringTable::new();
        let mut builder = PProfBuilder::<PySpyProfile>::new();
        let stack = |name: &str, strings: &mut StringTable| {
            let filename = strings.add("app.py");
            let name = strings.add(name);
            [
                (
                    FunctionMirror {
                        name,
                        filename: filename.clone(),
                    },
                    20,
                ),
                (
                    FunctionMirror {
                        name: strings.add("main"),
                        filename,
                    },
                    10,
                ),
            ]
        };
        let label = |key: &str, value: &str, strings: &mut StringTable| StringLabel {
            key: strings.add(key),
            value: strings.add(value),
        };
        let a = [
            label("span_id", "00000000000000aa", &mut strings),
            label("span_name", "GET /a", &mut strings),
        ];
        let b = [label("span_id", "00000000000000bb", &mut strings)];
        let work = stack("work", &mut strings);
        let idle = stack("idle", &mut strings);
        builder.add_labeled_sample(work.clone(), &a, [1]);
        builder.add_labeled_sample(work.clone(), &b, [2]);
        builder.add_sample(work.clone(), [4]);
        builder.add_labeled_sample(work.clone(), &a, [8]);
        builder.add_labeled_sample(idle.clone(), &a, [16]);
        builder.add_sample(work, [32]);

        let profile = builder.into_profile(strings);
        let mut actual: Vec<_> = profile
            .sample
            .iter()
            .map(|sample| {
                let stack: Vec<_> = sample
                    .location_id
                    .iter()
                    .rev()
                    .map(|id| {
                        let line = &profile.location[*id as usize - 1].line[0];
                        let function = &profile.function[line.function_id as usize - 1];
                        (
                            profile.string_table[function.name as usize].as_str(),
                            line.line,
                        )
                    })
                    .collect();
                let labels: Vec<_> = sample
                    .label
                    .iter()
                    .map(|label| {
                        assert_eq!((label.num, label.num_unit), (0, 0));
                        (
                            profile.string_table[label.key as usize].as_str(),
                            profile.string_table[label.str as usize].as_str(),
                        )
                    })
                    .collect();
                (stack, labels, sample.value.clone())
            })
            .collect();
        actual.sort();
        let work = vec![("main", 10), ("work", 20)];
        let a = vec![("span_id", "00000000000000aa"), ("span_name", "GET /a")];
        let mut expected = vec![
            (work.clone(), a.clone(), vec![9]),
            (work.clone(), vec![("span_id", "00000000000000bb")], vec![2]),
            (work, vec![], vec![36]),
            (vec![("main", 10), ("idle", 20)], a, vec![16]),
        ];
        expected.sort();
        assert_eq!(actual, expected, "{profile:#?}");
    }

    #[test]
    fn distinct_ffi_stacks_remain_distinct() {
        let mut builder = PProfBuilder::<MemoryProfile>::new();

        builder.add_ffi_sample(&[frame(1, 2, 10)], &values(0, 0, 100, 1));
        builder.add_ffi_sample(&[frame(1, 2, 20)], &values(0, 0, 200, 2));
        builder.flush_ffi_samples();

        assert_eq!(builder.profile.sample.len(), 2);
        let mut sample_values: Vec<_> = builder
            .profile
            .sample
            .iter()
            .map(|sample| sample.value.clone())
            .collect();
        sample_values.sort();
        assert_eq!(sample_values, vec![vec![1, 100, 0, 0], vec![2, 200, 0, 0]]);
    }

    #[test]
    fn take_profile_and_reset_moves_samples_and_resets() {
        let mut builder = PProfBuilder::<MemoryProfile>::new();
        let mut strings = StringTable::new();
        let time_range = TimeRange::new(UNIX_EPOCH, UNIX_EPOCH + Duration::from_secs(10)).unwrap();

        builder.set_profile_type(&mut strings, 512 * 1024);
        builder.add_ffi_sample(&[frame(1, 2, 10)], &values(300, 2, 100, 1));

        let profile = builder
            .take_profile_and_reset(&strings, &time_range)
            .expect("expected a profile with samples");
        assert_eq!(profile.sample.len(), 1);
        assert_eq!(profile.sample[0].value, vec![1, 100, 2, 300]);
        assert_eq!(profile.sample_type.len(), 4);
        assert_eq!(profile.string_table.len(), strings.set.len());
        assert_eq!(profile.duration_nanos, 10_000_000_000);

        assert!(
            builder
                .take_profile_and_reset(&strings, &time_range)
                .is_none()
        );
    }

    #[test]
    fn reset_discards_accumulated_ffi_samples() {
        let mut builder = PProfBuilder::<MemoryProfile>::new();
        let frames = [frame(1, 2, 10)];

        builder.add_ffi_sample(&frames, &values(0, 0, 100, 1));
        builder.reset();
        builder.add_ffi_sample(&frames, &values(0, 0, 200, 2));
        builder.flush_ffi_samples();

        assert_eq!(builder.profile.sample.len(), 1);
        assert_eq!(builder.profile.sample[0].value, vec![2, 200, 0, 0]);
    }

    #[test]
    fn new_string_table_interns_empty_at_zero() {
        // Every "interning failed, so index 0" path in encode::interner
        // depends on index 0 being the empty string.
        let mut strings = StringTable::new();
        assert_eq!(strings.add("").index, 0);
    }

    #[test]
    fn clear_reuses_capacity_and_resets_string_ids() {
        let mut strings = StringTable::new();
        strings.set.reserve(128);
        strings.add(&"old name".repeat(1024));
        strings.add("old filename.py");
        let capacity = strings.set.capacity();
        let allocation_size = strings.set.allocation_size();
        strings.clear();
        assert_eq!(strings.set.capacity(), capacity);
        assert_eq!(strings.memory_size_bytes(), allocation_size);
        assert_eq!(strings.set.len(), 1);
        assert_eq!(strings.add("").index, 0);
        assert_eq!(strings.add("new filename.py").index, 1);
        assert_eq!(strings.into_pprof_table(), ["", "new filename.py"]);
    }

    #[test]
    fn take_profile_and_reset_leaves_the_string_table_intact() {
        // The master table is shared by every profiler and must survive every
        // upload window: indices handed out to C++ in one window still have to
        // resolve in the next, because live tracebacks keep holding them.
        // dump_pprof is feature-gated and needs Python attached, so the
        // property is tested directly here.
        let mut builder = PProfBuilder::<MemoryProfile>::new();
        let mut strings = StringTable::new();
        let time_range = TimeRange::new(UNIX_EPOCH, UNIX_EPOCH + Duration::from_secs(10)).unwrap();

        let kept = strings.add("some.module:some_function");
        let len_before = strings.set.len();

        builder.set_profile_type(&mut strings, 512 * 1024);
        builder.add_ffi_sample(&[frame(kept.index, 2, 10)], &values(300, 2, 100, 1));
        builder
            .take_profile_and_reset(&strings, &time_range)
            .expect("a profile with one sample");

        // The table only ever grows here. set_memory_profile_type adds seven
        // distinct strings -- alloc_objects, alloc_space, inuse_objects,
        // inuse_space, count, bytes, space -- with "count" and "bytes" reused
        // across the four value types rather than re-added.
        assert_eq!(strings.set.len(), len_before + 7);
        assert_eq!(strings.add("some.module:some_function").index, kept.index);
    }

    #[test]
    fn functions_dedupe_on_name_and_filename_while_locations_keep_the_line() {
        // This is the guarantee that replaces Datadog::intern_function. The
        // renderer no longer interns functions or caches function ids; it just
        // pushes (name_id, file_id, line) and relies on add_function_mirror
        // deduping on exactly (name, filename) -- upstream's key, modulo
        // system_name, which both sides leave empty.
        let mut builder = PProfBuilder::<MemoryProfile>::new();

        let a = builder.add_function_mirror(FunctionMirror {
            name: StringID { index: 1 },
            filename: StringID { index: 2 },
        });
        let b = builder.add_function_mirror(FunctionMirror {
            name: StringID { index: 1 },
            filename: StringID { index: 2 },
        });
        let c = builder.add_function_mirror(FunctionMirror {
            name: StringID { index: 1 },
            filename: StringID { index: 3 },
        });

        assert_eq!(a, b, "same (name, filename) must be one function");
        assert_ne!(a, c, "a different filename must be a different function");
        assert_eq!(
            builder.profile.function.len(),
            2,
            "one emitted Function per distinct (name, filename)"
        );

        // The line lives on the location, not the function, so the same
        // function at two lines is two locations.
        let l10 = builder.add_location_mirror(LocationMirror {
            function_id: a,
            line: 10,
        });
        let l20 = builder.add_location_mirror(LocationMirror {
            function_id: a,
            line: 20,
        });
        let l10_again = builder.add_location_mirror(LocationMirror {
            function_id: a,
            line: 10,
        });

        assert_ne!(l10, l20, "same function at two lines is two locations");
        assert_eq!(l10, l10_again, "identical locations must dedupe");
        assert_eq!(builder.profile.location.len(), 2);
    }
}
