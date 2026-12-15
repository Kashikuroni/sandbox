mod manager;
pub use manager::TestTaskManager;

use crate::contracts::{Cancellation, Executor, ProcessOutput, ProcessResult, ProcessSpec};
use std::io;

pub struct TestExecutor {
    pub chunks: Vec<ProcessOutput>,
    pub result: ProcessResult,
}

impl Executor for TestExecutor {
    fn execute(
        &self,
        _spec: &ProcessSpec,
        cancel: Cancellation,
        output: &mut dyn FnMut(ProcessOutput),
    ) -> io::Result<ProcessResult> {
        for chunk in &self.chunks {
            if *cancel.borrow() {
                return Ok(ProcessResult::Cancelled);
            }
            output(chunk.clone());
        }
        if *cancel.borrow() {
            return Ok(ProcessResult::Cancelled);
        }
        Ok(self.result.clone())
    }
}
