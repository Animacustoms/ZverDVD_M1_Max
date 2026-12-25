//! The slots a heap sync leaves are the same with a part of them made ahead.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree};

use super::super::{HEAP_IIDS, HeapDesc, Placement, SHADER_VISIBLE, VIEW_TAG, VIEWS_KIND, View, create_heap, exclusive_sync, heap, inline, metal, sync_heaps};
use super::*;

/// The switch is on whatever the environment says (its thread does not run:
/// a test calls [`part`] itself).
pub(super) static ON: AtomicBool = AtomicBool::new(false);

type Stop = Box<dyn FnOnce() + Send>;
/// What a test does in the next part, between its marks and its slots. (With
/// `STALLS_TEST` on, every fourth part that took slots stands there
/// for a while.)
static TAKEN: Mutex<Option<Stop>> = Mutex::new(None);

pub(super) fn taken(slots: usize) {
    let stop = TAKEN.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(stop) = stop {
        stop();
    }
    static PARTS: AtomicU32 = AtomicU32::new(0);
    if slots != 0 && metal::STALLS_TEST.load(Ordering::Relaxed) && PARTS.fetch_add(1, Ordering::Relaxed).is_multiple_of(4) {
        std::thread::sleep(Duration::from_millis(1));
    }
}

const SLOTS: u32 = 2048;

/// The switch on until it goes.
struct On;

impl On {
    fn new() -> On {
        ON.store(true, Ordering::Relaxed);
        On
    }
}

impl Drop for On {
    fn drop(&mut self) {
        ON.store(false, Ordering::Relaxed);
        TAKEN.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
}

fn alloc(bytes: usize, kind: u32) -> u64 {
    // SAFETY: a fresh allocation.
    let at = unsafe { VirtualAlloc(std::ptr::null(), bytes, kind, PAGE_READWRITE) } as u64;
    assert!(at != 0);
    at
}

/// A record in the title's heap at `start`, of a constant buffer view, and
/// its mark, as a store of the title's leaves them.
fn store(start: u64, slot: u32, address: u64) {
    let [i, generation] = inline::words(&View::Constant(address, 256), false).expect("named whole");
    let at = start + 32 * u64::from(slot);
    // SAFETY: inside the test's heap.
    unsafe { (at as *mut [u32; 3]).write_volatile([VIEW_TAG, i, generation]) };
    reports::tests::store_marks(at);
}

/// Runs `test` on a placed view heap of [`SLOTS`] slots whose marks decide,
/// with the switch on and no other sync running: the heap's start and twin.
fn on_a_told_heap(name: &str, test: impl FnOnce(u64, &metal::MetalHeap)) {
    if !crate::metal::on() || crate::metal::metal().is_none() {
        println!("SKIPPED {name}: needs VICTORY_GPU=metal and its bridge");
        return;
    }
    let _one = reports::tests::ONE.lock().unwrap_or_else(|e| e.into_inner());
    // (Before the syncs are to ourselves: a test that holds it may sync.)
    let _alone = metal::BUILDING_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    let start = alloc(SLOTS as usize * 32, MEM_RESERVE | MEM_COMMIT);
    #[repr(C)]
    struct Extended(HeapDesc, Placement);
    let extended = Extended(
        HeapDesc { kind: VIEWS_KIND, count: SLOTS, flags: SHADER_VISIBLE, nodes: 1 },
        Placement { address: start, size: u64::from(SLOTS) * 32 },
    );
    let mut h = std::ptr::null();
    assert_eq!(create_heap(std::ptr::null(), &extended.0, &HEAP_IIDS[0], &mut h), crate::object::S_OK);
    {
        let twin = heap(h).metal().expect("a view heap's twin");
        let _sync = exclusive_sync();
        let _adopted = reports::tests::adopted(start, SLOTS);
        let _on = On::new();
        test(start, twin);
    }
    crate::object::slot::<extern "system" fn(crate::object::This) -> u32>(h, 0x10)(h);
    // SAFETY: ours, and its heap is gone.
    unsafe { VirtualFree(start as *mut _, 0, MEM_RELEASE) };
}

#[test]
fn the_switch_and_its_halves() {
    let own = Some(" sync_ahead ");
    assert_eq!([how(false, own), how(false, None)], [How::Off; 2]);
    assert_eq!([how(true, None), how(true, Some("first_piece")), how(true, own)], [How::On, How::On, How::Halves]);
    let works = |how: How| [0, 63, 64, 127, 128].map(|frame| how.works(frame));
    assert_eq!([works(How::Off), works(How::On)], [[false; 5], [true; 5]]);
    assert_eq!(works(How::Halves), [false, false, true, true, false]);
}

#[test]
fn the_line_is_of_a_frame() {
    let line = text(&[18, 40, 16_000, 4_000, 2, 3_000_000, 2_500_000], 2);
    assert_eq!(
        line,
        "2 frames, calls 9.0, changed slots made before a call 8000, in the calls 2000, parts 20.0; calls that waited for a part 1.00, \
         1.500 ms, the longest 2.50 ms"
    );
    assert!(text(&[0; COUNTERS], 0).starts_with("0 frames, calls 0.0"));
}

/// The one new race: a part has taken a slot's mark and not written the slot
/// yet when a submission comes. Its heap sync finds no mark; it waits for the
/// part, and the slot is made when it returns.
#[test]
fn a_submission_waits_for_the_slots_whose_marks_a_part_took() {
    on_a_told_heap("a_submission_waits_for_the_slots_whose_marks_a_part_took", |start, twin| {
        let data = alloc(1 << 16, MEM_RESERVE | MEM_COMMIT);
        crate::metal::memory::wrap(data as usize, 1 << 16);
        store(start, 7, data + 0x100);
        static WRITING: AtomicBool = AtomicBool::new(false);
        let (took, taken) = mpsc::channel();
        *TAKEN.lock().unwrap() = Some(Box::new(move || {
            took.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(100));
            WRITING.store(true, Ordering::SeqCst);
        }));
        std::thread::scope(|s| {
            let ahead = s.spawn(part);
            taken.recv().unwrap();
            assert!(twin.needs_mirror(7, start + 7 * 32) && reports::take(start).is_empty(), "taken and not written");
            sync_heaps();
            assert!(WRITING.load(Ordering::SeqCst), "the sync went ahead of the part");
            assert!(!twin.needs_mirror(7, start + 7 * 32), "the slot is not made at the submission");
            assert_eq!(ahead.join().unwrap(), 1);
        });
        // While a call has the lock a part takes nothing, and the mark stays.
        store(start, 9, data + 0x200);
        let held = call();
        assert_eq!(std::thread::scope(|s| s.spawn(part).join().unwrap()), 0);
        drop(held);
        sync_heaps();
        assert!(!twin.needs_mirror(9, start + 9 * 32));
        crate::metal::memory::unwrap(data as usize, 1 << 16);
        // SAFETY: ours, and no wrap is over it.
        unsafe { VirtualFree(data as *mut _, 0, MEM_RELEASE) };
    });
}

/// The title stores records while parts are made and submissions come: at
/// each submission every slot is made from the record it holds, and names
/// that record's memory.
#[test]
fn every_slot_told_before_a_submission_is_made_at_it() {
    on_a_told_heap("every_slot_told_before_a_submission_is_made_at_it", |start, twin| {
        let data = alloc(1 << 16, MEM_RESERVE | MEM_COMMIT);
        crate::metal::memory::wrap(data as usize, 1 << 16);
        metal::STALLS_TEST.store(true, Ordering::Relaxed);
        let stop = AtomicBool::new(false);
        let (mut by_parts, mut wrong) = (0, Vec::new());
        let gpu = crate::metal::memory::translate(data, 256).expect("wrapped").gpu;
        let mut named = [None; SLOTS as usize];
        std::thread::scope(|s| {
            let ahead = s.spawn(|| {
                let mut slots = 0;
                while !stop.load(Ordering::Relaxed) {
                    slots += part();
                }
                slots
            });
            for round in 0..300u32 {
                // A slot in three keeps its record; some are written twice.
                for slot in (0..SLOTS).filter(|slot| (slot + round) % 3 != 0) {
                    if slot % 7 == 0 {
                        store(start, slot, data + u64::from((slot + round + 1) % 255) * 256);
                    }
                    let at = u64::from((slot + round) % 255) * 256;
                    store(start, slot, data + at);
                    named[slot as usize] = Some(gpu + at);
                }
                sync_heaps();
                // (All the records there are were told before this sync: no part writes a slot now.)
                let made = |slot: &u32| {
                    let entry = twin.entry_at(*slot);
                    !twin.needs_mirror(*slot, start + u64::from(*slot) * 32)
                        && named[*slot as usize].is_none_or(|gpu| (entry.gpu, entry.metadata) == (gpu, 256))
                };
                wrong.extend((0..SLOTS).filter(|slot| !made(slot)).map(|slot| (round, slot)));
            }
            stop.store(true, Ordering::Relaxed);
            by_parts = ahead.join().unwrap();
        });
        metal::STALLS_TEST.store(false, Ordering::Relaxed);
        println!("RAN every_slot_told_before_a_submission_is_made_at_it: {by_parts} slots taken by parts");
        assert!(wrong.is_empty(), "not made at a submission (round, slot), {} in all: {:?}", wrong.len(), &wrong[..wrong.len().min(8)]);
        assert!(by_parts > 0, "no part took a slot");
        crate::metal::memory::unwrap(data as usize, 1 << 16);
        // SAFETY: ours, and no wrap is over it.
        unsafe { VirtualFree(data as *mut _, 0, MEM_RELEASE) };
    });
}

/// A slot made ahead of its memory: the memory comes at any step of the
/// slot's making (0 to 3) or after the part (4), and the slot names it once
/// the next submission's heap sync is done.
#[test]
fn a_slot_made_before_its_memory_was_there_names_it_after_the_call() {
    use crate::metal::memory::{VIEW_NOLOCK_TEST, unwrap_deferred, wrap_slice};
    on_a_told_heap("a_slot_made_before_its_memory_was_there_names_it_after_the_call", |start, twin| {
        let m =crate::metal::metal().expect("asked above");
        let backing = alloc(1 << 16, MEM_RESERVE | MEM_COMMIT);
        // Addresses alone: nothing reads them here. A view a step, each at its own.
        let views = alloc(5 << 16, MEM_RESERVE);
        let section = m.wrap(backing as *const u8, 1 << 16).expect("a buffer over the pages");
        let (handle, gpu) = (section.handle, section.gpu);
        VIEW_NOLOCK_TEST.store(true, Ordering::Relaxed);
        let mut lost = Vec::new();
        for step in 0..5u8 {
            let (slot, view) = (u32::from(step) * 300, views + (u64::from(step) << 16));
            let enter = move || wrap_slice(view as usize, 1 << 16, handle, 0, gpu);
            store(start, slot, view + 0x100);
            let entered = std::rc::Rc::new(Cell::new(false));
            let seen = entered.clone();
            metal::MISSED_STOP.with(|s| {
                *s.borrow_mut() = Some(Box::new(move |at| {
                    if at == step && !seen.replace(true) {
                        enter();
                    }
                }));
            });
            assert_eq!(part(), 1, "step {step}");
            metal::MISSED_STOP.with(|s| *s.borrow_mut() = None);
            assert_eq!(entered.get(), step < 4, "step {step}");
            if step == 4 {
                assert_ne!(twin.entry_at(slot).gpu, gpu + 0x100, "made without its memory");
                enter();
            }
            sync_heaps();
            let made = twin.entry_at(slot);
            if (made.gpu, made.metadata) != (gpu + 0x100, 256) {
                lost.push((step, made));
            }
        }
        VIEW_NOLOCK_TEST.store(false, Ordering::Relaxed);
        for step in 0..5 {
            let _ = unwrap_deferred(views as usize + (step << 16), 1 << 16);
        }
        crate::metal::memory::leave_now(crate::metal::memory::leave::SUBMISSION);
        m.release(handle);
        for at in [backing, views] {
            // SAFETY: ours, no longer used.
            unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
        }
        assert!(lost.is_empty(), "the slot does not name its memory (step, entry): {lost:?}");
    });
}
