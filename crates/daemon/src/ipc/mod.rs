//! Transport for a connection accepted by the daemon lifecycle.

use sandbox_core::tasks::TaskError;
use sandbox_protocol::{
    Command, ErrorCode, ErrorResponse, Event, Reply, RequestId, Response, VERSION,
    framing::{FRAME_TIMEOUT, FrameError, ServerMessage, decode_request, read_frame, write_frame},
};
use std::{fmt, io};
use tokio::{
    net::UnixStream,
    sync::{Semaphore, mpsc},
    time::timeout,
};

pub const MAX_CONNECTIONS: usize = 32;
pub const MAX_SUBSCRIPTIONS: usize = MAX_CONNECTIONS - 4;

pub trait RequestHandler: Send + Sync {
    fn handle(&self, id: &RequestId, command: Command) -> Result<Dispatch, TaskError>;
}

pub struct Dispatch {
    reply: Reply,
    events: Option<mpsc::Receiver<Event>>,
    after_reply: Option<Box<dyn FnOnce() + Send>>,
}

impl Dispatch {
    pub fn reply(reply: Reply) -> Self {
        Self {
            reply,
            events: None,
            after_reply: None,
        }
    }

    pub fn with_events(events: mpsc::Receiver<Event>) -> Self {
        Self {
            events: Some(events),
            ..Self::reply(Reply::Subscribed)
        }
    }

    /// Performs the action after writing the reply, then closes the connection.
    pub fn after_reply(reply: Reply, action: impl FnOnce() + Send + 'static) -> Self {
        Self {
            after_reply: Some(Box::new(action)),
            ..Self::reply(reply)
        }
    }
}

#[derive(Debug)]
pub enum ConnectionError {
    PeerCredentials(io::Error),
    PeerUser,
    Frame(FrameError),
}

impl fmt::Display for ConnectionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PeerCredentials(error) => write!(formatter, "Cannot verify IPC peer: {error}"),
            Self::PeerUser => formatter.write_str("IPC peer belongs to another user"),
            Self::Frame(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for ConnectionError {}

impl From<FrameError> for ConnectionError {
    fn from(error: FrameError) -> Self {
        Self::Frame(error)
    }
}

pub async fn serve_connection(
    mut stream: UnixStream,
    handler: &impl RequestHandler,
    subscription_slots: &Semaphore,
) -> Result<(), ConnectionError> {
    let peer = stream
        .peer_cred()
        .map_err(ConnectionError::PeerCredentials)?;
    // SAFETY: geteuid has no preconditions and returns this process's effective UID.
    if peer.uid() != unsafe { libc::geteuid() } {
        return Err(ConnectionError::PeerUser);
    }
    let (mut reader, mut writer) = stream.split();
    let mut subscription: Option<(RequestId, mpsc::Receiver<Event>)> = None;
    let mut subscription_slot = None;
    loop {
        // Keep the frame reader alive across event writes, including a partial frame.
        let has_subscription = subscription.is_some();
        let read = async {
            if !has_subscription {
                return timeout(FRAME_TIMEOUT, read_frame(&mut reader))
                    .await
                    .map_err(|_| FrameError::Timeout)?;
            }
            read_frame(&mut reader).await
        };
        tokio::pin!(read);
        let payload = loop {
            let frame = if let Some((id, events)) = &mut subscription {
                tokio::select! {
                    frame = &mut read => frame,
                    event = events.recv() => {
                        let Some(event) = event else {
                            // Without the stream the client needs a fresh snapshot.
                            return Ok(());
                        };
                        write_frame(&mut writer, &ServerMessage::Event {
                            version: VERSION,
                            subscription: id.clone(),
                            event,
                        }).await?;
                        continue;
                    }
                }
            } else {
                read.await
            };
            let Some(payload) = frame? else { return Ok(()) };
            break payload;
        };
        let request = match decode_request(&payload)? {
            Ok(request) => request,
            Err(response) => {
                write_frame(&mut writer, &ServerMessage::Response(response)).await?;
                continue;
            }
        };
        let id = request.id;
        let (mut result, mut events, after_reply) = match handler.handle(&id, request.command) {
            Ok(dispatch) => (Ok(dispatch.reply), dispatch.events, dispatch.after_reply),
            Err(error) => (Err(error.into()), None, None),
        };
        if events.is_some() && subscription_slot.is_none() {
            match subscription_slots.try_acquire() {
                Ok(permit) => subscription_slot = Some(permit),
                Err(_) => {
                    events = None;
                    result = Err(ErrorResponse {
                        code: ErrorCode::Unavailable,
                        message: "Too many active IPC subscriptions".into(),
                    });
                }
            }
        }
        let response = ServerMessage::Response(Response {
            version: VERSION,
            id: id.clone(),
            result,
        });
        if let Err(error) = write_frame(&mut writer, &response).await {
            if !matches!(error, FrameError::TooLarge) {
                return Err(error.into());
            }
            write_frame(
                &mut writer,
                &ServerMessage::Response(Response {
                    version: VERSION,
                    id,
                    result: Err(ErrorResponse {
                        code: ErrorCode::Internal,
                        message: "Response exceeds the IPC size limit".into(),
                    }),
                }),
            )
            .await?;
            continue;
        }
        if let Some(events) = events {
            subscription = Some((id, events));
        }
        if let Some(action) = after_reply {
            action();
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests;
