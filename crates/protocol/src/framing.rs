//! Each frame is a big-endian u32 payload length followed by that many UTF-8 JSON bytes.
//! Clients send a [Request] per frame. The server sends a [ServerMessage] with a
//! `type` tag (`response` or `event`) and a `data` object.
//! An event carries the request ID of its subscription and is sent only after the
//! subscription reply. Each connection holds at most one active subscription.
//! After a subscribed connection closes, get a fresh snapshot before resubscribing.

use crate::{
    Command, ErrorCode, ErrorResponse, Event, ProtocolVersion, Request, RequestId, Response,
    VERSION,
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::{fmt, io, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    time::timeout,
};

pub const MAX_FRAME_BYTES: usize = 1024 * 1024;
pub const FRAME_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub enum FrameError {
    Io(io::Error),
    Timeout,
    Empty,
    TooLarge,
    Json(serde_json::Error),
}

impl fmt::Display for FrameError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "IPC frame I/O failed: {error}"),
            Self::Timeout => formatter.write_str("IPC frame timed out"),
            Self::Empty => formatter.write_str("Empty IPC frame"),
            Self::TooLarge => formatter.write_str("IPC frame exceeds the size limit"),
            Self::Json(error) => write!(
                formatter,
                "Invalid IPC JSON at {}:{}",
                error.line(),
                error.column()
            ),
        }
    }
}

impl std::error::Error for FrameError {}

impl From<io::Error> for FrameError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum ServerMessage {
    Response(Response),
    Event {
        version: ProtocolVersion,
        subscription: RequestId,
        event: Event,
    },
}

/// Reads one complete payload. Clean EOF is reported only at a frame boundary.
/// The caller must discard the connection if this future is cancelled.
pub async fn read_frame(
    reader: &mut (impl AsyncRead + Unpin),
) -> Result<Option<Vec<u8>>, FrameError> {
    let mut header = [0; 4];
    if reader.read(&mut header[..1]).await? == 0 {
        return Ok(None);
    }
    timeout(FRAME_TIMEOUT, async {
        reader.read_exact(&mut header[1..]).await?;
        let length = u32::from_be_bytes(header) as usize;
        match length {
            0 => return Err(FrameError::Empty),
            length if length > MAX_FRAME_BYTES => return Err(FrameError::TooLarge),
            _ => {}
        }
        let mut payload = vec![0; length];
        reader.read_exact(&mut payload).await?;
        Ok(Some(payload))
    })
    .await
    .map_err(|_| FrameError::Timeout)?
}

pub async fn write_frame(
    writer: &mut (impl AsyncWrite + Unpin),
    message: &impl Serialize,
) -> Result<(), FrameError> {
    let mut payload = BoundedPayload::default();
    if let Err(error) = serde_json::to_writer(&mut payload, message) {
        return Err(if payload.exceeded {
            FrameError::TooLarge
        } else {
            FrameError::Json(error)
        });
    }
    let bytes = payload.bytes;
    timeout(FRAME_TIMEOUT, async {
        writer
            .write_all(&(bytes.len() as u32).to_be_bytes())
            .await?;
        writer.write_all(&bytes).await?;
        writer.flush().await
    })
    .await
    .map_err(|_| FrameError::Timeout)?
    .map_err(FrameError::Io)
}

#[derive(Default)]
struct BoundedPayload {
    bytes: Vec<u8>,
    exceeded: bool,
}

impl io::Write for BoundedPayload {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() > MAX_FRAME_BYTES - self.bytes.len() {
            self.exceeded = true;
            return Err(io::Error::other("IPC frame exceeds the size limit"));
        }
        self.bytes.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Deserialize)]
struct RequestEnvelope<'a> {
    version: ProtocolVersion,
    id: RequestId,
    #[serde(borrow)]
    command: Option<&'a RawValue>,
}

/// Reject unsupported versions before interpreting their command schema.
/// A parseable envelope can receive a correlated rejection without closing the connection.
pub fn decode_request(payload: &[u8]) -> Result<Result<Request, Response>, FrameError> {
    let RequestEnvelope {
        version,
        id,
        command,
    } = serde_json::from_slice(payload).map_err(FrameError::Json)?;
    let (code, message) = if version != VERSION {
        (
            ErrorCode::UnsupportedVersion,
            "Unsupported protocol version",
        )
    } else if let Some(command) =
        command.and_then(|raw| serde_json::from_str::<Command>(raw.get()).ok())
    {
        return Ok(Ok(Request {
            version,
            id,
            command,
        }));
    } else {
        (ErrorCode::InvalidRequest, "Invalid request command")
    };
    Ok(Err(Response {
        version: VERSION,
        id,
        result: Err(ErrorResponse {
            code,
            message: message.into(),
        }),
    }))
}

pub fn decode_server_message(payload: &[u8]) -> Result<ServerMessage, FrameError> {
    serde_json::from_slice(payload).map_err(FrameError::Json)
}
