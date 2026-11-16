//! Container/helper output, deliberately separate from the application's debug log.
use crate::{core::LogSettings, log_files::LogFiles};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};
#[derive(Clone, Serialize, Deserialize)]
pub struct Line {
    pub seq: u64,
    pub time: String,
    pub process: String,
    pub text: String,
    #[serde(default)]
    pub operation: Option<sandbox_core::operations::OperationId>,
}
pub struct Memory {
    lines: Mutex<VecDeque<Line>>,
    sequence: AtomicU64,
    limit: AtomicUsize,
    pub revision: Arc<AtomicU64>,
}
impl Default for Memory {
    fn default() -> Self {
        Self {
            lines: Mutex::new(VecDeque::new()),
            sequence: AtomicU64::new(0),
            limit: AtomicUsize::new(2000),
            revision: Arc::new(AtomicU64::new(0)),
        }
    }
}
pub struct ProcessLog {
    memory: Arc<Memory>,
    files: Mutex<LogFiles>,
    pub revision: Arc<AtomicU64>,
    secrets: Vec<String>,
    operation: Mutex<Option<sandbox_core::operations::OperationId>>,
}
impl ProcessLog {
    pub fn new(directory: PathBuf, secrets: Vec<String>, memory: Arc<Memory>) -> Self {
        let session = format!(
            "{}-{}",
            chrono::Utc::now().timestamp_millis(),
            std::process::id()
        );
        Self {
            revision: memory.revision.clone(),
            memory,
            files: Mutex::new(LogFiles::new(
                Some(directory),
                session,
                LogSettings::default(),
            )),
            secrets,
            operation: Mutex::new(None),
        }
    }
    pub fn configure(&self, limit: usize, policy: LogSettings) {
        self.memory.limit.store(limit.max(1), Ordering::Release);
        let mut lines = self.memory.lines.lock().unwrap();
        while lines.len() > limit.max(1) {
            lines.pop_front();
        }
        self.files.lock().unwrap().configure(policy);
        self.revision.fetch_add(1, Ordering::Release);
    }
    pub fn set_operation(&self, id: Option<sandbox_core::operations::OperationId>) {
        *self.operation.lock().unwrap() = id;
    }
    pub fn append(&self, process: &str, mut text: String) {
        text = crate::logging::redact(&text);
        for secret in &self.secrets {
            text = text.replace(secret, "[redacted]");
        }
        let mut lines = self.memory.lines.lock().unwrap();
        let line = Line {
            seq: self.memory.sequence.fetch_add(1, Ordering::Relaxed),
            time: chrono::Local::now().format("%d.%m.%Y %H:%M:%S").to_string(),
            process: process.into(),
            text,
            operation: self.operation.lock().unwrap().clone(),
        };
        let mut bytes = serde_json::to_vec(&line).unwrap_or_default();
        bytes.push(b'\n');
        lines.push_back(line);
        while lines.len() > self.memory.limit.load(Ordering::Acquire) {
            lines.pop_front();
        }
        drop(lines);
        let mut files = self.files.lock().unwrap();
        if files.due() {
            files.maintain(false);
        }
        if let Err(error) = files.write(&bytes) {
            tracing::error!(target:"app::storage",%error,"Could not write process logs");
        }
        self.revision.fetch_add(1, Ordering::Release);
    }
    pub fn snapshot(&self) -> Vec<Line> {
        self.memory.lines.lock().unwrap().iter().cloned().collect()
    }
    pub fn flush(&self) {
        let _ = self.files.lock().unwrap().flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shared_memory_has_one_global_limit() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!(
            "sandbox-process-scopes-{}",
            crate::docker::nonce()?
        ));
        let memory = Arc::new(Memory::default());
        let first = ProcessLog::new(root.join("first"), vec![], memory.clone());
        let second = ProcessLog::new(root.join("second"), vec![], memory);
        first.configure(2, Default::default());
        first.append("mysql", "old".into());
        second.append("api", "other".into());
        first.append("mysql", "new".into());
        assert_eq!(first.snapshot().len(), 2);
        assert_eq!(second.snapshot().len(), 2);
        assert_eq!(first.snapshot()[1].text, "new");
        assert_ne!(first.snapshot()[1].seq, second.snapshot()[0].seq);
        first.flush();
        second.flush();
        std::fs::remove_dir_all(root)?;
        Ok(())
    }
    #[test]
    fn container_secrets_are_redacted_before_memory_and_file() -> anyhow::Result<()> {
        let root =
            std::env::temp_dir().join(format!("sandbox-process-log-{}", crate::docker::nonce()?));
        let secret = "private-test-password";
        let logs = ProcessLog::new(
            root.clone(),
            vec![secret.into()],
            Arc::new(Memory::default()),
        );
        logs.append("mysql", format!("first line\nsecond line {secret}"));
        logs.flush();
        assert_eq!(
            logs.snapshot()[0].text,
            "first line\nsecond line [redacted]"
        );
        let file = std::fs::read_dir(&root)?
            .find_map(|e| {
                let path = e.ok()?.path();
                (path.extension()?.to_str() == Some("log")).then_some(path)
            })
            .unwrap();
        assert!(!std::fs::read_to_string(file)?.contains(secret));
        std::fs::remove_dir_all(root)?;
        Ok(())
    }
}
