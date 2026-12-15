//! Shared client boundary for CLI and GUI.
use protocol::{DaemonEndpoint, DaemonInfo, Event, ProtocolVersion, Request, RequestId, Response};
pub use sandbox_protocol as protocol;

#[derive(Debug, PartialEq, Eq)]
pub enum ClientError {
    Unavailable,
    LaunchFailed(String),
    UnsupportedVersion(ProtocolVersion),
    DisconnectedBeforeSend,
    TimeoutBeforeSend,
    /// The peer may already have executed the command. Do not retry blindly.
    OutcomeUnknown(RequestId),
    InvalidResponse,
    Server(protocol::ErrorResponse),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectionState {
    Disconnected,
    Connecting,
    Connected(DaemonInfo),
}

pub trait DaemonLauncher: Send + Sync {
    fn ensure_running(&self, endpoint: &DaemonEndpoint) -> Result<DaemonInfo, ClientError>;
}

pub trait Client: Send + Sync {
    fn state(&self) -> ConnectionState;
    fn request(&self, request: Request) -> Result<Response, ClientError>;
    /// Poll without blocking the UI thread.
    fn try_event(&self) -> Result<Option<Event>, ClientError>;
}

#[cfg(feature = "test-support")]
pub mod test_support;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::{ProcessLauncher, Subscription, SubscriptionItem, UnixClient};
