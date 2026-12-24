//! mac: `VICTORY_METAL_CLEAR_CENSUS=1` (log only, off by default): which
//! targets the clears that get a render pass of their own clear, to tell
//! which of those passes a compute kernel could do in their place
//! (`super::clear_stats` counts them by why, and names no target).
//!
//! Every 5 s a line for the window and one for each set of targets flushed
//! together, by why, the most passes first:
//!
//! ```text
//! clear census (5 s): frames=<n> flushes=<n> passes=<n> clears=<n> sets=<n> left_out=<n>
//! clear census set: why=<why> flushes=<n> passes=<n> targets=<target;...>
//! ```
//!
//! A target is
//! `<c|d>:f<Metal pixel format>:<w>x<h>:s<samples>:u<usage>:<own|pool>:m<level>:a<first slice>+<slices>:<value>`:
//! c a colour target, d a depth one; `v<format>` after the format where it is
//! cleared through a view of another; the usage is the Metal texture's in hex
//! (1 read, 2 written by shaders, 4 a target, 10 views of other formats),
//! with `+w` after it where the write is not there yet and the texture would
//! be made anew for it (`VICTORY_METAL_RT_LAZY_USAGE`); `pool`: placed in the
//! heap of the render targets' pool. The value is the colour's four floats,
//! or the depth, the stencil and which of the two are cleared (`z`, `s`).
//!
//! The passes are the clears' own: those a draw's pass takes as its load
//! action are not here. Nothing recorded changes.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::clear_stats::Why;

/// The most sets kept in a window, and said of it.
const KEPT: usize = 512;
const SAID: usize = 48;

pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_METAL_CLEAR_CENSUS"))
}

/// One cleared target, as the clear was recorded.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Target {
    pub(crate) depth: bool,
    pub(crate) format: u64,
    /// The format it is cleared as (0: its own).
    pub(crate) view: u64,
    pub(crate) size: (u32, u32),
    pub(crate) samples: u32,
    pub(crate) usage: u64,
    /// The usage lacks shader writes until the texture is made anew.
    pub(crate) lazy: bool,
    pub(crate) pooled: bool,
    pub(crate) level: u16,
    pub(crate) slices: (u16, u32),
    pub(crate) color: [f32; 4],
    /// The depth, the stencil, and which are cleared (1 depth, 2 stencil).
    pub(crate) deep: (f32, u8, u32),
}

impl Target {
    fn text(&self) -> String {
        let value = if self.depth {
            let (z, s, which) = self.deep;
            format!("{z}/{s}/{}{}", if which & 1 != 0 { "z" } else { "" }, if which & 2 != 0 { "s" } else { "" })
        } else {
            self.color.map(|c| c.to_string()).join(",")
        };
        format!(
            "{}:f{}{}:{}x{}:s{}:u{:x}{}:{}:m{}:a{}+{}:{value}",
            if self.depth { 'd' } else { 'c' },
            self.format,
            if self.view == 0 || self.view == self.format { String::new() } else { format!("v{}", self.view) },
            self.size.0,
            self.size.1,
            self.samples,
            self.usage,
            if self.lazy { "+w" } else { "" },
            if self.pooled { "pool" } else { "own" },
            self.level,
            self.slices.0,
            self.slices.1,
        )
    }
}

#[derive(Default)]
struct Window {
    /// By why and the targets' text: flushes, passes.
    sets: HashMap<(&'static str, String), (u64, u64)>,
    flushes: u64,
    passes: u64,
    clears: u64,
    left_out: u64,
}

impl Window {
    fn add(&mut self, why: &'static str, targets: &[Target], passes: u64) {
        self.flushes += 1;
        self.passes += passes;
        self.clears += targets.len() as u64;
        let mut texts: Vec<String> = targets.iter().map(Target::text).collect();
        texts.sort_unstable();
        let key = (why, texts.join(";"));
        if self.sets.len() >= KEPT && !self.sets.contains_key(&key) {
            self.left_out += 1;
            return;
        }
        let set = self.sets.entry(key).or_default();
        set.0 += 1;
        set.1 += passes;
    }

    fn lines(self, frames: u64) -> Vec<String> {
        let mut sets: Vec<_> = self.sets.into_iter().collect();
        sets.sort_unstable_by(|a, b| b.1.1.cmp(&a.1.1).then_with(|| a.0.cmp(&b.0)));
        let left_out = self.left_out + sets.iter().skip(SAID).map(|s| s.1.0).sum::<u64>();
        let mut out = vec![format!(
            "clear census (5 s): frames={frames} flushes={} passes={} clears={} sets={} left_out={left_out}",
            self.flushes,
            self.passes,
            self.clears,
            sets.len()
        )];
        out.extend(sets.iter().take(SAID).map(|((why, targets), (flushes, passes))| format!("clear census set: why={why} flushes={flushes} passes={passes} targets={targets}")));
        out
    }
}

/// `targets` were cleared together for `why`, in `passes` passes of their own.
pub(crate) fn flushed(why: Why, targets: &[Target], passes: u64) {
    if targets.is_empty() {
        return;
    }
    static WINDOW: Mutex<Option<(Instant, u64, Window)>> = Mutex::new(None);
    let mut w = WINDOW.lock().unwrap_or_else(|e| e.into_inner());
    let frame = crate::frame::current();
    let (at, from, window) = w.get_or_insert_with(|| (Instant::now(), frame, Window::default()));
    window.add(why.name(), targets, passes);
    if at.elapsed() < Duration::from_secs(5) {
        return;
    }
    let (done, frames) = (std::mem::take(window), frame.saturating_sub(*from));
    (*at, *from) = (Instant::now(), frame);
    drop(w);
    for line in done.lines(frames) {
        tracing::info!("{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sets_are_said_by_their_passes() {
        let colour = Target {
            depth: false,
            format: 115,
            view: 115,
            size: (320, 180),
            samples: 1,
            usage: 0x7,
            lazy: false,
            pooled: true,
            level: 0,
            slices: (0, 1),
            color: [0.0, 0.5, 0.0, 1.0],
            deep: (0.0, 0, 0),
        };
        let depth = Target { depth: true, format: 260, view: 0, usage: 0x5, lazy: true, pooled: false, deep: (1.0, 0, 3), slices: (2, 4), ..colour };
        let mut w = Window::default();
        w.add("close", &[depth], 4);
        w.add("dispatch", &[depth, colour], 1);
        w.add("dispatch", &[colour, depth], 1);
        assert_eq!(
            w.lines(30),
            [
                "clear census (5 s): frames=30 flushes=3 passes=6 clears=5 sets=2 left_out=0",
                "clear census set: why=close flushes=1 passes=4 targets=d:f260:320x180:s1:u5+w:own:m0:a2+4:1/0/zs",
                "clear census set: why=dispatch flushes=2 passes=2 targets=c:f115:320x180:s1:u7:pool:m0:a0+1:0,0.5,0,1;d:f260:320x180:s1:u5+w:own:m0:a2+4:1/0/zs",
            ]
        );
    }
}
