use crate::logger::LoggerHandle;
use crossbeam::channel::{Sender, bounded};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::thread::{self, JoinHandle};

enum WorkerMsg {
    Task(Box<dyn FnOnce() + Send>),
    Shutdown,
}

static GLOBAL_POOL: RwLock<Option<Weak<WorkerPool>>> = RwLock::new(None);

/// Submit a task to the global (most recently started) `WorkerPool`.
/// Prefer `engine.submit(f, shard_idx)` when running multiple engines concurrently.
pub fn submit<F>(f: F, shard_idx: usize)
where
    F: FnOnce() + Send + 'static,
{
    let pool = {
        let lock = GLOBAL_POOL.read().unwrap();
        lock.as_ref().and_then(Weak::upgrade)
    };
    if let Some(pool) = pool {
        pool.submit(f, shard_idx);
    } else {
        eprintln!("WorkerPool is not running or has been shut down.");
    }
}

pub struct WorkerPool {
    /// Immutable slice of shard senders — zero locks on the hot submit path.
    senders: Box<[Sender<WorkerMsg>]>,
    stopped: AtomicBool,
    workers: Mutex<Vec<JoinHandle<()>>>,
    logger: LoggerHandle,
}

impl WorkerPool {
    pub fn new(worker_count: usize) -> Arc<Self> {
        Self::with_logger(worker_count, LoggerHandle::default())
    }

    pub fn with_logger(worker_count: usize, logger: LoggerHandle) -> Arc<Self> {
        let count = worker_count.max(1);
        let mut senders = Vec::with_capacity(count);
        let mut workers = Vec::with_capacity(count);

        for id in 0..count {
            let (tx, rx) = bounded::<WorkerMsg>(10_000);
            senders.push(tx);
            let log = logger.clone();

            let handle = thread::spawn(move || {
                'outer: while let Ok(msg) = rx.recv() {
                    match msg {
                        WorkerMsg::Task(f) => f(),
                        WorkerMsg::Shutdown => break 'outer,
                    }
                    while let Ok(next) = rx.try_recv() {
                        match next {
                            WorkerMsg::Task(f) => f(),
                            WorkerMsg::Shutdown => break 'outer,
                        }
                    }
                }
                log.debug(format_args!("Worker {} stopped.", id));
            });
            workers.push(handle);
        }

        let pool = Arc::new(Self {
            senders: senders.into_boxed_slice(),
            stopped: AtomicBool::new(false),
            workers: Mutex::new(workers),
            logger,
        });

        if let Ok(mut global) = GLOBAL_POOL.write() {
            *global = Some(Arc::downgrade(&pool));
        }

        pool
    }

    #[inline]
    pub fn submit<F>(&self, f: F, shard_idx: usize)
    where
        F: FnOnce() + Send + 'static,
    {
        if self.stopped.load(Ordering::Relaxed) || self.senders.is_empty() {
            return;
        }
        let idx = shard_idx % self.senders.len();
        if self.senders[idx].send(WorkerMsg::Task(Box::new(f))).is_err() {
            self.logger.warn(format_args!(
                "WorkerPool shard {} closed while submitting task",
                idx
            ));
        }
    }

    pub fn shutdown(&self) {
        if self.stopped.swap(true, Ordering::SeqCst) {
            return;
        }
        self.logger
            .debug(format_args!("Shutting down worker pool..."));

        for tx in self.senders.iter() {
            let _ = tx.send(WorkerMsg::Shutdown);
        }

        let handles = {
            let mut w = self.workers.lock().unwrap();
            std::mem::take(&mut *w)
        };
        for worker in handles {
            let _ = worker.join();
        }
        self.logger.debug(format_args!("All workers stopped."));
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}
