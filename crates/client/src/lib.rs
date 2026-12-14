//! Shared client boundary for CLI and GUI.
use protocol::{Event, Request, Response};
pub use sandbox_protocol as protocol;

#[derive(Debug, PartialEq, Eq)]
pub enum ClientError {
    Disconnected,
    Timeout,
    InvalidResponse,
}

pub trait Client: Send + Sync {
    fn request(&self, request: Request) -> Result<Response, ClientError>;
    /// Poll without blocking the UI thread.
    fn try_event(&self) -> Result<Option<Event>, ClientError>;
}

#[cfg(feature = "test-support")]
pub mod test_support;
