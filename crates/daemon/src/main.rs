#[cfg(unix)]
use sandbox_core::tasks::TaskError;
#[cfg(unix)]
use sandbox_daemon::{
    ipc::{self, Dispatch, RequestHandler},
    lifecycle::{self, Lifecycle},
};
#[cfg(unix)]
use sandbox_protocol::{Command, DaemonCommand, DaemonStatus, Reply, RequestId};

#[cfg(unix)]
struct Control(Lifecycle);

#[cfg(unix)]
impl RequestHandler for Control {
    fn handle(&self, _: &RequestId, command: Command) -> Result<Dispatch, TaskError> {
        let Command::Daemon(action) = command else {
            return Err(TaskError::Unavailable);
        };
        let mut info = self.0.info();
        if action == DaemonCommand::Status {
            return Ok(Dispatch::reply(Reply::Daemon(info)));
        }
        let lifecycle = self.0.clone();
        info.status = DaemonStatus::Stopping;
        Ok(Dispatch::after_reply(Reply::Daemon(info), move || {
            if action == DaemonCommand::Restart {
                lifecycle.request_restart();
            } else {
                lifecycle.request_stop();
            }
        }))
    }
}

#[cfg(unix)]
#[tokio::main(flavor = "current_thread")]
async fn main() -> std::io::Result<()> {
    let endpoint = lifecycle::endpoint_from_args(std::env::args_os().skip(1))?;
    let subscription_slots =
        std::sync::Arc::new(tokio::sync::Semaphore::new(ipc::MAX_SUBSCRIPTIONS));
    lifecycle::run(endpoint, ipc::MAX_CONNECTIONS, |stream, control| {
        let subscription_slots = subscription_slots.clone();
        async move {
            if let Err(error) =
                ipc::serve_connection(stream, &Control(control), &subscription_slots).await
            {
                use std::io::Write;
                let _ = writeln!(std::io::stderr(), "sandboxd: {error}");
            }
        }
    })
    .await
}

#[cfg(not(unix))]
fn main() -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "sandboxd requires Unix sockets",
    ))
}
