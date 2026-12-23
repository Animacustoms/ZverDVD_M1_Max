//! mac (`VICTORY_METAL_STEP_PLACE=1|check`, off by default): the place of an
//! address in the pager's arena by the number of its step.
//!
//! A step of the arena (`crate::pager`, 32 MiB) is one wrap, but the lookups
//! go by the address' 64 KiB page: each new page of a step already found
//! takes the wraps' lock again, and the kept cache of wraps
//! (`VICTORY_METAL_WRAP_CACHE`) is the heap sync's alone. Here each thread
//! keeps, by the step's number, the wrap that is the whole step, and an
//! address in it is answered with no lock.
//!
//! What makes an answer good:
//! - [`STEP_EPOCH`] steps under the wraps' lock held for writing whenever a
//!   wrap that touches the arena leaves the table (`WrapsTable::remove`, and
//!   the replacing in `WrapsTable::insert`: every way out goes through one
//!   of the two). An entry counts only under the epoch it was kept in, read
//!   while the lookup that found it held the lock.
//! - The answer is pinned and then the epoch is read again ([`answer`]), as
//!   `VICTORY_METAL_ROOT_KEEP` does: a release steps the epoch before it
//!   looks at the pins, so with the epoch as it was the pin came first.
//! - Only a wrap that begins and ends with its step is kept, no span, and
//!   only once it is handed out and resident ([`whole_step`]): else a second
//!   thread would have the place before the buffer is resident.
//! - A root view is answered only where no hand-out lies across the step's
//!   end: there the whole lookup cuts its window to the step
//!   (`pager::within_step`) and finds this wrap whatever title buffer holds
//!   the address. Elsewhere it may find a span over two steps.
//!
//! `=check`: the whole lookup answers and the step's place is compared with
//! it. `VICTORY_METAL_AB=steps`: on in every other 64 frames; the other
//! half looks up as before, and its addresses are counted all the same.
use super::*;
use std::cell::{Cell, RefCell};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Off,
    Check,
    On,
}

fn mode_of(value: Option<&str>) -> Mode {
    match value.map(str::trim) {
        Some("1") => Mode::On,
        Some("check") => Mode::Check,
        _ => Mode::Off,
    }
}

/// The mode, and whether it holds in every other half of the frames only.
type Asked = (Mode, bool);

#[cfg(test)]
thread_local! {
    /// A test's own setting, for its thread alone.
    static FORCED: Cell<Option<Asked>> = const { Cell::new(None) };
}

fn asked() -> Asked {
    #[cfg(test)]
    if let Some(forced) = FORCED.with(Cell::get) {
        return forced;
    }
    static ASKED: std::sync::OnceLock<Asked> = std::sync::OnceLock::new();
    *ASKED.get_or_init(|| {
        let mode = mode_of(std::env::var("VICTORY_METAL_STEP_PLACE").ok().as_deref());
        let halves = std::env::var("VICTORY_METAL_AB").is_ok_and(|ab| ab.trim() == "steps");
        if mode != Mode::Off {
            tracing::info!(
                ?mode,
                halves,
                "VICTORY_METAL_STEP_PLACE: an address in the arena of streamed memory is answered by its step's number, the wraps' lock \
                 not taken (check: the lookup answers, compared with it); the \"step places\" line counts it"
            );
            if mode == Mode::Check && (crate::args_lean::check() || wrap_ring() == WrapRing::Check) {
                tracing::warn!("VICTORY_METAL_STEP_PLACE=check beside VICTORY_ARGS_LEAN=check or VICTORY_METAL_WRAP_CACHE=ring_check: not in one run");
            }
        } else if halves {
            tracing::warn!("VICTORY_METAL_AB=steps does nothing: its switch (VICTORY_METAL_STEP_PLACE) is off");
        }
        (mode, halves)
    })
}

/// Whether the steps' places are asked and kept now.
fn working((mode, halves): Asked) -> bool {
    mode != Mode::Off && (!halves || crate::frame::half_b(crate::frame::current()))
}

/// Steps when a wrap that touches the arena leaves the table; from 1 (0 is
/// an entry never kept).
static STEP_EPOCH: AtomicU64 = AtomicU64::new(1);
/// [`STEP_EPOCH`] and the frame at the line before.
static SAID_AT: [AtomicU64; 2] = [const { AtomicU64::new(1) }; 2];

/// The wrap of `len` bytes at `start` leaves the table, whose lock is held
/// for writing. (With the switch off too: two loads and a compare.)
pub(super) fn went(start: usize, len: usize) {
    if crate::pager::touches_arena(start, len) {
        STEP_EPOCH.fetch_add(1, Ordering::SeqCst);
    }
}

/// What is counted, per half, source ([`reads_from`]) and kind of lookup.
mod what {
    /// Lookups that took the wraps' lock: of an address in the arena, outside it.
    pub(super) const LOCKED: usize = 0;
    pub(super) const LOCKED_OUTSIDE: usize = 1;
    /// Answered by the step.
    pub(super) const BY_STEP: usize = 2;
    /// Not answered: nothing kept, or under another epoch; the range runs
    /// past the step; a hand-out lies across the step's end (a root view);
    /// the epoch stepped while it was pinned.
    pub(super) const EMPTY: usize = 3;
    pub(super) const PAST_STEP: usize = 4;
    pub(super) const EDGE: usize = 5;
    pub(super) const LATE: usize = 6;
    /// Not kept: the wrap is not the whole step; it is not resident yet.
    pub(super) const NOT_WHOLE: usize = 7;
    pub(super) const NOT_RESIDENT: usize = 8;
    /// `=check`: the lookup's place; another, but the epoch or the step's
    /// end changed meanwhile; another.
    pub(super) const SAME: usize = 9;
    pub(super) const MOVED: usize = 10;
    pub(super) const WRONG: usize = 11;
    pub(super) const COUNT: usize = 12;
}

/// Halves, sources, kinds (a range, a root view), counts.
const CELLS: usize = 2 * reads_from::COUNT * 2 * what::COUNT;

fn cell(half: usize, source: usize, root: bool, what: usize) -> usize {
    ((half * reads_from::COUNT + source) * 2 + usize::from(root)) * what::COUNT + what
}

static COUNTS: [AtomicU64; CELLS] = [const { AtomicU64::new(0) }; CELLS];

/// A thread's counts are poured into [`COUNTS`] every so many.
const POUR: u32 = 256;

/// A thread's own counts, and how many since they were poured.
struct Own {
    cells: [Cell<u64>; CELLS],
    since: Cell<u32>,
}

/// A thread's kept steps, by number: the epoch each was kept in, its wrap.
struct Steps(Vec<(u64, CachedWrap)>);

thread_local! {
    static OWN: Own = const { Own { cells: [const { Cell::new(0) }; CELLS], since: Cell::new(0) } };
    static STEPS: RefCell<Steps> = const { RefCell::new(Steps(Vec::new())) };
}

fn count(root: bool, what: usize) {
    let half = usize::from(asked().1 && crate::frame::half_b(crate::frame::current()));
    let source = usize::from(READS_FROM.with(Cell::get)).min(reads_from::COUNT - 1);
    OWN.with(|own| {
        let c = &own.cells[cell(half, source, root, what)];
        c.set(c.get() + 1);
        own.since.set(own.since.get() + 1);
        if own.since.get() >= POUR {
            own.since.set(0);
            for (all, own) in COUNTS.iter().zip(&own.cells) {
                let n = own.replace(0);
                if n != 0 {
                    all.fetch_add(n, Ordering::Relaxed);
                }
            }
        }
    });
}

impl Steps {
    /// The place of `[va, end)` in step `number`, kept in `epoch`; else why
    /// not.
    fn find(&self, number: usize, epoch: u64, va: u64, end: u64) -> Result<Place, usize> {
        let (_, wrap) = self.0.get(number).filter(|(kept, _)| *kept == epoch).ok_or(what::EMPTY)?;
        wrap.place(va, end).ok_or(what::PAST_STEP)
    }

    fn holds(&self, number: usize, epoch: u64) -> bool {
        self.0.get(number).is_some_and(|(kept, _)| *kept == epoch)
    }

    fn keep(&mut self, number: usize, epoch: u64, wrap: CachedWrap) {
        if self.0.len() <= number {
            self.0.resize(number + 1, (0, CachedWrap::default()));
        }
        self.0[number] = (epoch, wrap);
    }
}

/// The place kept for `[va, end)` of step `number`: pinned with `pin`, and
/// then the epoch read again. A release steps the epoch before it looks at
/// the pins; with another epoch here the pin may have come too late, and
/// the lookup answers (the pin goes with the list's others).
fn answer(steps: &Steps, epoch: &AtomicU64, number: usize, va: u64, end: u64, pin: impl FnOnce(Handle)) -> Result<Place, usize> {
    let before = epoch.load(Ordering::SeqCst);
    let place = steps.find(number, before, va, end)?;
    pin(place.handle);
    if epoch.load(Ordering::SeqCst) == before { Ok(place) } else { Err(what::LATE) }
}

/// The wrap of `map` that is the whole step `[start, start + len)`, handed
/// out and resident; else why it is not kept.
fn whole_step(map: &WrapsTable, start: usize, len: usize) -> Result<CachedWrap, usize> {
    let w = map.get(&start).filter(|w| w.len == len).ok_or(what::NOT_WHOLE)?;
    // (Not handed out: its release would not wait for the GPU's work, which
    // the lookup that marks it sees to.)
    if !w.touched.load(Ordering::Acquire) || w.lazy.as_ref().is_some_and(|lazy| !lazy.resident()) {
        return Err(what::NOT_RESIDENT);
    }
    Ok(CachedWrap {
        start: start as u64,
        end: (start + len) as u64,
        base_offset: w.base_offset as u64,
        base_gpu: w.gpu,
        handle: w.handle,
        id: w.id,
        wrap_id: w.wrap_id,
    })
}

/// What the steps say to a lookup.
pub(super) enum Said {
    /// Nothing: the whole lookup.
    Nothing,
    /// The place, pinned.
    Place(Place),
    /// `=check`: the whole lookup answers, and this is compared with it.
    Compare(Would),
}

/// `=check`: the place the step would have given.
pub(super) struct Would {
    place: Place,
    va: u64,
    root: bool,
    number: usize,
    epoch: u64,
}

/// Asks the steps for `len` bytes at `va`, or for the root view `va`
/// (`root`). Before the thread's caches of wraps.
pub(super) fn ask(va: u64, len: u64, root: bool) -> Said {
    let asked = asked();
    if !working(asked) {
        return Said::Nothing;
    }
    let Some(step) = crate::pager::step_of(va as usize) else { return Said::Nothing };
    let Some(end) = va.checked_add(len.max(1)) else { return Said::Nothing };
    if root && !crate::pager::end_clean(step.number) {
        count(root, what::EDGE);
        return Said::Nothing;
    }
    let epoch = STEP_EPOCH.load(Ordering::SeqCst);
    let said = STEPS.with_borrow(|steps| {
        answer(steps, &STEP_EPOCH, step.number, va, end, |handle| {
            collect(handle);
        })
    });
    match said {
        Ok(place) if asked.0 == Mode::Check => Said::Compare(Would { place, va, root, number: step.number, epoch }),
        Ok(place) => {
            count(root, what::BY_STEP);
            Said::Place(place)
        }
        Err(why) => {
            count(root, why);
            Said::Nothing
        }
    }
}

impl Would {
    /// `=check`: the lookup, made after the step was asked, found `found`.
    pub(super) fn against(self, found: Option<Place>) {
        let moved = STEP_EPOCH.load(Ordering::SeqCst) != self.epoch || (self.root && !crate::pager::end_clean(self.number));
        let said = match found {
            Some(found) if found == self.place => what::SAME,
            _ if moved => what::MOVED,
            _ => what::WRONG,
        };
        count(self.root, said);
        if said == what::WRONG {
            static SAID: AtomicU64 = AtomicU64::new(0);
            if SAID.fetch_add(1, Ordering::Relaxed) < 8 {
                tracing::warn!(va = format_args!("{:#x}", self.va), root = self.root, by_the_step = ?self.place, looked_up = ?found, "VICTORY_METAL_STEP_PLACE=check: the step's place is not the lookup's");
            }
            #[cfg(test)]
            panic!("VICTORY_METAL_STEP_PLACE=check: by the step {:?}, looked up {found:?} for {:#x}", self.place, self.va);
        }
    }
}

/// A lookup of `va` took the wraps' lock: counted, in both halves.
pub(super) fn looked_up(va: u64, root: bool) {
    if asked().0 != Mode::Off {
        count(root, if crate::pager::step_of(va as usize).is_some() { what::LOCKED } else { what::LOCKED_OUTSIDE });
    }
}

/// A lookup found `va` in `map`, whose lock it still holds: its step is
/// kept for the thread's next ones.
pub(super) fn learn(map: &WrapsTable, va: u64, root: bool) {
    if !working(asked()) {
        return;
    }
    let Some(step) = crate::pager::step_of(va as usize) else { return };
    // (Stands still while the lock is held.)
    let epoch = STEP_EPOCH.load(Ordering::SeqCst);
    if STEPS.with_borrow(|steps| steps.holds(step.number, epoch)) {
        return;
    }
    match whole_step(map, step.start, step.len) {
        Ok(wrap) => STEPS.with_borrow_mut(|steps| steps.keep(step.number, epoch, wrap)),
        Err(why) => count(root, why),
    }
}

/// The line after the frame summary; none without the switch.
pub(crate) fn line(frames: f64) -> Option<String> {
    let (mode, halves) = asked();
    if mode == Mode::Off {
        return None;
    }
    let counts: Vec<u64> = COUNTS.iter().map(|c| c.swap(0, Ordering::Relaxed)).collect();
    let (epoch, frame) = (STEP_EPOCH.load(Ordering::Relaxed), crate::frame::current());
    let stepped = epoch.saturating_sub(SAID_AT[0].swap(epoch, Ordering::Relaxed));
    let from = SAID_AT[1].swap(frame, Ordering::Relaxed).min(frame);
    let by_half = halves.then(|| crate::list::metal::frames_by_half(from, frame));
    Some(words(mode, frames.max(1.0), by_half, stepped, &counts))
}

/// The line's words: a frame's counts by half (`by_half`: the frames of
/// each), by source and by kind of lookup; the epoch's steps in all.
fn words(mode: Mode, frames: f64, by_half: Option<[u64; 2]>, stepped: u64, counts: &[u64]) -> String {
    use std::fmt::Write;
    let mut s = format!(
        "step places (VICTORY_METAL_STEP_PLACE={}; a frame): wraps gone from the arena {stepped} in all",
        if mode == Mode::Check { "check" } else { "1" }
    );
    let halves: &[(&str, usize)] = if by_half.is_some() { &[("; A (off): ", 0), ("; B (on): ", 1)] } else { &[("; ", 0)] };
    for &(name, half) in halves {
        let frames = by_half.map_or(frames, |by| by[half].max(1) as f64);
        s.push_str(name);
        for (source, source_name) in reads_from::NAMES.iter().enumerate() {
            for root in [false, true] {
                let n = |what: usize| counts[cell(half, source, root, what)];
                let a = |what: usize| n(what) as f64 / frames;
                if (0..what::COUNT).all(|w| n(w) == 0) {
                    continue;
                }
                let _ = write!(
                    s,
                    "[{source_name}, {}: under the lock in the arena {:.0}, outside {:.0}; by the step {:.0}; not by it: nothing kept {:.1}, past the \
                     step {:.1}, a hand-out over its end {:.1}, gone meanwhile {:.2}; not kept: not a whole step {:.1}, not resident {:.1}",
                    if root { "root views" } else { "ranges" },
                    a(what::LOCKED),
                    a(what::LOCKED_OUTSIDE),
                    a(what::BY_STEP),
                    a(what::EMPTY),
                    a(what::PAST_STEP),
                    a(what::EDGE),
                    a(what::LATE),
                    a(what::NOT_WHOLE),
                    a(what::NOT_RESIDENT),
                );
                if mode == Mode::Check {
                    let _ = write!(
                        s,
                        "; compared: the same {:.0}, changed meanwhile {} in all, WRONG {} in all",
                        a(what::SAME),
                        n(what::MOVED),
                        n(what::WRONG)
                    );
                }
                s.push(']');
            }
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    const STEP: usize = 32 << 20;

    /// This thread's setting while it lives.
    struct Forced;

    impl Forced {
        fn of(mode: Mode) -> Self {
            FORCED.with(|f| f.set(Some((mode, false))));
            STEPS.with_borrow_mut(|steps| steps.0.clear());
            Self
        }
    }

    impl Drop for Forced {
        fn drop(&mut self) {
            FORCED.with(|f| f.set(None));
        }
    }

    fn a_step(at: usize, len: usize, touched: bool, lazy: Option<Arc<Lazy>>) -> Wrap {
        Wrap {
            len,
            handle: 7,
            base_offset: 0x4000,
            gpu: 0x9000_0000,
            id: Some(3),
            wrap_id: at as u64,
            owned: true,
            touched: AtomicBool::new(touched),
            lazy,
        }
    }

    #[test]
    fn the_steps_are_asked_only_when_named() {
        assert_eq!(mode_of(None), Mode::Off);
        assert_eq!(mode_of(Some("0")), Mode::Off);
        assert_eq!(mode_of(Some(" 1 ")), Mode::On);
        assert_eq!(mode_of(Some("check")), Mode::Check);
    }

    /// Only a whole step handed out and resident is kept.
    #[test]
    fn a_step_is_kept_whole_handed_out_and_resident() {
        let at = 0x6000_0000;
        let mut map = WrapsTable::new();
        assert_eq!(whole_step(&map, at, STEP).err(), Some(what::NOT_WHOLE));
        map.insert(at, a_step(at, STEP / 2, true, None));
        assert_eq!(whole_step(&map, at, STEP).err(), Some(what::NOT_WHOLE));
        map.insert(at, a_step(at, STEP, false, None));
        assert_eq!(whole_step(&map, at, STEP).err(), Some(what::NOT_RESIDENT));
        let lazy = lazy_sections::wrap_made(7, STEP, lazy_sections::Kind::CpuWrap);
        map.insert(at, a_step(at, STEP, true, Some(lazy)));
        assert_eq!(whole_step(&map, at, STEP).err(), Some(what::NOT_RESIDENT));
        map.insert(at, a_step(at, STEP, true, None));
        let kept = whole_step(&map, at, STEP).expect("a whole step");
        let va = (at + 0x12345) as u64;
        assert_eq!(kept.place(va, va + 16), find(&map, va as usize));
    }

    /// An entry answers under its own epoch, inside its step, and not where
    /// the epoch stepped while it was pinned.
    #[test]
    fn a_kept_step_answers_until_the_epoch_steps() {
        let at = 0x6000_0000;
        let mut map = WrapsTable::new();
        map.insert(at, a_step(at, STEP, true, None));
        let epoch = AtomicU64::new(5);
        let mut steps = Steps(Vec::new());
        let (va, last) = ((at + 0x20010) as u64, (at + STEP) as u64);
        let ask = |steps: &Steps, va, end| answer(steps, &epoch, 2, va, end, |_| ());
        assert_eq!(ask(&steps, va, va + 1), Err(what::EMPTY));
        steps.keep(2, 5, whole_step(&map, at, STEP).unwrap());
        assert_eq!(ask(&steps, va, va + 1).ok(), find(&map, va as usize));
        assert!(ask(&steps, last - 16, last).is_ok());
        assert_eq!(ask(&steps, last - 16, last + 1), Err(what::PAST_STEP));
        assert_eq!(answer(&steps, &epoch, 1, va, va + 1, |_| ()), Err(what::EMPTY));
        let mut pinned = 0;
        let late = answer(&steps, &epoch, 2, va, va + 1, |handle| {
            pinned = handle;
            epoch.fetch_add(1, Ordering::SeqCst);
        });
        assert_eq!((late, pinned), (Err(what::LATE), 7));
        assert_eq!(ask(&steps, va, va + 1), Err(what::EMPTY));
    }

    /// Over real wraps: a second page of a step is answered with no lookup,
    /// as the lookup answers it; a step that went and came again gives no
    /// old place (in one step and in two, `VICTORY_UNWRAP_BATCH`); a range
    /// over a step's end is a span as ever; a root view beside a hand-out
    /// over the end is looked up; an address outside the arena is.
    #[test]
    fn a_step_of_the_arena_answers_for_all_its_pages() {
        let name = "a_step_of_the_arena_answers_for_all_its_pages";
        if super::super::super::metal().is_none() {
            println!("SKIPPED {name}: no Metal bridge");
            return;
        }
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree};
        // SAFETY: fresh memory of our own: two steps and 64 KiB outside them.
        let base = unsafe { VirtualAlloc(std::ptr::null(), 2 * STEP + 0x1_0000, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as usize;
        assert_ne!(base, 0);
        let arena = crate::pager::test_arena(base, 2 * STEP);
        let forced = Forced::of(Mode::On);
        let by_step = |va: usize, len: u64, root: bool| match ask(va as u64, len, root) {
            Said::Place(p) => Some(p),
            _ => None,
        };
        let looked = |va: usize| looked_place(va as u64, 16).map(|(p, _)| p);
        wrap_step(base, STEP, false);
        wrap_step(base + STEP, STEP, false);
        wrap(base + 2 * STEP, 0x1_0000);

        // 1. The first page is looked up; another page and a root view are the step's.
        assert_eq!(by_step(base + 0x100, 16, false), None);
        let first = translate((base + 0x100) as u64, 16).expect("the step's wrap");
        let second = by_step(base + 0x35_0040, 16, false).expect("by the step");
        assert_eq!(Some(second), looked(base + 0x35_0040));
        assert_eq!(second.wrap_id, first.wrap_id);
        let root = by_step(base + 0x77_0000, 1, true).expect("a root view by the step");
        assert_eq!(Some(root), root_view_place((base + 0x77_0000) as u64).map(|(p, _)| p));

        // 2. Gone and made again at the same address.
        unwrap(base, STEP);
        assert_eq!(by_step(base + 0x100, 16, false), None);
        assert_eq!(translate((base + 0x100) as u64, 16), None);
        wrap_step(base, STEP, false);
        let again = translate((base + 0x100) as u64, 16).expect("the new wrap");
        assert_ne!(again.wrap_id, first.wrap_id);
        assert_eq!(by_step(base + 0x100, 16, false), Some(again));
        // (And in two steps: between them, and after.)
        let _ = unwrap_deferred_in_two(base, STEP);
        assert_eq!(by_step(base + 0x100, 16, false), None);
        assert_eq!(translate((base + 0x100) as u64, 16), None);
        leave_now(leave::FRAME);
        wrap_step(base, STEP, false);
        let third = translate((base + 0x100) as u64, 16).expect("the third wrap");
        assert_ne!(third.wrap_id, again.wrap_id);
        assert_eq!(by_step(base + 0x100, 16, false), Some(third));

        // 4. Over the step's end: a span, which is not kept as the step.
        assert_eq!(by_step(base + STEP - 16, 32, false), None);
        let span = translate((base + STEP - 16) as u64, 32).expect("a span over two steps");
        assert!(span.left >= 32 && span.wrap_id != third.wrap_id);
        assert_eq!(by_step(base + 0x100, 16, false).map(|p| p.wrap_id), Some(third.wrap_id));
        // A hand-out over the end: a root view is looked up, a range is the step's.
        arena.hand_out_over(1, true);
        assert_eq!(by_step(base + 0x77_0000, 1, true), None);
        assert!(by_step(base + 0x77_0000, 16, false).is_some());
        arena.hand_out_over(1, false);
        assert!(by_step(base + 0x77_0000, 1, true).is_some());

        // 6. Outside the arena.
        assert!(translate((base + 2 * STEP) as u64, 16).is_some());
        assert_eq!(by_step(base + 2 * STEP, 16, false), None);

        // `=check`: the lookup answers, and the comparison (which stops the test on another place) is made.
        drop(forced);
        let forced = Forced::of(Mode::Check);
        for page in 0..4 {
            let va = (base + page * 0x1_0000 + 0x40) as u64;
            assert_eq!(translate(va, 16).map(|p| p.wrap_id), Some(third.wrap_id));
            assert_eq!(translate_root_view(va).map(|p| p.wrap_id), Some(third.wrap_id));
        }
        assert!(matches!(ask((base + 0x40) as u64, 16, false), Said::Compare(_)));

        // The arena is off: as before.
        drop(arena);
        assert!(matches!(ask((base + 0x40) as u64, 16, false), Said::Nothing));
        drop(forced);
        unwrap(base, STEP);
        unwrap(base + STEP, STEP);
        unwrap(base + 2 * STEP, 0x1_0000);
        // SAFETY: allocated above; its wraps are gone.
        unsafe { VirtualFree(base as *mut _, 0, MEM_RELEASE) };
    }

    #[test]
    fn the_line_gives_each_half_its_own_frames() {
        let mut counts = vec![0u64; CELLS];
        counts[cell(0, usize::from(reads_from::RECORDING), true, what::LOCKED)] = 640;
        counts[cell(1, usize::from(reads_from::RECORDING), true, what::BY_STEP)] = 1280;
        let s = words(Mode::On, 192.0, Some([128, 64]), 9, &counts);
        assert!(s.contains("wraps gone from the arena 9 in all"), "{s}");
        assert!(s.contains("A (off): [recording, root views: under the lock in the arena 5, outside 0; by the step 0"), "{s}");
        assert!(s.contains("B (on): [recording, root views: under the lock in the arena 0, outside 0; by the step 20"), "{s}");
        assert!(!s.contains("WRONG") && !s.contains("ranges"), "{s}");
        let s = words(Mode::Check, 64.0, None, 0, &counts);
        assert!(s.contains("; [recording, root views: under the lock in the arena 10,"), "{s}");
        assert!(s.contains("WRONG 0 in all"), "{s}");
    }
}
