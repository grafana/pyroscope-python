//! One allocation sample: interned frames plus allocation and heap values.
//!
//! Port of `Pyroscope::Sample` (`pyroscope/Pyroscope.h` of the former dd-trace-py fork), which
//! stood in for upstream's libdatadog-backed `Datadog::Sample`.

use crate::Sink;
use pyroscope_pprof::ffi::{FFIFrame, FFIInternedString, FFISampleValues};

/// The frame appended once when frames were dropped. Upstream appends
/// `"<N frame(s) omitted>"`; this appends one countless marker.
pub const TRUNCATED_MARKER: &str = "<truncated>";

pub(crate) struct Sample {
    /// Leaf first.
    frames: Vec<FFIFrame>,
    max_nframes: usize,
    values: FFISampleValues,
    truncated: bool,
}

const ZERO: FFISampleValues = FFISampleValues {
    alloc_space: 0,
    alloc_count: 0,
    heap_space: 0,
    heap_count: 0,
};

impl Sample {
    pub(crate) fn new(max_nframes: usize) -> Self {
        Self {
            // One extra slot for the truncation marker.
            frames: Vec::with_capacity(max_nframes + 1),
            max_nframes,
            values: ZERO,
            truncated: false,
        }
    }

    fn push_frame_ids(
        &mut self,
        function_name: FFIInternedString,
        file_name: FFIInternedString,
        line: i32,
    ) {
        self.frames.push(FFIFrame {
            function_name,
            file_name,
            line,
        });
    }

    pub(crate) fn push_frame(
        &mut self,
        sink: &dyn Sink,
        function_name: &str,
        file_name: &str,
        line: i32,
    ) {
        if self.frames.len() >= self.max_nframes {
            self.incr_dropped_frames();
            return;
        }
        let function_name = sink.intern(function_name);
        let file_name = sink.intern(file_name);
        self.push_frame_ids(function_name, file_name, line);
    }

    pub(crate) fn push_alloc(&mut self, size: usize, count: usize) {
        self.values.alloc_space = self.values.alloc_space.wrapping_add(size);
        self.values.alloc_count = self.values.alloc_count.wrapping_add(count);
    }

    pub(crate) fn push_heap(&mut self, size: usize, count: usize) {
        self.values.heap_space = self.values.heap_space.wrapping_add(size);
        self.values.heap_count = self.values.heap_count.wrapping_add(count);
    }

    pub(crate) fn reset_alloc(&mut self) {
        self.values.alloc_space = 0;
        self.values.alloc_count = 0;
    }

    pub(crate) fn clear(&mut self) {
        self.values = ZERO;
        self.frames.clear();
        self.truncated = false;
    }

    /// Hands the sample to the sink. The first export after frames were dropped appends the
    /// truncation marker, which then stays for later (heap) exports of the same sample.
    pub(crate) fn export_sample(&mut self, sink: &dyn Sink) {
        if self.truncated {
            let id = sink.intern(TRUNCATED_MARKER);
            let file = FFIInternedString { index: id.index };
            self.push_frame_ids(id, file, 0);
            self.truncated = false;
        }
        sink.push(&self.frames, &self.values);
    }

    pub(crate) fn incr_dropped_frames(&mut self) {
        self.truncated = true;
    }

    #[cfg(test)]
    pub(crate) fn frames(&self) -> &[FFIFrame] {
        &self.frames
    }

    #[cfg(test)]
    pub(crate) fn values(&self) -> &FFISampleValues {
        &self.values
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Pushed frames as (function, file, line) ids, and the four values.
    type Pushed = (Vec<(u32, u32, i32)>, [usize; 4]);

    #[derive(Default)]
    struct Recorder {
        strings: Mutex<Vec<String>>,
        pushed: Mutex<Vec<Pushed>>,
    }

    impl Sink for Recorder {
        fn intern(&self, s: &str) -> FFIInternedString {
            let mut strings = self.strings.lock().unwrap();
            let index = strings.iter().position(|x| x == s).unwrap_or_else(|| {
                strings.push(s.to_owned());
                strings.len() - 1
            });
            FFIInternedString {
                index: index as u32,
            }
        }

        fn push(&self, frames: &[FFIFrame], values: &FFISampleValues) {
            self.pushed.lock().unwrap().push((
                frames
                    .iter()
                    .map(|f| (f.function_name.index, f.file_name.index, f.line))
                    .collect(),
                [
                    values.alloc_space,
                    values.alloc_count,
                    values.heap_space,
                    values.heap_count,
                ],
            ));
        }
    }

    #[test]
    fn truncation_appends_one_marker_that_persists_across_exports() {
        let sink = Recorder::default();
        let mut sample = Sample::new(2);
        sample.push_frame(&sink, "leaf", "a.py", 3);
        sample.push_frame(&sink, "mid", "a.py", 2);
        sample.push_frame(&sink, "root", "a.py", 1);
        sample.push_alloc(100, 2);
        sample.export_sample(&sink);
        sample.reset_alloc();
        sample.push_heap(100, 1);
        sample.export_sample(&sink);

        let strings = sink.strings.lock().unwrap().clone();
        let name = |i: u32| strings[i as usize].as_str();
        let pushed = sink.pushed.lock().unwrap();
        assert_eq!(pushed.len(), 2);
        for (frames, _) in pushed.iter() {
            let frames: Vec<_> = frames
                .iter()
                .map(|&(f, file, line)| (name(f), name(file), line))
                .collect();
            assert_eq!(
                frames,
                [
                    ("leaf", "a.py", 3),
                    ("mid", "a.py", 2),
                    (TRUNCATED_MARKER, TRUNCATED_MARKER, 0)
                ]
            );
        }
        assert_eq!(pushed[0].1, [100, 2, 0, 0]);
        assert_eq!(pushed[1].1, [0, 0, 100, 1]);
        assert_eq!(sample.frames().len(), 3);
        assert_eq!(sample.values().heap_space, 100);
        drop(pushed);

        sample.clear();
        assert!(sample.frames().is_empty());
        assert_eq!(sample.values().heap_space, 0);
        sample.export_sample(&sink);
        assert!(
            sink.pushed.lock().unwrap()[2].0.is_empty(),
            "clear resets truncation"
        );
    }
}
