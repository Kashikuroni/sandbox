use std::fs;
use std::os::unix::fs::{FileTypeExt, PermissionsExt, symlink};
use std::os::unix::net::UnixListener as StdUnixListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::time::{sleep, timeout};

use super::*;

struct TestProfile(PathBuf);

impl TestProfile {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let suffix = NEXT.fetch_add(1, Ordering::Relaxed);
        Self(PathBuf::from(format!(
            "/tmp/sbd-{}-{suffix}",
            process::id()
        )))
    }

    fn endpoint(&self) -> DaemonEndpoint {
        DaemonEndpoint {
            socket: self.0.join("daemon.sock"),
        }
    }

    fn acquire(&self) -> io::Result<ProfileLease> {
        ProfileLease::acquire(&self.endpoint().socket)
    }
}

impl Drop for TestProfile {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn accepts_only_absolute_socket_argument() {
    let parse = |args: &[&str]| endpoint_from_args(args.iter().map(OsString::from));
    assert_eq!(
        parse(&["--socket", "/tmp/profile/daemon.sock"])
            .unwrap()
            .socket,
        PathBuf::from("/tmp/profile/daemon.sock")
    );
    for args in [
        &[][..],
        &["--socket"],
        &["--socket", "relative"],
        &["--socket", "/tmp/profile/daemon.sock", "extra"],
    ] {
        assert_eq!(parse(args).unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }
}

#[test]
fn leases_exclude_competitors_and_keep_profiles_independent() -> io::Result<()> {
    let first = TestProfile::new();
    let second = TestProfile::new();
    let lease = first.acquire()?;
    assert_eq!(
        first.acquire().err().unwrap().kind(),
        io::ErrorKind::AddrInUse
    );
    let _other = second.acquire()?;
    drop(lease);
    first.acquire()?;
    Ok(())
}

#[test]
fn rejects_shared_directory_and_symlink_lock() -> io::Result<()> {
    let profile = TestProfile::new();
    fs::create_dir(&profile.0)?;
    fs::set_permissions(&profile.0, fs::Permissions::from_mode(0o755))?;
    assert_eq!(
        profile.acquire().err().unwrap().kind(),
        io::ErrorKind::PermissionDenied
    );

    fs::set_permissions(&profile.0, fs::Permissions::from_mode(0o700))?;
    let target = profile.0.join("other-file");
    fs::write(&target, b"keep")?;
    symlink(&target, profile.0.join("daemon.sock.lock"))?;
    assert!(profile.acquire().is_err());
    assert_eq!(fs::read(&target)?, b"keep");
    Ok(())
}

#[tokio::test]
async fn recovers_stale_socket_but_preserves_live_socket_and_other_entries() -> io::Result<()> {
    let profile = TestProfile::new();
    let lease = profile.acquire()?;
    let path = profile.endpoint().socket;

    fs::write(&path, b"keep")?;
    assert!(lease.bind().await.is_err());
    assert_eq!(fs::read(&path)?, b"keep");
    fs::remove_file(&path)?;
    symlink(profile.0.join("missing"), &path)?;
    assert!(lease.bind().await.is_err());
    assert!(fs::symlink_metadata(&path)?.file_type().is_symlink());
    fs::remove_file(&path)?;

    let live = StdUnixListener::bind(&path)?;
    assert_eq!(
        lease.bind().await.err().unwrap().kind(),
        io::ErrorKind::AddrInUse
    );
    assert!(fs::symlink_metadata(&path)?.file_type().is_socket());
    drop(live);

    let socket = lease.bind().await?;
    assert_eq!(
        fs::symlink_metadata(&path)?.permissions().mode() & 0o777,
        0o600
    );
    drop(socket);
    assert!(!path.exists());
    Ok(())
}

#[tokio::test]
async fn leaves_replacement_socket_on_cleanup() -> io::Result<()> {
    let profile = TestProfile::new();
    let lease = profile.acquire()?;
    let socket = lease.bind().await?;
    let path = profile.endpoint().socket;
    fs::rename(&path, profile.0.join("renamed.sock"))?;
    let _replacement = StdUnixListener::bind(&path)?;
    drop(socket);
    assert!(fs::symlink_metadata(&path)?.file_type().is_socket());
    Ok(())
}

#[tokio::test]
async fn readiness_and_stop_work_across_client_disconnect() -> io::Result<()> {
    let profile = TestProfile::new();
    let endpoint = profile.endpoint();
    let (observed, mut sessions) = tokio::sync::mpsc::unbounded_channel();
    let daemon = tokio::spawn(run(endpoint.clone(), 1, move |mut stream, lifecycle| {
        let observed = observed.clone();
        async move {
            observed.send(lifecycle.clone()).unwrap();
            let _ = stream.read_u8().await;
        }
    }));

    let connect = || async {
        timeout(Duration::from_secs(2), async {
            loop {
                match UnixStream::connect(&endpoint.socket).await {
                    Ok(stream) => return stream,
                    Err(_) => sleep(Duration::from_millis(5)).await,
                }
            }
        })
        .await
        .unwrap()
    };
    let first = connect().await;
    let lifecycle = sessions.recv().await.unwrap();
    assert_eq!(lifecycle.info().status, DaemonStatus::Ready);
    drop(first);

    let _second = connect().await;
    timeout(Duration::from_secs(2), sessions.recv())
        .await
        .unwrap()
        .unwrap();
    lifecycle.request_stop();
    assert_eq!(lifecycle.info().status, DaemonStatus::Stopping);
    timeout(Duration::from_secs(2), daemon).await.unwrap()??;
    assert!(!endpoint.socket.exists());
    profile.acquire()?;
    Ok(())
}
