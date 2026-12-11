//! Background persistence for [`Store`] so the UI thread never touches the disk.
//!
//! One worker thread applies operations in submission order. Every operation names a
//! *target* (a store name such as `"play-queue"`, or a finer key such as
//! `"lyrics:BV1xx"`); operations on different targets touch different files.
//!
//! Coalescing: a [`StoreWriter::merge`] folds into the most recent queued operation for
//! the same target when that operation is also a merge that has not started yet. Because
//! it is the *last* queued operation for that target, everything queued after it touches
//! other files, so folding is equivalent to applying the merges one after another
//! (top-level keys, later value wins). Rapid track switches therefore cost one write of the
//! final queue snapshot instead of one per switch, and the last write is never lost.

use crate::store::Store;
use anyhow::{Result, ensure};
use serde_json::{Map, Value};
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

type Job = Box<dyn FnOnce(&Store) -> Result<()> + Send + 'static>;

enum Payload {
    /// Top-level merge into a store file (same semantics as [`Store::write`]).
    Merge(Map<String, Value>),
    /// Opaque operation; never folded.
    Job(Job),
}

struct Op {
    /// Sequence number of the first submission this op carries (folds keep it).
    seq: u64,
    target: String,
    payload: Payload,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WriterStats {
    pub submitted: u64,
    pub coalesced: u64,
    pub applied: u64,
    pub failed: u64,
}

#[derive(Default)]
struct State {
    queue: VecDeque<Op>,
    /// Target and first sequence number of the op the worker is applying.
    running: Option<(String, u64)>,
    next_seq: u64,
    shutdown: bool,
    stats: WriterStats,
}

impl State {
    fn pending_at_or_below(&self, mark: u64) -> bool {
        self.running.as_ref().is_some_and(|(_, seq)| *seq <= mark)
            || self.queue.iter().any(|op| op.seq <= mark)
    }
}

struct Shared {
    state: Mutex<State>,
    work: Condvar,
    idle: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|err| err.into_inner())
    }
}

struct Inner {
    shared: Arc<Shared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.shared.lock().shutdown = true;
        self.shared.work.notify_all();
        if let Some(thread) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = thread.join();
        }
    }
}

/// Cheap-to-clone handle to the background store writer. The worker drains every queued
/// operation before exiting when the last handle is dropped.
#[derive(Clone)]
pub struct StoreWriter {
    inner: Arc<Inner>,
}

impl StoreWriter {
    pub fn spawn(store: Store) -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            work: Condvar::new(),
            idle: Condvar::new(),
        });
        let worker = shared.clone();
        let thread = std::thread::Builder::new()
            .name("biu-store-writer".into())
            .spawn(move || run(worker, store))
            .expect("spawn store writer thread");
        Self {
            inner: Arc::new(Inner {
                shared,
                thread: Mutex::new(Some(thread)),
            }),
        }
    }

    fn shared(&self) -> &Shared {
        &self.inner.shared
    }

    /// Queue a top-level merge into store `name` (like [`Store::write`] for non-lyrics
    /// stores). Consecutive merges to the same store coalesce.
    pub fn merge(&self, name: &str, value: Value) -> Result<()> {
        ensure!(
            name != "lyrics-cache",
            "lyrics-cache merges have manual-edit rules; use lyrics::save_cached_lyrics"
        );
        let Value::Object(value) = value else {
            anyhow::bail!("store value must be a JSON object");
        };
        let mut state = self.shared().lock();
        state.next_seq += 1;
        let seq = state.next_seq;
        state.stats.submitted += 1;
        if let Some(last) = state.queue.iter_mut().rev().find(|op| op.target == name)
            && let Payload::Merge(pending) = &mut last.payload
        {
            // `last.seq` stays: the folded op now also carries this submission, and
            // `flush` waits for any op whose first submission is at or below its mark.
            pending.extend(value);
            state.stats.coalesced += 1;
            return Ok(());
        }
        state.queue.push_back(Op {
            seq,
            target: name.to_owned(),
            payload: Payload::Merge(value),
        });
        drop(state);
        self.shared().work.notify_one();
        Ok(())
    }

    /// Queue an arbitrary operation. It runs after everything submitted before it.
    pub fn submit(
        &self,
        target: impl Into<String>,
        job: impl FnOnce(&Store) -> Result<()> + Send + 'static,
    ) {
        let mut state = self.shared().lock();
        state.next_seq += 1;
        let seq = state.next_seq;
        state.stats.submitted += 1;
        state.queue.push_back(Op {
            seq,
            target: target.into(),
            payload: Payload::Job(Box::new(job)),
        });
        drop(state);
        self.shared().work.notify_one();
    }

    /// Block until everything submitted before this call is on disk.
    pub fn flush(&self) {
        self.flush_timeout(Duration::MAX);
    }

    /// [`Self::flush`] with a deadline; returns `false` if it timed out.
    pub fn flush_timeout(&self, timeout: Duration) -> bool {
        let deadline = Instant::now().checked_add(timeout);
        let mut state = self.shared().lock();
        let mark = state.next_seq;
        while state.pending_at_or_below(mark) {
            state = match deadline {
                None => self
                    .shared()
                    .idle
                    .wait(state)
                    .unwrap_or_else(|e| e.into_inner()),
                Some(deadline) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return false;
                    }
                    self.shared()
                        .idle
                        .wait_timeout(state, deadline - now)
                        .unwrap_or_else(|e| e.into_inner())
                        .0
                }
            };
        }
        true
    }

    /// Block until no queued or running operation targets `target` (read-your-writes for
    /// one key without waiting on unrelated work).
    pub fn flush_target(&self, target: &str) {
        let mut state = self.shared().lock();
        while state.running.as_ref().is_some_and(|(t, _)| t == target)
            || state.queue.iter().any(|op| op.target == target)
        {
            state = self
                .shared()
                .idle
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    pub fn stats(&self) -> WriterStats {
        self.shared().lock().stats
    }
}

fn run(shared: Arc<Shared>, store: Store) {
    loop {
        let op = {
            let mut state = shared.lock();
            loop {
                if let Some(op) = state.queue.pop_front() {
                    state.running = Some((op.target.clone(), op.seq));
                    break op;
                }
                if state.shutdown {
                    return;
                }
                state = shared.work.wait(state).unwrap_or_else(|e| e.into_inner());
            }
        };
        let Op {
            target, payload, ..
        } = op;
        let result = catch_unwind(AssertUnwindSafe(|| match payload {
            Payload::Merge(value) => store.write(&target, Value::Object(value)),
            Payload::Job(job) => job(&store),
        }));
        let ok = match result {
            Ok(Ok(())) => true,
            Ok(Err(err)) => {
                log::warn!("store write for {target} failed: {err:#}");
                false
            }
            Err(_) => {
                log::error!("store write for {target} panicked");
                false
            }
        };
        let mut state = shared.lock();
        state.running = None;
        if ok {
            state.stats.applied += 1;
        } else {
            state.stats.failed += 1;
        }
        drop(state);
        shared.idle.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

    /// Park the worker on a job until the returned sender fires, so the test controls
    /// what is queued behind it.
    fn block_worker(writer: &StoreWriter) -> mpsc::Sender<()> {
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (started_tx, started_rx) = mpsc::channel::<()>();
        writer.submit("gate", move |_| {
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            Ok(())
        });
        started_rx.recv().unwrap();
        release_tx
    }

    #[test]
    fn rapid_queue_snapshots_coalesce_and_last_write_wins() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::new(dir.path());
        let writer = StoreWriter::spawn(store.clone());
        let release = block_worker(&writer);
        for i in 0..1_000 {
            writer.merge("play-queue", json!({ "items": [i], "currentIndex": i }))?;
        }
        writer.merge("play-queue", json!({ "mode": "shuffle" }))?;
        release.send(()).unwrap();
        writer.flush();
        let disk = store.read("play-queue")?;
        assert_eq!(disk["currentIndex"], 999);
        assert_eq!(disk["items"], json!([999]));
        assert_eq!(disk["mode"], "shuffle");
        let stats = writer.stats();
        assert_eq!(stats.submitted, 1_002);
        assert_eq!(stats.coalesced, 1_000, "{stats:?}");
        assert_eq!(stats.applied, 2); // gate + one coalesced queue write
        Ok(())
    }

    #[test]
    fn merges_do_not_fold_across_an_opaque_job_on_the_same_target() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::new(dir.path());
        let writer = StoreWriter::spawn(store.clone());
        let release = block_worker(&writer);
        writer.merge("search-history", json!({ "items": ["a"], "extra": 1 }))?;
        writer.submit("search-history", |store| {
            store.update("search-history", |map| {
                map.remove("extra");
                Ok(())
            })
        });
        writer.merge("search-history", json!({ "items": ["b"] }))?;
        release.send(()).unwrap();
        writer.flush();
        let disk = store.read("search-history")?;
        assert_eq!(disk["items"], json!(["b"]));
        assert!(
            disk.get("extra").is_none(),
            "removal ran between the two merges"
        );
        assert_eq!(writer.stats().coalesced, 0);
        Ok(())
    }

    #[test]
    fn jobs_run_in_submission_order_and_flush_waits_for_folded_ops() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::new(dir.path());
        let writer = StoreWriter::spawn(store.clone());
        let order = Arc::new(Mutex::new(Vec::new()));
        let release = block_worker(&writer);
        writer.merge("play-queue", json!({ "currentIndex": 1 }))?;
        for i in 0..50 {
            let order = order.clone();
            writer.submit(format!("lyrics:{i}"), move |_| {
                std::thread::sleep(Duration::from_micros(200));
                order.lock().unwrap().push(i);
                Ok(())
            });
        }
        // Folds into the first op, which therefore runs before the 50 jobs; flush must
        // still wait for all of them.
        writer.merge("play-queue", json!({ "currentIndex": 2 }))?;
        release.send(()).unwrap();
        writer.flush();
        assert_eq!(*order.lock().unwrap(), (0..50).collect::<Vec<_>>());
        assert_eq!(store.read("play-queue")?["currentIndex"], 2);
        Ok(())
    }

    #[test]
    fn concurrent_submitters_never_corrupt_or_lose_the_final_state() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::new(dir.path());
        let writer = StoreWriter::spawn(store.clone());
        let threads: Vec<_> = (0..4)
            .map(|t| {
                let writer = writer.clone();
                std::thread::spawn(move || {
                    for i in 0..200 {
                        writer
                            .merge("play-queue", json!({ format!("t{t}"): i }))
                            .unwrap();
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        writer.flush();
        let disk = store.read("play-queue")?;
        for t in 0..4 {
            assert_eq!(disk[format!("t{t}")], 199);
        }
        let stats = writer.stats();
        assert_eq!(stats.submitted, 800);
        assert_eq!(stats.applied + stats.coalesced, 800);
        assert_eq!(stats.failed, 0);
        Ok(())
    }

    #[test]
    fn failures_and_panics_do_not_stop_the_worker() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::new(dir.path());
        let writer = StoreWriter::spawn(store.clone());
        writer.submit("x", |_| anyhow::bail!("disk full"));
        writer.submit("y", |_| panic!("bug"));
        assert!(writer.merge("lyrics-cache", json!({})).is_err());
        assert!(writer.merge("play-queue", json!([1])).is_err());
        writer.merge("play-queue", json!({ "currentIndex": 7 }))?;
        writer.flush();
        assert_eq!(store.read("play-queue")?["currentIndex"], 7);
        assert_eq!(writer.stats().failed, 2);
        Ok(())
    }

    #[test]
    fn flush_target_and_drop_drain_pending_work() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::new(dir.path());
        let ran = Arc::new(AtomicUsize::new(0));
        {
            let writer = StoreWriter::spawn(store.clone());
            let ran2 = ran.clone();
            writer.submit("lyrics:BV1", move |_| {
                std::thread::sleep(Duration::from_millis(20));
                ran2.fetch_add(1, Ordering::SeqCst);
                Ok(())
            });
            writer.flush_target("lyrics:BV1");
            assert_eq!(ran.load(Ordering::SeqCst), 1);
            writer.merge("play-queue", json!({ "currentIndex": 3 }))?;
            assert!(writer.flush_timeout(Duration::from_secs(5)));
            writer.merge("play-queue", json!({ "currentIndex": 4 }))?;
            // Dropped without flush: the worker drains before exiting.
        }
        assert_eq!(store.read("play-queue")?["currentIndex"], 4);
        Ok(())
    }
}
