use super::protocol::{Event, Request, Response, VERSION};
use super::{Client, ClientError};
use std::{collections::VecDeque, sync::Mutex};

pub struct TestClient<F> {
    handler: F,
    events: Mutex<VecDeque<Event>>,
}

impl<F> TestClient<F> {
    pub fn new(handler: F, events: impl IntoIterator<Item = Event>) -> Self {
        Self {
            handler,
            events: Mutex::new(events.into_iter().collect()),
        }
    }
}

impl<F> Client for TestClient<F>
where
    F: Fn(Request) -> Result<Response, ClientError> + Send + Sync,
{
    fn request(&self, request: Request) -> Result<Response, ClientError> {
        let id = request.id.clone();
        let response = (self.handler)(request)?;
        if response.id != id || response.version != VERSION {
            return Err(ClientError::InvalidResponse);
        }
        Ok(response)
    }

    fn try_event(&self) -> Result<Option<Event>, ClientError> {
        Ok(self.events.lock().unwrap().pop_front())
    }
}
