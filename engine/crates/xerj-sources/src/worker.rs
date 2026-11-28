//! One running source: a thread, its stop flag and its shared status.

use crate::change::{FactsObserver, Sink};
use crate::pg::connector::{self, Ctx};
use crate::spec::SourceSpec;
use crate::status::{Shared, Status};
use crate::store::Store;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use xerj_common::thread_spawn::{Spawn, SpawnedThread, StdSpawn};

pub struct Worker {
    pub spec: SourceSpec,
    pub status: Shared,
    stop: Arc<AtomicBool>,
    /// Set by the worker thread as its last act, so [`Worker::stop`] can
    /// wait with a deadline (a raw pthread has no `is_finished`).
    done: Arc<AtomicBool>,
    join: Option<SpawnedThread>,
}

impl Worker {
    pub fn spawn(
        spec: SourceSpec,
        store: Store,
        sink: Arc<dyn Sink>,
        facts: Option<Arc<dyn FactsObserver>>,
    ) -> Self {
        Self::spawn_using(&StdSpawn, spec, store, sink, facts)
    }

    /// [`Worker::spawn`] with the spawner injected.
    ///
    /// #1122: this used `Builder::spawn(..).expect(..)`, so a node at its
    /// thread or memory limit aborted (`panic = "abort"`) when a source was
    /// created or restored at boot. A thread that cannot be started now
    /// leaves the source in `error` with a message, and the node stays up.
    /// Not gated on the memory watermark: like a pool worker, a source is
    /// started once and a soft watermark must not refuse it.
    pub(crate) fn spawn_using<S: Spawn + ?Sized>(
        spawner: &S,
        spec: SourceSpec,
        store: Store,
        sink: Arc<dyn Sink>,
        facts: Option<Arc<dyn FactsObserver>>,
    ) -> Self {
        let status: Shared = Arc::new(Mutex::new(Status {
            started_at: chrono::Utc::now().to_rfc3339(),
            ..Default::default()
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let (s2, st2, spec2, done2) = (status.clone(), stop.clone(), spec.clone(), done.clone());
        let name = format!("xerj-source-{}", spec.name);
        let spawned = xerj_common::thread_spawn::try_spawn_with(spawner, true, &name, move || {
            // Set on the way out, including an unwinding panic.
            let _done = SetOnDrop(done2);
            let ctx = Ctx {
                spec: &spec2,
                store: &store,
                status: &s2,
                sink: sink.as_ref(),
                facts: facts.as_deref(),
                stop: &st2,
            };
            connector::run(&ctx);
        });
        let join = match spawned {
            Ok(thread) => Some(thread),
            Err(failure) => {
                // The job was not run; dropping it releases the store and sink.
                drop(failure.job);
                let message = format!("could not start the source thread: {}", failure.error);
                tracing::warn!(target: "xerj_sources", source = %spec.name, "{message}");
                let mut st = status.lock().unwrap_or_else(|p| p.into_inner());
                st.state = crate::status::State::Error;
                st.error = Some(crate::status::ErrorInfo {
                    message,
                    hint: "The node is at its thread or memory limit. Free memory or raise \
                           the limit, then re-create the source or restart the node."
                        .into(),
                    at: chrono::Utc::now().to_rfc3339(),
                });
                done.store(true, Ordering::Release);
                None
            }
        };
        Self {
            spec,
            status,
            stop,
            done,
            join,
        }
    }

    pub fn status(&self) -> Status {
        self.status
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Ask the worker to stop and wait up to `wait` for it. The worker
    /// acknowledges its last applied LSN on the way out.
    pub fn stop(mut self, wait: Duration) -> bool {
        self.stop.store(true, Ordering::Relaxed);
        let deadline = Instant::now() + wait;
        if let Some(j) = self.join.take() {
            while !self.done.load(Ordering::Acquire) {
                if Instant::now() >= deadline {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = j.join();
        }
        true
    }
}

struct SetOnDrop(Arc<AtomicBool>);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::change::Op;
    use crate::spec::Mode;
    use crate::status::State;
    use xerj_common::thread_spawn::BoxedJob;

    struct NullSink;

    impl Sink for NullSink {
        fn apply(&self, _ops: &[Op]) -> anyhow::Result<()> {
            Ok(())
        }
        fn clear_index(&self, _index: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    /// Refuses the thread the way `pthread_create` does at the thread limit.
    struct RefuseSpawn;

    impl Spawn for RefuseSpawn {
        fn spawn(&self, _name: &str, job: BoxedJob) -> std::io::Result<SpawnedThread> {
            drop(job);
            Err(std::io::Error::from_raw_os_error(11))
        }
    }

    fn spec() -> SourceSpec {
        SourceSpec {
            name: "shop".into(),
            // Nothing listens on port 1: a started worker fails to connect
            // and backs off until it is stopped.
            url: "postgres://u@127.0.0.1:1/db?sslmode=disable".into(),
            password_env: None,
            password_file: None,
            tables: vec![],
            exclude_tables: vec![],
            index_prefix: None,
            mode: Mode::Auto,
            publication: None,
            watermark_column: None,
            poll_secs: 30,
            facts_namespace: None,
            snapshot_limit: None,
        }
    }

    /// #1122: `Builder::spawn(..).expect(..)` aborted the node here. A
    /// refused thread is now a source in `error`, and `stop` returns.
    #[test]
    fn a_refused_source_thread_is_an_error_status_not_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path(), "shop");
        let worker = Worker::spawn_using(&RefuseSpawn, spec(), store, Arc::new(NullSink), None);
        let status = worker.status();
        assert_eq!(status.state, State::Error);
        let error = status.error.expect("an error is reported");
        assert!(
            error.message.contains("could not start the source thread"),
            "{}",
            error.message
        );
        assert!(worker.stop(Duration::from_secs(1)), "nothing to wait for");
    }

    #[test]
    fn a_started_source_thread_stops_within_the_wait() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path(), "shop");
        let worker = Worker::spawn(spec(), store, Arc::new(NullSink), None);
        assert!(
            worker.stop(Duration::from_secs(20)),
            "the worker saw the stop flag and finished"
        );
    }
}
