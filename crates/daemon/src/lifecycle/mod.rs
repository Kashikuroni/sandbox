//! Own the profile socket and coordinate shutdown independently of the IPC protocol.

mod ownership;

use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::process;

use sandbox_protocol::{DaemonEndpoint, DaemonInfo, DaemonStatus, VERSION};
use tokio::net::UnixStream;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::{Duration, Instant, sleep_until};

use ownership::ProfileLease;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Starting,
    Ready,
    Stop,
    Restart,
}

/// Control handle for the request handler. Request shutdown after sending the reply.
#[derive(Clone)]
pub struct Lifecycle {
    endpoint: DaemonEndpoint,
    phase: watch::Sender<Phase>,
}

impl Lifecycle {
    pub fn info(&self) -> DaemonInfo {
        let status = match *self.phase.borrow() {
            Phase::Starting => DaemonStatus::Starting,
            Phase::Ready => DaemonStatus::Ready,
            Phase::Stop | Phase::Restart => DaemonStatus::Stopping,
        };
        DaemonInfo {
            endpoint: self.endpoint.clone(),
            pid: process::id(),
            status,
            version: VERSION,
        }
    }

    pub fn request_stop(&self) {
        self.request_shutdown(Phase::Stop);
    }

    pub fn request_restart(&self) {
        self.request_shutdown(Phase::Restart);
    }

    fn request_shutdown(&self, shutdown: Phase) {
        self.phase.send_if_modified(|phase| {
            if matches!(phase, Phase::Stop | Phase::Restart) {
                return false;
            }
            *phase = shutdown;
            true
        });
    }
}

/// Parse the daemon's arguments after the program name.
pub fn endpoint_from_args(args: impl IntoIterator<Item = OsString>) -> io::Result<DaemonEndpoint> {
    let mut args = args.into_iter();
    if let (Some(flag), Some(path), None) = (args.next(), args.next(), args.next())
        && flag == "--socket"
        && PathBuf::from(&path).is_absolute()
    {
        return Ok(DaemonEndpoint {
            socket: path.into(),
        });
    }

    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "usage: sandboxd --socket <absolute path>",
    ))
}

/// Serve a single profile until an explicit stop or restart, SIGINT, or SIGTERM.
/// The callback owns one connection and must finish writing its reply before
/// requesting shutdown. Shutdown cancels outstanding connection handlers.
pub async fn run<F, Fut>(
    endpoint: DaemonEndpoint,
    connection_limit: usize,
    serve: F,
) -> io::Result<()>
where
    F: Fn(UnixStream, Lifecycle) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    if connection_limit == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "connection limit must be positive",
        ));
    }
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let lease = ProfileLease::acquire(&endpoint.socket)?;
    let socket = lease.bind().await?;
    let (phase, mut changes) = watch::channel(Phase::Starting);
    let lifecycle = Lifecycle { endpoint, phase };
    let mut connections = JoinSet::new();
    let mut retry_at = Instant::now();
    lifecycle.phase.send_replace(Phase::Ready);
    let phase = loop {
        let phase = *changes.borrow_and_update();
        if matches!(phase, Phase::Stop | Phase::Restart) {
            break phase;
        }

        tokio::select! {
            biased;
            _ = changes.changed() => {}
            _ = interrupt.recv() => lifecycle.request_stop(),
            _ = terminate.recv() => lifecycle.request_stop(),
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
            result = async {
                sleep_until(retry_at).await;
                socket.listener.accept().await
            }, if connections.len() < connection_limit => {
                match result {
                    Ok((stream, _)) => { connections.spawn(serve(stream, lifecycle.clone())); }
                    Err(error) if retryable_accept_error(&error) => {
                        retry_at = Instant::now() + Duration::from_millis(100);
                    }
                    Err(error) => return Err(error),
                }
            }
        }
    };

    drop(socket);
    connections.shutdown().await;
    if phase == Phase::Restart {
        return Err(lease.restart());
    }
    Ok(())
}

fn retryable_accept_error(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(
            libc::EMFILE
                | libc::ENFILE
                | libc::ENOBUFS
                | libc::ENOMEM
                | libc::ECONNABORTED
                | libc::ECONNRESET
                | libc::EINTR
        )
    )
}

#[cfg(test)]
mod tests;
