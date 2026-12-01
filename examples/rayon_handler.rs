//! A compute handler on a caller-owned rayon pool, fed from the delivery bus.
//!
//! `producer` sends `N_MESSAGES` jobs, with sequence numbers `0..N_MESSAGES`,
//! to `sink`. `N_ASYNC` async workers each hold an [`Coalition::inbox`] clone.
//! For each delivery a worker takes a permit of a `tokio::sync::Semaphore`
//! with `MAX_IN_FLIGHT` permits, then awaits `AsyncThreadPool::spawn_async` on
//! a `rayon::ThreadPool` of `POOL_THREADS` threads named `rayon-handler-{i}`,
//! and releases the permit once the job's result is back. Each job sleeps
//! `JOB_TIME` and records its thread name, its sequence number, and the peak
//! of an in-flight counter that it raises on entry and lowers on exit.
//!
//! The example exits non-zero unless all of these hold:
//!
//! - every recorded thread name starts with `rayon-handler-`;
//! - the peak in-flight count is at most `MAX_IN_FLIGHT`;
//! - the handled sequence numbers are `0..N_MESSAGES`, each exactly once.
//!
//! Rayon is for compute. A handler that blocks on I/O goes on
//! `tokio::task::spawn_blocking` instead (see `examples/worker_pool.rs`).
//!
//! Self-terminating.
//!
//! # How to run
//! ```text
//! cargo run --example rayon_handler
//! ```
//!
//! # Prerequisites
//! Docker must be running.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use surrealdb_types::SurrealValue;
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinHandle;
use tokio::time::{Duration, Instant, sleep, timeout, timeout_at};
use tokio_rayon::{AsyncThreadPool, rayon};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use surrealdb_live_message::logger;
use surrealdb_live_message::subsystems::agents::Coalition;
use surrealdb_live_message::subsystems::sdb::{self, SurrealDBWrapper};

const SENDER: &str = "producer";
const SINK: &str = "sink";
const N_MESSAGES: i64 = 16;
const N_ASYNC: usize = 4;
const POOL_THREADS: usize = 4;
const MAX_IN_FLIGHT: usize = 2;
const JOB_TIME: Duration = Duration::from_millis(200);
const THREAD_PREFIX: &str = "rayon-handler-";

const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const HANDLE_TIMEOUT: Duration = Duration::from_secs(15);
const JOIN_TIMEOUT: Duration = Duration::from_secs(10);
const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Serialize, Deserialize, SurrealValue)]
pub struct Job {
    pub seq: i64,
}

/// What one job recorded: its sequence number and the name of its thread.
#[derive(Debug)]
struct Handled {
    seq: i64,
    thread: String,
}

/// The in-flight counter and its peak, shared by every job.
#[derive(Debug, Default)]
struct InFlight {
    now: AtomicUsize,
    peak: AtomicUsize,
}

/// The compute handler: raise the in-flight count and its peak, sleep
/// `JOB_TIME`, lower the count, and return the sequence number with the name
/// of the thread that ran it.
fn handle(seq: i64, in_flight: &InFlight) -> Handled {
    let now = in_flight.now.fetch_add(1, Ordering::SeqCst) + 1;
    in_flight.peak.fetch_max(now, Ordering::SeqCst);
    std::thread::sleep(JOB_TIME);
    in_flight.now.fetch_sub(1, Ordering::SeqCst);
    let thread = std::thread::current()
        .name()
        .unwrap_or("<unnamed>")
        .to_string();
    Handled { seq, thread }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    logger::setup();

    let pool = Arc::new(
        rayon::ThreadPoolBuilder::new()
            .num_threads(POOL_THREADS)
            .thread_name(|i| format!("{THREAD_PREFIX}{i}"))
            .build()
            .context("failed to build the rayon pool")?,
    );
    let permits = Arc::new(Semaphore::new(MAX_IN_FLIGHT));
    let in_flight = Arc::new(InFlight::default());

    let token = CancellationToken::new();
    let tracker = TaskTracker::new();

    let sdb_token = token.child_token();
    let mut sdb_handle = tracker.spawn(async move { sdb::sdb_task(sdb_token).await });
    tracker.close();

    // Every path out of `body` reaches the teardown below it, and `run` shuts
    // its coalition down on every path after the coalition is built.
    let mut sdb_seen = false;
    let body = async {
        tokio::select! {
            result = SurrealDBWrapper::wait_until_ready() => {
                result.context("SurrealDB ready signal failed")?;
            }
            result = &mut sdb_handle => {
                sdb_seen = true;
                match result {
                    Ok(Ok(())) => anyhow::bail!("sdb_task exited before signalling ready"),
                    Ok(Err(e)) => return Err(anyhow::Error::new(e).context("sdb_task failed during startup")),
                    Err(e)     => return Err(anyhow::Error::new(e).context("sdb_task panicked during startup")),
                }
            }
            _ = sleep(STARTUP_TIMEOUT) => {
                anyhow::bail!("SurrealDB not ready within {STARTUP_TIMEOUT:?}");
            }
        }
        tracing::info!("SurrealDB ready.");
        run(pool, permits, in_flight).await
    };
    let outcome = body.await;

    // Teardown: each wait is bounded by TEARDOWN_TIMEOUT.
    token.cancel();
    let mut teardown_failures = Vec::new();
    if !sdb_seen {
        match timeout(TEARDOWN_TIMEOUT, &mut sdb_handle).await {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(e))) => {
                teardown_failures.push(format!("sdb_task failed: {:#}", anyhow::Error::new(e)))
            }
            Ok(Err(e)) => teardown_failures.push(format!("sdb_task panicked: {e}")),
            Err(_elapsed) => {
                teardown_failures.push(format!("sdb_task did not stop within {TEARDOWN_TIMEOUT:?}"))
            }
        }
    }
    if timeout(TEARDOWN_TIMEOUT, tracker.wait()).await.is_err() {
        teardown_failures.push(format!(
            "the task tracker did not drain within {TEARDOWN_TIMEOUT:?}"
        ));
    }

    let Outcome {
        mut failures,
        peak,
        handled,
    } = match outcome {
        Ok(outcome) => outcome,
        Err(e) if teardown_failures.is_empty() => return Err(e),
        Err(e) => return Err(e.context(teardown_failures.join("; "))),
    };
    failures.extend(teardown_failures);
    if !failures.is_empty() {
        anyhow::bail!("rayon_handler: {}", failures.join("; "));
    }
    tracing::info!(
        peak,
        handled,
        "rayon_handler verified: every job ran once on the pool, peak in flight {peak} of {MAX_IN_FLIGHT}"
    );
    tracing::info!("stopped cleanly");
    Ok(())
}

/// The result of [`run`]: the failed checks, the peak in-flight count, and
/// the number of jobs handled.
struct Outcome {
    failures: Vec<String>,
    peak: usize,
    handled: usize,
}

/// The async workers, the receiver of their results, and the results
/// collected before the coalition shuts down.
type Exchanged = (
    Vec<JoinHandle<anyhow::Result<()>>>,
    mpsc::UnboundedReceiver<Handled>,
    Vec<Handled>,
);

/// Build the coalition, send the jobs, handle them on `pool`, shut the
/// coalition down, and check the handled jobs. Once the coalition is built,
/// it is shut down on every path out of this function.
async fn run(
    pool: Arc<rayon::ThreadPool>,
    permits: Arc<Semaphore>,
    in_flight: Arc<InFlight>,
) -> anyhow::Result<Outcome> {
    let coalition = Coalition::<Job>::new(vec![SENDER.to_string(), SINK.to_string()])
        .await
        .context("failed to build coalition")?;

    // Shutdown closes the bus, so every worker's recv() returns Err and the
    // worker ends; the results it sent meanwhile are still read below.
    let exchanged = exchange(&coalition, pool, permits, in_flight.clone()).await;
    coalition.shutdown().await;
    let (workers, mut handled_rx, mut handled) = exchanged?;

    // All joins share one deadline; a worker still running at it is aborted.
    let mut failures = Vec::new();
    let join_deadline = Instant::now() + JOIN_TIMEOUT;
    for (id, mut w) in workers.into_iter().enumerate() {
        match timeout_at(join_deadline, &mut w).await {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(e))) => failures.push(format!("async worker {id} failed: {e:#}")),
            Ok(Err(e)) => failures.push(format!("async worker {id} panicked: {e}")),
            Err(_elapsed) => {
                w.abort();
                failures.push(format!(
                    "async worker {id} did not end within {JOIN_TIMEOUT:?} of the first join; aborted"
                ));
            }
        }
    }
    while let Ok(h) = handled_rx.try_recv() {
        handled.push(h);
    }

    let peak = in_flight.peak.load(Ordering::SeqCst);
    Ok(verify(failures, peak, &handled))
}

/// Spawn the async workers on `coalition`'s inbox, send the jobs, and collect
/// results until every sequence number is handled or `HANDLE_TIMEOUT` passes.
async fn exchange(
    coalition: &Coalition<Job>,
    pool: Arc<rayon::ThreadPool>,
    permits: Arc<Semaphore>,
    in_flight: Arc<InFlight>,
) -> anyhow::Result<Exchanged> {
    // Each async worker holds a permit from before `spawn_async` until the
    // job's result is back, so at most MAX_IN_FLIGHT jobs are on the pool.
    let (handled_tx, mut handled_rx) = mpsc::unbounded_channel::<Handled>();
    let mut workers = Vec::with_capacity(N_ASYNC);
    for _ in 0..N_ASYNC {
        let rx = coalition.inbox();
        let (pool, permits, in_flight) = (pool.clone(), permits.clone(), in_flight.clone());
        let handled_tx = handled_tx.clone();
        workers.push(tokio::spawn(async move {
            while let Ok(d) = rx.recv().await {
                let seq = d.message.payload.seq;
                let permit = permits
                    .clone()
                    .acquire_owned()
                    .await
                    .context("the permit semaphore is closed")?;
                let in_flight = in_flight.clone();
                let handled = pool.spawn_async(move || handle(seq, &in_flight)).await;
                drop(permit);
                if handled_tx.send(handled).is_err() {
                    anyhow::bail!("the results channel is closed; seq {seq} was not recorded");
                }
            }
            anyhow::Ok(())
        }));
    }
    drop(handled_tx);

    let producer = coalition
        .agent(SENDER)
        .await
        .context("producer missing from coalition")?;
    for seq in 0..N_MESSAGES {
        producer
            .send(SINK, Job { seq })
            .await
            .with_context(|| format!("send seq {seq}"))?;
    }
    tracing::info!("sent {N_MESSAGES} jobs to {N_ASYNC} async workers");

    // Collect until every sequence number is handled or HANDLE_TIMEOUT passes.
    let mut handled = Vec::new();
    let deadline = Instant::now() + HANDLE_TIMEOUT;
    while handled.len() < N_MESSAGES as usize {
        match timeout_at(deadline, handled_rx.recv()).await {
            Ok(Some(h)) => handled.push(h),
            Ok(None) => break,
            Err(_elapsed) => {
                tracing::warn!(
                    "{} of {N_MESSAGES} jobs handled within {HANDLE_TIMEOUT:?}",
                    handled.len()
                );
                break;
            }
        }
    }
    Ok((workers, handled_rx, handled))
}

/// Add to `failures` each check that `handled` and `peak` fail: a thread name
/// without `THREAD_PREFIX`, a peak above `MAX_IN_FLIGHT`, and sequence numbers
/// missing, repeated or never sent.
fn verify(mut failures: Vec<String>, peak: usize, handled: &[Handled]) -> Outcome {
    let mut counts: BTreeMap<i64, usize> = BTreeMap::new();
    for h in handled {
        *counts.entry(h.seq).or_default() += 1;
    }
    let off_pool: Vec<(i64, &str)> = handled
        .iter()
        .filter(|h| !h.thread.starts_with(THREAD_PREFIX))
        .map(|h| (h.seq, h.thread.as_str()))
        .collect();
    let missing: Vec<i64> = (0..N_MESSAGES)
        .filter(|s| !counts.contains_key(s))
        .collect();
    let repeated: Vec<(i64, usize)> = counts
        .iter()
        .filter(|(_, n)| **n > 1)
        .map(|(s, n)| (*s, *n))
        .collect();
    let unexpected: Vec<i64> = counts
        .keys()
        .copied()
        .filter(|s| !(0..N_MESSAGES).contains(s))
        .collect();

    if !off_pool.is_empty() {
        failures.push(format!(
            "jobs ran on a thread whose name does not start with {THREAD_PREFIX:?}: \
             (seq, thread) {off_pool:?}"
        ));
    }
    if peak > MAX_IN_FLIGHT {
        failures.push(format!(
            "peak in-flight jobs {peak}, above MAX_IN_FLIGHT {MAX_IN_FLIGHT}"
        ));
    }
    if !missing.is_empty() {
        failures.push(format!("sequence numbers never handled: {missing:?}"));
    }
    if !repeated.is_empty() {
        failures.push(format!(
            "sequence numbers handled more than once: (seq, count) {repeated:?}"
        ));
    }
    if !unexpected.is_empty() {
        failures.push(format!(
            "sequence numbers handled but never sent: {unexpected:?}"
        ));
    }
    Outcome {
        failures,
        peak,
        handled: handled.len(),
    }
}
