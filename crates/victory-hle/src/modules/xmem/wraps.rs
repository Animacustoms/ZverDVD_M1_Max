//! mac (`VICTORY_XMEM_WRAPS=1|check`, off by default; with
//! `VICTORY_XMEM_BATCH`): the Metal wraps of a portion's views go under one
//! hold of the wraps' lock, before anything else of the portion is done,
//! and the wraps of its views that come enter under one hold at its end
//! (`victory_gpu::wraps_many`), in place of a hold for every view.
//!
//! A portion is open on the thread that maps it, XMem's lock held:
//! 1. [`open`], before the first half: the wraps of every view the half
//!    will take out go together, and the writes still owed to their
//!    addresses are waited for. Only then is any address of the portion
//!    told to the memory watch, detached or shown another page: for every
//!    view the order is the one it has by itself (wrap gone, the unpaid
//!    writes made, then the rest).
//! 2. The first half, the usual `unmap_as`: it finds its view's wrap gone
//!    already ([`gone`], the number its pages' reuse waits for) and asks
//!    nothing of the wraps. What is left of a view cut in two is kept
//!    ([`mapped`]) and enters at the half's end ([`flush`]), after the
//!    whole view left: entered before, it would go with it.
//! 3. The second half, the usual `map`: the wraps of the views that come
//!    are kept and enter together at its end ([`flush`]), and then, for
//!    each, what follows a wrap in `physical_mapped_metal`, in its order.
//!    Until then the addresses show their new pages and no wrap holds
//!    them (a lookup there finds none, as it does today between a view's
//!    two halves); that time is said in the "xmem time" line.
//!
//! Without the switch no portion is ever open, and [`gone`] and [`mapped`]
//! are one thread-local load before the calls that were there.
use std::cell::RefCell;
use std::collections::HashMap;

use victory_gpu::PhysicalMetalView as View;

#[derive(Default)]
struct Portion {
    /// By a view's address: its wrap is gone, and the number its pages wait for.
    gone: HashMap<usize, Option<u64>>,
    /// Views whose wraps are still to enter.
    enter: Vec<View>,
    /// Of them all, what was left of views cut in two (for the check).
    remnants: Vec<View>,
}

thread_local! {
    static OPEN: RefCell<Option<Portion>> = const { RefCell::new(None) };
}

/// A portion open on this thread; dropped, what is still to enter does
/// ([`flush`]) and the portion is closed.
pub(super) struct Open;

impl Drop for Open {
    fn drop(&mut self) {
        flush();
        OPEN.with(|open| *open.borrow_mut() = None);
    }
}

/// Opens a portion whose first half will take out `views` (`(at, len)`,
/// each a whole view with a Metal buffer in a direct reservation): their
/// wraps go now, together. `None`, and nothing done, where the switch is
/// not in effect.
pub(super) fn open(views: &[(usize, usize)]) -> Option<Open> {
    if !victory_gpu::wraps_many::on() {
        return None;
    }
    let serials = if views.is_empty() { Vec::new() } else { victory_gpu::wraps_many::unmapping(views) };
    let gone = views.iter().map(|&(at, _)| at).zip(serials).collect();
    OPEN.with(|open| *open.borrow_mut() = Some(Portion { gone, ..Portion::default() }));
    Some(Open)
}

/// The view at `at` goes: `Some` with the number its pages' reuse waits
/// for where the open portion took its wrap out already (and a wrap of it
/// still to enter, what was left of a cut view, no longer is); `None`
/// where the caller asks the wraps itself.
pub(super) fn gone(at: usize) -> Option<Option<u64>> {
    OPEN.with(|open| {
        let mut open = open.borrow_mut();
        let portion = open.as_mut()?;
        let serial = portion.gone.remove(&at)?;
        portion.enter.retain(|view| view.0 != at);
        portion.remnants.retain(|view| view.0 != at);
        Some(serial)
    })
}

/// `victory_gpu::physical_mapped_metal(view)`, now or, with a portion
/// open, at its half's end. `left_of`: the view is what was left of one
/// cut in two, whose pages wait for that number.
pub(super) fn mapped(view: View, left_of: Option<Option<u64>>) {
    let kept = OPEN.with(|open| {
        let mut open = open.borrow_mut();
        let Some(portion) = open.as_mut() else { return false };
        portion.enter.push(view);
        if let Some(serial) = left_of {
            portion.remnants.push(view);
            portion.gone.insert(view.0, serial);
        }
        true
    });
    if !kept {
        let (at, len, handle, offset, gpu, section, index) = view;
        victory_gpu::physical_mapped_metal(at, len, handle, offset, gpu, section, index);
    }
}

/// The views kept so far enter, under one hold of the wraps' lock.
pub(super) fn flush() {
    let enter = OPEN.with(|open| open.borrow_mut().as_mut().map(|portion| std::mem::take(&mut portion.enter)).unwrap_or_default());
    if !enter.is_empty() {
        victory_gpu::physical_mapped_metal_many(&enter);
    }
}

/// For the check: what was left of cut views in the open portion and still stands.
pub(super) fn remnants() -> Vec<View> {
    OPEN.with(|open| open.borrow().as_ref().map(|portion| portion.remnants.clone()).unwrap_or_default())
}

/// The check's verdict on one address: `want` is the wrap's slice that
/// must hold it (buffer, offset in it, GPU address, each at the address
/// itself), or `None` where no wrap may hold it; `holds` is the wrap found
/// (`victory_gpu::wraps_many::holding`).
pub(super) fn right(at: usize, want: Option<(u64, usize, u64)>, holds: Option<(usize, usize, u64, usize, u64)>) -> bool {
    match (want, holds) {
        (None, None) => true,
        (Some((handle, offset, gpu)), Some((start, _, h, o, g))) => {
            let into = at - start;
            h == handle && o + into == offset && g + into as u64 == gpu
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The check's verdict: a wrap must hold the address with the very
    /// slice wanted (found from the wrap's start), and none may hold an
    /// address that is to have none.
    #[test]
    fn the_check_takes_only_the_wanted_slice() {
        let wrap = Some((0x1000, 0x3000, 7, 0x8000, 0x90_0000));
        assert!(right(0x2000, Some((7, 0x9000, 0x90_1000)), wrap));
        assert!(!right(0x2000, Some((8, 0x9000, 0x90_1000)), wrap));
        assert!(!right(0x2000, Some((7, 0x8000, 0x90_1000)), wrap));
        assert!(!right(0x2000, Some((7, 0x9000, 0x90_0000)), wrap));
        assert!(!right(0x2000, Some((7, 0x9000, 0x90_1000)), None));
        assert!(right(0x2000, None, None));
        assert!(!right(0x2000, None, wrap));
    }

    /// No portion open: nothing is kept, and a view's wrap is the caller's
    /// to ask for.
    #[test]
    fn nothing_is_kept_with_no_portion_open() {
        assert_eq!(gone(0x1000), None);
        assert!(remnants().is_empty());
        flush();
    }

    /// An open portion: a view's wrap is gone once, with its number; what
    /// is left of a cut view is kept with that number, and is no longer
    /// once it goes too.
    #[test]
    fn an_open_portion_keeps_what_is_left_of_a_cut_view() {
        OPEN.with(|open| {
            *open.borrow_mut() = Some(Portion { gone: HashMap::from([(0x1000, Some(5))]), ..Portion::default() });
        });
        assert_eq!(gone(0x1000), Some(Some(5)));
        assert_eq!(gone(0x1000), None);
        mapped((0x3000, 0x1000, 7, 0, 0x90_0000, 1, 2), Some(Some(5)));
        assert_eq!(remnants().len(), 1);
        assert_eq!(gone(0x3000), Some(Some(5)));
        assert!(remnants().is_empty());
        OPEN.with(|open| {
            assert!(open.borrow().as_ref().is_some_and(|portion| portion.enter.is_empty()));
            *open.borrow_mut() = None;
        });
    }
}
