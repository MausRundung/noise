//! Lock-free single-producer/single-consumer f32 ring between the capture and
//! render callbacks.
//!
//! Both callbacks run on WASAPI-owned threads with hard deadlines, so neither
//! may block on a mutex the other holds. The producer publishes samples with a
//! release store of `tail`, the consumer takes them with an acquire load and
//! publishes its position with `head`. Slots are atomics too, which keeps the
//! whole ring in safe code; on x86 these are plain moves.
//!
//! If the consumer falls more than `capacity` samples behind (a multi-second
//! stall, which has already broken the audio), `pop` skips the overwritten
//! samples instead of returning stale audio.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// A bounded lock-free f32 ring buffer.
#[derive(Debug)]
pub struct AudioRing {
    slots: Box<[AtomicU32]>,
    mask: usize,
    capacity: usize,
    /// Absolute consumer position (samples popped since creation).
    head: AtomicU64,
    /// Absolute producer position (samples pushed since creation).
    tail: AtomicU64,
    dropped: AtomicU64,
}

impl AudioRing {
    /// New ring holding at most `capacity` samples (rounded up to a power of
    /// two, at least 1).
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1).next_power_of_two();
        let slots = (0..capacity).map(|_| AtomicU32::new(0)).collect();
        Self {
            slots,
            mask: capacity - 1,
            capacity,
            head: AtomicU64::new(0),
            tail: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
        }
    }

    /// Appends samples, evicting the oldest ones when full. Returns how many
    /// samples were accepted (always `samples.len()`).
    pub fn push(&self, samples: &[f32]) -> usize {
        if samples.is_empty() {
            return 0;
        }
        let tail = self.tail.load(Ordering::Relaxed);
        // A block larger than the ring can only keep its newest `capacity`
        // samples; the skipped ones are accounted as lost by `pop`.
        let skip = samples.len().saturating_sub(self.capacity);
        let first = tail + skip as u64;
        for (offset, &sample) in samples[skip..].iter().enumerate() {
            let index = ((first + offset as u64) as usize) & self.mask;
            self.slots[index].store(sample.to_bits(), Ordering::Relaxed);
        }
        self.tail
            .store(tail + samples.len() as u64, Ordering::Release);
        samples.len()
    }

    /// Reads up to `out.len()` samples, returning how many were written.
    pub fn pop(&self, out: &mut [f32]) -> usize {
        let mut head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        let unread = tail.wrapping_sub(head) as usize;
        let lost = unread.saturating_sub(self.capacity);
        if lost > 0 {
            head += lost as u64;
            self.dropped.fetch_add(lost as u64, Ordering::Relaxed);
        }
        let available = (tail.wrapping_sub(head) as usize).min(self.capacity);
        let count = out.len().min(available);
        for (offset, slot) in out.iter_mut().take(count).enumerate() {
            let index = ((head + offset as u64) as usize) & self.mask;
            *slot = f32::from_bits(self.slots[index].load(Ordering::Relaxed));
        }
        self.head.store(head + count as u64, Ordering::Relaxed);
        count
    }

    /// Samples currently buffered.
    pub fn len(&self) -> usize {
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        (tail.wrapping_sub(head) as usize).min(self.capacity)
    }

    /// True when empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Samples discarded because the ring was full.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Discards buffered samples (not counted as drops).
    pub fn clear(&self) {
        let tail = self.tail.load(Ordering::Acquire);
        self.head.store(tail, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_pop_roundtrip() {
        let ring = AudioRing::new(8);
        assert_eq!(ring.push(&[1.0, 2.0, 3.0]), 3);
        let mut out = [0.0f32; 5];
        assert_eq!(ring.pop(&mut out), 3);
        assert_eq!(&out[..3], &[1.0, 2.0, 3.0]);
        assert!(ring.is_empty());
    }

    #[test]
    fn overflow_drops_oldest() {
        let ring = AudioRing::new(4);
        ring.push(&[1.0, 2.0, 3.0]);
        ring.push(&[4.0, 5.0, 6.0]);
        let mut out = [0.0f32; 8];
        assert_eq!(ring.pop(&mut out), 4);
        assert_eq!(&out[..4], &[3.0, 4.0, 5.0, 6.0]);
        assert_eq!(ring.dropped(), 2);
    }

    #[test]
    fn oversized_block_keeps_tail() {
        let ring = AudioRing::new(4);
        ring.push(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0]);
        let mut out = [0.0f32; 4];
        assert_eq!(ring.pop(&mut out), 4);
        assert_eq!(out, [4.0, 5.0, 6.0, 7.0]);
        assert_eq!(ring.dropped(), 3);
    }

    #[test]
    fn zero_capacity_is_clamped() {
        let ring = AudioRing::new(0);
        ring.push(&[7.0]);
        assert_eq!(ring.len(), 1);
    }

    #[test]
    fn clear_discards_without_dropping() {
        let ring = AudioRing::new(8);
        ring.push(&[1.0, 2.0]);
        ring.clear();
        assert!(ring.is_empty());
        assert_eq!(ring.dropped(), 0);
        ring.push(&[3.0]);
        let mut out = [0.0f32; 2];
        assert_eq!(ring.pop(&mut out), 1);
        assert_eq!(out[0], 3.0);
    }

    #[test]
    fn wraps_past_capacity() {
        let ring = AudioRing::new(4);
        for block in 0..100 {
            ring.push(&[block as f32; 4]);
            let mut out = [0.0f32; 4];
            assert_eq!(ring.pop(&mut out), 4);
            assert_eq!(out, [block as f32; 4]);
        }
        assert_eq!(ring.dropped(), 0);
    }
}