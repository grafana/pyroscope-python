use crate::{CapacityError, Consumer, Full, PopError, RingBuffer};
use std::sync::LazyLock;
#[cfg(all(unix, not(miri)))]
use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(all(unix, not(miri)))]
use std::time::{Duration, Instant};

fn ring(capacity: usize) -> RingBuffer {
    RingBuffer::new(capacity).unwrap()
}

#[test]
fn pop_returns_one_record() {
    let rb = ring(8);
    let mut p = rb.producer().unwrap();
    p.push_slice(&[1, 2, 3, 4, 5], 0).unwrap();
    p.push_slice(&[6], 0).unwrap();

    let mut c = rb.consumer().unwrap();
    let mut out = [0; 8];
    assert_eq!(c.pop_slice(&mut out), Ok((5, 0)));
    assert_eq!(out[..5], [1, 2, 3, 4, 5]);
    assert_eq!(c.pop_slice(&mut out), Ok((1, 0)));
    assert_eq!(out[0], 6);
    assert_eq!(c.pop_slice(&mut out), Err(PopError::Empty));
}

#[test]
fn peek_keeps_the_record() {
    let rb = ring(8);
    let mut p = rb.producer().unwrap();
    let mut c = rb.consumer().unwrap();
    assert_eq!(c.peek(), None);
    p.push_slice(&[1, 2], 7).unwrap();
    p.push_slice(&[3], 8).unwrap();
    assert_eq!(c.peek(), Some((2, 7)));
    assert_eq!(c.peek(), Some((2, 7)));
    assert_eq!(drain(&mut c), vec![(vec![1, 2], 7), (vec![3], 8)]);
    assert_eq!(c.peek(), None);
}

#[test]
fn capacity_must_be_a_power_of_two() {
    for capacity in [0, 3, 6, 1000] {
        assert_eq!(
            RingBuffer::new(capacity).err(),
            Some(CapacityError::NotPowerOfTwo),
            "{capacity}"
        );
    }
    for capacity in [1, 2, 1024] {
        assert_eq!(ring(capacity).capacity(), capacity);
    }
    assert_eq!(
        RingBuffer::new(1 << (usize::BITS - 1)).err(),
        Some(CapacityError::Alloc)
    );
}

#[test]
fn one_word_holds_one_empty_record() {
    let rb = ring(1);
    let mut p = rb.producer().unwrap();
    let mut c = rb.consumer().unwrap();
    for metadata in 0..3 {
        p.push_slice(&[], metadata).unwrap();
        assert_eq!(p.push_slice(&[], 9), Err(Full));
        assert_eq!(p.push_slice(&[1], 9), Err(Full));
        assert_eq!(c.pop_slice(&mut []), Ok((0, metadata)));
    }
}

#[test]
fn headers_keep_full_values_and_metadata() {
    let rb = ring(8);
    let mut p = rb.producer().unwrap();
    let mut c = rb.consumer().unwrap();
    let mut out = [0; 7];
    for (values, metadata) in [
        (&[u64::MAX, 0, u64::MAX][..], u32::MAX),
        (&[1 << 32, u32::MAX as u64][..], 1 << 31),
        (&[][..], u32::MAX),
        (&[u64::MAX; 7][..], 0),
    ] {
        p.push_slice(values, metadata).unwrap();
        assert_eq!(c.pop_slice(&mut out), Ok((values.len(), metadata)));
        assert_eq!(&out[..values.len()], values);
    }
}

#[test]
fn push_with_writes_each_value_once_in_order() {
    let rb = ring(8);
    let mut p = rb.producer().unwrap();
    let mut calls = Vec::new();
    p.push_with(3, 7, |i| {
        calls.push(i);
        [10 * i as u64]
    })
    .unwrap();
    assert_eq!(calls, [0, 1, 2]);
    assert_eq!(
        p.push_with(5, 8, |_| -> [u64; 1] {
            unreachable!("full record writes nothing")
        }),
        Err(Full)
    );
    assert_eq!(
        drain(&mut rb.consumer().unwrap()),
        vec![(vec![0, 10, 20], 7)]
    );
}

#[test]
fn chunks_straddle_the_wraparound_at_every_offset() {
    fn check<const W: usize>(chunks: usize) {
        for offset in 0..8 {
            let rb = ring(8);
            let mut p = rb.producer().unwrap();
            let mut c = rb.consumer().unwrap();
            // Move head and tail to `offset`.
            for _ in 0..offset {
                p.push_slice(&[], 0).unwrap();
                c.pop_slice(&mut []).unwrap();
            }
            let word = |i: usize, j: usize| (100 * i + j) as u64;
            p.push_with(chunks, offset as u32, |i| {
                std::array::from_fn::<_, W, _>(|j| word(i, j))
            })
            .unwrap();
            let expected: Vec<u64> = (0..chunks)
                .flat_map(|i| (0..W).map(move |j| word(i, j)))
                .collect();
            assert_eq!(
                drain(&mut c),
                vec![(expected, offset as u32)],
                "W={W} offset={offset}"
            );
        }
    }
    check::<1>(7);
    check::<2>(3);
    check::<3>(2);
    check::<7>(1);
}

#[test]
fn metadata_stays_with_records_across_wraparound_and_failed_operations() {
    let rb = ring(8);
    let mut producer = rb.producer().unwrap();
    let mut consumer = rb.consumer().unwrap();
    for count in 1..100 {
        producer.push_slice(&[10, 20, 30], count).unwrap();
        producer.push_slice(&[], count + 100).unwrap();
        assert_eq!(producer.push_slice(&[40, 50, 60], 999), Err(Full));
        assert_eq!(
            consumer.pop_slice(&mut [0; 2]),
            Err(PopError::TooSmall { needed: 3 })
        );
        let mut frames = [0; 3];
        assert_eq!(consumer.pop_slice(&mut frames), Ok((3, count)));
        assert_eq!(frames, [10, 20, 30]);
        assert_eq!(consumer.pop_slice(&mut []), Ok((0, count + 100)));
        assert_eq!(consumer.pop_slice(&mut []), Err(PopError::Empty));
    }
}

#[test]
fn empty_record() {
    let rb = ring(4);
    let mut p = rb.producer().unwrap();
    p.push_slice(&[], 0).unwrap();
    let mut c = rb.consumer().unwrap();
    assert_eq!(c.pop_slice(&mut []), Ok((0, 0)));
    assert_eq!(c.pop_slice(&mut []), Err(PopError::Empty));
}

#[test]
fn too_small_output_keeps_record() {
    let rb = ring(4);
    let mut p = rb.producer().unwrap();
    p.push_slice(&[1, 2, 3], 5).unwrap();
    let mut c = rb.consumer().unwrap();
    assert_eq!(
        c.pop_slice(&mut [0; 2]),
        Err(PopError::TooSmall { needed: 3 })
    );
    assert_eq!(drain(&mut c), vec![(vec![1, 2, 3], 5)]);
}

#[test]
fn full_is_all_or_nothing() {
    let rb = ring(8);
    let mut p = rb.producer().unwrap();
    p.push_slice(&[1, 2, 3], 0).unwrap();
    assert_eq!(p.push_slice(&[4, 5, 6, 7], 0), Err(Full));
    p.push_slice(&[4, 5], 0).unwrap();
    assert_eq!(p.push_slice(&[6], 0), Err(Full));

    let mut c = rb.consumer().unwrap();
    assert_eq!(c.pop_slice(&mut [0; 3]), Ok((3, 0)));
    p.push_slice(&[6, 7], 0).unwrap();
    assert_eq!(drain(&mut c), vec![(vec![4, 5], 0), (vec![6, 7], 0)]);
}

#[test]
fn empty_record_takes_a_slot() {
    let rb = ring(2);
    let mut p = rb.producer().unwrap();
    p.push_slice(&[], 0).unwrap();
    p.push_slice(&[], 0).unwrap();
    assert_eq!(p.push_slice(&[], 0), Err(Full));
}

#[test]
fn second_producer_or_consumer_is_refused() {
    let rb = ring(4);
    let p = rb.producer().unwrap();
    assert!(rb.producer().is_none());
    drop(p);
    assert!(rb.producer().is_some());

    let c = rb.consumer().unwrap();
    assert!(rb.consumer().is_none());
    assert!(rb.producer().is_some());
    drop(c);
    assert!(rb.consumer().is_some());
}

#[test]
fn oversized_record_leaves_buffer_unchanged() {
    let rb = ring(4);
    let mut p = rb.producer().unwrap();
    assert_eq!(p.push_slice(&[1, 2, 3, 4], 0), Err(Full));
    let mut c = rb.consumer().unwrap();
    assert_eq!(c.pop_slice(&mut [0; 4]), Err(PopError::Empty));
    p.push_slice(&[7, 8, 9], 0).unwrap();
    assert_eq!(p.push_slice(&[], 0), Err(Full));
    assert_eq!(drain(&mut c), vec![(vec![7, 8, 9], 0)]);
    p.push_slice(&[10], 0).unwrap();
    assert_eq!(drain(&mut c), vec![(vec![10], 0)]);
}

#[test]
fn wraps_machine_word_counter() {
    use std::sync::atomic::Ordering;
    let rb = ring(8);
    rb.head.store(usize::MAX - 2, Ordering::Relaxed);
    rb.tail.store(usize::MAX - 2, Ordering::Relaxed);
    let mut p = rb.producer().unwrap();
    let mut c = rb.consumer().unwrap();
    p.push_slice(&[1, 2, 3, 4], 1).unwrap();
    assert_eq!(drain(&mut c), vec![(vec![1, 2, 3, 4], 1)]);
    p.push_slice(&[5, 6], 2).unwrap();
    assert_eq!(drain(&mut c), vec![(vec![5, 6], 2)]);
}

#[test]
fn wraps_around() {
    let rb = ring(8);
    let mut c = rb.consumer().unwrap();
    for i in 0..1000u64 {
        let mut p = rb.producer().unwrap();
        p.push_slice(&[i, i + 1, i + 2], i as u32).unwrap();
        p.push_slice(&[i], 0).unwrap();
        assert_eq!(
            drain(&mut c),
            vec![(vec![i, i + 1, i + 2], i as u32), (vec![i], 0)]
        );
    }
}

/// Words of record `n`: its number in the high half and its position in the low half.
fn record(n: usize) -> Vec<u64> {
    (0..n % 7 + 1)
        .map(|i| ((n as u64) << 32) | i as u64)
        .collect()
}

#[test]
fn concurrent_records_stay_intact() {
    const RECORDS: usize = if cfg!(miri) { 64 } else { 200_000 };
    static RB: LazyLock<RingBuffer> = LazyLock::new(|| ring(64));

    let writer = std::thread::spawn(|| {
        let mut written = 0;
        while written < RECORDS {
            let Some(mut p) = RB.producer() else { continue };
            if p.push_slice(&record(written), written as u32 + 1).is_ok() {
                written += 1;
            }
        }
    });

    let mut c = RB.consumer().unwrap();
    let mut buf = [0; 7];
    for n in 0..RECORDS {
        let len = loop {
            match c.pop_slice(&mut buf) {
                Ok((len, count)) => {
                    assert_eq!(count, n as u32 + 1);
                    break len;
                }
                Err(e) => assert_eq!(e, PopError::Empty),
            }
        };
        assert_eq!(&buf[..len], record(n).as_slice());
    }
    writer.join().unwrap();
    assert_eq!(c.pop_slice(&mut buf), Err(PopError::Empty));
}

#[cfg(all(unix, not(miri)))]
#[test]
fn written_from_signal_handler() {
    static RB: LazyLock<RingBuffer> = LazyLock::new(|| ring(1024));
    static SIGNALS: AtomicUsize = AtomicUsize::new(0);
    static DROPPED: AtomicUsize = AtomicUsize::new(0);

    extern "C" fn handler(_: libc::c_int) {
        let n = SIGNALS.fetch_add(1, Ordering::Relaxed);
        let Some(mut p) = RB.producer() else {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let words = [n as u64; 5];
        if p.push_slice(&words[..n % 5 + 1], n as u32).is_err() {
            DROPPED.fetch_add(1, Ordering::Relaxed);
        }
    }

    // Allocate before the handler can run.
    LazyLock::force(&RB);
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handler as *const () as usize;
        sa.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut sa.sa_mask);
        assert_eq!(libc::sigaction(libc::SIGPROF, &sa, std::ptr::null_mut()), 0);
        let tick = libc::timeval {
            tv_sec: 0,
            tv_usec: 1000,
        };
        let timer = libc::itimerval {
            it_interval: tick,
            it_value: tick,
        };
        assert_eq!(
            libc::setitimer(libc::ITIMER_PROF, &timer, std::ptr::null_mut()),
            0
        );
    }

    let mut received = 0;
    let mut buf = [0; 5];
    let deadline = Instant::now() + Duration::from_secs(10);
    while received < 50 && Instant::now() < deadline {
        let Some(mut c) = RB.consumer() else { continue };
        while let Ok((len, n)) = c.pop_slice(&mut buf) {
            let n = n as usize;
            assert_eq!(len, n % 5 + 1);
            assert!(buf[..len].iter().all(|&v| v == n as u64));
            received += 1;
        }
    }

    unsafe {
        let off: libc::itimerval = std::mem::zeroed();
        libc::setitimer(libc::ITIMER_PROF, &off, std::ptr::null_mut());
    }
    assert!(
        received >= 50,
        "received {received} records, dropped {}",
        DROPPED.load(Ordering::Relaxed)
    );
}

fn drain(c: &mut Consumer<'_>) -> Vec<(Vec<u64>, u32)> {
    let mut buf = [0; 16];
    std::iter::from_fn(|| {
        c.pop_slice(&mut buf)
            .ok()
            .map(|(len, metadata)| (buf[..len].to_vec(), metadata))
    })
    .collect()
}
