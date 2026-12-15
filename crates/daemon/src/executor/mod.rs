//! Blocking Unix process execution with streaming output and group cancellation.
use crate::contracts::{Cancellation, Executor, ProcessOutput, ProcessResult, ProcessSpec};
use std::{
    io::{self, Read},
    os::unix::process::{CommandExt, ExitStatusExt},
    process::{Child, Command, ExitStatus, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

const POLL_INTERVAL: Duration = Duration::from_millis(10);
const TERMINATION_GRACE: Duration = Duration::from_millis(200);

#[derive(Clone, Copy, Debug, Default)]
pub struct ProcessExecutor;

enum ReaderMessage {
    Output(ProcessOutput),
    Finished(io::Result<()>),
}

fn signal_group(pid: u32, signal: libc::c_int) {
    // SAFETY: kill is called with a process-group ID and a valid signal number.
    unsafe {
        libc::kill(-(pid as libc::pid_t), signal);
    }
}

fn spawn_reader(
    mut stream: impl Read + Send + 'static,
    wrap: impl Fn(Vec<u8>) -> ProcessOutput + Send + 'static,
    sender: mpsc::Sender<ReaderMessage>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let result = (|| {
            let mut buffer = [0; 16 * 1024];
            loop {
                let read = stream.read(&mut buffer)?;
                if read == 0 {
                    return Ok(());
                }
                if sender
                    .send(ReaderMessage::Output(wrap(buffer[..read].to_vec())))
                    .is_err()
                {
                    return Ok(());
                }
            }
        })();
        let _ = sender.send(ReaderMessage::Finished(result));
    })
}

fn terminal_result(status: ExitStatus, terminating: Option<ProcessResult>) -> ProcessResult {
    if let Some(result) = terminating {
        result
    } else if let Some(code) = status.code() {
        ProcessResult::Exited(code)
    } else {
        ProcessResult::Signalled(status.signal().unwrap_or(0))
    }
}

fn drive(
    child: &mut Child,
    receiver: &mpsc::Receiver<ReaderMessage>,
    cancel: &mut Cancellation,
    timeout: Option<Duration>,
    output: &mut dyn FnMut(ProcessOutput),
) -> io::Result<ProcessResult> {
    let pid = child.id();
    let started = Instant::now();
    let mut terminating: Option<(ProcessResult, Instant)> = None;
    let mut forced_termination = false;
    let mut exited = None;
    let mut readers_finished = 0;
    loop {
        loop {
            match receiver.try_recv() {
                Ok(ReaderMessage::Output(chunk)) => output(chunk),
                Ok(ReaderMessage::Finished(result)) => {
                    result?;
                    readers_finished += 1;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    readers_finished = 2;
                    break;
                }
            }
        }
        if exited.is_none() {
            if terminating.is_none() {
                if *cancel.borrow_and_update() {
                    signal_group(pid, libc::SIGTERM);
                    terminating = Some((ProcessResult::Cancelled, Instant::now()));
                } else if timeout.is_some_and(|timeout| started.elapsed() >= timeout) {
                    signal_group(pid, libc::SIGTERM);
                    terminating = Some((ProcessResult::TimedOut, Instant::now()));
                }
            }
            if let Some(status) = child.try_wait()? {
                exited = Some(status);
            }
        }
        if let Some((_, sent_at)) = terminating
            && sent_at.elapsed() >= TERMINATION_GRACE
            && !forced_termination
        {
            signal_group(pid, libc::SIGKILL);
            forced_termination = true;
        }
        if let Some(status) = exited
            && readers_finished == 2
            && (terminating.is_none() || forced_termination)
        {
            return Ok(terminal_result(
                status,
                terminating.map(|(result, _)| result),
            ));
        }
        thread::sleep(POLL_INTERVAL);
    }
}

impl Executor for ProcessExecutor {
    fn execute(
        &self,
        spec: &ProcessSpec,
        mut cancel: Cancellation,
        output: &mut dyn FnMut(ProcessOutput),
    ) -> io::Result<ProcessResult> {
        let mut command = Command::new(&spec.command.program);
        command
            .args(&spec.command.args)
            .current_dir(&spec.command.cwd)
            .env_clear()
            .envs(&spec.env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        let mut child = command.spawn()?;
        let (sender, receiver) = mpsc::channel();
        let stdout = spawn_reader(
            child.stdout.take().expect("piped stdout"),
            ProcessOutput::Stdout,
            sender.clone(),
        );
        let stderr = spawn_reader(
            child.stderr.take().expect("piped stderr"),
            ProcessOutput::Stderr,
            sender,
        );
        let result = drive(&mut child, &receiver, &mut cancel, spec.timeout, output);
        if result.is_err() {
            signal_group(child.id(), libc::SIGKILL);
        }
        let _ = child.kill();
        let wait_result = child.wait();
        stdout
            .join()
            .map_err(|_| io::Error::other("stdout reader thread panicked"))?;
        stderr
            .join()
            .map_err(|_| io::Error::other("stderr reader thread panicked"))?;
        wait_result?;
        result
    }
}

#[cfg(test)]
mod tests;
