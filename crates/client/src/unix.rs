//! Blocking API: call from a worker thread, never the GUI event loop.
use crate::protocol::framing::{self, MAX_FRAME_BYTES, ServerMessage};
use crate::{Client, ClientError, ConnectionState, DaemonLauncher, protocol::*};
use std::{
    fs::{self, OpenOptions},
    os::unix::{
        fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt},
        process::CommandExt,
    },
    path::PathBuf,
    process::{Command as Process, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    net::UnixStream,
    runtime::{Builder, Runtime},
    time::timeout,
};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);
fn id() -> RequestId {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    RequestId::try_from(format!(
        "c-{}-{now}-{}",
        std::process::id(),
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    ))
    .expect("generated valid request id")
}
fn runtime() -> Result<Runtime, ClientError> {
    Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| ClientError::Unavailable)
}
fn request(command: Command) -> Request {
    Request {
        version: VERSION,
        id: id(),
        command,
    }
}
fn check_response(response: Response, id: &RequestId) -> Result<Response, ClientError> {
    if &response.id != id {
        return Err(ClientError::InvalidResponse);
    }
    if response.version != VERSION
        || matches!(&response.result, Err(e) if e.code == ErrorCode::UnsupportedVersion)
    {
        return Err(ClientError::UnsupportedVersion(response.version));
    }
    Ok(response)
}
async fn exchange(
    stream: &mut UnixStream,
    req: &Request,
    limit: Duration,
) -> Result<Response, ClientError> {
    let bytes = serde_json::to_vec(req).map_err(|_| ClientError::InvalidResponse)?;
    if bytes.len() > MAX_FRAME_BYTES {
        return Err(ClientError::InvalidResponse);
    }
    // Once writing begins even a partial write can have reached the server.
    let unknown = || ClientError::OutcomeUnknown(req.id.clone());
    timeout(limit, framing::write_frame(stream, req))
        .await
        .map_err(|_| unknown())?
        .map_err(|_| unknown())?;
    let frame = timeout(limit, framing::read_frame(stream))
        .await
        .map_err(|_| unknown())?
        .map_err(|_| unknown())?
        .ok_or_else(unknown)?;
    match framing::decode_server_message(&frame) {
        Ok(ServerMessage::Response(response)) => match check_response(response, &req.id) {
            Err(ClientError::InvalidResponse) => Err(unknown()),
            other => other,
        },
        _ => Err(unknown()),
    }
}
fn validate_directory(endpoint: &DaemonEndpoint) -> Result<(), ClientError> {
    use std::path::{Component, Path};
    let path = &endpoint.socket;
    if !path.is_absolute()
        || path.file_name().is_none()
        || path.components().any(|c| c == Component::ParentDir)
        || path.parent() == Some(Path::new("/"))
    {
        return Err(ClientError::Unavailable);
    }
    let metadata = fs::symlink_metadata(path.parent().ok_or(ClientError::Unavailable)?)
        .map_err(|_| ClientError::Unavailable)?;
    // SAFETY: geteuid has no preconditions.
    if !metadata.is_dir()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o7777 != 0o700
    {
        return Err(ClientError::Unavailable);
    }
    Ok(())
}
async fn connect(endpoint: &DaemonEndpoint, limit: Duration) -> Result<UnixStream, ClientError> {
    validate_directory(endpoint)?;
    let metadata = match fs::symlink_metadata(&endpoint.socket) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(ClientError::DisconnectedBeforeSend);
        }
        Err(_) => return Err(ClientError::Unavailable),
    };
    // SAFETY: geteuid has no preconditions.
    if !metadata.file_type().is_socket() || metadata.uid() != unsafe { libc::geteuid() } {
        return Err(ClientError::Unavailable);
    }
    let stream = timeout(limit, UnixStream::connect(&endpoint.socket))
        .await
        .map_err(|_| ClientError::TimeoutBeforeSend)?
        .map_err(|_| ClientError::DisconnectedBeforeSend)?;
    let peer = stream.peer_cred().map_err(|_| ClientError::Unavailable)?;
    // SAFETY: geteuid has no preconditions.
    if peer.uid() != unsafe { libc::geteuid() } {
        return Err(ClientError::Unavailable);
    }
    Ok(stream)
}
async fn raw(
    endpoint: &DaemonEndpoint,
    req: &Request,
    limit: Duration,
) -> Result<Response, ClientError> {
    let mut stream = connect(endpoint, limit).await?;
    exchange(&mut stream, req, limit).await
}
fn info(endpoint: &DaemonEndpoint, limit: Duration) -> Result<DaemonInfo, ClientError> {
    let response = runtime()?.block_on(raw(
        endpoint,
        &request(Command::Daemon(DaemonCommand::Status)),
        limit,
    ))?;
    match response.result {
        Ok(Reply::Daemon(info)) if info.endpoint == *endpoint && info.version == VERSION => {
            Ok(info)
        }
        Err(error) => Err(ClientError::Server(error)),
        _ => Err(ClientError::InvalidResponse),
    }
}

/// Coordinates startup across clients using a lock distinct from the daemon's ownership lock.
pub struct ProcessLauncher {
    pub executable: PathBuf,
    pub timeout: Duration,
}
impl DaemonLauncher for ProcessLauncher {
    fn ensure_running(&self, endpoint: &DaemonEndpoint) -> Result<DaemonInfo, ClientError> {
        if tokio::runtime::Handle::try_current().is_ok() {
            return std::thread::scope(|s| {
                s.spawn(|| self.ensure_running(endpoint)).join().unwrap()
            });
        }
        let deadline = Instant::now() + self.timeout;
        let parent = endpoint
            .socket
            .parent()
            .ok_or_else(|| ClientError::LaunchFailed("socket has no parent".into()))?;
        match fs::DirBuilder::new().mode(0o700).create(parent) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(ClientError::LaunchFailed(e.to_string())),
        }
        validate_directory(endpoint)?;
        let mut lock_path = endpoint.socket.as_os_str().to_os_string();
        lock_path.push(".launch.lock");
        let lock = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(lock_path)
            .map_err(|e| ClientError::LaunchFailed(e.to_string()))?;
        let metadata = lock
            .metadata()
            .map_err(|e| ClientError::LaunchFailed(e.to_string()))?;
        // SAFETY: geteuid has no preconditions.
        if !metadata.is_file()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o7777 != 0o600
            || metadata.nlink() != 1
        {
            return Err(ClientError::Unavailable);
        }
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) => {}
                Err(e) => return Err(ClientError::LaunchFailed(e.to_string())),
            }
            if Instant::now() >= deadline {
                return Err(ClientError::LaunchFailed(
                    "timed out waiting for startup lock".into(),
                ));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let probe = || {
            info(
                endpoint,
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(250)),
            )
        };
        match probe() {
            Ok(value) if value.status == DaemonStatus::Ready => return Ok(value),
            Err(ClientError::UnsupportedVersion(v)) => {
                return Err(ClientError::UnsupportedVersion(v));
            }
            Ok(_) => {}
            Err(ClientError::DisconnectedBeforeSend) => {
                let mut command = Process::new(&self.executable);
                command
                    .arg("--socket")
                    .arg(&endpoint.socket)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                // SAFETY: setsid is async-signal-safe and touches no Rust state.
                unsafe {
                    command.pre_exec(|| {
                        if libc::setsid() < 0 {
                            Err(std::io::Error::last_os_error())
                        } else {
                            Ok(())
                        }
                    });
                }
                let mut child = command
                    .spawn()
                    .map_err(|e| ClientError::LaunchFailed(e.to_string()))?;
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
            }
            Err(e) => return Err(e),
        }
        while Instant::now() < deadline {
            match probe() {
                Ok(value) if value.status == DaemonStatus::Ready => return Ok(value),
                Err(ClientError::UnsupportedVersion(v)) => {
                    return Err(ClientError::UnsupportedVersion(v));
                }
                _ => {}
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Err(ClientError::LaunchFailed(
            "daemon did not become ready before timeout".into(),
        ))
    }
}

#[derive(Clone)]
pub struct UnixClient {
    endpoint: DaemonEndpoint,
    launcher: Arc<dyn DaemonLauncher>,
    timeout: Duration,
    state: Arc<Mutex<ConnectionState>>,
    events: Arc<Mutex<Option<EventReader>>>,
}
impl UnixClient {
    pub fn new(
        endpoint: DaemonEndpoint,
        launcher: Arc<dyn DaemonLauncher>,
        timeout: Duration,
    ) -> Self {
        Self {
            endpoint,
            launcher,
            timeout,
            state: Arc::new(Mutex::new(ConnectionState::Disconnected)),
            events: Arc::new(Mutex::new(None)),
        }
    }
    /// A snapshot and its sequence are obtained before each subscription. Recovery is explicit in the returned stream.
    pub fn subscribe(&self, attempt: Attempt) -> Result<Subscription, ClientError> {
        if tokio::runtime::Handle::try_current().is_ok() {
            return std::thread::scope(|s| s.spawn(|| self.subscribe(attempt)).join().unwrap());
        }
        let mut subscription = Subscription {
            client: self.clone(),
            attempt,
            reader: None,
            pending: None,
        };
        let snapshot = subscription.reconnect()?;
        subscription.pending = Some(snapshot);
        Ok(subscription)
    }
}
impl Client for UnixClient {
    fn state(&self) -> ConnectionState {
        self.state.lock().unwrap().clone()
    }
    fn request(&self, req: Request) -> Result<Response, ClientError> {
        if tokio::runtime::Handle::try_current().is_ok() {
            return std::thread::scope(|s| s.spawn(|| self.request(req)).join().unwrap());
        }
        *self.state.lock().unwrap() = ConnectionState::Connecting;
        let daemon_only = matches!(req.command, Command::Daemon(_));
        if !daemon_only {
            match self.launcher.ensure_running(&self.endpoint) {
                Ok(info) => *self.state.lock().unwrap() = ConnectionState::Connected(info),
                Err(e) => {
                    *self.state.lock().unwrap() = ConnectionState::Disconnected;
                    return Err(e);
                }
            }
        }
        let result = (|| {
            if let Command::Tasks(TaskCommand::Subscribe { attempt, after }) = &req.command {
                let (response, reader) =
                    open_subscription(&self.endpoint, &req, attempt.clone(), *after, self.timeout)?;
                if reader.is_some() {
                    *self.events.lock().unwrap() = reader;
                }
                Ok(response)
            } else {
                runtime()?.block_on(raw(&self.endpoint, &req, self.timeout))
            }
        })();
        if let Ok(Response {
            result: Ok(Reply::Daemon(info)),
            ..
        }) = &result
        {
            *self.state.lock().unwrap() = ConnectionState::Connected(info.clone());
        }
        if result.is_err()
            || (daemon_only
                && !matches!(
                    &result,
                    Ok(Response {
                        result: Ok(Reply::Daemon(_)),
                        ..
                    })
                ))
        {
            *self.state.lock().unwrap() = ConnectionState::Disconnected;
        }
        result
    }
    fn try_event(&self) -> Result<Option<Event>, ClientError> {
        let Ok(mut guard) = self.events.try_lock() else {
            return Ok(None);
        };
        let Some(reader) = guard.as_mut() else {
            return Err(ClientError::Unavailable);
        };
        match reader.rx.try_recv() {
            Ok(Ok(event)) => Ok(Some(event)),
            Ok(Err(e)) => {
                *guard = None;
                Err(e)
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => Ok(None),
            Err(_) => {
                *guard = None;
                Err(ClientError::Unavailable)
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum SubscriptionItem {
    Snapshot(Snapshot),
    Event(Event),
}
struct EventReader {
    rx: std::sync::mpsc::Receiver<Result<Event, ClientError>>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
}
impl Drop for EventReader {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}
fn open_subscription(
    endpoint: &DaemonEndpoint,
    req: &Request,
    attempt: Attempt,
    mut sequence: EventSequence,
    limit: Duration,
) -> Result<(Response, Option<EventReader>), ClientError> {
    let rt = runtime()?;
    let mut stream = rt.block_on(connect(endpoint, limit))?;
    let response = rt.block_on(exchange(&mut stream, req, limit))?;
    if !matches!(&response.result, Ok(Reply::Subscribed)) {
        return Ok((response, None));
    }
    let (tx, rx) = std::sync::mpsc::sync_channel(256);
    let (shutdown, mut closed) = tokio::sync::oneshot::channel();
    let expected_id = req.id.clone();
    std::thread::spawn(move || {
        rt.block_on(async move {
            loop {
                let frame = tokio::select! {
                    _ = &mut closed => break,
                    result = framing::read_frame(&mut stream) => result,
                };
                let event = match frame {
                    Ok(Some(bytes)) => match framing::decode_server_message(&bytes) {
                        Ok(ServerMessage::Event {
                            version,
                            subscription,
                            event,
                        }) if version == VERSION
                            && subscription == expected_id
                            && event.attempt == attempt
                            && event.sequence.0 == sequence.0.saturating_add(1)
                            && !matches!(event.update, Update::ResyncRequired) =>
                        {
                            sequence = event.sequence;
                            Ok(event)
                        }
                        _ => Err(ClientError::InvalidResponse),
                    },
                    _ => Err(ClientError::Unavailable),
                };
                let failed = event.is_err();
                if tx.try_send(event).is_err() || failed {
                    break;
                }
            }
        });
    });
    Ok((
        response,
        Some(EventReader {
            rx,
            shutdown: Some(shutdown),
        }),
    ))
}

pub struct Subscription {
    client: UnixClient,
    attempt: Attempt,
    reader: Option<EventReader>,
    pending: Option<Snapshot>,
}
impl Subscription {
    fn reconnect(&mut self) -> Result<Snapshot, ClientError> {
        self.reader = None;
        let response = self
            .client
            .request(request(Command::Tasks(TaskCommand::Status(
                self.attempt.clone(),
            ))))?;
        let snapshot = match response.result {
            Ok(Reply::Snapshot(snapshot)) if snapshot.attempt == self.attempt => snapshot,
            Err(e) => return Err(ClientError::Server(e)),
            _ => return Err(ClientError::InvalidResponse),
        };
        let req = request(Command::Tasks(TaskCommand::Subscribe {
            attempt: self.attempt.clone(),
            after: snapshot.sequence,
        }));
        let (response, reader) = open_subscription(
            &self.client.endpoint,
            &req,
            self.attempt.clone(),
            snapshot.sequence,
            self.client.timeout,
        )?;
        match response.result {
            Ok(Reply::Subscribed) => {}
            Err(e) => return Err(ClientError::Server(e)),
            _ => return Err(ClientError::InvalidResponse),
        }
        self.reader = reader;
        Ok(snapshot)
    }
    /// Wait up to `wait`; a broken stream or a sequence gap yields a fresh snapshot.
    pub fn next(&mut self, wait: Duration) -> Result<Option<SubscriptionItem>, ClientError> {
        if tokio::runtime::Handle::try_current().is_ok() {
            return std::thread::scope(|s| s.spawn(|| self.next(wait)).join().unwrap());
        }
        if let Some(snapshot) = self.pending.take() {
            return Ok(Some(SubscriptionItem::Snapshot(snapshot)));
        }
        if let Some(reader) = &self.reader {
            match reader.rx.recv_timeout(wait) {
                Ok(Ok(event)) => return Ok(Some(SubscriptionItem::Event(event))),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => return Ok(None),
                _ => {}
            }
        }
        self.reconnect()
            .map(|s| Some(SubscriptionItem::Snapshot(s)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::framing::{decode_request, read_frame, write_frame};
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        thread,
    };
    use tokio::net::UnixListener;

    fn endpoint() -> DaemonEndpoint {
        let directory = std::env::temp_dir().join(format!(
            "sb-client-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .unwrap();
        DaemonEndpoint {
            socket: directory.join("daemon.sock"),
        }
    }
    fn attempt() -> Attempt {
        Attempt {
            run: "run".to_owned().try_into().unwrap(),
            id: "attempt".to_owned().try_into().unwrap(),
        }
    }
    fn snapshot(seq: u64) -> Snapshot {
        Snapshot {
            metadata: RunMetadata {
                context: RunContext::Checks(CheckContext {
                    request: CheckRequest {
                        project: "p".into(),
                        worktree: "/tmp".into(),
                        selection: Selection::Full,
                        only: vec![],
                    },
                    branch: None,
                    revision: None,
                    worktree_digest: "x".into(),
                }),
                created_at_ms: 0,
                finished_at_ms: None,
            },
            state: RunState::Queued,
            attempt: attempt(),
            sequence: EventSequence(seq),
            tasks: vec![],
            stale: false,
        }
    }
    struct FakeLauncher {
        calls: AtomicUsize,
    }
    impl DaemonLauncher for FakeLauncher {
        fn ensure_running(&self, endpoint: &DaemonEndpoint) -> Result<DaemonInfo, ClientError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(DaemonInfo {
                pid: 1,
                status: DaemonStatus::Ready,
                version: VERSION,
                endpoint: endpoint.clone(),
            })
        }
    }
    fn client(endpoint: DaemonEndpoint, launcher: Arc<FakeLauncher>) -> UnixClient {
        UnixClient::new(endpoint, launcher, Duration::from_millis(300))
    }
    async fn receive(stream: &mut UnixStream) -> Request {
        decode_request(&read_frame(stream).await.unwrap().unwrap())
            .unwrap()
            .unwrap()
    }
    async fn respond(stream: &mut UnixStream, req: Request, reply: Reply) {
        write_frame(
            stream,
            &ServerMessage::Response(Response {
                version: VERSION,
                id: req.id,
                result: Ok(reply),
            }),
        )
        .await
        .unwrap();
    }

    #[test]
    fn lost_ack_is_uncertain_and_never_retried() {
        let ep = endpoint();
        let listener = std::os::unix::net::UnixListener::bind(&ep.socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let server = thread::spawn(move || {
            let rt = runtime().unwrap();
            rt.block_on(async {
                let listener = UnixListener::from_std(listener).unwrap();
                let (mut stream, _) = listener.accept().await.unwrap();
                let req = receive(&mut stream).await;
                assert!(matches!(
                    req.command,
                    Command::Checks(ChecksCommand::Start(_))
                ));
            });
        });
        let launcher = Arc::new(FakeLauncher {
            calls: AtomicUsize::new(0),
        });
        let c = client(ep.clone(), launcher.clone());
        let req = request(Command::Checks(ChecksCommand::Start(CheckRequest {
            project: "p".into(),
            worktree: "/tmp".into(),
            selection: Selection::Full,
            only: vec![],
        })));
        assert_eq!(
            c.request(req.clone()),
            Err(ClientError::OutcomeUnknown(req.id))
        );
        assert_eq!(launcher.calls.load(Ordering::SeqCst), 1);
        server.join().unwrap();
        fs::remove_file(&ep.socket).unwrap();
        fs::remove_dir(ep.socket.parent().unwrap()).unwrap();
    }
    #[test]
    fn subscription_recovers_with_new_snapshot_and_sequence() {
        let ep = endpoint();
        let listener = std::os::unix::net::UnixListener::bind(&ep.socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let (release, wait) = std::sync::mpsc::channel();
        let server = thread::spawn(move || {
            let rt = runtime().unwrap();
            rt.block_on(async {
                let listener = UnixListener::from_std(listener).unwrap();
                for seq in [3, 5] {
                    let (mut status, _) = listener.accept().await.unwrap();
                    let req = receive(&mut status).await;
                    assert!(matches!(
                        req.command,
                        Command::Tasks(TaskCommand::Status(_))
                    ));
                    respond(&mut status, req, Reply::Snapshot(snapshot(seq))).await;

                    let (mut stream, _) = listener.accept().await.unwrap();
                    let req = receive(&mut stream).await;
                    assert!(matches!(
                        &req.command,
                        Command::Tasks(TaskCommand::Subscribe { after: EventSequence(n), .. })
                            if *n == seq
                    ));
                    let subscription = req.id.clone();
                    respond(&mut stream, req, Reply::Subscribed).await;
                    if seq == 3 {
                        // Disconnect the first subscription before sending an event.
                        continue;
                    }
                    wait.recv_timeout(Duration::from_secs(5)).unwrap();
                    let message = ServerMessage::Event {
                        version: VERSION,
                        subscription,
                        event: Event {
                            attempt: attempt(),
                            sequence: EventSequence(6),
                            update: Update::Stale,
                        },
                    };
                    write_frame(&mut stream, &message).await.unwrap();
                }
            });
        });
        let c = client(
            ep.clone(),
            Arc::new(FakeLauncher {
                calls: AtomicUsize::new(0),
            }),
        );
        let mut sub = c.subscribe(attempt()).unwrap();
        assert_eq!(
            sub.next(Duration::from_secs(1)).unwrap(),
            Some(SubscriptionItem::Snapshot(snapshot(3)))
        );
        assert_eq!(
            sub.next(Duration::from_secs(1)).unwrap(),
            Some(SubscriptionItem::Snapshot(snapshot(5)))
        );
        assert_eq!(sub.next(Duration::from_millis(10)).unwrap(), None);
        release.send(()).unwrap();
        assert!(matches!(
            sub.next(Duration::from_secs(1)).unwrap(),
            Some(SubscriptionItem::Event(Event {
                sequence: EventSequence(6),
                ..
            }))
        ));
        server.join().unwrap();
        fs::remove_file(&ep.socket).unwrap();
        fs::remove_dir(ep.socket.parent().unwrap()).unwrap();
    }
    #[test]
    fn trait_subscription_delivers_events_without_blocking() {
        let ep = endpoint();
        let listener = std::os::unix::net::UnixListener::bind(&ep.socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let (release, wait) = std::sync::mpsc::channel();
        let server = thread::spawn(move || {
            let rt = runtime().unwrap();
            rt.block_on(async {
                let listener = UnixListener::from_std(listener).unwrap();
                let (mut stream, _) = listener.accept().await.unwrap();
                let req = receive(&mut stream).await;
                let subscription = req.id.clone();
                respond(&mut stream, req, Reply::Subscribed).await;
                wait.recv().unwrap();
                write_frame(
                    &mut stream,
                    &ServerMessage::Event {
                        version: VERSION,
                        subscription,
                        event: Event {
                            attempt: attempt(),
                            sequence: EventSequence(4),
                            update: Update::Stale,
                        },
                    },
                )
                .await
                .unwrap();
            });
        });
        let c = client(
            ep.clone(),
            Arc::new(FakeLauncher {
                calls: AtomicUsize::new(0),
            }),
        );
        let req = request(Command::Tasks(TaskCommand::Subscribe {
            attempt: attempt(),
            after: EventSequence(3),
        }));
        assert!(matches!(
            c.request(req).unwrap().result,
            Ok(Reply::Subscribed)
        ));
        assert_eq!(c.try_event(), Ok(None));
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match c.try_event() {
                Ok(Some(event)) => {
                    assert_eq!(event.sequence, EventSequence(4));
                    break;
                }
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
                other => panic!("event missing: {other:?}"),
            }
        }
        server.join().unwrap();
        fs::remove_file(&ep.socket).unwrap();
        fs::remove_dir(ep.socket.parent().unwrap()).unwrap();
    }
    #[test]
    fn launcher_timeout_and_status_do_not_start_work() {
        let ep = endpoint();
        let launcher = ProcessLauncher {
            executable: "/usr/bin/true".into(),
            timeout: Duration::from_millis(80),
        };
        assert!(matches!(
            launcher.ensure_running(&ep),
            Err(ClientError::LaunchFailed(_))
        ));
        let fake = Arc::new(FakeLauncher {
            calls: AtomicUsize::new(0),
        });
        let c = client(ep.clone(), fake.clone());
        assert!(matches!(
            c.request(request(Command::Daemon(DaemonCommand::Status))),
            Err(ClientError::DisconnectedBeforeSend)
        ));
        assert_eq!(fake.calls.load(Ordering::SeqCst), 0);
        let mut path = ep.socket.as_os_str().to_os_string();
        path.push(".launch.lock");
        fs::remove_file(path).unwrap();
        fs::remove_dir(ep.socket.parent().unwrap()).unwrap();
    }
}
