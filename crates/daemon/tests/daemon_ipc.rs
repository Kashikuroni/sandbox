#![cfg(unix)]

use sandbox_protocol::{
    Command, DaemonCommand, DaemonInfo, DaemonStatus, Reply, Request, RequestId, VERSION,
    framing::{ServerMessage, read_frame, write_frame},
};
use std::{
    fs, io,
    os::unix::fs::DirBuilderExt,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command as Process},
    time::{Duration, Instant},
};
use tokio::{
    net::UnixStream,
    time::{sleep, timeout},
};

const LIMIT: Duration = Duration::from_secs(5);

struct Instance {
    child: Child,
    socket: PathBuf,
}

impl Drop for Instance {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(self.socket.parent().unwrap());
    }
}

fn launch(socket: &Path) -> Child {
    Process::new(env!("CARGO_BIN_EXE_sandboxd"))
        .arg("--socket")
        .arg(socket)
        .spawn()
        .unwrap()
}

async fn send(socket: &Path, command: DaemonCommand) -> io::Result<DaemonInfo> {
    let mut stream = UnixStream::connect(socket).await?;
    exchange(&mut stream, command).await
}

async fn exchange(stream: &mut UnixStream, command: DaemonCommand) -> io::Result<DaemonInfo> {
    let request = Request {
        id: RequestId::try_from("integration".to_owned()).unwrap(),
        version: VERSION,
        command: Command::Daemon(command),
    };
    write_frame(stream, &request)
        .await
        .map_err(io::Error::other)?;
    let bytes = timeout(LIMIT, read_frame(stream))
        .await
        .expect("response timeout")
        .map_err(io::Error::other)?
        .ok_or(io::ErrorKind::UnexpectedEof)?;
    let ServerMessage::Response(response) = serde_json::from_slice(&bytes)? else {
        panic!("expected response");
    };
    assert_eq!(response.id, request.id);
    assert_eq!(response.version, VERSION);
    let Reply::Daemon(info) = response.result.unwrap() else {
        panic!("expected daemon status")
    };
    Ok(info)
}

async fn ready(instance: &mut Instance) -> DaemonInfo {
    timeout(LIMIT, async {
        loop {
            assert!(
                instance.child.try_wait().unwrap().is_none(),
                "daemon exited"
            );
            if let Ok(info) = send(&instance.socket, DaemonCommand::Status).await
                && info.status == DaemonStatus::Ready
            {
                return info;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("daemon readiness timeout")
}

#[tokio::test]
async fn daemon_recovers_after_accept_runs_out_of_descriptors() {
    let directory = PathBuf::from(format!("/tmp/sandboxd-fd-test-{}", std::process::id()));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&directory)
        .unwrap();
    let socket = directory.join("control.sock");
    let mut command = Process::new(env!("CARGO_BIN_EXE_sandboxd"));
    command.arg("--socket").arg(&socket);
    // SAFETY: the hook only calls setrlimit in the child before exec.
    unsafe {
        command.pre_exec(|| {
            let limit = libc::rlimit {
                rlim_cur: 24,
                rlim_max: 24,
            };
            if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut instance = Instance {
        child: command.spawn().unwrap(),
        socket,
    };
    let initial = ready(&mut instance).await;
    let mut clients = Vec::new();
    for _ in 0..sandbox_daemon::ipc::MAX_CONNECTIONS {
        let mut client = UnixStream::connect(&instance.socket).await.unwrap();
        match timeout(
            Duration::from_millis(500),
            exchange(&mut client, DaemonCommand::Status),
        )
        .await
        {
            Ok(Ok(info)) => {
                assert_eq!(info, initial);
                clients.push(client);
            }
            Ok(Err(_)) | Err(_) => break,
        }
    }
    assert!(!clients.is_empty());
    assert!(clients.len() < sandbox_daemon::ipc::MAX_CONNECTIONS);
    assert!(instance.child.try_wait().unwrap().is_none());
    drop(clients);
    assert_eq!(ready(&mut instance).await, initial);
    assert_eq!(
        send(&instance.socket, DaemonCommand::Stop)
            .await
            .unwrap()
            .status,
        DaemonStatus::Stopping
    );
}

#[tokio::test]
async fn daemon_survives_client_exit_restart_and_crash_until_stopped() {
    // Short private paths also fit the macOS Unix-domain socket limit.
    let directory = PathBuf::from(format!("/tmp/sandboxd-test-{}", std::process::id()));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&directory)
        .unwrap();
    let socket = directory.join("control.sock");
    let mut instance = Instance {
        child: launch(&socket),
        socket,
    };
    let mut competitor = launch(&instance.socket);
    let deadline = Instant::now() + LIMIT;
    loop {
        if instance.child.try_wait().unwrap().is_some() {
            std::mem::swap(&mut instance.child, &mut competitor);
        }
        if let Some(status) = competitor.try_wait().unwrap() {
            assert!(!status.success());
            break;
        }
        if Instant::now() >= deadline {
            let _ = competitor.kill();
            let _ = competitor.wait();
            panic!("both daemon candidates stayed alive");
        }
        sleep(Duration::from_millis(20)).await;
    }
    let initial = ready(&mut instance).await;
    assert_eq!(initial.pid, instance.child.id());
    assert_eq!(initial.endpoint.socket, instance.socket);
    // Keep an acknowledged connection to distinguish a restart from a no-op.
    let mut previous = UnixStream::connect(&instance.socket).await.unwrap();
    let second = exchange(&mut previous, DaemonCommand::Status)
        .await
        .unwrap();
    assert_eq!(initial, second);
    let restarting = send(&instance.socket, DaemonCommand::Restart)
        .await
        .unwrap();
    assert_eq!(restarting.status, DaemonStatus::Stopping);
    assert!(
        timeout(LIMIT, read_frame(&mut previous))
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
    let restarted = ready(&mut instance).await;
    assert_eq!(restarted.pid, initial.pid);
    assert_eq!(restarted.endpoint, initial.endpoint);

    instance.child.kill().unwrap();
    instance.child.wait().unwrap();
    instance.child = launch(&instance.socket);
    let recovered = ready(&mut instance).await;
    assert_eq!(recovered.pid, instance.child.id());
    send(&instance.socket, DaemonCommand::Stop).await.unwrap();
    let deadline = Instant::now() + LIMIT;
    while instance.child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "daemon did not stop");
        sleep(Duration::from_millis(20)).await;
    }
    assert!(instance.child.wait().unwrap().success());
    assert!(!instance.socket.exists());
}
