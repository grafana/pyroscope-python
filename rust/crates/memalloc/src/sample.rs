//! One allocation sample: interned frames plus allocation and heap values.
//!
//! Port of `Pyroscope::Sample` (`pyroscope/Pyroscope.h` of the former dd-trace-py fork), which
//! stood in for upstream's libdatadog-backed `Datadog::Sample`.

use crate::Sink;
use pyroscope_pprof::ffi::{FFIFrame, FFISampleValues};

pub(crate) struct Sample {
    /// Leaf first.
    frames: Vec<FFIFrame>,
    values: FFISampleValues,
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
            values: ZERO,
        }
    }

    pub(crate) fn push_frame(&mut self, frame: FFIFrame) {
        self.frames.push(frame);
    }

    #[cfg(test)]
    fn push_frames(&mut self, frames: &[FFIFrame]) {
        self.frames.extend_from_slice(frames);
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
    }

    /// Hands the sample to the sink.
    pub(crate) fn export_sample(&self, sink: &dyn Sink) {
        sink.push(&self.frames, &self.values);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pyroscope_pprof::StringTable;
    use pyroscope_pprof::ffi::FFIInternedString;
    use std::sync::Mutex;

    /// Pushed frames as (function, file, line) ids, and the four values.
    type Pushed = (Vec<(u32, u32, i32)>, [usize; 4]);

    #[derive(Default)]
    struct Recorder {
        pushed: Mutex<Vec<Pushed>>,
    }

    impl Sink for Recorder {
        fn with_strings(&self, f: &mut dyn FnMut(&mut StringTable)) {
            f(&mut StringTable::new());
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

    fn frame(name: u32, file: u32, line: i32) -> FFIFrame {
        FFIFrame {
            function_name: FFIInternedString { index: name },
            file_name: FFIInternedString { index: file },
            line,
        }
    }

    #[test]
    fn exports_frames_with_alloc_then_heap_values_and_clears() {
        let sink = Recorder::default();
        let mut sample = Sample::new(2);
        sample.push_frames(&[frame(1, 2, 3), frame(4, 2, 1)]);
        sample.push_alloc(100, 2);
        sample.export_sample(&sink);
        sample.reset_alloc();
        sample.push_heap(100, 1);
        sample.export_sample(&sink);
        sample.clear();
        sample.export_sample(&sink);

        let pushed = sink.pushed.lock().unwrap();
        let frames = vec![(1, 2, 3), (4, 2, 1)];
        assert_eq!(
            *pushed,
            [
                (frames.clone(), [100, 2, 0, 0]),
                (frames, [0, 0, 100, 1]),
                (vec![], [0, 0, 0, 0]),
            ]
        );
    }
}
