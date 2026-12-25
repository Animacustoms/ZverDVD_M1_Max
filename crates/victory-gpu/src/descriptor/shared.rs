//! mac (`VICTORY_SHAPES_SHARED=1`, `super::inline::shapes_shared`):
//! one table by number for every thread, where each thread kept a copy of
//! its own (`super::inline`'s shapes, `super::metal`'s short forms).
//!
//! The numbers only grow and what a number stands for never changes, so a
//! place is written once and read without a lock. The table is made of
//! pieces of [`PIECE`] places, each made when the first of its numbers is
//! written: nothing is moved or copied when the table grows, and a reader
//! never meets one that is growing.
//!
//! The order: a value is written, then its place is marked as written with
//! release (`OnceLock::set`), and a reader looks at the mark with acquire
//! (`OnceLock::get`) before the value; a piece is published the same way. So
//! a reader finds the whole value or none. None says "not seen yet from
//! here", not "not there": the caller then asks the way it did before.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

/// Places in a piece.
const PIECE: usize = 1 << 12;
/// Pieces: as many as hold every shape number a record has bits for.
const PIECES: usize = super::inline::SHAPES / PIECE;

pub(super) struct Shared<T: 'static> {
    pieces: [OnceLock<Box<[OnceLock<T>]>>; PIECES],
    made: AtomicUsize,
}

impl<T> Shared<T> {
    pub(super) const fn new() -> Self {
        Self { pieces: [const { OnceLock::new() }; PIECES], made: AtomicUsize::new(0) }
    }

    /// What `number` stands for, if it is seen from here.
    #[inline]
    pub(super) fn get(&self, number: usize) -> Option<&T> {
        self.pieces.get(number / PIECE)?.get()?[number % PIECE].get()
    }

    /// `number` stands for `value`; of two threads that say it at once one
    /// is kept (they say the same). Nothing past the last number.
    pub(super) fn set(&self, number: usize, value: T) {
        let Some(piece) = self.pieces.get(number / PIECE) else { return };
        let piece = piece.get_or_init(|| {
            self.made.fetch_add(1, Relaxed);
            (0..PIECE).map(|_| OnceLock::new()).collect()
        });
        let _ = piece[number % PIECE].set(value);
    }

    /// The bytes of the pieces made.
    pub(super) fn bytes(&self) -> usize {
        self.made.load(Relaxed) * PIECE * size_of::<OnceLock<T>>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A value as long as a shape, every word of which tells its number.
    fn value(number: usize) -> [u32; 29] {
        std::array::from_fn(|k| (number as u32).wrapping_mul(0x9e37_79b1) ^ k as u32)
    }

    #[test]
    fn a_place_is_empty_until_it_is_written_and_then_stays() {
        let table: Box<Shared<[u32; 29]>> = Box::new(Shared::new());
        assert_eq!((table.get(0), table.get(PIECE), table.bytes()), (None, None, 0));
        // The last of a piece, the first of the next, and the numbers at which a doubling array was copied.
        for number in [0, PIECE - 1, PIECE, 65_535, 65_536, 131_071, 131_072, super::super::inline::SHAPES - 1] {
            assert_eq!(table.get(number), None, "{number}");
            table.set(number, value(number));
            assert_eq!(table.get(number), Some(&value(number)), "{number}");
        }
        // Pieces 0, 1, 15, 16, 31, 32 and the last.
        assert_eq!(table.bytes(), 7 * PIECE * size_of::<OnceLock<[u32; 29]>>());
        table.set(65_536, value(1));
        assert_eq!(table.get(65_536), Some(&value(65_536)), "the first one written is kept");
        let past = super::super::inline::SHAPES;
        table.set(past, value(past));
        assert_eq!((table.get(past), table.get(usize::MAX)), (None, None));
    }

    /// One value stays where it is while the table grows past 65,536 and
    /// 131,072: a reader may hold it.
    #[test]
    fn nothing_moves_when_the_table_grows() {
        let table: Box<Shared<[u32; 29]>> = Box::new(Shared::new());
        table.set(5, value(5));
        let held = table.get(5).expect("written");
        let at = std::ptr::from_ref(held);
        for number in 6..132_000 {
            table.set(number, value(number));
        }
        assert_eq!(std::ptr::from_ref(table.get(5).expect("there")), at);
        assert_eq!(*held, value(5));
        assert_eq!(table.bytes(), 33 * PIECE * size_of::<OnceLock<[u32; 29]>>());
        assert!((5..132_000).all(|n| table.get(n) == Some(&value(n))));
    }

    /// Two threads write (the same numbers, as two that work out one short
    /// form) and eight read, up to and past the count told, from the first
    /// number to past 131,072: a reader finds the whole value or none, and
    /// always the value of a number it was told of.
    #[test]
    fn many_read_while_the_table_grows() {
        const LAST: usize = 140_000;
        let table: Box<Shared<[u32; 29]>> = Box::new(Shared::new());
        let told = AtomicUsize::new(0);
        let done = AtomicBool::new(false);
        // (The writers wait for every reader: none comes when all is written.)
        let start = std::sync::Barrier::new(10);
        let found = std::thread::scope(|scope| {
            let readers: Vec<_> = (0..8u64)
                .map(|reader| {
                    let (table, told, done, start) = (&table, &told, &done, &start);
                    scope.spawn(move || {
                        start.wait();
                        let mut seed = 0x2545_F491_4F6C_DD1D ^ (reader + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                        let mut found = 0u64;
                        while !done.load(Ordering::Acquire) {
                            let count = told.load(Ordering::Acquire);
                            for k in 0..64 {
                                seed ^= seed << 13;
                                seed ^= seed >> 7;
                                seed ^= seed << 17;
                                // Every other one near the end that grows, some of those past what was told.
                                let number =
                                    if k % 2 == 0 { count.saturating_sub(32) + seed as usize % 64 } else { seed as usize % (count + 1) };
                                match table.get(number) {
                                    Some(v) => {
                                        assert_eq!(*v, value(number), "{number} of {count}");
                                        found += 1;
                                    }
                                    None => assert!(number >= count, "{number} was told of ({count}) and is not seen"),
                                }
                            }
                        }
                        found
                    })
                })
                .collect();
            let writers: Vec<_> = (0..2)
                .map(|writer| {
                    let (table, told, start) = (&table, &told, &start);
                    scope.spawn(move || {
                        start.wait();
                        for number in 0..LAST {
                            table.set(number, value(number));
                            if writer == 0 {
                                told.store(number + 1, Ordering::Release);
                            }
                        }
                    })
                })
                .collect();
            let wrote: Vec<_> = writers.into_iter().map(|w| w.join()).collect();
            done.store(true, Ordering::Release);
            wrote.into_iter().for_each(|w| w.expect("a writer"));
            readers.into_iter().map(|r| r.join().expect("a reader")).collect::<Vec<_>>()
        });
        assert!(found.iter().all(|&n| n > 0), "{found:?}");
        assert!((0..LAST).all(|n| table.get(n) == Some(&value(n))));
        assert_eq!(table.bytes(), LAST.div_ceil(PIECE) * PIECE * size_of::<OnceLock<[u32; 29]>>());
    }
}
