use std::{
    any::Any,
    mem,
    sync::{Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
};

use bytes::Bytes;

use crate::assets::{
    AssetConfig, AssetData, AssetError, AssetLabel, Deps, JobQueues, LoadError,
    Priority, Readers, catch_panic,
    loader::{BuildFn, ErasedLoader},
};

#[derive(Clone)]
pub(super) struct Pool {
    inner: Arc<Inner>,
}

impl Pool {
    pub(super) fn spawn(cfg: &AssetConfig) -> (Self, Workers) {
        let pool = Pool {
            inner: Arc::new(Inner {
                io_cv: Condvar::new(),
                parse_cv: Condvar::new(),
                state: Mutex::new(State {
                    queues: JobQueues::new(),
                    stopping: false,
                }),
            }),
        };

        let mut handles = Vec::new();
        for _ in 0..cfg.io_threads.max(1) {
            let pool = pool.clone();
            handles.push(thread::spawn(move || {
                while let Some(job) = pool.next_io() {
                    job();
                }
            }));
        }

        let parse_threads = cfg.parse_threads.unwrap_or_else(|| {
            thread::available_parallelism()
                .map(|n| n.get().saturating_sub(1).max(1))
                .unwrap_or(1)
        });

        for _ in 0..parse_threads {
            let pool = pool.clone();
            handles.push(thread::spawn(move || {
                while let Some(job) = pool.next_parse() {
                    job();
                }
            }));
        }

        let workers = Workers {
            pool: pool.clone(),
            handles,
        };
        (pool, workers)
    }

    pub(super) fn submit(
        &self,
        route: Route,
        job: LoadJob,
        priority: Priority,
    ) {
        match route {
            Route::Fetch(fetch) => {
                let pool = self.clone();
                self.push_io(
                    priority,
                    Box::new(move || {
                        let result = catch_panic(job.label.clone(), || {
                            fetch().map(Some)
                        });
                        pool.push_parse(priority, Box::new(|| job.run(result)));
                    }),
                );
            }
            Route::Ready(bytes) => {
                self.push_parse(priority, Box::new(|| job.run(Ok(bytes))));
            }
        }
    }

    // ------------------------------------------------------------------------

    fn next_io(&self) -> Option<Job> {
        let mut state = self.inner.state.lock().expect("pool mutex poisoned");
        loop {
            if state.stopping {
                return None;
            }

            if let Some(job) = state.queues.pop_io() {
                return Some(job);
            }

            state = self.inner.io_cv.wait(state).expect("pool mutex poisoned");
        }
    }

    fn next_parse(&self) -> Option<Job> {
        let mut state = self.inner.state.lock().expect("pool mutex poisoned");
        loop {
            if state.stopping {
                return None;
            }

            if let Some(job) = state.queues.pop_parse() {
                return Some(job);
            }

            state = self
                .inner
                .parse_cv
                .wait(state)
                .expect("pool mutex poisoned");
        }
    }

    fn push_io(&self, priority: Priority, job: Job) {
        let mut state = self.inner.state.lock().expect("pool mutex poisoned");
        if state.stopping {
            return;
        }

        state.queues.push_io(priority, job);
        drop(state);
        self.inner.io_cv.notify_one();
    }

    fn push_parse(&self, priority: Priority, job: Job) {
        let mut state = self.inner.state.lock().expect("pool mutex poisoned");
        if state.stopping {
            return;
        }

        state.queues.push_parse(priority, job);
        drop(state);
        self.inner.parse_cv.notify_one();
    }
}

struct Inner {
    io_cv: Condvar,
    parse_cv: Condvar,
    state: Mutex<State>,
}

struct State {
    queues: JobQueues<Job>,
    stopping: bool,
}

type Job = Box<dyn FnOnce() + Send>;

pub(super) struct Workers {
    handles: Vec<JoinHandle<()>>,
    pool: Pool,
}

impl Drop for Workers {
    fn drop(&mut self) {
        let abandoned = {
            let mut state =
                self.pool.inner.state.lock().expect("pool mutex poisoned");
            state.stopping = true;
            mem::replace(&mut state.queues, JobQueues::new())
        };

        self.pool.inner.io_cv.notify_all();
        self.pool.inner.parse_cv.notify_all();
        drop(abandoned);

        for h in self.handles.drain(..) {
            let _ = h.join();
        }
    }
}

type FetchFn = Box<dyn FnOnce() -> Result<Bytes, AssetError> + Send>;

pub(super) enum Route {
    Fetch(FetchFn),
    Ready(Option<Bytes>),
}

impl Route {
    pub(super) fn resolve(
        data: Option<AssetData>,
        readers: &Readers,
    ) -> Result<Self, LoadError> {
        Ok(match data {
            None => Route::Ready(None),
            Some(AssetData::Inline(bytes)) => Route::Ready(Some(bytes)),
            Some(AssetData::Path(path)) => {
                let reader = readers.get(&path.scheme).ok_or(
                    LoadError::UnknownScheme {
                        path: path.path.clone().into(),
                        scheme: path.scheme.clone().into(),
                    },
                )?;

                Route::Fetch(Box::new(move || {
                    reader
                        .read(&path.path)
                        .map_err(|source| AssetError::Read { path, source })
                }))
            }
        })
    }
}

pub(super) type SubmitFn =
    Box<dyn FnOnce(Deps, Result<BuildFn, AssetError>) + Send>;

pub(super) struct LoadJob {
    pub(super) desc: Box<dyn Any + Send>,
    pub(super) label: AssetLabel,
    pub(super) loader: Arc<dyn ErasedLoader>,
    pub(super) submit: SubmitFn,
}

impl LoadJob {
    fn run(self, bytes: Result<Option<Bytes>, AssetError>) {
        let LoadJob {
            desc,
            label,
            loader,
            submit,
        } = self;
        let mut deps = Deps::new();

        let result = catch_panic(label.clone(), || {
            bytes.and_then(|b| loader.parse(desc, label, b, &mut deps))
        });

        submit(deps, result);
    }
}

#[cfg(test)]
mod tests;
