//! Lock-free ring buffer of `u64` words that can be written from a signal handler and read from a
//! normal thread.
//!
//! Each [`Producer::push_with`] or [`Producer::push_slice`] publishes one record, and each
//! [`Consumer::pop_slice`] returns one record. A record is a header word, holding its length and
//! 32 bits of metadata, followed by its values, one word each. Words carry no type tag: a header
//! is found from the length in the previous one. A producer writes a record that does not wrap
//! around in one pass over contiguous words.
//! Both sides take a try-lock, so a nested or concurrent signal handler fails to get a
//! [`Producer`] instead of corrupting the buffer.

use core::cell::UnsafeCell;
use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

type Slot = UnsafeCell<MaybeUninit<u64>>;

/// Holds a power-of-two number of words, set by [`RingBuffer::new`]. A record takes one word for
/// its length and metadata plus one word per value.
pub struct RingBuffer {
    slots: Box<[Slot]>,
    head: AtomicUsize,
    tail: AtomicUsize,
    producer_locked: AtomicBool,
    consumer_locked: AtomicBool,
}

// SAFETY: a slot is accessed by the producer only while it is free and by the consumer only
// while it is published; head and tail hand slots over with release/acquire ordering.
unsafe impl Sync for RingBuffer {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Full;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PopError {
    Empty,
    /// The next record is longer than the output slice. It stays in the buffer.
    TooSmall {
        needed: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapacityError {
    /// The capacity is not a power of two.
    NotPowerOfTwo,
    /// The words could not be allocated.
    Alloc,
}

/// The low half of a header is the record's length, the high half its metadata.
fn header(len: u32, metadata: u32) -> u64 {
    (u64::from(metadata) << 32) | u64::from(len)
}

impl RingBuffer {
    /// Allocates `capacity` words. The words are not initialized: only published records are read.
    pub fn new(capacity: usize) -> Result<Self, CapacityError> {
        if !capacity.is_power_of_two() {
            return Err(CapacityError::NotPowerOfTwo);
        }
        let mut slots = Vec::new();
        slots
            .try_reserve_exact(capacity)
            .map_err(|_| CapacityError::Alloc)?;
        slots.resize_with(capacity, || UnsafeCell::new(MaybeUninit::uninit()));
        Ok(RingBuffer {
            slots: slots.into_boxed_slice(),
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            producer_locked: AtomicBool::new(false),
            consumer_locked: AtomicBool::new(false),
        })
    }

    /// The number of words, headers included.
    pub fn capacity(&self) -> usize {
        self.slots.len()
    }

    /// Returns `None` if another producer is active, e.g. when called from a nested signal handler.
    pub fn producer(&self) -> Option<Producer<'_>> {
        if !try_lock(&self.producer_locked) {
            return None;
        }
        Some(Producer {
            head: self.head.load(Ordering::Relaxed),
            tail: self.tail.load(Ordering::Acquire),
            rb: self,
        })
    }

    pub fn consumer(&self) -> Option<Consumer<'_>> {
        if !try_lock(&self.consumer_locked) {
            return None;
        }
        Some(Consumer {
            head: self.head.load(Ordering::Acquire),
            tail: self.tail.load(Ordering::Relaxed),
            rb: self,
        })
    }

    fn slot(&self, index: usize) -> *mut MaybeUninit<u64> {
        self.slots[index & (self.slots.len() - 1)].get()
    }

    /// The `len` slots from `index` on, split where they wrap around. `len` is at most the
    /// capacity.
    fn segments(&self, index: usize, len: usize) -> (&[Slot], &[Slot]) {
        let start = index & (self.slots.len() - 1);
        let (before, after) = self.slots.split_at(start);
        let first = len.min(after.len());
        (&after[..first], &before[..len - first])
    }
}

fn try_lock(flag: &AtomicBool) -> bool {
    flag.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_ok()
}

/// Exclusive write access.
pub struct Producer<'a> {
    rb: &'a RingBuffer,
    head: usize,
    tail: usize,
}

impl Producer<'_> {
    /// Publishes `values` as one record. On `Full`, nothing is written.
    pub fn push_slice(&mut self, values: &[u64], metadata: u32) -> Result<(), Full> {
        self.push_with(values.len(), metadata, |i| [values[i]])
    }

    /// Publishes one record of `chunks` chunks of `W` words, chunk `i` being `value(i)`, called
    /// once for each `i` in order. On `Full`, `value` is not called and nothing is written.
    pub fn push_with<const W: usize>(
        &mut self,
        chunks: usize,
        metadata: u32,
        mut value: impl FnMut(usize) -> [u64; W],
    ) -> Result<(), Full> {
        const { assert!(W > 0) };
        let Some(len) = chunks.checked_mul(W) else {
            return Err(Full);
        };
        let Ok(header_len) = u32::try_from(len) else {
            return Err(Full);
        };
        if !self.fits(len) {
            self.tail = self.rb.tail.load(Ordering::Acquire);
            if !self.fits(len) {
                return Err(Full);
            }
        }
        let start = self.head.wrapping_add(1);
        // The entire record fits in free slots and we hold the producer lock. The consumer
        // cannot read these slots until the release store below.
        let (first, second) = self.rb.segments(start, len);
        if second.is_empty() {
            // `first` holds exactly `chunks` chunks.
            for (i, slots) in first.as_chunks::<W>().0.iter().enumerate() {
                for (slot, word) in slots.iter().zip(value(i)) {
                    // SAFETY: a free slot of this record, see above.
                    unsafe { (*slot.get()).write(word) };
                }
            }
        } else {
            let words = (0..chunks).flat_map(value);
            for (slot, word) in first.iter().chain(second).zip(words) {
                // SAFETY: a free slot of this record, see above.
                unsafe { (*slot.get()).write(word) };
            }
        }
        // SAFETY: the header slot is free too; publish only after all values are written.
        unsafe { (*self.rb.slot(self.head)).write(header(header_len, metadata)) };
        self.head = start.wrapping_add(len);
        self.rb.head.store(self.head, Ordering::Release);
        Ok(())
    }

    fn fits(&self, len: usize) -> bool {
        self.rb.capacity() - self.head.wrapping_sub(self.tail) > len
    }
}

impl Drop for Producer<'_> {
    fn drop(&mut self) {
        self.rb.producer_locked.store(false, Ordering::Release);
    }
}

pub struct Consumer<'a> {
    rb: &'a RingBuffer,
    head: usize,
    tail: usize,
}

impl Consumer<'_> {
    /// The length and metadata of the next record, which stays in the buffer. `None` if empty.
    pub fn peek(&mut self) -> Option<(usize, u32)> {
        if self.tail == self.head {
            self.head = self.rb.head.load(Ordering::Acquire);
            if self.tail == self.head {
                return None;
            }
        }
        // SAFETY: the record is published and the producer does not reuse its slots until tail
        // moves past them.
        let header = unsafe { (*self.rb.slot(self.tail)).assume_init_read() };
        let len = header as u32 as usize;
        let metadata = (header >> 32) as u32;
        // Producers publish whole records, so a header never claims unpublished words.
        assert!(
            len < self.head.wrapping_sub(self.tail),
            "record overruns the published words"
        );
        Some((len, metadata))
    }

    /// Copies the next record into `out` and returns its length and metadata.
    pub fn pop_slice(&mut self, out: &mut [u64]) -> Result<(usize, u32), PopError> {
        let (len, metadata) = self.peek().ok_or(PopError::Empty)?;
        if len > out.len() {
            return Err(PopError::TooSmall { needed: len });
        }
        let start = self.tail.wrapping_add(1);
        let (first, second) = self.rb.segments(start, len);
        for (out, slot) in out.iter_mut().zip(first.iter().chain(second)) {
            // SAFETY: the values of a published record are initialized, see above.
            *out = unsafe { (*slot.get()).assume_init_read() };
        }
        self.tail = start.wrapping_add(len);
        self.rb.tail.store(self.tail, Ordering::Release);
        Ok((len, metadata))
    }
}

impl Drop for Consumer<'_> {
    fn drop(&mut self) {
        self.rb.consumer_locked.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests;
