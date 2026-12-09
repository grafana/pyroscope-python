//! Pprof builders, interned strings, shared frame types and protobuf definitions.
//! This crate has no dependency on Python, SDK sessions, transports or samplers.

pub mod proto;
mod time_range;
pub use time_range::TimeRange;

use crate::ffi::FFIInternedString;
use crate::ffi::{FFIFrame, FFISampleValues};
use crate::proto::{Function, Label, Line, Location, Profile, Sample, ValueType};
use hashbrown::hash_map::EntryRef;
use hashbrown::{DefaultHashBuilder, HashTable, hash_table};
use std::collections::HashMap;
use std::hash::BuildHasher;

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
    ffi_samples: hashbrown::HashMap<Vec<u64>, K::Values>,
    ffi_locations_scratch: Vec<u64>,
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
        for (location_id, value) in self.ffi_samples.drain() {
            self.profile.sample.push(Sample {
                location_id,
                value: value.as_ref().to_vec(),
                label: vec![],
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

    /// Take the window's profile and reset the builder. The profile gets a copy
    /// of all of `st`, so `st` should hold only this window's strings.
    pub fn take_profile_and_reset(
        &mut self,
        st: &StringTable,
        time_range: &TimeRange,
    ) -> Option<Profile> {
        let mut profile = self.take_window(time_range)?;
        st.clone_pprof_table(&mut profile.string_table);
        Some(profile)
    }

    /// Take the window's profile and reset the builder. The profile gets a
    /// string table of its own with only the strings it references, and its
    /// profile type is interned there.
    ///
    /// `shared` is the table that the builder's string IDs index. It is only
    /// read, so IDs that outlive the window stay valid: live heap samples keep
    /// theirs across uploads. The cost is in the referenced strings, not in
    /// the size of `shared`.
    pub fn take_compacted_profile_and_reset(
        &mut self,
        shared: &StringTable,
        period: K::PeriodConfig,
        time_range: &TimeRange,
    ) -> Option<Profile> {
        let mut profile = self.take_window(time_range)?;
        let mut remapper = StringRemapper::new(shared);
        remapper.remap_profile(&mut profile);
        let mut own = remapper.into_strings();
        K::set_profile_type(&mut profile, &mut own, period);
        profile.string_table = own.into_pprof_table();
        Some(profile)
    }

    /// The window's profile without a string table, or `None` without samples.
    fn take_window(&mut self, time_range: &TimeRange) -> Option<Profile> {
        self.flush_ffi_samples();
        if self.profile.sample.is_empty() {
            self.reset();
            return None;
        }
        self.set_time_range(time_range);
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
        let mut location_ids = std::mem::take(&mut self.ffi_locations_scratch);
        location_ids.clear();
        let frames = frames.into_iter();
        location_ids.reserve(frames.size_hint().0);
        for (function, line) in frames {
            let function_id = self.add_function_mirror(function);
            location_ids.push(self.add_location_mirror(LocationMirror { function_id, line }));
        }

        match self.ffi_samples.entry_ref(location_ids.as_slice()) {
            EntryRef::Occupied(mut entry) => {
                let accumulated = entry.get_mut().as_mut();
                for (accumulated, value) in accumulated.iter_mut().zip(sample_values.as_ref()) {
                    *accumulated = accumulated.saturating_add(*value);
                }
            }
            EntryRef::Vacant(entry) => {
                entry.insert_entry_with_key(location_ids.clone(), sample_values);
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

/// Moves a profile from the string IDs of a shared table to those of a table
/// of its own, which receives only the strings the profile references.
struct StringRemapper<'a> {
    shared: &'a StringTable,
    own: StringTable,
}

impl<'a> StringRemapper<'a> {
    fn new(shared: &'a StringTable) -> Self {
        Self {
            shared,
            own: StringTable::new(),
        }
    }

    /// Rewrite every string ID in `profile`. Its string table is left alone.
    fn remap_profile(&mut self, profile: &mut Profile) {
        for sample_type in &mut profile.sample_type {
            self.remap_value_type(sample_type);
        }
        if let Some(period_type) = &mut profile.period_type {
            self.remap_value_type(period_type);
        }
        for label in profile.sample.iter_mut().flat_map(|s| &mut s.label) {
            label.key = self.remap(label.key);
            label.str = self.remap(label.str);
            label.num_unit = self.remap(label.num_unit);
        }
        for mapping in &mut profile.mapping {
            mapping.filename = self.remap(mapping.filename);
            mapping.build_id = self.remap(mapping.build_id);
        }
        for function in &mut profile.function {
            function.name = self.remap(function.name);
            function.system_name = self.remap(function.system_name);
            function.filename = self.remap(function.filename);
        }
        profile.drop_frames = self.remap(profile.drop_frames);
        profile.keep_frames = self.remap(profile.keep_frames);
        for comment in &mut profile.comment {
            *comment = self.remap(*comment);
        }
        profile.default_sample_type = self.remap(profile.default_sample_type);
    }

    fn remap_value_type(&mut self, value_type: &mut ValueType) {
        value_type.r#type = self.remap(value_type.r#type);
        value_type.unit = self.remap(value_type.unit);
    }

    /// The own table's ID for the string with the shared table's ID `id`.
    fn remap(&mut self, id: i64) -> i64 {
        if id == 0 {
            return 0;
        }
        // An ID that the shared table never handed out is not expected. Like
        // a failed interning, it becomes the empty string.
        let s = u32::try_from(id)
            .ok()
            .and_then(|index| self.shared.get(&StringID { index }))
            .unwrap_or("");
        self.own.add(s).pprof()
    }

    /// The own table, holding the strings of every ID remapped so far.
    fn into_strings(self) -> StringTable {
        self.own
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

/// Interned strings with dense IDs: ID `n` is index `n` of the pprof string
/// table made from this table, and `get` finds the string of an ID by index,
/// not by a search. ID 0 is always the empty string.
pub struct StringTable {
    /// `strings[id]` is the string with ID `id`.
    strings: Vec<Box<str>>,
    /// The IDs, hashed by their strings.
    ids: HashTable<u32>,
    hasher: DefaultHashBuilder,
}

impl Default for StringTable {
    fn default() -> Self {
        Self::new()
    }
}

impl StringTable {
    pub fn new() -> Self {
        let mut s = Self {
            strings: Vec::new(),
            ids: HashTable::new(),
            hasher: DefaultHashBuilder::default(),
        };
        s.add("");
        s
    }

    /// Drop interned strings and invalidate their IDs while retaining table capacity.
    /// The empty string is reinserted at index zero.
    pub fn clear(&mut self) {
        self.strings.clear();
        self.ids.clear();
        self.add("");
    }

    /// Make room for `additional` more strings.
    pub fn reserve(&mut self, additional: usize) {
        let Self {
            strings,
            ids,
            hasher,
        } = self;
        strings.reserve(additional);
        ids.reserve(additional, |&id| hasher.hash_one(&*strings[id as usize]));
    }

    /// The number of strings, the empty one included.
    #[allow(clippy::len_without_is_empty)] // Never empty: it always holds "".
    pub fn len(&self) -> usize {
        self.strings.len()
    }

    pub fn add(&mut self, s: &str) -> StringID {
        let Self {
            strings,
            ids,
            hasher,
        } = self;
        let entry = ids.entry(
            hasher.hash_one(s),
            |&id| *strings[id as usize] == *s,
            |&id| hasher.hash_one(&*strings[id as usize]),
        );
        match entry {
            hash_table::Entry::Occupied(entry) => StringID {
                index: *entry.get(),
            },
            hash_table::Entry::Vacant(entry) => {
                assert!(strings.len() < u32::MAX as usize);
                let index = strings.len() as u32;
                entry.insert(index);
                strings.push(s.into());
                StringID { index }
            }
        }
    }

    /// The string with ID `id`, or `None` for an ID that this table has not
    /// handed out since it was created or last cleared.
    pub fn get(&self, id: &StringID) -> Option<&str> {
        self.strings.get(id.index as usize).map(|s| &**s)
    }

    #[cfg(debug_assertions)]
    pub fn debug_get_ffi(&self, id: &FFIInternedString) -> &str {
        self.get(&id.into()).unwrap_or("NOT FOUND WTF")
    }

    pub fn memory_size_bytes(&self) -> usize {
        let mut sz =
            self.ids.allocation_size() + self.strings.capacity() * std::mem::size_of::<Box<str>>();
        for s in &self.strings {
            sz += s.len();
        }
        sz
    }

    pub fn into_pprof_table(self) -> Vec<String> {
        self.strings.into_iter().map(String::from).collect()
    }

    pub fn clone_pprof_table(&self, dst: &mut Vec<String>) {
        dst.clear();
        dst.extend(self.strings.iter().map(|s| String::from(&**s)));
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
        StringTable,
    };
    use crate::TimeRange;
    use crate::proto::Profile;
    use prost::Message;
    use std::time::{Duration, UNIX_EPOCH};

    const HEAP_SAMPLE_SIZE: u64 = 512 * 1024;

    fn ten_seconds() -> TimeRange {
        TimeRange::new(UNIX_EPOCH, UNIX_EPOCH + Duration::from_secs(10)).unwrap()
    }

    /// The profile as uploaded: encoded, then decoded again.
    fn uploaded(profile: Profile) -> (Profile, usize) {
        let bytes = profile.encode_to_vec();
        (Profile::decode(bytes.as_slice()).unwrap(), bytes.len())
    }

    /// A sample's (function, filename, line) frames from root to leaf, its
    /// values and its (key, value) labels.
    type DecodedSample<'a> = (
        Vec<(&'a str, &'a str, i64)>,
        Vec<i64>,
        Vec<(&'a str, &'a str)>,
    );

    /// Every sample, decoded and sorted.
    fn samples(profile: &Profile) -> Vec<DecodedSample<'_>> {
        let string = |id: i64| profile.string_table[id as usize].as_str();
        let mut samples: Vec<_> = profile
            .sample
            .iter()
            .map(|sample| {
                let frames = sample
                    .location_id
                    .iter()
                    .rev()
                    .flat_map(|id| {
                        let location = profile.location.iter().find(|l| l.id == *id).unwrap();
                        location.line.iter().map(|line| {
                            let function = profile
                                .function
                                .iter()
                                .find(|f| f.id == line.function_id)
                                .unwrap();
                            (string(function.name), string(function.filename), line.line)
                        })
                    })
                    .collect();
                let labels = sample
                    .label
                    .iter()
                    .map(|l| (string(l.key), string(l.str)))
                    .collect();
                (frames, sample.value.clone(), labels)
            })
            .collect();
        samples.sort();
        samples
    }

    fn memory_profile_type(profile: &Profile) -> (Vec<(&str, &str)>, (&str, &str), i64) {
        let string = |id: i64| profile.string_table[id as usize].as_str();
        let sample_type = profile
            .sample_type
            .iter()
            .map(|t| (string(t.r#type), string(t.unit)))
            .collect();
        let period_type = profile.period_type.as_ref().unwrap();
        (
            sample_type,
            (string(period_type.r#type), string(period_type.unit)),
            profile.period,
        )
    }

    const MEMORY_SAMPLE_TYPES: [(&str, &str); 4] = [
        ("alloc_objects", "count"),
        ("alloc_space", "bytes"),
        ("inuse_objects", "count"),
        ("inuse_space", "bytes"),
    ];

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
        assert_eq!(profile.string_table.len(), strings.len());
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
    fn strings_are_found_by_id() {
        let mut strings = StringTable::new();
        let name = strings.add("some.module:some_function");
        let filename = strings.add("some/module.py");
        assert_eq!(strings.add("some.module:some_function"), name);
        assert_eq!(strings.get(&StringID { index: 0 }), Some(""));
        assert_eq!(strings.get(&name), Some("some.module:some_function"));
        assert_eq!(strings.get(&filename), Some("some/module.py"));
        assert_eq!(strings.get(&StringID { index: 3 }), None);
        assert_eq!(strings.len(), 3);
        assert_eq!(
            strings.into_pprof_table(),
            ["", "some.module:some_function", "some/module.py"]
        );
    }

    #[test]
    fn clear_reuses_capacity_and_resets_string_ids() {
        let mut strings = StringTable::new();
        strings.reserve(128);
        let reserved = strings.memory_size_bytes();
        let old = strings.add(&"old name".repeat(1024));
        strings.add("old filename.py");
        assert_eq!(
            strings.memory_size_bytes(),
            reserved + "old name".len() * 1024 + "old filename.py".len()
        );
        strings.clear();
        assert_eq!(strings.memory_size_bytes(), reserved);
        assert_eq!(strings.len(), 1);
        assert_eq!(strings.get(&old), None);
        assert_eq!(strings.add("").index, 0);
        assert_eq!(strings.add("new filename.py").index, 1);
        assert_eq!(strings.into_pprof_table(), ["", "new filename.py"]);
    }

    #[test]
    fn compacted_profile_holds_only_the_referenced_strings() {
        // The shared table also holds strings no sample references, like the
        // names of functions whose allocations were freed long ago.
        let mut shared = StringTable::new();
        for i in 0..100 {
            shared.add(&format!("unreferenced_{i}"));
        }
        let main = shared.add("main").index;
        let work = shared.add("work").index;
        let alloc = shared.add("alloc").index;
        let app = shared.add("app.py").index;
        let lib = shared.add("lib.py").index;
        let shared_len = shared.len();

        let mut builder = PProfBuilder::<MemoryProfile>::new();
        // Leaf to root, as the memory profiler pushes them.
        let work_stack = [frame(work, lib, 20), frame(main, app, 10)];
        let alloc_stack = [frame(alloc, lib, 30), frame(main, app, 10)];
        builder.add_ffi_sample(&work_stack, &values(300, 3, 100, 1));
        builder.add_ffi_sample(&alloc_stack, &values(0, 0, 200, 2));
        builder.add_ffi_sample(&work_stack, &values(0, 0, 50, 1));

        let profile = builder
            .take_compacted_profile_and_reset(&shared, HEAP_SAMPLE_SIZE, &ten_seconds())
            .expect("a profile with two stacks");
        let (profile, _) = uploaded(profile);

        assert_eq!(
            samples(&profile),
            [
                (
                    vec![("main", "app.py", 10), ("alloc", "lib.py", 30)],
                    vec![2, 200, 0, 0],
                    vec![]
                ),
                (
                    vec![("main", "app.py", 10), ("work", "lib.py", 20)],
                    vec![2, 150, 3, 300],
                    vec![]
                ),
            ],
            "{profile:#?}"
        );
        assert_eq!(
            memory_profile_type(&profile),
            (
                MEMORY_SAMPLE_TYPES.to_vec(),
                ("space", "bytes"),
                HEAP_SAMPLE_SIZE as i64
            ),
            "{profile:#?}"
        );
        assert_eq!(profile.duration_nanos, 10_000_000_000);
        // Function strings in the order the functions were first seen, then
        // the profile type. Each string once, nothing unreferenced.
        assert_eq!(
            profile.string_table,
            [
                "",
                "work",
                "lib.py",
                "main",
                "app.py",
                "alloc",
                "alloc_objects",
                "count",
                "alloc_space",
                "bytes",
                "inuse_objects",
                "inuse_space",
                "space",
            ],
            "{profile:#?}"
        );
        assert_eq!(shared.len(), shared_len, "the shared table is only read");
    }

    #[test]
    fn compacted_profile_size_does_not_grow_with_the_shared_table() {
        // The memory profiler re-exports a live heap sample in every upload
        // window with the IDs it got at allocation time, while new modules
        // keep adding strings to the shared table.
        let mut shared = StringTable::new();
        let main = shared.add("main").index;
        let work = shared.add("work").index;
        let app = shared.add("app.py").index;
        let live = [frame(work, app, 20), frame(main, app, 10)];

        let mut builder = PProfBuilder::<MemoryProfile>::new();
        let mut upload_size = None;
        for window in 0..10 {
            for i in 0..100 {
                shared.add(&format!("window_{window}.module_{i}:function"));
            }
            builder.add_ffi_sample(&live, &values(4096, 1, 0, 0));
            let profile = builder
                .take_compacted_profile_and_reset(&shared, HEAP_SAMPLE_SIZE, &ten_seconds())
                .expect("the live heap sample");
            let (profile, size) = uploaded(profile);
            assert_eq!(
                samples(&profile),
                [(
                    vec![("main", "app.py", 10), ("work", "app.py", 20)],
                    vec![0, 0, 1, 4096],
                    vec![]
                )],
                "window {window}: {profile:#?}"
            );
            assert_eq!(profile.string_table.len(), 11, "window {window}");
            assert_eq!(
                size,
                *upload_size.get_or_insert(size),
                "window {window}: {profile:#?}"
            );
        }
        assert_eq!(shared.len(), 4 + 10 * 100);
        assert_eq!(shared.get(&StringID { index: work }), Some("work"));
    }

    #[test]
    fn compacted_profile_remaps_labels_and_a_preset_profile_type() {
        let mut shared = StringTable::new();
        shared.add("unreferenced");
        let mut builder = PProfBuilder::<PySpyProfile>::new();
        // The py-spy builder scales sample values by the period, so its type
        // is set before the samples, in the shared table.
        builder.set_profile_type(&mut shared, 100);
        builder.add_stacktrace(
            &mut shared,
            [("work", "app.py", 20), ("main", "app.py", 10)],
            [("thread_name", "worker"), ("span", "42")],
            3,
        );
        builder.add_stacktrace(
            &mut shared,
            [("main", "app.py", 10)],
            [("thread_name", "main")],
            1,
        );

        let profile = builder
            .take_compacted_profile_and_reset(&shared, 100, &ten_seconds())
            .expect("a profile with two samples");
        let (profile, _) = uploaded(profile);

        assert_eq!(
            samples(&profile),
            [
                (
                    vec![("main", "app.py", 10)],
                    vec![10_000_000],
                    vec![("thread_name", "main")]
                ),
                (
                    vec![("main", "app.py", 10), ("work", "app.py", 20)],
                    vec![30_000_000],
                    vec![("thread_name", "worker"), ("span", "42")]
                ),
            ],
            "{profile:#?}"
        );
        let string = |id: i64| profile.string_table[id as usize].as_str();
        let sample_type: Vec<_> = profile
            .sample_type
            .iter()
            .map(|t| (string(t.r#type), string(t.unit)))
            .collect();
        assert_eq!(sample_type, [("cpu", "nanoseconds")], "{profile:#?}");
        assert!(
            !profile.string_table.iter().any(|s| s == "unreferenced"),
            "{profile:#?}"
        );
        let mut distinct = profile.string_table.clone();
        distinct.sort();
        distinct.dedup();
        assert_eq!(distinct.len(), profile.string_table.len(), "{profile:#?}");
    }

    #[test]
    fn compacted_profile_maps_unknown_ids_to_the_empty_string() {
        let mut shared = StringTable::new();
        let main = shared.add("main").index;
        let mut builder = PProfBuilder::<MemoryProfile>::new();
        builder.add_ffi_sample(&[frame(main + 100, main, 10)], &values(0, 0, 100, 1));

        let profile = builder
            .take_compacted_profile_and_reset(&shared, HEAP_SAMPLE_SIZE, &ten_seconds())
            .expect("a profile with one sample");
        let (profile, _) = uploaded(profile);

        assert_eq!(
            samples(&profile),
            [(vec![("", "main", 10)], vec![1, 100, 0, 0], vec![])],
            "{profile:#?}"
        );
    }

    #[test]
    fn compacted_take_leaves_the_shared_table_intact() {
        // The shared table must survive every upload window: indices handed
        // out to C++ in one window still have to resolve in the next, because
        // live tracebacks keep holding them. dump_pprof is feature-gated and
        // needs Python attached, so the property is tested directly here.
        let mut builder = PProfBuilder::<MemoryProfile>::new();
        let mut shared = StringTable::new();
        let kept = shared.add("some.module:some_function");
        let len_before = shared.len();

        builder.add_ffi_sample(&[frame(kept.index, 0, 10)], &values(300, 2, 100, 1));
        builder
            .take_compacted_profile_and_reset(&shared, HEAP_SAMPLE_SIZE, &ten_seconds())
            .expect("a profile with one sample");
        assert!(
            builder
                .take_compacted_profile_and_reset(&shared, HEAP_SAMPLE_SIZE, &ten_seconds())
                .is_none(),
            "the builder is reset"
        );

        // The profile type goes to the profile's own table, not to this one.
        assert_eq!(shared.len(), len_before);
        assert_eq!(shared.add("some.module:some_function"), kept);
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
