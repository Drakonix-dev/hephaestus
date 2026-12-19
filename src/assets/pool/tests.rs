use std::{
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    time::Duration,
};

use super::*;
use crate::assets::{AssetPath, AssetReader};

/// Only reached when something is broken, so a hang fails the test.
const TIMEOUT: Duration = Duration::from_secs(10);

type Outcome = Result<BuildFn, AssetError>;

fn spawn(io_threads: u8, parse_threads: usize) -> (Pool, Workers) {
    Pool::spawn(&AssetConfig {
        io_threads,
        parse_threads: Some(parse_threads),
        ..Default::default()
    })
}

/// Loader whose parse step is a closure over the bytes it was given.
struct StubLoader<F>(F);

impl<F> ErasedLoader for StubLoader<F>
where
    F: Fn(Option<Bytes>) + Send + Sync + 'static,
{
    fn parse(
        self: Arc<Self>,
        _desc: Box<dyn Any + Send>,
        _label: AssetLabel,
        bytes: Option<Bytes>,
        _deps: &mut Deps,
    ) -> Result<BuildFn, AssetError> {
        (self.0)(bytes);
        Ok(Box::new(|_| Ok(Box::new(()))))
    }
}

/// A job that parses with `parse`, and a receiver for what it submits.
fn load_job(
    label: &str,
    parse: impl Fn(Option<Bytes>) + Send + Sync + 'static,
) -> (LoadJob, Receiver<Outcome>) {
    let (tx, rx) = mpsc::channel();
    let job = LoadJob {
        desc: Box::new(()),
        label: AssetLabel::from(label),
        loader: Arc::new(StubLoader(parse)),
        submit: Box::new(move |_deps, result| {
            let _ = tx.send(result);
        }),
    };
    (job, rx)
}

fn fetch(
    f: impl FnOnce() -> Result<Bytes, AssetError> + Send + 'static,
) -> Route {
    Route::Fetch(Box::new(f))
}

fn recv<T>(rx: &Receiver<T>) -> T {
    rx.recv_timeout(TIMEOUT).expect("job never reported")
}

fn recv_err(rx: &Receiver<Outcome>) -> AssetError {
    recv(rx).err().expect("load should have failed")
}

/// Occupies one worker until the returned sender is used or dropped.
/// Declare it after `Workers`, so a failing test unblocks before joining.
#[must_use]
fn block_worker(push: impl FnOnce(Job)) -> Sender<()> {
    let (started_tx, started) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    push(Box::new(move || {
        let _ = started_tx.send(());
        let _ = gate.recv();
    }));
    recv(&started);
    release
}

/// Drops `workers` on another thread; the receiver fires once joined.
fn begin_shutdown(workers: Workers) -> Receiver<()> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        drop(workers);
        let _ = tx.send(());
    });
    rx
}

fn shutdown(workers: Workers) {
    begin_shutdown(workers)
        .recv_timeout(TIMEOUT)
        .expect("shutdown hung");
}

fn wait_until_stopping(pool: &Pool) {
    while !pool.inner.state.lock().unwrap().stopping {
        thread::yield_now();
    }
}

// Loading ----------------------------------------------------------------

#[test]
fn ready_route_parses_given_bytes() {
    let (pool, _workers) = spawn(1, 1);

    for bytes in [None, Some(Bytes::from_static(b"inline"))] {
        let (tx, parsed) = mpsc::channel();
        let (job, outcome) = load_job("a", move |b| {
            let _ = tx.send(b);
        });
        pool.submit(Route::Ready(bytes.clone()), job, Priority::Normal);

        assert!(recv(&outcome).is_ok());
        assert_eq!(recv(&parsed), bytes);
    }
}

#[test]
fn ready_route_does_not_wait_for_io() {
    let (pool, _workers) = spawn(1, 1);
    let _gate = block_worker(|job| pool.push_io(Priority::High, job));

    let (job, outcome) = load_job("a", |_| {});
    pool.submit(Route::Ready(None), job, Priority::Normal);

    assert!(recv(&outcome).is_ok());
}

#[test]
fn fetch_route_parses_fetched_bytes() {
    let (pool, _workers) = spawn(1, 1);
    let (tx, parsed) = mpsc::channel();
    let (job, outcome) = load_job("a", move |b| {
        let _ = tx.send(b);
    });

    pool.submit(
        fetch(|| Ok(Bytes::from_static(b"fetched"))),
        job,
        Priority::Normal,
    );

    assert!(recv(&outcome).is_ok());
    assert_eq!(recv(&parsed), Some(Bytes::from_static(b"fetched")));
}

#[test]
fn fetch_error_is_submitted_without_parsing() {
    let (pool, _workers) = spawn(1, 1);
    let (tx, parsed) = mpsc::channel();
    let (job, outcome) = load_job("a", move |_| {
        let _ = tx.send(());
    });

    let route = fetch(|| {
        Err(AssetError::Read {
            path: AssetPath::from("missing"),
            source: io::ErrorKind::NotFound.into(),
        })
    });
    pool.submit(route, job, Priority::Normal);

    assert!(matches!(recv_err(&outcome), AssetError::Read { .. }));
    assert!(parsed.try_recv().is_err(), "parse ran after a failed read");
}

// With one worker per stage, the second load only finishes if the worker
// survived the first one's panic.

#[test]
fn fetch_panic_fails_the_load_and_worker_survives() {
    let (pool, _workers) = spawn(1, 1);

    let (job, outcome) = load_job("bad", |_| {});
    pool.submit(fetch(|| panic!("fetch boom")), job, Priority::Normal);
    match recv_err(&outcome) {
        AssetError::Panicked { asset, message } => {
            assert_eq!(asset.to_string(), "bad");
            assert_eq!(message, "fetch boom");
        }
        err => panic!("expected Panicked, got {err:?}"),
    }

    let (job, outcome) = load_job("good", |_| {});
    pool.submit(fetch(|| Ok(Bytes::new())), job, Priority::Normal);
    assert!(recv(&outcome).is_ok());
}

#[test]
fn parse_panic_fails_the_load_and_worker_survives() {
    let (pool, _workers) = spawn(1, 1);

    let (job, outcome) = load_job("bad", |_| panic!("parse boom"));
    pool.submit(Route::Ready(None), job, Priority::Normal);
    match recv_err(&outcome) {
        AssetError::Panicked { asset, message } => {
            assert_eq!(asset.to_string(), "bad");
            assert_eq!(message, "parse boom");
        }
        err => panic!("expected Panicked, got {err:?}"),
    }

    let (job, outcome) = load_job("good", |_| {});
    pool.submit(Route::Ready(None), job, Priority::Normal);
    assert!(recv(&outcome).is_ok());
}

// Scheduling -------------------------------------------------------------

const SHUFFLED: [Priority; 3] =
    [Priority::Low, Priority::High, Priority::Normal];
const SERVED: [Priority; 3] = [Priority::High, Priority::Normal, Priority::Low];

#[test]
fn io_worker_fetches_by_priority() {
    let (pool, _workers) = spawn(1, 1);
    let gate = block_worker(|job| pool.push_io(Priority::High, job));

    let (tx, fetched) = mpsc::channel();
    for p in SHUFFLED {
        let tx = tx.clone();
        let (job, _) = load_job("a", |_| {});
        let route = fetch(move || {
            let _ = tx.send(p);
            Ok(Bytes::new())
        });
        pool.submit(route, job, p);
    }
    drop(gate);

    assert_eq!(SERVED.map(|_| recv(&fetched)), SERVED);
}

#[test]
fn parse_worker_parses_by_priority() {
    let (pool, _workers) = spawn(1, 1);
    let gate = block_worker(|job| pool.push_parse(Priority::High, job));

    let (tx, parsed) = mpsc::channel();
    for p in SHUFFLED {
        let tx = tx.clone();
        let (job, _) = load_job("a", move |_| {
            let _ = tx.send(p);
        });
        pool.submit(Route::Ready(None), job, p);
    }
    drop(gate);

    assert_eq!(SERVED.map(|_| recv(&parsed)), SERVED);
}

#[test]
fn fetched_job_keeps_its_priority_for_parsing() {
    let (pool, _workers) = spawn(1, 1);
    let gate = block_worker(|job| pool.push_parse(Priority::High, job));

    let (tx, parsed) = mpsc::channel();
    for p in SHUFFLED {
        let tx = tx.clone();
        let (job, _) = load_job("a", move |_| {
            let _ = tx.send(p);
        });
        pool.submit(fetch(|| Ok(Bytes::new())), job, p);

        // The only I/O worker runs this after queueing the parse job, so
        // parse jobs are queued in SHUFFLED order.
        drop(block_worker(|job| pool.push_io(Priority::Low, job)));
    }
    drop(gate);

    assert_eq!(SERVED.map(|_| recv(&parsed)), SERVED);
}

/// Two jobs that each finish only once the other has started.
fn assert_runs_two_at_once(push: impl Fn(Job)) {
    let (a_tx, a_rx) = mpsc::channel();
    let (b_tx, b_rx) = mpsc::channel();
    let (done_tx, done) = mpsc::channel();

    for (tx, rx) in [(a_tx, b_rx), (b_tx, a_rx)] {
        let done_tx = done_tx.clone();
        push(Box::new(move || {
            let _ = tx.send(());
            let _ = done_tx.send(rx.recv_timeout(TIMEOUT).is_ok());
        }));
    }

    for _ in 0..2 {
        let met = done.recv_timeout(TIMEOUT * 2).expect("job never ran");
        assert!(met, "jobs ran one at a time");
    }
}

#[test]
fn io_jobs_run_concurrently() {
    let (pool, _workers) = spawn(2, 1);
    assert_runs_two_at_once(|job| pool.push_io(Priority::Normal, job));
}

#[test]
fn parse_jobs_run_concurrently() {
    let (pool, _workers) = spawn(1, 2);
    assert_runs_two_at_once(|job| pool.push_parse(Priority::Normal, job));
}

#[test]
fn zero_io_threads_still_spawns_one() {
    let (pool, _workers) = spawn(0, 1);
    let (job, outcome) = load_job("a", |_| {});
    pool.submit(fetch(|| Ok(Bytes::new())), job, Priority::Normal);
    assert!(recv(&outcome).is_ok());
}

#[test]
fn every_submitted_load_finishes_under_contention() {
    let (pool, _workers) = spawn(4, 4);

    let submitters: Vec<_> = (0..4)
        .map(|_| {
            let pool = pool.clone();
            thread::spawn(move || {
                (0..250)
                    .map(|i| {
                        let (job, outcome) = load_job("a", |_| {});
                        pool.submit(
                            fetch(|| Ok(Bytes::new())),
                            job,
                            SERVED[i % SERVED.len()],
                        );
                        outcome
                    })
                    .collect::<Vec<_>>()
            })
        })
        .collect();

    for submitter in submitters {
        for outcome in submitter.join().unwrap() {
            assert!(recv(&outcome).is_ok());
        }
    }
}

// Shutdown ---------------------------------------------------------------

#[test]
fn idle_workers_shut_down() {
    // Repeated to catch a stop that races a worker going to sleep.
    for _ in 0..100 {
        let (_pool, workers) = spawn(2, 2);
        shutdown(workers);
    }
}

#[test]
fn shutdown_waits_for_the_running_job() {
    let (pool, workers) = spawn(1, 1);
    let finished = Arc::new(AtomicBool::new(false));
    let (started_tx, started) = mpsc::channel();
    let (release, gate) = mpsc::channel::<()>();

    let flag = finished.clone();
    pool.push_parse(
        Priority::Normal,
        Box::new(move || {
            let _ = started_tx.send(());
            let _ = gate.recv();
            flag.store(true, Ordering::SeqCst);
        }),
    );
    recv(&started);

    let joined = begin_shutdown(workers);
    wait_until_stopping(&pool);
    assert!(joined.try_recv().is_err(), "joined before the job ended");

    drop(release);
    recv(&joined);
    assert!(finished.load(Ordering::SeqCst));
}

#[test]
fn shutdown_drops_queued_jobs_without_running_them() {
    let (pool, workers) = spawn(1, 1);
    let io_gate = block_worker(|job| pool.push_io(Priority::High, job));
    let parse_gate = block_worker(|job| pool.push_parse(Priority::High, job));

    let (io_job, io_outcome) = load_job("io", |_| {});
    pool.submit(fetch(|| Ok(Bytes::new())), io_job, Priority::Normal);
    let (parse_job, parse_outcome) = load_job("parse", |_| {});
    pool.submit(Route::Ready(None), parse_job, Priority::Normal);

    let joined = begin_shutdown(workers);
    wait_until_stopping(&pool);
    drop((io_gate, parse_gate));
    recv(&joined);

    // Disconnected means the job was dropped without submitting.
    for outcome in [io_outcome, parse_outcome] {
        assert!(matches!(
            outcome.recv_timeout(TIMEOUT),
            Err(RecvTimeoutError::Disconnected)
        ));
    }
    // Queued I/O jobs hold a Pool; a leaked one would keep Inner alive.
    assert_eq!(Arc::strong_count(&pool.inner), 1);
}

#[test]
fn fetch_finishing_during_shutdown_is_not_parsed() {
    let (pool, workers) = spawn(1, 1);
    let (started_tx, started) = mpsc::channel();
    let (release, gate) = mpsc::channel::<()>();

    let (job, outcome) = load_job("a", |_| {});
    let route = fetch(move || {
        let _ = started_tx.send(());
        let _ = gate.recv();
        Ok(Bytes::new())
    });
    pool.submit(route, job, Priority::Normal);
    recv(&started);

    let joined = begin_shutdown(workers);
    wait_until_stopping(&pool);
    drop(release);
    recv(&joined);

    assert!(matches!(
        outcome.recv_timeout(TIMEOUT),
        Err(RecvTimeoutError::Disconnected)
    ));
}

#[test]
fn submit_after_shutdown_drops_the_job() {
    let (pool, workers) = spawn(1, 1);
    shutdown(workers);

    for route in [Route::Ready(None), fetch(|| Ok(Bytes::new()))] {
        let (job, outcome) = load_job("late", |_| {});
        pool.submit(route, job, Priority::High);
        assert!(matches!(
            outcome.recv_timeout(TIMEOUT),
            Err(RecvTimeoutError::Disconnected)
        ));
    }
    assert_eq!(Arc::strong_count(&pool.inner), 1);
}

// Route ------------------------------------------------------------------

/// Serves the requested path back as bytes, except `missing`.
struct EchoReader;

impl AssetReader for EchoReader {
    fn read(&self, path: &str) -> io::Result<Bytes> {
        if path == "missing" {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(Bytes::copy_from_slice(path.as_bytes()))
    }
}

fn resolve(data: Option<AssetData>) -> Result<Route, LoadError> {
    let mut readers = Readers::new();
    readers.register("echo", EchoReader);
    Route::resolve(data, &readers)
}

fn resolve_fetch(path: &'static str) -> FetchFn {
    match resolve(Some(AssetData::Path(path.into()))) {
        Ok(Route::Fetch(fetch)) => fetch,
        _ => panic!("expected a fetch route for {path}"),
    }
}

#[test]
fn resolve_without_data_is_ready_and_empty() {
    assert!(matches!(resolve(None), Ok(Route::Ready(None))));
}

#[test]
fn resolve_inline_is_ready_with_its_bytes() {
    let bytes = Bytes::from_static(b"inline");
    match resolve(Some(AssetData::Inline(bytes.clone()))) {
        Ok(Route::Ready(Some(b))) => assert_eq!(b, bytes),
        _ => panic!("expected a ready route"),
    }
}

#[test]
fn resolve_path_fetches_through_the_scheme_reader() {
    let bytes = resolve_fetch("echo://dir/a.txt")().unwrap();
    assert_eq!(bytes, "dir/a.txt");
}

#[test]
fn resolve_path_read_error_names_the_path() {
    match resolve_fetch("echo://missing")() {
        Err(AssetError::Read { path, source }) => {
            assert_eq!(path, AssetPath::from("echo://missing"));
            assert_eq!(source.kind(), io::ErrorKind::NotFound);
        }
        other => panic!("expected Read error, got {other:?}"),
    }
}

#[test]
fn resolve_unknown_scheme_is_rejected() {
    match resolve(Some(AssetData::Path("nope://a.txt".into()))) {
        Err(LoadError::UnknownScheme { path, scheme }) => {
            assert_eq!((path.as_str(), scheme.as_str()), ("a.txt", "nope"));
        }
        _ => panic!("expected UnknownScheme"),
    }
}
