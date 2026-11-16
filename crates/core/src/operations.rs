//! Application-owned jobs. Cancellation never detaches a blocking worker.
use anyhow::{Result, ensure};
use std::{
    collections::BTreeMap,
    future::Future,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
};
use tokio::{runtime::Handle, sync::watch, task::JoinHandle};
use tracing::Instrument;

static NEXT: AtomicU64 = AtomicU64::new(0);
#[derive(Clone, Debug)]
pub enum Status {
    Queued,
    Running,
    Succeeded,
    Cancelled,
    Failed(String),
}
#[derive(
    Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(try_from = "String", into = "String")]
pub struct OperationId(String);
impl TryFrom<String> for OperationId {
    type Error = String;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.is_empty()
            || value.len() > 128
            || !value
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        {
            return Err("Invalid OperationId".to_string());
        }
        Ok(Self(value))
    }
}
impl From<OperationId> for String {
    fn from(value: OperationId) -> Self {
        value.0
    }
}
impl OperationId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
impl std::fmt::Display for OperationId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

pub struct Operation {
    pub id: OperationId,
    pub name: String,
    pub flag: Arc<AtomicBool>,
    cancel: watch::Sender<bool>,
    status: Mutex<Status>,
}
impl Operation {
    fn span(&self) -> tracing::Span {
        tracing::info_span!("operation", operation_id=%self.id)
    }
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::Release);
        self.cancel.send_replace(true);
    }
    pub fn cancellation(&self) -> watch::Receiver<bool> {
        self.cancel.subscribe()
    }
    pub fn status(&self) -> Status {
        self.status.lock().unwrap().clone()
    }
    pub fn running(&self) {
        *self.status.lock().unwrap() = Status::Running;
    }
    fn finish(&self, result: Result<()>) {
        *self.status.lock().unwrap() = match result {
            Ok(()) => Status::Succeeded,
            Err(_) if self.flag.load(Ordering::Acquire) => Status::Cancelled,
            Err(error) => Status::Failed(format!("{error:#}")),
        };
    }
}

enum Worker {
    Async(JoinHandle<()>),
    Blocking(thread::JoinHandle<()>),
}
pub struct Operations {
    handle: Handle,
    stopping: AtomicBool,
    jobs: Mutex<BTreeMap<OperationId, Arc<Operation>>>,
    workers: Mutex<Vec<Worker>>,
}
impl Operations {
    pub fn new(handle: Handle) -> Arc<Self> {
        Arc::new(Self {
            handle,
            stopping: AtomicBool::new(false),
            jobs: Mutex::new(BTreeMap::new()),
            workers: Mutex::new(vec![]),
        })
    }
    fn register(&self, name: &str, flag: Arc<AtomicBool>) -> Result<Arc<Operation>> {
        ensure!(
            !self.stopping.load(Ordering::Acquire),
            "Application is shutting down"
        );
        let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let id =
            OperationId::try_from(format!("{nanos:x}-{sequence:x}")).map_err(anyhow::Error::msg)?;
        let (cancel, _) = watch::channel(false);
        Ok(Arc::new(Operation {
            id,
            name: name.into(),
            flag,
            cancel,
            status: Mutex::new(Status::Queued),
        }))
    }
    pub fn spawn<F, Fut>(&self, name: &str, work: F) -> Result<Arc<Operation>>
    where
        F: FnOnce(Arc<Operation>) -> Fut + Send + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        let mut jobs = self.jobs.lock().unwrap();
        self.reap(&mut jobs);
        let operation = self.register(name, Arc::new(AtomicBool::new(false)))?;
        let job = operation.clone();
        job.running();
        let execution_job = job.clone();
        let span = execution_job.span();
        let execution = self
            .handle
            .spawn(async move { work(execution_job).await }.instrument(span));
        let worker = self.handle.spawn(async move {
            let result = execution
                .await
                .map_err(anyhow::Error::from)
                .and_then(|result| result);
            job.finish(result);
        });
        self.workers.lock().unwrap().push(Worker::Async(worker));
        jobs.insert(operation.id.clone(), operation.clone());
        Ok(operation)
    }
    pub fn spawn_blocking(
        &self,
        name: &str,
        flag: Arc<AtomicBool>,
        work: impl FnOnce(Arc<Operation>) -> Result<()> + Send + 'static,
    ) -> Result<Arc<Operation>> {
        let mut jobs = self.jobs.lock().unwrap();
        self.reap(&mut jobs);
        let operation = self.register(name, flag)?;
        let job = operation.clone();
        let worker = thread::Builder::new().name(name.into()).spawn(move || {
            let span = job.span();
            let _entered = span.enter();
            job.running();
            let result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(job.clone())))
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("Background worker panicked")));
            job.finish(result);
        })?;
        self.workers.lock().unwrap().push(Worker::Blocking(worker));
        jobs.insert(operation.id.clone(), operation.clone());
        Ok(operation)
    }
    fn reap(&self, jobs: &mut BTreeMap<OperationId, Arc<Operation>>) {
        self.workers.lock().unwrap().retain(|worker| match worker {
            Worker::Async(worker) => !worker.is_finished(),
            Worker::Blocking(worker) => !worker.is_finished(),
        });
        while jobs.len() >= 200 {
            let completed = jobs
                .iter()
                .find(|(_, job)| !matches!(job.status(), Status::Queued | Status::Running))
                .map(|(id, _)| id.clone());
            if let Some(id) = completed {
                jobs.remove(&id);
            } else {
                break;
            }
        }
    }
    pub fn snapshot(&self) -> Vec<Arc<Operation>> {
        self.jobs.lock().unwrap().values().cloned().collect()
    }
    pub fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }
    pub fn stop(&self) {
        let jobs = self.jobs.lock().unwrap();
        self.stopping.store(true, Ordering::Release);
        for job in jobs.values() {
            if matches!(job.status(), Status::Queued | Status::Running) {
                job.cancel();
            }
        }
    }
    pub async fn join(&self) {
        self.stop();
        let workers = std::mem::take(&mut *self.workers.lock().unwrap());
        for worker in workers {
            match worker {
                Worker::Async(worker) => {
                    let _ = worker.await;
                }
                Worker::Blocking(worker) => {
                    let _ = tokio::task::spawn_blocking(move || worker.join()).await;
                }
            }
        }
    }
    pub fn handle(&self) -> &Handle {
        &self.handle
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn shutdown_cancels_and_joins_a_blocking_worker() -> Result<()> {
        let jobs = Operations::new(Handle::current());
        let (send, receive) = std::sync::mpsc::channel();
        let job = jobs.spawn_blocking("test", Arc::new(AtomicBool::new(false)), move |job| {
            while !job.flag.load(Ordering::Acquire) {
                thread::sleep(std::time::Duration::from_millis(2));
            }
            send.send(())?;
            anyhow::bail!("Cancelled")
        })?;
        jobs.join().await;
        receive.try_recv()?;
        assert!(matches!(job.status(), Status::Cancelled));
        assert!(jobs.spawn("late", |_| async { Ok(()) }).is_err());
        Ok(())
    }
}
