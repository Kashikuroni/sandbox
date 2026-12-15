#![cfg(unix)]

use sandbox_client::{Client, DaemonLauncher, ProcessLauncher, UnixClient};
use sandbox_protocol::{
    Command, DaemonCommand, DaemonEndpoint, DaemonStatus, Reply, Request, VERSION,
};
use std::{
    fs,
    os::unix::fs::DirBuilderExt,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

const LIMIT: Duration = Duration::from_secs(5);

fn control(command: DaemonCommand) -> Request {
    Request {
        id: "control".to_owned().try_into().unwrap(),
        version: VERSION,
        command: Command::Daemon(command),
    }
}

#[test]
fn concurrent_launchers_share_a_daemon_until_explicit_stop() {
    // Short paths keep the socket below the macOS Unix-domain socket limit.
    let root = std::path::Path::new("/tmp");
    let directory = root.join(format!("sandbox-client-{}", std::process::id()));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&directory)
        .unwrap();
    let endpoint = DaemonEndpoint {
        socket: directory.join("profile/control.sock"),
    };
    let launcher = Arc::new(ProcessLauncher {
        executable: env!("CARGO_BIN_EXE_sandboxd").into(),
        timeout: LIMIT,
    });
    let client = UnixClient::new(endpoint.clone(), launcher.clone(), LIMIT);
    assert!(client.request(control(DaemonCommand::Status)).is_err());
    assert!(!endpoint.socket.exists());

    let (a, b) = thread::scope(|scope| {
        let first = scope.spawn(|| launcher.ensure_running(&endpoint));
        let second = launcher.ensure_running(&endpoint);
        (first.join().unwrap(), second)
    });
    let status = client.request(control(DaemonCommand::Status));
    let stop = client.request(control(DaemonCommand::Stop)).unwrap();
    let deadline = Instant::now() + LIMIT;
    while endpoint.socket.exists() {
        assert!(
            Instant::now() < deadline,
            "daemon did not release its socket"
        );
        thread::sleep(Duration::from_millis(10));
    }
    fs::remove_dir_all(directory).unwrap();
    let info = a.unwrap();
    assert_eq!(info.status, DaemonStatus::Ready);
    assert_eq!(b.unwrap(), info);
    assert_eq!(status.unwrap().result, Ok(Reply::Daemon(info)));
    assert!(
        matches!(stop.result, Ok(Reply::Daemon(info)) if info.status == DaemonStatus::Stopping)
    );
}
