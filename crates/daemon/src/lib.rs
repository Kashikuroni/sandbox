//! Interfaces for daemon components. Assembly and transport live outside the task engine.
pub mod contracts;
pub mod events;
#[cfg(unix)]
pub mod executor;
#[cfg(unix)]
pub mod ipc;
#[cfg(unix)]
pub mod lifecycle;
pub mod scheduler;
pub mod storage;

pub mod tasks;

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

#[cfg(test)]
mod tests;
