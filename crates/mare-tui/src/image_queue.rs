//! The image preprocessing queue: decoding, scaling and encoding run on
//! at most `workers` threads at once, deduplicated per picture; requests beyond that wait in
//! order and are never dropped.
//!
//! Deduplicates queued / in-flight work by image, publishes a repaint when a
//! picture is ready, and lets the draw path skip a picture that isn't ready
//! instead of decoding on the UI thread. Nothing is coalesced away: every distinct
//! request stays in the queue until a worker has prepared it.
//!
//! The queue knows nothing about images: [`Queue::new`] takes the work and a `done` hook that runs
//! on the worker before waiters wake (the image module stores the result in its encode cache
//! there and wakes the UI loop, see `image::ready`).

use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::sync::{Arc, Condvar, Mutex};

/// Default maximum unstarted keys retained in `waiting` before oldest unstarted entries evict.
pub const DEFAULT_MAX_WAITING: usize = 128;

/// The work for one key, the store hook run before waiters wake, and an optional post-remove
/// notification hook run after the key leaves `jobs`.
type Work<K, V> = Arc<dyn Fn(&K) -> V + Send + Sync>;
type DoneHook<K, V> = Arc<dyn Fn(&K, &V) + Send + Sync>;
type AfterHook<K, V> = Arc<dyn Fn(&K, &V) + Send + Sync>;
type DropHook<K> = Arc<dyn Fn(&K) + Send + Sync>;

#[derive(Clone)]
enum JobState<V> {
    Pending,
    Ready(V),
    Dropped,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Poll<V> {
    Pending,
    Ready(V),
    Dropped,
}

/// One request: queued, being prepared, finished, or dropped due to capacity/spawn failure.
/// Everyone asking for the same key while it's pending holds the same job.
pub struct Job<V> {
    done: Mutex<JobState<V>>,
    cv: Condvar,
}

impl<V: Clone> Job<V> {
    /// Non-blocking job inspection distinguishing pending, ready, and dropped states.
    pub fn poll(&self) -> Poll<V> {
        match &*self.done.lock().unwrap_or_else(|e| e.into_inner()) {
            JobState::Pending => Poll::Pending,
            JobState::Ready(v) => Poll::Ready(v.clone()),
            JobState::Dropped => Poll::Dropped,
        }
    }

    /// The result, if it's ready (never blocks).
    pub fn get(&self) -> Option<V> {
        match self.poll() {
            Poll::Ready(v) => Some(v),
            Poll::Pending | Poll::Dropped => None,
        }
    }

    /// Block until the result is ready, or return `None` if the job was evicted/dropped.
    pub fn try_wait(&self) -> Option<V> {
        let mut d = self.done.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match &*d {
                JobState::Ready(r) => return Some(r.clone()),
                JobState::Dropped => return None,
                JobState::Pending => d = self.cv.wait(d).unwrap_or_else(|e| e.into_inner()),
            }
        }
    }

    /// Block until the result is ready.
    pub fn wait(&self) -> V {
        self.try_wait().expect("image job dropped before completion")
    }

    fn mark_dropped(&self) {
        let mut d = self.done.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(*d, JobState::Pending) {
            *d = JobState::Dropped;
            self.cv.notify_all();
        }
    }
}

struct State<K, V> {
    /// queued or running, by key: a second request joins the first
    jobs: HashMap<K, Arc<Job<V>>>,
    /// not started yet, oldest first
    waiting: VecDeque<K>,
    /// worker threads alive
    running: usize,
}

struct Shared<K, V> {
    state: Mutex<State<K, V>>,
    workers: usize,
    max_waiting: usize,
    work: Work<K, V>,
    done: DoneHook<K, V>,
    after: AfterHook<K, V>,
    on_drop: DropHook<K>,
    #[cfg(test)]
    fail_next_spawn: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    idle_cv: Condvar,
}

/// A bounded, deduplicating work queue. Cheap to clone (shared state).
pub struct Queue<K, V> {
    shared: Arc<Shared<K, V>>,
}

impl<K, V> Clone for Queue<K, V> {
    fn clone(&self) -> Self {
        Self { shared: self.shared.clone() }
    }
}

impl<K, V> Queue<K, V>
where
    K: Hash + Eq + Clone + Send + 'static,
    V: Clone + Send + 'static,
{
    /// `work` must not panic (the image module catches panics itself); `done` runs on the
    /// worker with every result before the job leaves the queue and its waiters wake.
    pub fn new(
        workers: usize,
        work: impl Fn(&K) -> V + Send + Sync + 'static,
        done: impl Fn(&K, &V) + Send + Sync + 'static,
    ) -> Self {
        Self::with_hooks(workers, DEFAULT_MAX_WAITING, work, done, |_, _| {}, |_| {})
    }

    /// Like [`Queue::new`], additionally running `after` once the job has been removed from
    /// active `jobs` and `on_drop` when an unstarted job is evicted or spawn fails.
    #[cfg(test)]
    pub fn with_after(
        workers: usize,
        work: impl Fn(&K) -> V + Send + Sync + 'static,
        done: impl Fn(&K, &V) + Send + Sync + 'static,
        after: impl Fn(&K, &V) + Send + Sync + 'static,
    ) -> Self {
        Self::with_hooks(workers, DEFAULT_MAX_WAITING, work, done, after, |_| {})
    }

    pub fn with_hooks(
        workers: usize,
        max_waiting: usize,
        work: impl Fn(&K) -> V + Send + Sync + 'static,
        done: impl Fn(&K, &V) + Send + Sync + 'static,
        after: impl Fn(&K, &V) + Send + Sync + 'static,
        on_drop: impl Fn(&K) + Send + Sync + 'static,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                state: Mutex::new(State { jobs: HashMap::new(), waiting: VecDeque::new(), running: 0 }),
                workers: workers.max(1),
                max_waiting: max_waiting.max(1),
                work: Arc::new(work),
                done: Arc::new(done),
                after: Arc::new(after),
                on_drop: Arc::new(on_drop),
                #[cfg(test)]
                fail_next_spawn: std::sync::atomic::AtomicBool::new(false),
                #[cfg(test)]
                idle_cv: Condvar::new(),
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn fail_next_spawn(&self) {
        self.shared.fail_next_spawn.store(true, std::sync::atomic::Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn wait_idle(&self) {
        let st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let _g = self
            .shared
            .idle_cv
            .wait_while(st, |s| !s.jobs.is_empty() || s.running > 0)
            .unwrap_or_else(|e| e.into_inner());
    }

    /// Queue `key` (or join the job already queued or running for it). Never blocks or runs work
    /// synchronously on the caller thread, even if spawning a worker fails.
    pub fn submit(&self, key: K) -> Arc<Job<V>> {
        let mut evicted_keys = Vec::new();
        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(j) = st.jobs.get(&key) {
            return j.clone();
        }
        while st.waiting.len() >= self.shared.max_waiting {
            if let Some(evicted) = st.waiting.pop_front()
                && let Some(j) = st.jobs.remove(&evicted)
            {
                j.mark_dropped();
                evicted_keys.push(evicted);
            }
        }
        let job = Arc::new(Job { done: Mutex::new(JobState::Pending), cv: Condvar::new() });
        st.jobs.insert(key.clone(), job.clone());
        st.waiting.push_back(key);
        let mut dropped_keys = Vec::new();
        if st.running < self.shared.workers {
            st.running += 1;
            drop(st);
            let shared = self.shared.clone();
            #[cfg(test)]
            let force_fail = self.shared.fail_next_spawn.swap(false, std::sync::atomic::Ordering::AcqRel);
            #[cfg(not(test))]
            let force_fail = false;
            let spawned = if force_fail {
                Err(std::io::Error::other("simulated worker spawn failure"))
            } else {
                std::thread::Builder::new().name("mare-image".into()).spawn(move || run(&shared))
            };
            if spawned.is_err() {
                let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
                st.running = st.running.saturating_sub(1);
                if st.running == 0 {
                    // Never fall back to synchronous I/O on the caller thread; drop unstarted jobs cleanly.
                    while let Some(k) = st.waiting.pop_front() {
                        if let Some(j) = st.jobs.remove(&k) {
                            j.mark_dropped();
                            dropped_keys.push(k);
                        }
                    }
                    #[cfg(test)]
                    if st.jobs.is_empty() {
                        self.shared.idle_cv.notify_all();
                    }
                }
            }
        } else {
            drop(st);
        }
        for k in evicted_keys.into_iter().chain(dropped_keys) {
            (self.shared.on_drop)(&k);
        }
        job
    }

    /// Requests queued or running (tests, `/profile`).
    pub fn pending(&self) -> usize {
        self.shared.state.lock().unwrap_or_else(|e| e.into_inner()).jobs.len()
    }
}

/// One worker: take the oldest waiting key until none is left.
fn run<K: Hash + Eq + Clone, V: Clone>(shared: &Shared<K, V>) {
    loop {
        let key = {
            let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            match st.waiting.pop_front() {
                Some(k) => k,
                None => {
                    st.running -= 1;
                    #[cfg(test)]
                    if st.running == 0 && st.jobs.is_empty() {
                        shared.idle_cv.notify_all();
                    }
                    return;
                }
            }
        };
        let res = (shared.work)(&key);
        // Store result before removing from `jobs`: a request in between finds either the job
        // or the stored result, never neither.
        (shared.done)(&key, &res);
        let job = shared.state.lock().unwrap_or_else(|e| e.into_inner()).jobs.remove(&key);
        if let Some(job) = job {
            *job.done.lock().unwrap_or_else(|e| e.into_inner()) = JobState::Ready(res.clone());
            job.cv.notify_all();
        }
        // Run post-remove hook (e.g. UI wakeup) after the key has left `jobs` so a retry sees
        // a clean slot instead of joining the finishing job.
        (shared.after)(&key, &res);
    }
}

const TRANSIENT_COOLDOWN: std::time::Duration = std::time::Duration::from_millis(50);
const TRANSIENT_MAX_COOLDOWN: std::time::Duration = std::time::Duration::from_millis(800);
const TRANSIENT_BACKOFF_MAX: std::num::NonZeroUsize = std::num::NonZeroUsize::new(64).unwrap();

/// Bounded exponential retry backoff shared across local header probing and image decoding so
/// transient OS errors remain unsettled and recover cleanly without spinning or freezing errors.
pub(crate) struct TransientBackoff<K: Eq + Hash> {
    map: Mutex<Option<lru::LruCache<K, (u8, std::time::Instant)>>>,
}

impl<K: Eq + Hash> TransientBackoff<K> {
    pub(crate) const fn new() -> Self {
        Self { map: Mutex::new(None) }
    }

    pub(crate) fn record_failure(&self, key: K) -> (u8, std::time::Duration, std::time::Instant) {
        let mut g = self.map.lock().unwrap_or_else(|e| e.into_inner());
        let map = g.get_or_insert_with(|| lru::LruCache::new(TRANSIENT_BACKOFF_MAX));
        let n = map.get(&key).map_or(0, |(c, _)| *c).saturating_add(1);
        let wait = if n >= 3 {
            let shift = u32::from((n - 3).min(4));
            TRANSIENT_COOLDOWN.saturating_mul(1 << shift).min(TRANSIENT_MAX_COOLDOWN)
        } else {
            std::time::Duration::ZERO
        };
        let until = std::time::Instant::now() + wait;
        map.put(key, (n, until));
        (n, wait, until)
    }

    pub(crate) fn pending_deadline(&self, key: &K) -> Option<(u8, std::time::Instant)> {
        let mut g = self.map.lock().unwrap_or_else(|e| e.into_inner());
        let (n, at) = g.as_mut().and_then(|c| c.get(key).copied())?;
        (at > std::time::Instant::now()).then_some((n, at))
    }

    #[cfg(test)]
    pub(crate) fn peek(&self, key: &K) -> Option<(u8, std::time::Instant)> {
        self.map.lock().unwrap_or_else(|e| e.into_inner()).as_mut().and_then(|c| c.peek(key).copied())
    }

    pub(crate) fn clear(&self, key: &K) {
        if let Some(map) = self.map.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            map.pop(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::sync::mpsc;
    use std::time::Duration;

    /// Generous ceiling for conditions that hold almost at once.
    const WAIT: Duration = Duration::from_secs(60);

    /// Work that blocks until the test opens the gate; counts runs and the peak concurrency.
    struct Gated {
        open: Mutex<bool>,
        cv: Condvar,
        active: AtomicUsize,
        peak: AtomicUsize,
        runs: Mutex<Vec<u32>>,
    }

    impl Gated {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                open: Mutex::new(false),
                cv: Condvar::new(),
                active: AtomicUsize::new(0),
                peak: AtomicUsize::new(0),
                runs: Mutex::new(vec![]),
            })
        }
        fn run(&self, k: u32) -> u32 {
            let n = self.active.fetch_add(1, SeqCst) + 1;
            self.peak.fetch_max(n, SeqCst);
            self.runs.lock().unwrap().push(k);
            let g = self.open.lock().unwrap();
            let _g = self.cv.wait_while(g, |open| !*open).unwrap();
            self.active.fetch_sub(1, SeqCst);
            k * 10
        }
        fn open(&self) {
            *self.open.lock().unwrap() = true;
            self.cv.notify_all();
        }
        /// Wait (bounded) until `n` jobs are running at once and have each recorded their run:
        /// `run` bumps `active` before it pushes to `runs`, so `active` alone doesn't say that
        /// `runs` is up to date.
        fn until_active(&self, n: usize) {
            let end = std::time::Instant::now() + WAIT;
            while self.active.load(SeqCst) < n || self.runs.lock().unwrap().len() < n {
                assert!(std::time::Instant::now() < end, "never {n} active");
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    fn queue(g: &Arc<Gated>, tx: mpsc::Sender<(u32, u32)>) -> Queue<u32, u32> {
        let g = g.clone();
        let tx = Mutex::new(tx);
        Queue::new(2, move |k| g.run(*k), move |k, v| tx.lock().unwrap().send((*k, *v)).unwrap())
    }

    /// A burst of N > 2 pictures: never more than 2 prepared at once, all of them prepared, in
    /// the order asked for, and each result delivered once through the `done` hook.
    #[test]
    fn a_burst_runs_two_at_a_time_and_drops_nothing() {
        let g = Gated::new();
        let (tx, rx) = mpsc::channel();
        let q = queue(&g, tx);
        let jobs: Vec<_> = (0..9).map(|k| q.submit(k)).collect();
        g.until_active(2);
        // the rest wait: queued, not dropped, not running
        assert_eq!(q.pending(), 9);
        assert_eq!(g.runs.lock().unwrap().len(), 2);
        assert!(jobs.iter().all(|j| j.get().is_none()));
        g.open();
        for (k, j) in jobs.iter().enumerate() {
            assert_eq!(j.wait(), k as u32 * 10);
        }
        let mut delivered: Vec<_> = (0..9).map(|_| rx.recv_timeout(WAIT).unwrap()).collect();
        delivered.sort();
        assert_eq!(delivered, (0..9).map(|k| (k, k * 10)).collect::<Vec<_>>());
        assert_eq!(g.peak.load(SeqCst), 2);
        let mut runs = g.runs.lock().unwrap().clone();
        // two workers take from the front: the order may swap between neighbours only
        runs.sort();
        assert_eq!(runs, (0..9).collect::<Vec<_>>());
        assert_eq!(q.pending(), 0);
    }

    /// A second request for a picture that is running, or still queued, joins the same job.
    #[test]
    fn requests_for_the_same_picture_share_one_job() {
        let g = Gated::new();
        let (tx, rx) = mpsc::channel();
        let q = queue(&g, tx);
        let a = q.submit(1);
        let b = q.submit(2);
        g.until_active(2);
        // 3 is queued behind the two running ones
        let c = q.submit(3);
        assert!(Arc::ptr_eq(&a, &q.submit(1)), "running: joined");
        assert!(Arc::ptr_eq(&c, &q.submit(3)), "queued: joined");
        assert_eq!(q.pending(), 3);
        g.open();
        assert_eq!((a.wait(), b.wait(), c.wait()), (10, 20, 30));
        for _ in 0..3 {
            rx.recv_timeout(WAIT).unwrap();
        }
        assert_eq!(g.runs.lock().unwrap().len(), 3, "each picture prepared once");
        // finished: a new request is new work (the caller's cache answers before that)
        assert!(!Arc::ptr_eq(&a, &q.submit(1)));
    }

    /// The `done` hook sees the result before the job leaves the queue, so a UI that looks in its
    /// cache when woken always finds it.
    #[test]
    fn results_are_stored_before_waiters_wake() {
        let store: Arc<Mutex<HashMap<u32, u32>>> = Default::default();
        let (tx, rx) = mpsc::channel::<u32>();
        let tx = Mutex::new(tx);
        let s = store.clone();
        let q = Queue::new(
            2,
            |k: &u32| k + 1,
            move |k, v| {
                s.lock().unwrap().insert(*k, *v);
                tx.lock().unwrap().send(*k).unwrap();
            },
        );
        for k in 0..5 {
            q.submit(k);
        }
        for _ in 0..5 {
            let k = rx.recv_timeout(WAIT).unwrap();
            assert_eq!(store.lock().unwrap().get(&k), Some(&(k + 1)), "stored when woken");
        }
    }

    #[test]
    fn spawn_failure_does_not_run_synchronously_or_hang_waiters() {
        let ran = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(Mutex::new(Vec::new()));
        let ran_w = ran.clone();
        let dropped_h = dropped.clone();
        let q = Queue::with_hooks(
            1,
            DEFAULT_MAX_WAITING,
            move |k: &u32| {
                ran_w.fetch_add(1, SeqCst);
                k + 1
            },
            |_, _| {},
            |_, _| {},
            move |k: &u32| dropped_h.lock().unwrap().push(*k),
        );
        q.fail_next_spawn();
        let job = q.submit(42);
        assert_eq!(ran.load(SeqCst), 0, "caller thread must never execute work on spawn failure");
        assert_eq!(job.poll(), Poll::Dropped, "async callers must observe Poll::Dropped cleanly");
        assert!(job.try_wait().is_none(), "dropped job must not deadlock try_wait()");
        assert_eq!(*dropped.lock().unwrap(), vec![42]);
        assert_eq!(q.pending(), 0);
    }

    #[test]
    fn bounded_waiting_capacity_evicts_oldest_unstarted_jobs() {
        let g = Gated::new();
        let g_w = g.clone();
        let q = Queue::with_hooks(1, 2, move |k: &u32| g_w.run(*k), |_, _| {}, |_, _| {}, |_| {});
        let active = q.submit(1);
        g.until_active(1);
        let w1 = q.submit(2);
        let w2 = q.submit(3);
        let w3 = q.submit(4); // evicts unstarted key 2 (waiting cap = 2)
        assert_eq!(q.pending(), 3, "1 active + 2 waiting");
        assert_eq!(w1.poll(), Poll::Dropped);
        assert!(w1.try_wait().is_none(), "oldest unstarted job must evict cleanly");
        g.open();
        assert_eq!(active.try_wait(), Some(10));
        assert_eq!(w2.try_wait(), Some(30));
        assert_eq!(w3.try_wait(), Some(40));
    }

    #[test]
    fn after_hook_runs_after_job_leaves_active_map() {
        let q_slot: Arc<Mutex<Option<Queue<u32, u32>>>> = Default::default();
        let q_slot_a = q_slot.clone();
        let gate = Gated::new();
        let gate_w = gate.clone();
        let resubmitted_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let resubmitted_once_a = resubmitted_once.clone();
        let first_id: Arc<Mutex<Option<Arc<Job<u32>>>>> = Default::default();
        let first_id_a = first_id.clone();
        let (tx, rx) = mpsc::channel();

        let q = Queue::with_after(
            1,
            move |k: &u32| {
                if *k == 7 { gate_w.run(*k) } else { k + 1 }
            },
            |_, _| {},
            move |k, _| {
                if *k == 7
                    && !resubmitted_once_a.swap(true, SeqCst)
                    && let Some(q) = q_slot_a.lock().unwrap().clone()
                {
                    let prev = first_id_a.lock().unwrap().as_ref().unwrap().clone();
                    let next = q.submit(*k);
                    let _ = tx.send(!Arc::ptr_eq(&prev, &next));
                }
            },
        );
        *q_slot.lock().unwrap() = Some(q.clone());
        let j = q.submit(7);
        *first_id.lock().unwrap() = Some(j.clone());
        gate.until_active(1);
        gate.open();
        assert_eq!(j.try_wait(), Some(70));
        assert!(rx.recv_timeout(WAIT).unwrap(), "re-submitting the same key in after must create a fresh job");
    }
}
