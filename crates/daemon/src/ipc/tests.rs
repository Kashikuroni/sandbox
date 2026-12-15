use super::*;
use sandbox_protocol::{
    Attempt, DaemonCommand, EventSequence, Request, TaskCommand, Update,
    framing::{MAX_FRAME_BYTES, decode_server_message},
};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::AsyncWriteExt;

async fn serve_connection(
    stream: UnixStream,
    handler: &impl RequestHandler,
) -> Result<(), ConnectionError> {
    super::serve_connection(stream, handler, &Semaphore::new(MAX_SUBSCRIPTIONS)).await
}

#[derive(Default)]
struct Handler(AtomicUsize);

impl RequestHandler for Handler {
    fn handle(&self, _: &RequestId, command: Command) -> Result<Dispatch, TaskError> {
        self.0.fetch_add(1, Ordering::Relaxed);
        match command {
            Command::Tasks(TaskCommand::Subscribe { attempt, after }) => {
                let (sender, events) = mpsc::channel(1);
                sender
                    .try_send(Event {
                        attempt,
                        sequence: EventSequence(after.0 + 1),
                        update: Update::Stale,
                    })
                    .unwrap();
                Ok(Dispatch::with_events(events))
            }
            _ => Err(TaskError::NotFound),
        }
    }
}

fn id(value: &str) -> RequestId {
    RequestId::try_from(value.to_owned()).unwrap()
}

fn status(id_value: &str) -> Request {
    Request {
        version: VERSION,
        id: id(id_value),
        command: Command::Daemon(DaemonCommand::Status),
    }
}

async fn message(stream: &mut UnixStream) -> ServerMessage {
    let payload = read_frame(stream).await.unwrap().unwrap();
    decode_server_message(&payload).unwrap()
}

fn assert_error(message: ServerMessage, expected_id: &str, expected_code: ErrorCode) {
    let ServerMessage::Response(response) = message else {
        panic!("expected response")
    };
    assert_eq!(response.version, VERSION);
    assert_eq!(response.id, id(expected_id));
    assert_eq!(response.result.unwrap_err().code, expected_code);
}

#[tokio::test]
async fn idle_connection_expires_after_a_reply() {
    let (mut client, server) = UnixStream::pair().unwrap();
    let handler = Handler::default();
    let (result, ()) = tokio::join!(serve_connection(server, &handler), async {
        write_frame(&mut client, &status("status")).await.unwrap();
        assert_error(message(&mut client).await, "status", ErrorCode::NotFound);
        let eof = timeout(FRAME_TIMEOUT * 2, read_frame(&mut client)).await;
        assert!(eof.unwrap().unwrap().is_none());
    });
    assert!(matches!(
        result,
        Err(ConnectionError::Frame(FrameError::Timeout))
    ));
}

#[tokio::test]
async fn full_subscription_limit_leaves_connection_usable() {
    let (mut client, server) = UnixStream::pair().unwrap();
    let handler = Handler::default();
    let slots = Semaphore::new(1);
    let _occupied = slots.try_acquire().unwrap();
    let (result, ()) = tokio::join!(super::serve_connection(server, &handler, &slots), async {
        let request = Request {
            version: VERSION,
            id: id("subscribe"),
            command: Command::Tasks(TaskCommand::Subscribe {
                attempt: Attempt {
                    run: "run".to_owned().try_into().unwrap(),
                    id: "attempt".to_owned().try_into().unwrap(),
                },
                after: EventSequence(0),
            }),
        };
        write_frame(&mut client, &request).await.unwrap();
        assert_error(
            message(&mut client).await,
            "subscribe",
            ErrorCode::Unavailable,
        );
        write_frame(&mut client, &status("status")).await.unwrap();
        assert_error(message(&mut client).await, "status", ErrorCode::NotFound);
        drop(client);
    });
    result.unwrap();
}

#[tokio::test]
async fn fragmented_and_consecutive_frames_preserve_correlation() {
    let (mut client, server) = UnixStream::pair().unwrap();
    let handler = Handler::default();
    let (result, ()) = tokio::join!(serve_connection(server, &handler), async {
        let mut frames = Vec::new();
        write_frame(&mut frames, &status("first")).await.unwrap();
        write_frame(&mut frames, &status("second")).await.unwrap();
        for byte in frames {
            client.write_all(&[byte]).await.unwrap();
            tokio::task::yield_now().await;
        }
        assert_error(message(&mut client).await, "first", ErrorCode::NotFound);
        assert_error(message(&mut client).await, "second", ErrorCode::NotFound);
        drop(client);
    });
    result.unwrap();
    assert_eq!(handler.0.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn version_precedes_command_decoding_and_rejection_preserves_connection() {
    let (mut client, server) = UnixStream::pair().unwrap();
    let handler = Handler::default();
    let (result, ()) = tokio::join!(serve_connection(server, &handler), async {
        for (request_id, version, expected_code) in [
            ("newer", 2, ErrorCode::UnsupportedVersion),
            ("invalid", 1, ErrorCode::InvalidRequest),
        ] {
            let frame = format!(
                r#"{{"version":{version},"id":"{request_id}","command":{{"future_field":true}}}}"#
            );
            client
                .write_all(&(frame.len() as u32).to_be_bytes())
                .await
                .unwrap();
            client.write_all(frame.as_bytes()).await.unwrap();
            assert_error(message(&mut client).await, request_id, expected_code);
        }
        write_frame(&mut client, &status("valid")).await.unwrap();
        assert_error(message(&mut client).await, "valid", ErrorCode::NotFound);
        drop(client);
    });
    result.unwrap();
    assert_eq!(handler.0.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn subscription_acknowledgement_precedes_correlated_event() {
    let (mut client, server) = UnixStream::pair().unwrap();
    let handler = Handler::default();
    let attempt = Attempt {
        run: "run".to_owned().try_into().unwrap(),
        id: "attempt".to_owned().try_into().unwrap(),
    };
    let request = Request {
        version: VERSION,
        id: id("subscribe"),
        command: Command::Tasks(TaskCommand::Subscribe {
            attempt: attempt.clone(),
            after: EventSequence(10),
        }),
    };
    let (result, ()) = tokio::join!(serve_connection(server, &handler), async {
        write_frame(&mut client, &request).await.unwrap();
        assert_eq!(
            message(&mut client).await,
            ServerMessage::Response(Response {
                version: VERSION,
                id: request.id.clone(),
                result: Ok(Reply::Subscribed),
            })
        );
        assert_eq!(
            message(&mut client).await,
            ServerMessage::Event {
                version: VERSION,
                subscription: request.id,
                event: Event {
                    attempt,
                    sequence: EventSequence(11),
                    update: Update::Stale
                },
            }
        );
        assert!(read_frame(&mut client).await.unwrap().is_none());
    });
    result.unwrap();
}

#[tokio::test]
async fn malformed_and_oversized_connections_are_isolated() {
    let (mut oversized, oversized_server) = UnixStream::pair().unwrap();
    let (mut malformed, malformed_server) = UnixStream::pair().unwrap();
    let (mut healthy, healthy_server) = UnixStream::pair().unwrap();
    let handler = Handler::default();
    let (rejected_length, rejected_json, result, ()) = tokio::join!(
        serve_connection(oversized_server, &handler),
        serve_connection(malformed_server, &handler),
        serve_connection(healthy_server, &handler),
        async {
            // Leave an incomplete frame open while the healthy connection makes progress.
            malformed.write_all(&1u32.to_be_bytes()).await.unwrap();
            oversized
                .write_all(&((MAX_FRAME_BYTES + 1) as u32).to_be_bytes())
                .await
                .unwrap();
            write_frame(&mut healthy, &status("healthy")).await.unwrap();
            assert_error(message(&mut healthy).await, "healthy", ErrorCode::NotFound);
            malformed.write_all(b"{").await.unwrap();
            drop(healthy);
        }
    );
    assert!(matches!(
        rejected_length,
        Err(ConnectionError::Frame(FrameError::TooLarge))
    ));
    assert!(matches!(
        rejected_json,
        Err(ConnectionError::Frame(FrameError::Json(_)))
    ));
    result.unwrap();
    assert_eq!(handler.0.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn lifecycle_action_runs_after_reply_and_closes_connection() {
    struct StopHandler;
    static ACTION_COUNT: AtomicUsize = AtomicUsize::new(0);

    impl RequestHandler for StopHandler {
        fn handle(&self, _: &RequestId, command: Command) -> Result<Dispatch, TaskError> {
            assert_eq!(command, Command::Daemon(DaemonCommand::Stop));
            Ok(Dispatch::after_reply(Reply::History(vec![]), || {
                ACTION_COUNT.fetch_add(1, Ordering::Relaxed);
            }))
        }
    }

    let (mut client, server) = UnixStream::pair().unwrap();
    let mut frames = Vec::new();
    let stop = Request {
        command: Command::Daemon(DaemonCommand::Stop),
        ..status("stop")
    };
    write_frame(&mut frames, &stop).await.unwrap();
    write_frame(&mut frames, &status("ignored")).await.unwrap();
    client.write_all(&frames).await.unwrap();

    serve_connection(server, &StopHandler).await.unwrap();
    assert_eq!(
        message(&mut client).await,
        ServerMessage::Response(Response {
            version: VERSION,
            id: stop.id,
            result: Ok(Reply::History(vec![])),
        })
    );
    assert_eq!(ACTION_COUNT.load(Ordering::Relaxed), 1);
    // Unix can report either EOF or reset when the server closes with unread input.
    assert!(matches!(
        read_frame(&mut client).await,
        Ok(None) | Err(FrameError::Io(_))
    ));
}

#[tokio::test]
async fn silent_connection_times_out_before_first_request() {
    let (_client, server) = UnixStream::pair().unwrap();
    let result = serve_connection(server, &Handler::default()).await;
    assert!(matches!(
        result,
        Err(ConnectionError::Frame(FrameError::Timeout))
    ));
}
