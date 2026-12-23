//! Folders waiting for their thumbnails.
//!
//! A listing is often the only one a file manager makes, so the request it
//! raises must not be lost: not to a full worker queue, not to a server that is
//! failing right now, not to a listing that is still streaming in, and not to
//! files that appear while the folder is being worked on. Each folder has one
//! entry here; the `thumb` pool's workers drain them: newest first, but a
//! queued folder before its own subfolders (a file manager lists those right
//! after it, to count their items).

use std::collections::{HashSet, VecDeque};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Folders remembered at once; past it the oldest subfolder of a queued folder is forgotten, else the oldest.
const MAX_DIRS: usize = 256;
/// A folder listed this long ago and still not finished is given up on.
const MAX_AGE: Duration = Duration::from_secs(600);
/// Extra rounds for a folder whose files failed in a way worth another try.
const MAX_RETRY_ROUNDS: u32 = 3;
/// Just past the time a transiently failed file is left alone (`preview.rs`).
const RETRY_AFTER: Duration = Duration::from_secs(61);
/// Pause before looking again at a folder whose listing was still arriving.
const STREAM_AFTER: Duration = Duration::from_secs(1);
const TICK: Duration = Duration::from_millis(500);

/// What a finished round asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Done,
    /// The listing was not complete when the round started.
    Streaming,
    /// Some files failed transiently.
    Retry,
}

struct Job<T> {
    dir: PathBuf,
    /// What the listing that queued the folder held.
    entries: Vec<T>,
    listed_at: Instant,
    not_before: Instant,
    rounds: u32,
}

enum Next<T> {
    Run(Job<T>),
    Wait,
    /// Nothing left; the asking worker is no longer counted.
    Retire,
}

struct State<T> {
    waiting: VecDeque<Job<T>>,
    busy: HashSet<PathBuf>,
    workers: usize,
}

pub(crate) struct ThumbBacklog<T> {
    state: Mutex<State<T>>,
    max_workers: usize,
}

impl<T> ThumbBacklog<T> {
    pub(crate) fn new(max_workers: usize) -> Self {
        ThumbBacklog {
            state: Mutex::new(State { waiting: VecDeque::new(), busy: HashSet::new(), workers: 0 }),
            max_workers,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State<T>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queues `dir`, replacing an older request for it. True when the caller must start one more worker on [`Self::drain`].
    #[must_use]
    pub(crate) fn push(&self, dir: PathBuf, entries: Vec<T>, now: Instant) -> bool {
        let mut s = self.lock();
        s.waiting.retain(|j| j.dir != dir);
        s.waiting.push_back(Job { dir, entries, listed_at: now, not_before: now, rounds: 0 });
        if s.waiting.len() > MAX_DIRS {
            let queued: HashSet<&Path> = s.waiting.iter().map(|j| j.dir.as_path()).collect();
            let victim = s.waiting.iter().position(|j| under_queued(&j.dir, &queued)).unwrap_or(0);
            drop(queued);
            s.waiting.remove(victim);
        }
        if s.workers >= self.max_workers {
            return false;
        }
        s.workers += 1;
        true
    }

    /// The worker that [`Self::push`] asked for could not be started, or is leaving.
    pub(crate) fn worker_gone(&self) {
        let mut s = self.lock();
        s.workers = s.workers.saturating_sub(1);
    }

    /// `hold` keeps everything queued, for a server that would only fail it.
    fn next(&self, now: Instant, hold: bool) -> Next<T> {
        let mut s = self.lock();
        s.waiting.retain(|j| now.saturating_duration_since(j.listed_at) < MAX_AGE);
        if s.waiting.is_empty() {
            s.workers = s.workers.saturating_sub(1);
            return Next::Retire;
        }
        if hold {
            return Next::Wait;
        }
        let ready = |j: &Job<T>| j.not_before <= now && !s.busy.contains(&j.dir);
        let queued: HashSet<&Path> = s.waiting.iter().filter(|j| ready(j)).map(|j| j.dir.as_path()).collect();
        let due = s.waiting.iter().rposition(|j| ready(j) && !under_queued(&j.dir, &queued));
        drop(queued);
        match due.and_then(|i| s.waiting.remove(i)) {
            Some(job) => {
                s.busy.insert(job.dir.clone());
                Next::Run(job)
            }
            None => Next::Wait,
        }
    }

    fn finished(&self, mut job: Job<T>, outcome: Outcome, now: Instant) {
        let mut s = self.lock();
        s.busy.remove(&job.dir);
        // Listed again meanwhile: that newer request covers this one.
        if s.waiting.iter().any(|j| j.dir == job.dir) {
            return;
        }
        match outcome {
            Outcome::Done => {}
            Outcome::Streaming => {
                job.not_before = now + STREAM_AFTER;
                s.waiting.push_back(job);
            }
            Outcome::Retry if job.rounds < MAX_RETRY_ROUNDS => {
                job.rounds += 1;
                job.not_before = now + RETRY_AFTER;
                // Behind everything listed since: `next` takes from the back.
                s.waiting.push_front(job);
            }
            Outcome::Retry => {}
        }
    }

    /// A worker's whole life: runs folders until none is left or `stop` says so.
    pub(crate) fn drain(
        &self,
        stop: impl Fn() -> bool,
        hold: impl Fn() -> bool,
        run: impl Fn(&Path, &[T]) -> Outcome,
    ) {
        loop {
            if stop() {
                self.worker_gone();
                return;
            }
            match self.next(Instant::now(), hold()) {
                Next::Run(job) => {
                    // A panic must not leave the folder busy or the worker counted forever.
                    let outcome = catch_unwind(AssertUnwindSafe(|| run(&job.dir, &job.entries))).unwrap_or_else(|_| {
                        log::error!("thumbnails of {}: the worker panicked", job.dir.display());
                        Outcome::Done
                    });
                    self.finished(job, outcome, Instant::now());
                }
                Next::Wait => std::thread::sleep(TICK),
                Next::Retire => return,
            }
        }
    }
}

fn under_queued(dir: &Path, queued: &HashSet<&Path>) -> bool {
    dir.parent().is_some_and(|p| queued.contains(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_dir(b: &ThumbBacklog<u32>, now: Instant) -> Option<Job<u32>> {
        match b.next(now, false) {
            Next::Run(j) => Some(j),
            _ => None,
        }
    }

    #[test]
    fn newest_folder_first_and_one_entry_per_folder() {
        let b = ThumbBacklog::new(2);
        let now = Instant::now();
        assert!(b.push("/a".into(), vec![1], now));
        assert!(b.push("/b".into(), vec![2], now));
        assert!(!b.push("/a".into(), vec![3], now), "no third worker");
        let first = run_dir(&b, now).unwrap();
        assert_eq!((first.dir.clone(), first.entries.clone()), (PathBuf::from("/a"), vec![3]));
        assert_eq!(run_dir(&b, now).unwrap().dir, PathBuf::from("/b"));
    }

    #[test]
    fn a_queued_folder_goes_before_its_subfolders() {
        let b = ThumbBacklog::new(1);
        let now = Instant::now();
        for d in ["/p", "/p/a", "/p/b"] {
            let _ = b.push(d.into(), vec![0u32], now);
        }
        assert_eq!(run_dir(&b, now).unwrap().dir, PathBuf::from("/p"));
        assert_eq!(run_dir(&b, now).unwrap().dir, PathBuf::from("/p/b"));
    }

    #[test]
    fn subfolders_are_forgotten_before_their_folder() {
        let b = ThumbBacklog::new(1);
        let now = Instant::now();
        let _ = b.push("/p".into(), vec![0u32], now);
        for i in 0..MAX_DIRS {
            let _ = b.push(format!("/p/{i}").into(), vec![0], now);
        }
        assert_eq!(run_dir(&b, now).unwrap().dir, PathBuf::from("/p"));
    }

    #[test]
    fn a_folder_listed_while_it_runs_waits_for_the_round_to_end() {
        let b = ThumbBacklog::new(2);
        let now = Instant::now();
        let _ = b.push("/a".into(), vec![1], now);
        let running = run_dir(&b, now).unwrap();
        let _ = b.push("/a".into(), vec![1, 2], now);
        assert!(matches!(b.next(now, false), Next::Wait));
        b.finished(running, Outcome::Retry, now);
        assert_eq!(run_dir(&b, now).unwrap().entries, vec![1, 2]);
        assert!(matches!(b.next(now, false), Next::Retire), "the older round was not queued again");
    }

    #[test]
    fn streaming_and_failed_folders_come_back_later() {
        let b = ThumbBacklog::new(1);
        let now = Instant::now();
        let _ = b.push("/a".into(), vec![1], now);
        let job = run_dir(&b, now).unwrap();
        b.finished(job, Outcome::Streaming, now);
        assert!(matches!(b.next(now, false), Next::Wait));
        let mut at = now + STREAM_AFTER;
        let mut job = run_dir(&b, at).unwrap();
        for _ in 0..MAX_RETRY_ROUNDS {
            b.finished(job, Outcome::Retry, at);
            assert!(matches!(b.next(at, false), Next::Wait));
            at += RETRY_AFTER;
            job = run_dir(&b, at).unwrap();
        }
        b.finished(job, Outcome::Retry, at);
        assert!(matches!(b.next(at, false), Next::Retire), "rounds are bounded");
    }

    #[test]
    fn held_folders_are_kept_until_they_are_too_old() {
        let b = ThumbBacklog::new(1);
        let now = Instant::now();
        let _ = b.push("/a".into(), vec![1], now);
        assert!(matches!(b.next(now, true), Next::Wait));
        assert!(matches!(b.next(now + MAX_AGE, true), Next::Retire));
        assert!(b.push("/a".into(), vec![1], now), "a retired worker is replaced");
    }

    #[test]
    fn the_oldest_folder_is_forgotten_past_the_cap() {
        let b = ThumbBacklog::new(1);
        let now = Instant::now();
        for i in 0..=MAX_DIRS {
            let _ = b.push(format!("/{i}").into(), vec![0u32], now);
        }
        let mut seen = Vec::new();
        while let Some(j) = run_dir(&b, now) {
            seen.push(j.dir.clone());
            b.finished(j, Outcome::Done, now);
        }
        assert_eq!(seen.len(), MAX_DIRS);
        assert!(!seen.contains(&PathBuf::from("/0")));
    }

    #[test]
    fn a_panicking_round_frees_the_folder_and_the_worker() {
        let b = ThumbBacklog::new(1);
        assert!(b.push("/a".into(), vec![1u32], Instant::now()));
        b.drain(|| false, || false, |_, _| panic!("boom"));
        assert!(b.push("/a".into(), vec![1], Instant::now()));
        assert!(run_dir(&b, Instant::now()).is_some());
    }
}
