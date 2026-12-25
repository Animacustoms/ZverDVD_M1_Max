//! What keeps a helper in use for as long as the client runs: one that is
//! late is left in peace until it has caught up ([`Watch`]), and one that is
//! gone, or has been silent too long, is replaced ([`Keeper`]).
//!
//! A helper and everything that means something to it alone make a
//! [`Link`]: its connection, its shared memory, its files' numbers, its
//! clock. The next helper gets a link of its own with memory of its own. A
//! job is a [`Lent`], which holds the link it was posted through: it can be
//! looked at, given up and let go through that one only. A file's number is
//! kept with its link's generation ([`Named`]) and is no number for another.
//! So nothing said to one helper can reach the next, and one that is given
//! up may write late only where nobody reads.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

use crate::batch::{Client, Job, Taken};

/// How long a helper that has jobs may end none before it is taken for stuck.
pub const SILENCE: Duration = Duration::from_secs(5);
/// A thread that has not looked at its helper for this long did not watch it. (It looks every few
/// milliseconds once a job is late, whatever it waits for one before.)
const UNSEEN: Duration = Duration::from_secs(1);
/// Jobs the helper could not do, in a row, at which it is replaced (the jobs' own fault, or its files').
pub const LOST_RUN: u32 = 8;
/// The pause before a helper is started again: the first, and the longest. Each is twice the one before it.
const PAUSES: [Duration; 2] = [Duration::from_millis(500), Duration::from_secs(60)];
/// A helper that lived this long was a good one: the pauses begin anew after it.
const GOOD: Duration = Duration::from_secs(60);

/// One helper, and what is its alone.
pub struct Link {
    client: Client,
    caller: u32,
    /// Which helper of the run it is, from 1.
    generation: u32,
    /// Late: nothing new is posted until it has caught up.
    paused: AtomicBool,
}

impl Link {
    /// `client`, just started, as the helper `generation` of the run; none if it gives no caller's number.
    pub fn new(client: Client, generation: u32) -> Option<Link> {
        let caller = client.caller()?;
        Some(Link { client, caller, generation, paused: AtomicBool::new(false) })
    }

    pub fn generation(&self) -> u32 {
        self.generation
    }

    pub fn gone(&self) -> bool {
        self.client.gone()
    }

    pub fn paused(&self) -> bool {
        self.paused.load(SeqCst)
    }

    pub fn wakes(&self) -> [u64; 2] {
        self.client.wakes()
    }

    /// The helper's process id.
    pub fn helper(&self) -> u32 {
        self.client.helper()
    }

    /// Posts a job (as [`Client::post`]), `file` named to this helper.
    pub fn post(self: &Arc<Link>, kind: u32, bc: u32, file: Number, offset: u64, source: usize, room: usize) -> Option<Lent> {
        // (A number of another helper's: some other file's here, or nobody's.)
        if file.generation != self.generation {
            return None;
        }
        let job = self.client.post(self.caller, kind, bc, file.number, offset, source, room)?;
        Some(Lent { link: self.clone(), job })
    }
}

/// A file's number with one helper.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Number {
    generation: u32,
    number: u32,
}

/// A file's number with the helper it was last named to.
#[derive(Default)]
pub struct Named(Mutex<Option<(u32, Option<Number>)>>);

impl Named {
    /// The file's number with `link`'s helper; it is named to it by `path`
    /// if it was not yet. None if it could not be (not asked again for this helper).
    pub fn with<P: AsRef<Path>>(&self, link: &Link, path: impl FnOnce() -> Option<P>) -> Option<Number> {
        let mut named = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((generation, number)) = *named
            && generation == link.generation
        {
            return number;
        }
        let number = path().and_then(|path| link.client.file(path.as_ref()).ok()).map(|number| Number { generation: link.generation, number });
        // (A thread still at an older link's: that number is of no more use, the newer one stays.)
        if named.is_none_or(|(generation, _)| generation < link.generation) {
            *named = Some((link.generation, number));
        }
        number
    }
}

/// A job with the helper it was posted to.
pub struct Lent {
    link: Arc<Link>,
    job: Job,
}

impl Lent {
    pub fn link(&self) -> &Arc<Link> {
        &self.link
    }

    /// See [`Client::look`].
    pub fn look(&self) -> Taken<'_> {
        self.link.client.look(&self.job)
    }

    /// See [`Client::taken`].
    pub fn taken(&self) -> bool {
        self.link.client.taken(&self.job)
    }

    /// See [`Client::times`].
    pub fn times(&self) -> Option<[u64; 2]> {
        self.link.client.times(&self.job)
    }

    /// Waits for it as [`Client::wait`] does.
    pub fn wait(&self, wait: Duration, out: usize) -> bool {
        self.link.client.wait(wait, &self.job, out)
    }

    /// See [`Client::withdraw`]: the job back in `Err` if the helper has it.
    pub fn withdraw(self) -> Result<(), Lent> {
        if self.link.client.withdraw(&self.job) { Ok(()) } else { Err(self) }
    }

    /// See [`Client::done`].
    pub fn done(self) {
        self.link.client.done(self.job);
    }

    /// See [`Client::abandon`].
    pub fn abandon(self) {
        self.link.client.abandon(self.job);
    }
}

/// The helper in use, and the thread that starts the next one.
#[derive(Default)]
pub struct Keeper {
    link: RwLock<Option<Arc<Link>>>,
    /// No helper any more, for good.
    ended: AtomicBool,
    turn: Mutex<()>,
    come: Condvar,
}

/// What became of a helper ([`Keeper::run`] says it).
pub enum Said {
    /// It is started, after how long without one.
    Started { generation: u32, without: Duration },
    /// It did not start; the next try is in `again`.
    NotStarted { why: String, again: Duration },
    /// It is gone (or was ended: [`Keeper::retire`]) after `lived`; the next one is started in `again`.
    Gone { generation: u32, lived: Duration, again: Duration },
}

impl Keeper {
    pub const fn new() -> Keeper {
        Keeper { link: RwLock::new(None), ended: AtomicBool::new(false), turn: Mutex::new(()), come: Condvar::new() }
    }

    /// The helper in use; none while there is none.
    pub fn link(&self) -> Option<Arc<Link>> {
        let link = self.link.read().unwrap_or_else(|e| e.into_inner()).clone()?;
        if link.gone() {
            // (Died by itself: its keeper hears of it here, or within a second.)
            self.wake();
            return None;
        }
        Some(link)
    }

    /// Ends `link`'s helper; the next one is started in its time. Waits for nothing.
    pub fn retire(&self, link: &Link) {
        link.client.kill();
        self.wake();
    }

    /// Ends the helper, and no other is started.
    pub fn end(&self) {
        self.ended.store(true, SeqCst);
        if let Some(link) = self.link.read().unwrap_or_else(|e| e.into_inner()).as_ref() {
            link.client.kill();
        }
        self.wake();
    }

    pub fn ended(&self) -> bool {
        self.ended.load(SeqCst)
    }

    fn wake(&self) {
        drop(self.turn.lock().unwrap_or_else(|e| e.into_inner()));
        self.come.notify_all();
    }

    /// Rests `long` at most, less if `over` says so (looked at once a second, and when woken).
    fn rest(&self, long: Duration, over: impl Fn() -> bool) {
        let until = Instant::now().checked_add(long);
        let mut turn = self.turn.lock().unwrap_or_else(|e| e.into_inner());
        while !over() {
            let left = until.map_or(Duration::MAX, |until| until.saturating_duration_since(Instant::now()));
            if left.is_zero() {
                return;
            }
            turn = self.come.wait_timeout(turn, left.min(Duration::from_secs(1))).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// The keeper's own thread: starts a helper with `start` (its
    /// generation; it may take as long as it takes, nobody waits for this
    /// thread), and the next one whenever one is gone, after a pause that
    /// grows while they do not last. Returns after [`Keeper::end`].
    pub fn run(&self, mut start: impl FnMut(u32) -> Result<Link, String>, mut say: impl FnMut(Said)) {
        let [first, longest] = PAUSES;
        let (mut pause, mut generation, mut since) = (first, 0u32, Instant::now());
        while !self.ended() {
            generation += 1;
            // (The old link, held through the pause: its memory is let go here and not by a reader of the game's.)
            let mut old = None;
            match start(generation) {
                Ok(link) => {
                    let link = Arc::new(link);
                    *self.link.write().unwrap_or_else(|e| e.into_inner()) = Some(link.clone());
                    let started = Instant::now();
                    say(Said::Started { generation, without: started - since });
                    self.rest(Duration::MAX, || link.gone() || self.ended());
                    *self.link.write().unwrap_or_else(|e| e.into_inner()) = None;
                    // (Its connection may have ended from the other side alone.)
                    link.client.kill();
                    since = Instant::now();
                    if self.ended() {
                        return;
                    }
                    if started.elapsed() >= GOOD {
                        pause = first;
                    }
                    say(Said::Gone { generation, lived: started.elapsed(), again: pause });
                    old = Some(link);
                }
                Err(why) => say(Said::NotStarted { why, again: pause }),
            }
            self.rest(pause, || self.ended());
            drop(old);
            pause = (pause * 2).min(longest);
        }
    }
}

/// Why a job is given up as late.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Late {
    /// No thread of the helper's had begun it: it was taken back.
    Queued,
    /// The helper is at it still.
    AtWork,
}

/// How long a job may still be left with the helper.
#[derive(Clone, Copy, Debug)]
pub struct Patience {
    posted: Instant,
    /// When a thread of the helper's was first seen at it.
    begun: Option<Instant>,
}

impl Patience {
    pub fn new(posted: Instant) -> Patience {
        Patience { posted, begun: None }
    }

    /// What is left of `wait` for a job that is not ended (`taken`: the
    /// helper is at it), or how it is late. One the helper has begun has
    /// half of `wait` from there on at least: it stood in the queue, which
    /// says nothing of the helper, and is sooner ended than begun anew here.
    pub fn left(&mut self, taken: bool, wait: Duration, now: Instant) -> Result<Duration, Late> {
        if taken && self.begun.is_none() {
            self.begun = Some(now);
        }
        let until = self.begun.map_or(self.posted + wait, |begun| (self.posted + wait).max(begun + wait / 2));
        let left = until.saturating_duration_since(now);
        match left.is_zero() {
            false => Ok(left),
            true if taken => Err(Late::AtWork),
            true => Err(Late::Queued),
        }
    }
}

/// What the thread that takes the jobs back sees of a helper: whether it is
/// late (then it is paused), has caught up, or is silent.
pub struct Watch {
    link: Arc<Link>,
    /// The jobs it had ended by the last turn, and when that was.
    ended: u64,
    turned: Instant,
    /// Whether it had any job at the last turn (without one, it is not silent).
    had: bool,
    /// How long it has been watched with a job, ending none.
    silent: Duration,
    lost: u32,
    pause: Option<Pause>,
}

/// One pause, from its first late job to the end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pause {
    pub since: Instant,
    pub queued: u32,
    pub at_work: u32,
}

/// What [`Watch::turn`] found.
#[derive(Debug, PartialEq, Eq)]
pub enum Turn {
    Nothing,
    /// It has caught up: jobs go to it again.
    Resumed(Pause),
    /// It went, or was ended, in the middle of this pause.
    Cut(Pause),
    /// It has jobs and has ended none for so long: to be replaced ([`Keeper::retire`]).
    Silent(Duration),
}

impl Watch {
    pub fn new(link: Arc<Link>) -> Watch {
        let ended = link.client.ended(link.caller);
        Watch { link, ended, turned: Instant::now(), had: false, silent: Duration::ZERO, lost: 0, pause: None }
    }

    pub fn link(&self) -> &Arc<Link> {
        &self.link
    }

    /// Gives a late job up: it is the caller's to do by itself. `true` if a
    /// pause begins with it. The job back in `Err`: the helper has begun it just now.
    pub fn give_up(&mut self, lent: Lent, how: Late) -> Result<bool, Lent> {
        let begins = self.pause.is_none();
        // The first of a pause stays with the helper even if it has not
        // begun it: that it is ended says the helper works again, and that
        // it is not, that it is stuck. The others are taken back, and the
        // helper has the less to catch up with.
        if how == Late::Queued && !begins {
            lent.withdraw()?;
        } else {
            lent.abandon();
        }
        let pause = self.pause.get_or_insert(Pause { since: Instant::now(), queued: 0, at_work: 0 });
        match how {
            Late::Queued => pause.queued += 1,
            Late::AtWork => pause.at_work += 1,
        }
        self.link.paused.store(true, SeqCst);
        Ok(begins)
    }

    /// A job came back done: `true`, or not done: `false`. Whether too many were lost in a row.
    pub fn came(&mut self, done: bool) -> bool {
        self.lost = if done { 0 } else { self.lost + 1 };
        self.lost >= LOST_RUN
    }

    /// Called every turn of the thread's: `queued`, whether a job of this
    /// helper's waits there untaken; `out`, whether it has any.
    pub fn turn(&mut self, queued: bool, out: bool) -> Turn {
        let now = Instant::now();
        // (Given up and ended since: their places are free from here on.)
        let kept = self.link.client.reap().is_some();
        let ended = self.link.client.ended(self.link.caller);
        // Silence is what the thread itself saw of it: from one turn with a
        // job to the next one, no job ended between them. A thread that
        // slept, with no job or for want of a core, saw nothing meanwhile,
        // and begins anew.
        let (away, had) = (now - std::mem::replace(&mut self.turned, now), std::mem::replace(&mut self.had, kept || out));
        if std::mem::replace(&mut self.ended, ended) == ended && had && self.had && away < UNSEEN {
            self.silent += away;
        } else {
            self.silent = Duration::ZERO;
        }
        if self.link.gone() {
            return self.pause.take().map_or(Turn::Nothing, Turn::Cut);
        }
        if self.silent >= SILENCE {
            return Turn::Silent(self.silent);
        }
        match self.pause {
            // Caught up: it is at nothing that was given up, and nothing waits for it.
            Some(pause) if !kept && !queued => {
                self.pause = None;
                self.link.paused.store(false, SeqCst);
                Turn::Resumed(pause)
            }
            _ => Turn::Nothing,
        }
    }

    /// Whether this must be turned soon, though no job is out: a pause is to end.
    pub fn busy(&self) -> bool {
        self.pause.is_some()
    }
}
