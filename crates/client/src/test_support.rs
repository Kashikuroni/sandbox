use super::protocol::{ErrorCode, Event, Request, Response, VERSION};
use super::{Client, ClientError, ConnectionState};

/// Inject both ends independently so subscriptions can outlive a request.
pub struct TestClient<F, E> {
    pub state: ConnectionState,
    pub handler: F,
    pub events: E,
}

impl<F, E> Client for TestClient<F, E>
where
    F: Fn(Request) -> Result<Response, ClientError> + Send + Sync,
    E: Fn() -> Result<Option<Event>, ClientError> + Send + Sync,
{
    fn state(&self) -> ConnectionState {
        self.state.clone()
    }

    fn request(&self, request: Request) -> Result<Response, ClientError> {
        let id = request.id.clone();
        let response = (self.handler)(request)?;
        if response.id != id {
            return Err(ClientError::InvalidResponse);
        }
        if response.version != VERSION
            || matches!(&response.result, Err(e) if e.code == ErrorCode::UnsupportedVersion)
        {
            return Err(ClientError::UnsupportedVersion(response.version));
        }
        Ok(response)
    }

    fn try_event(&self) -> Result<Option<Event>, ClientError> {
        (self.events)()
    }
}
