//! The exchange with a helper process as it is built (`victory-unpack-host`),
//! on the Mac itself: synthetic streams, no game, no Wine.
#![cfg(target_os = "macos")]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use victory_unpack::KIND_ZLIB;
use victory_unpack::batch::{Client, Job, Taken};
use victory_unpack::keeper::{Keeper, Late, Lent, Link, Named, Patience, Pause, SILENCE, Said, Turn, Watch};

const HOST: &str = env!("CARGO_BIN_EXE_victory-unpack-host");

/// A name of its own in the temporary folder.
fn name(what: &str) -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    std::env::temp_dir().join(format!("victory-unpack-test-{}-{}-{what}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)))
}

/// A file of streams, each with what it unpacks to; removed at the end.
struct Data {
    path: PathBuf,
    /// Where a stream begins, how long it is, and its bytes.
    streams: Vec<(u64, usize, Vec<u8>)>,
}

impl Data {
    /// `count` streams of `size` bytes each; no two files of other `seed`s are alike anywhere.
    fn new(seed: u8, count: usize, size: usize) -> Data {
        let path = name("data");
        let mut file = std::fs::File::create(&path).unwrap();
        let (mut streams, mut at) = (Vec::new(), 0u64);
        for n in 0..count {
            let plain: Vec<u8> = (0..size).map(|i| ((i / 7) as u8 ^ (i >> 11) as u8).wrapping_mul(3).wrapping_add(seed).wrapping_add(n as u8)).collect();
            let packed = miniz_oxide::deflate::compress_to_vec_zlib(&plain, 6);
            file.write_all(&packed).unwrap();
            streams.push((at, packed.len(), plain));
            at += packed.len() as u64;
        }
        Data { path, streams }
    }
}

impl Drop for Data {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// `program` started with `environment`, by way of a script (a client gives its helper no variables of its own).
fn helper(environment: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = name("host.sh");
    std::fs::write(&script, format!("#!/bin/sh\nexec env {environment} '{HOST}' \"$@\"\n")).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

fn client(program: &Path, threads: usize) -> Client {
    let shared = name("shared");
    Client::start(program, threads, Duration::from_secs(10), &shared, shared.as_os_str()).unwrap()
}

fn post(client: &Client, caller: u32, file: u32, data: &Data, n: usize) -> Job {
    let (at, len, plain) = &data.streams[n];
    client.post(caller, KIND_ZLIB, 0, file, *at, *len, plain.len()).expect("room for it")
}

/// Waits for `job` to be ended; whether its bytes are `plain`.
fn right(client: &Client, job: &Job, plain: &[u8]) -> bool {
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        match client.look(job) {
            Taken::Done(bytes) => return bytes == plain,
            Taken::Lost => panic!("lost"),
            Taken::Running => assert!(Instant::now() < until, "never ended"),
        }
        client.wait(Duration::from_millis(50), job, 1);
    }
}

/// One thread at the helper, 20 ms a job. A job lies in a high slot while new ones keep coming into
/// the low ones that fall free: it is taken in its turn, not after the last of them.
#[test]
fn the_oldest_job_is_taken_first() {
    let data = Data::new(1, 1, 64 << 10);
    let script = helper("VICTORY_UNPACK_STALL_MS=20");
    let client = client(&script, 1);
    let (file, caller) = (client.file(&data.path).unwrap(), client.caller().unwrap());
    let mut others: Vec<Job> = (0..4).map(|_| post(&client, caller, file, &data, 0)).collect();
    let waits = post(&client, caller, file, &data, 0);
    // (Four are before it: it is ended with the fifth. Every one ended is let go and another posted.)
    let (mut after, until) = (0, Instant::now() + Duration::from_secs(20));
    while matches!(client.look(&waits), Taken::Running) {
        assert!(Instant::now() < until);
        for job in &mut others {
            if matches!(client.look(job), Taken::Done(_)) {
                client.done(*job);
                *job = post(&client, caller, file, &data, 0);
                after += 1;
            }
        }
        assert!(after <= 8, "{after} jobs posted after it were ended before it");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(right(&client, &waits, &data.streams[0].2));
    let _ = std::fs::remove_file(script);
}

unsafe extern "C" {
    fn kill(process: i32, signal: i32) -> i32;
}
const KILL: i32 = 9;
const STOP: i32 = 17;
const CONT: i32 = 19;

fn signal(process: u32, what: i32) {
    // SAFETY: a signal to a process of ours.
    assert_eq!(unsafe { kill(process as i32, what) }, 0);
}

fn link(threads: usize, generation: u32) -> Result<Link, String> {
    Link::new(client(Path::new(HOST), threads), generation).ok_or("no caller's number".into())
}

fn lend(link: &Arc<Link>, named: &Named, data: &Data, n: usize) -> Option<Lent> {
    let (at, len, plain) = &data.streams[n];
    let number = named.with(link, || Some(&data.path))?;
    link.post(KIND_ZLIB, 0, number, *at, *len, plain.len())
}

/// Waits for `lent` to be ended; whether its bytes are `plain`. Lets it go.
fn came(lent: Lent, plain: &[u8]) -> bool {
    let until = Instant::now() + Duration::from_secs(20);
    let right = loop {
        match lent.look() {
            Taken::Done(bytes) => break bytes == plain,
            Taken::Lost => panic!("lost"),
            Taken::Running => assert!(Instant::now() < until, "never ended"),
        }
        lent.wait(Duration::from_millis(50), 1);
    };
    lent.done();
    right
}

/// How long the thread that watches the helper does not look at it (in the game's run of 23 December: 11.3 s).
const AWAY: Duration = Duration::from_secs(11);

/// The jobs all came back, and then there were none for 11 s: the next one finds no silence behind it.
#[test]
fn a_rest_without_jobs_is_no_silence() {
    let data = Data::new(1, 2, 192 << 10);
    let link = Arc::new(link(2, 1).unwrap());
    let named = Named::default();
    let mut watch = Watch::new(link.clone());
    // Seen at work, and at the next look ended, with nothing else to do: as a run of reads ends.
    let first = lend(&link, &named, &data, 0).unwrap();
    assert_eq!(watch.turn(false, true), Turn::Nothing);
    assert!(came(first, &data.streams[0].2));
    assert_eq!(watch.turn(false, false), Turn::Nothing);
    std::thread::sleep(AWAY);
    // (Stopped, so that the look is sure to find the job with it.)
    signal(link.helper(), STOP);
    let next = lend(&link, &named, &data, 1).unwrap();
    assert_eq!(watch.turn(true, true), Turn::Nothing);
    signal(link.helper(), CONT);
    assert!(came(next, &data.streams[1].2));
    assert_eq!(watch.turn(false, false), Turn::Nothing);
    assert!(!link.gone());
}

/// The watching thread itself stands still for 11 s with a job out: what it did not see is no silence
/// of the helper's. A helper that then ends nothing while it is watched is silent as ever.
#[test]
fn a_stall_of_the_watchers_is_no_silence() {
    let data = Data::new(1, 2, 192 << 10);
    let link = Arc::new(link(2, 1).unwrap());
    let named = Named::default();
    assert!(came(lend(&link, &named, &data, 0).unwrap(), &data.streams[0].2));
    let mut watch = Watch::new(link.clone());
    signal(link.helper(), STOP);
    let job = lend(&link, &named, &data, 1).unwrap();
    assert_eq!(watch.turn(true, true), Turn::Nothing);
    std::thread::sleep(AWAY);
    let back = Instant::now();
    assert_eq!(watch.turn(true, true), Turn::Nothing);
    let long = loop {
        std::thread::sleep(Duration::from_millis(10));
        match watch.turn(true, true) {
            Turn::Silent(long) => break long,
            turn => assert_eq!(turn, Turn::Nothing),
        }
    };
    assert!(long >= SILENCE && back.elapsed() >= SILENCE && back.elapsed() < SILENCE * 2, "{long:?}, {:?}", back.elapsed());
    signal(link.helper(), CONT);
    assert!(came(job, &data.streams[1].2));
}

/// A helper that stands still for a while: its late jobs are given up and it is paused, not ended; it
/// is the same process that goes on. What it writes late lands in no other job's place.
#[test]
fn a_late_helper_is_paused_and_goes_on() {
    let (old, new) = (Data::new(1, 6, 192 << 10), Data::new(100, 6, 192 << 10));
    let link = Arc::new(link(2, 1).unwrap());
    let (named_old, named_new) = (Named::default(), Named::default());
    // (Both files are named and read from once.)
    assert!(came(lend(&link, &named_old, &old, 0).unwrap(), &old.streams[0].2));
    assert!(came(lend(&link, &named_new, &new, 0).unwrap(), &new.streams[0].2));
    let mut watch = Watch::new(link.clone());
    signal(link.helper(), STOP);
    let at = Instant::now();
    let mut lent: Vec<Lent> = (0..6).map(|n| lend(&link, &named_old, &old, n).unwrap()).collect();
    assert_eq!(watch.turn(true, true), Turn::Nothing);
    let wait = Duration::from_millis(100);
    let mut patience = Patience::new(at);
    while patience.left(false, wait, Instant::now()).is_ok() {
        std::thread::sleep(Duration::from_millis(5));
    }
    let last = lent.pop().unwrap();
    // The first stays with the helper, the next four are taken back; the sixth is still waited for.
    for (n, lent) in lent.drain(..).enumerate() {
        assert_eq!(patience.left(lent.taken(), wait, Instant::now()).unwrap_err(), Late::Queued);
        assert_eq!(watch.give_up(lent, Late::Queued).ok(), Some(n == 0));
        assert!(link.paused());
    }
    // As long as the helper has not caught up, the pause lasts.
    assert_eq!((watch.turn(true, true), watch.turn(false, true)), (Turn::Nothing, Turn::Nothing));
    // (The places of those taken back are given to others, before the helper wakes.)
    let others: Vec<Lent> = (0..5).map(|n| lend(&link, &named_new, &new, n).unwrap()).collect();
    signal(link.helper(), CONT);
    assert!(came(last, &old.streams[5].2));
    for (n, lent) in others.into_iter().enumerate() {
        assert!(came(lent, &new.streams[n].2), "stream {n}");
    }
    let until = Instant::now() + Duration::from_secs(10);
    let pause = loop {
        match watch.turn(false, false) {
            Turn::Resumed(pause) => break pause,
            turn => assert_eq!(turn, Turn::Nothing),
        }
        assert!(Instant::now() < until, "the pause does not end");
        std::thread::sleep(Duration::from_millis(1));
    };
    assert_eq!((pause.queued, pause.at_work), (5, 0));
    assert!(!link.paused() && !link.gone());
    for n in 0..6 {
        assert!(came(lend(&link, &named_new, &new, n).unwrap(), &new.streams[n].2));
    }
}

/// A job given up while the helper is at it keeps its place until the helper has ended it: jobs posted
/// meanwhile get their own bytes.
#[test]
fn a_job_given_up_at_work_keeps_its_place() {
    let (old, new) = (Data::new(3, 1, 256 << 10), Data::new(90, 1, 256 << 10));
    let script = helper("VICTORY_UNPACK_STALL_MS=150");
    let link = Arc::new(Link::new(client(&script, 4), 1).unwrap());
    let (named_old, named_new) = (Named::default(), Named::default());
    let mut watch = Watch::new(link.clone());
    for _ in 0..3 {
        let late = lend(&link, &named_old, &old, 0).unwrap();
        while !late.taken() {
            std::thread::sleep(Duration::from_millis(1));
        }
        // (The helper's thread sleeps before its work: it writes after these are posted.)
        assert_eq!(watch.give_up(late, Late::AtWork).ok(), Some(true));
        let others: Vec<Lent> = (0..3).map(|_| lend(&link, &named_new, &new, 0).unwrap()).collect();
        for lent in others {
            assert!(came(lent, &new.streams[0].2));
        }
        let until = Instant::now() + Duration::from_secs(10);
        while !matches!(watch.turn(false, false), Turn::Resumed(_)) {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    let _ = std::fs::remove_file(script);
}

/// A job taken back is never the helper's, and its place serves again; one the helper has begun is not taken back.
#[test]
fn a_job_is_taken_back_only_before_it_is_begun() {
    let data = Data::new(7, 1, 1 << 20);
    let client = client(Path::new(HOST), 2);
    let (file, caller) = (client.file(&data.path).unwrap(), client.caller().unwrap());
    let (mut back, mut begun) = (0u64, 0u64);
    // (The whole area ten times over: a place not given back would leave none.)
    for n in 0..160 {
        let jobs: Vec<Job> = (0..8).map(|_| post(&client, caller, file, &data, 0)).collect();
        if n % 3 == 0 {
            std::thread::sleep(Duration::from_micros(200));
        }
        for job in jobs.into_iter().rev() {
            if client.withdraw(&job) {
                back += 1;
            } else {
                begun += 1;
                assert!(right(&client, &job, &data.streams[0].2));
                client.done(job);
            }
        }
    }
    assert!(back > 0 && begun > 0, "{back} taken back, {begun} begun");
    // (The count of ended jobs, by which a caller is woken, knows nothing of those taken back.
    // A job is ended a moment before it is counted.)
    let until = Instant::now() + Duration::from_secs(5);
    while client.ended(caller) != begun {
        assert!(Instant::now() < until, "{} counted, {begun} begun", client.ended(caller));
    }
    let job = post(&client, caller, file, &data, 0);
    let before = Instant::now();
    assert!(client.wait(Duration::from_secs(5), &job, 1));
    assert!(before.elapsed() < Duration::from_secs(4));
    assert!(right(&client, &job, &data.streams[0].2));
}

/// What [`Keeper::run`] said, by its first letter and the generation.
type Heard = Arc<Mutex<Vec<(char, u32)>>>;

fn kept(keeper: &Arc<Keeper>, start: impl FnMut(u32) -> Result<Link, String> + Send + 'static) -> (Heard, std::thread::JoinHandle<()>) {
    let heard = Heard::default();
    let (keeper, told) = (keeper.clone(), heard.clone());
    let thread = std::thread::spawn(move || {
        keeper.run(start, |said| {
            told.lock().unwrap().push(match said {
                Said::Started { generation, .. } => ('s', generation),
                Said::NotStarted { .. } => ('n', 0),
                Said::Gone { generation, .. } => ('g', generation),
            });
        });
    });
    (heard, thread)
}

/// The helper in use, once it is `generation`.
fn started(keeper: &Keeper, generation: u32) -> Arc<Link> {
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(link) = keeper.link().filter(|l| l.generation() == generation) {
            return link;
        }
        assert!(Instant::now() < until, "no helper {generation}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Two files, named in one order to the first helper and in the other to the second: the same numbers
/// mean other files there. The helper dies with jobs out: they are lost, not wrong; a number and a job
/// of the first helper's reach nothing of the second's, and every byte that comes is its own file's.
#[test]
fn nothing_of_a_dead_helpers_reaches_the_next() {
    let (one, two) = (Data::new(11, 4, 256 << 10), Data::new(77, 4, 256 << 10));
    let (named_one, named_two) = (Named::default(), Named::default());
    let keeper = Arc::new(Keeper::new());
    let (heard, thread) = kept(&keeper, |generation| link(4, generation));
    let first = started(&keeper, 1);
    let old_one = named_one.with(&first, || Some(&one.path)).unwrap();
    let old_two = named_two.with(&first, || Some(&two.path)).unwrap();
    assert!(came(lend(&first, &named_one, &one, 0).unwrap(), &one.streams[0].2));
    assert!(came(lend(&first, &named_two, &two, 0).unwrap(), &two.streams[0].2));

    signal(first.helper(), STOP);
    let out: Vec<Lent> = (0..4).map(|n| lend(&first, &named_one, &one, n).unwrap()).collect();
    signal(first.helper(), KILL);
    let second = started(&keeper, 2);
    assert_ne!(first.helper(), second.helper());

    // In the other order: number 1 was the first file and is the second now.
    let new_two = named_two.with(&second, || Some(&two.path)).unwrap();
    let new_one = named_one.with(&second, || Some(&one.path)).unwrap();
    assert!(new_one != old_one && new_two != old_two);
    let (at, len, plain) = &one.streams[0];
    // An old number is no number there, and an old link takes nothing.
    assert!(second.post(KIND_ZLIB, 0, old_one, *at, *len, plain.len()).is_none());
    assert!(second.post(KIND_ZLIB, 0, old_two, *at, *len, plain.len()).is_none());
    assert!(first.post(KIND_ZLIB, 0, old_one, *at, *len, plain.len()).is_none());
    // A thread that still has the old link gets no number of it, and does not undo the new one.
    assert_eq!(named_one.with(&first, || Some(&one.path)), None);
    assert_eq!(named_one.with(&second, || None::<&Path>), Some(new_one));

    // The new one's jobs lie in the same slots as the old one's: letting those go frees nothing here.
    let now: Vec<Lent> = (0..4).map(|n| lend(&second, &named_two, &two, n).unwrap()).collect();
    for lent in out {
        assert_eq!(lent.link().generation(), 1);
        assert!(matches!(lent.look(), Taken::Lost));
        lent.done();
    }
    let more: Vec<Lent> = (0..4).map(|n| lend(&second, &named_one, &one, n).unwrap()).collect();
    for (n, lent) in now.into_iter().enumerate() {
        assert!(came(lent, &two.streams[n].2), "the second file, {n}");
    }
    for (n, lent) in more.into_iter().enumerate() {
        assert!(came(lent, &one.streams[n].2), "the first file, {n}");
    }
    keeper.end();
    thread.join().unwrap();
    assert!(keeper.link().is_none());
    assert_eq!(*heard.lock().unwrap(), [('s', 1), ('g', 1), ('s', 2)]);
}

/// A helper that stands still for good is told apart from a late one by its silence, and replaced. It
/// is out of our reach, as under Wine, where a process of the host has no handle to end it by: it lives
/// on, wakes with the next one at work, and what it writes then is in its own memory.
#[test]
fn a_silent_helper_is_replaced_and_may_wake() {
    use std::os::unix::fs::PermissionsExt;
    let (one, two) = (Data::new(20, 8, 256 << 10), Data::new(200, 8, 256 << 10));
    let (named_one, named_two) = (Named::default(), Named::default());
    // (The script is what we start and could kill; the helper is its child, and the script ends at once.)
    let (script, process) = (name("host.sh"), name("process"));
    std::fs::write(&script, format!("#!/bin/sh\n'{HOST}' \"$@\" &\necho $! > '{}'\n", process.display())).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let keeper = Arc::new(Keeper::new());
    let program = script.clone();
    let (_, thread) = kept(&keeper, move |generation| {
        let program = if generation == 1 { &program } else { Path::new(HOST) };
        Link::new(client(program, 4), generation).ok_or("no caller's number".into())
    });
    let first = started(&keeper, 1);
    let stuck: u32 = std::fs::read_to_string(&process).unwrap().trim().parse().unwrap();
    assert!(came(lend(&first, &named_one, &one, 0).unwrap(), &one.streams[0].2));
    let mut watch = Watch::new(first.clone());
    assert_eq!(watch.turn(false, false), Turn::Nothing);
    signal(stuck, STOP);
    let mut out: Vec<Lent> = (0..8).map(|n| lend(&first, &named_one, &one, n).unwrap()).collect();
    let began = Instant::now();
    // (Paused with the first late one; of these only that one is still the helper's.)
    for lent in out.drain(..4) {
        watch.give_up(lent, Late::Queued).ok().unwrap();
    }
    loop {
        match watch.turn(false, false) {
            Turn::Silent(long) => {
                assert!(long >= SILENCE && began.elapsed() < SILENCE * 3);
                break;
            }
            turn => assert_eq!(turn, Turn::Nothing),
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let before = Instant::now();
    keeper.retire(&first);
    assert!(before.elapsed() < Duration::from_millis(500), "ending a stuck helper holds its caller");
    assert!(matches!(out[0].look(), Taken::Lost));
    // The pause ends with the helper, and is told once.
    assert!(watch.busy());
    assert!(matches!(watch.turn(false, false), Turn::Cut(Pause { queued: 4, at_work: 0, .. })));
    assert!(!watch.busy());
    assert_eq!(watch.turn(false, false), Turn::Nothing);
    let second = started(&keeper, 2);
    let now: Vec<Lent> = (0..8).map(|n| lend(&second, &named_two, &two, n).unwrap()).collect();
    // The old one is still there, with four jobs and the one given up, and is let run.
    signal(stuck, CONT);
    for (n, lent) in now.into_iter().enumerate() {
        assert!(came(lent, &two.streams[n].2), "{n}");
    }
    assert!(!second.paused());
    // Its connection has ended: it ends by itself.
    let until = Instant::now() + Duration::from_secs(10);
    // SAFETY: no signal, only whether the process is there.
    while unsafe { kill(stuck as i32, 0) } == 0 {
        assert!(Instant::now() < until, "the helper given up does not end");
        std::thread::sleep(Duration::from_millis(5));
    }
    keeper.end();
    thread.join().unwrap();
    let _ = (std::fs::remove_file(script), std::fs::remove_file(process));
}

/// A helper that does not start is tried again and again, each time later; the first that starts is used.
#[test]
fn a_helper_that_does_not_start_is_tried_again() {
    let keeper = Arc::new(Keeper::new());
    let tries = Arc::new(Mutex::new(Vec::new()));
    let told = tries.clone();
    let (heard, thread) = kept(&keeper, move |generation| {
        told.lock().unwrap().push(Instant::now());
        if generation < 4 { Err("not there".into()) } else { link(1, generation) }
    });
    assert_eq!(started(&keeper, 4).generation(), 4);
    let tries = tries.lock().unwrap().clone();
    let apart: Vec<u128> = tries.windows(2).map(|w| (w[1] - w[0]).as_millis()).collect();
    assert!(apart[0] >= 500 && apart[1] >= 1000 && apart[2] >= 2000, "{apart:?}");
    keeper.end();
    thread.join().unwrap();
    assert_eq!(*heard.lock().unwrap(), [('n', 0), ('n', 0), ('n', 0), ('s', 4)]);
}

/// A job that stood in the queue has half the wait from when it was begun; one that was begun at once, the whole wait.
#[test]
fn a_job_is_late_by_its_work_too() {
    let (posted, wait) = (Instant::now(), Duration::from_millis(200));
    let ms = Duration::from_millis;
    let at = |n: u64| posted + ms(n);
    let mut quick = Patience::new(posted);
    assert_eq!(quick.left(true, wait, at(1)), Ok(ms(199)));
    assert_eq!(quick.left(true, wait, at(200)), Err(Late::AtWork));
    let mut queued = Patience::new(posted);
    assert_eq!(queued.left(false, wait, at(150)), Ok(ms(50)));
    assert_eq!(queued.left(false, wait, at(200)), Err(Late::Queued));
    assert_eq!(queued.left(true, wait, at(200)), Ok(ms(100)));
    assert_eq!(queued.left(true, wait, at(300)), Err(Late::AtWork));
}
