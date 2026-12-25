//! A fixed ring of packet slots between the thread that packetizes and the I/O thread that sends,
//! so that queueing a packet never allocates.
//!
//! One writer and one reader at a time. Each slot has its own lock, which the two only contend for
//! if that rule is broken.

use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use parking_lot::{Mutex, MutexGuard};

pub const SLAB_SLOTS: u32 = 2048;
pub const SLOT_SIZE: usize = 1500;

#[repr(C)] // `data` first, so that it keeps the alignment of `enqueue_ms`
pub struct Slot {
    pub data: [u8; SLOT_SIZE],
    pub len: u16,
    pub hdr_len: u8,
    /// Where the 2-byte transport-wide sequence number goes; 0 without that extension.
    pub twcc_offset: u8,
    pub enqueue_ms: u64,
}

impl Slot {
    const EMPTY: Self = Self {
        data: [0; SLOT_SIZE],
        len: 0,
        hdr_len: 0,
        twcc_offset: 0,
        enqueue_ms: 0,
    };
}

pub struct Slab {
    slots: Box<[Mutex<Slot>]>,
    head: AtomicU32,
    tail: AtomicU32,
    drops: AtomicU64,
}

impl Slab {
    pub fn new() -> Self {
        Self {
            slots: (0..SLAB_SLOTS).map(|_| Mutex::new(Slot::EMPTY)).collect(),
            head: AtomicU32::new(0),
            tail: AtomicU32::new(0),
            drops: AtomicU64::new(0),
        }
    }

    /// The next free slot. A full ring gives `None` and counts one drop.
    pub fn acquire_write(&self) -> Option<WriteSlot<'_>> {
        let idx = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        if idx.wrapping_sub(tail) >= SLAB_SLOTS {
            self.add_drops(1);
            return None;
        }
        Some(WriteSlot {
            slab: self,
            idx,
            slot: self.lock(idx),
        })
    }

    /// The oldest queued slot. It stays queued until [`ReadSlot::release`].
    pub fn peek(&self) -> Option<ReadSlot<'_>> {
        let idx = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        (idx != head).then(|| ReadSlot {
            slab: self,
            idx,
            slot: self.lock(idx),
        })
    }

    pub fn used(&self) -> u32 {
        let head = self.head.load(Ordering::Acquire);
        head.wrapping_sub(self.tail.load(Ordering::Acquire))
    }

    pub fn drops(&self) -> u64 {
        self.drops.load(Ordering::Relaxed)
    }

    pub fn add_drops(&self, count: u64) {
        self.drops.fetch_add(count, Ordering::Relaxed);
    }

    fn lock(&self, idx: u32) -> MutexGuard<'_, Slot> {
        self.slots[(idx % SLAB_SLOTS) as usize].lock()
    }
}

/// A slot being filled. Dropping it without [`Self::commit`] leaves it free.
pub struct WriteSlot<'a> {
    slab: &'a Slab,
    idx: u32,
    slot: MutexGuard<'a, Slot>,
}

impl WriteSlot<'_> {
    pub fn buf(&mut self) -> &mut [u8; SLOT_SIZE] {
        &mut self.slot.data
    }

    /// Queues the packet in the first `len` bytes.
    pub fn commit(mut self, len: u16, hdr_len: u8, twcc_offset: u8, enqueue_ms: u64) {
        self.slot.len = len;
        self.slot.hdr_len = hdr_len;
        self.slot.twcc_offset = twcc_offset;
        self.slot.enqueue_ms = enqueue_ms;
        drop(self.slot);
        self.slab
            .head
            .store(self.idx.wrapping_add(1), Ordering::Release);
    }
}

/// A queued slot, which the reader may change in place (to encrypt it, for example).
pub struct ReadSlot<'a> {
    slab: &'a Slab,
    idx: u32,
    slot: MutexGuard<'a, Slot>,
}

impl ReadSlot<'_> {
    /// Identifies this slot across calls to [`Slab::peek`].
    pub fn idx(&self) -> u32 {
        self.idx
    }

    /// Takes the slot off the ring.
    pub fn release(self) {
        drop(self.slot);
        self.slab
            .tail
            .store(self.idx.wrapping_add(1), Ordering::Release);
    }
}

impl Deref for ReadSlot<'_> {
    type Target = Slot;

    fn deref(&self) -> &Slot {
        &self.slot
    }
}

impl DerefMut for ReadSlot<'_> {
    fn deref_mut(&mut self) -> &mut Slot {
        &mut self.slot
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push(slab: &Slab, seq: u32) {
        let mut slot = slab.acquire_write().expect("free slot");
        assert_eq!(slot.buf().as_ptr() as usize % 4, 0);
        slot.buf()[..4].copy_from_slice(&seq.to_ne_bytes());
        slot.commit(4, 0, 0, 1000 + u64::from(seq));
    }

    fn pop(slab: &Slab, expected: u32) {
        let slot = slab.peek().expect("queued slot");
        assert_eq!((slot.len, slot.enqueue_ms), (4, 1000 + u64::from(expected)));
        assert_eq!(slot.data[..4], expected.to_ne_bytes());
        slot.release();
    }

    #[test]
    fn capacity_drops_and_wraparound() {
        const HALF: u32 = SLAB_SLOTS / 2;
        let slab = Slab::new();
        assert_eq!(slab.used(), 0);

        (0..SLAB_SLOTS).for_each(|seq| push(&slab, seq));
        assert_eq!((slab.used(), slab.drops()), (SLAB_SLOTS, 0));

        assert!(slab.acquire_write().is_none());
        assert!(slab.acquire_write().is_none());
        assert_eq!(slab.drops(), 2);

        (0..HALF).for_each(|seq| pop(&slab, seq));
        assert_eq!(slab.used(), HALF);

        (SLAB_SLOTS..SLAB_SLOTS + HALF).for_each(|seq| push(&slab, seq));
        assert_eq!((slab.used(), slab.drops()), (SLAB_SLOTS, 2));
        assert!(slab.acquire_write().is_none());
        assert_eq!(slab.drops(), 3);

        (HALF..SLAB_SLOTS + HALF).for_each(|seq| pop(&slab, seq));
        assert_eq!(slab.used(), 0);
        assert!(slab.peek().is_none());
    }

    #[test]
    fn indexes_wrap_at_32_bits() {
        let slab = Slab::new();
        slab.head.store(u32::MAX - 1, Ordering::Relaxed);
        slab.tail.store(u32::MAX - 1, Ordering::Relaxed);
        (0..4).for_each(|seq| push(&slab, seq));
        assert_eq!(slab.used(), 4);
        (0..4).for_each(|seq| pop(&slab, seq));
        assert_eq!(slab.used(), 0);
    }

    #[test]
    fn writer_and_reader_on_two_threads_keep_order() {
        const COUNT: u32 = 50_000;
        let slab = Slab::new();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for seq in 0..COUNT {
                    while slab.used() == SLAB_SLOTS {
                        std::thread::yield_now();
                    }
                    push(&slab, seq);
                }
            });
            for seq in 0..COUNT {
                while slab.used() == 0 {
                    std::thread::yield_now();
                }
                pop(&slab, seq);
            }
        });
        assert_eq!((slab.used(), slab.drops()), (0, 0));
    }
}
