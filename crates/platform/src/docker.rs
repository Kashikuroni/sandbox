//! Small, cancellable Docker CLI boundary. No user text is interpreted by a host shell.
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::VecDeque,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

/// A descendant may keep a command's pipe open after the command exits.
/// Drain available output, but do not wait forever for that descendant's EOF.
struct CommandPipe<R> {
    inner: R,
    finished: std::sync::Arc<AtomicBool>,
}
#[cfg(unix)]
fn command_pipe<R: Read + std::os::fd::AsRawFd>(
    inner: R,
    finished: &std::sync::Arc<AtomicBool>,
) -> std::io::Result<CommandPipe<R>> {
    let fd = inner.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(CommandPipe {
        inner,
        finished: finished.clone(),
    })
}
#[cfg(not(unix))]
fn command_pipe<R: Read>(
    inner: R,
    finished: &std::sync::Arc<AtomicBool>,
) -> std::io::Result<CommandPipe<R>> {
    Ok(CommandPipe {
        inner,
        finished: finished.clone(),
    })
}
impl<R: Read> Read for CommandPipe<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        loop {
            match self.inner.read(buffer) {
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if self.finished.load(Ordering::Acquire) {
                        return Ok(0);
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                result => return result,
            }
        }
    }
}

#[derive(Clone)]
pub struct Docker {
    pub binary: PathBuf,
    pub endpoint: Option<String>,
}
impl Docker {
    pub fn discover() -> Self {
        let binary = [
            "/usr/local/bin/docker",
            "/opt/homebrew/bin/docker",
            "/Applications/Docker.app/Contents/Resources/bin/docker",
        ]
        .into_iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
        .unwrap_or_else(|| "docker".into());
        Self {
            binary,
            endpoint: None,
        }
    }
    pub fn command(&self, args: &[String]) -> Command {
        let mut command = Command::new(&self.binary);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        if let Some(endpoint) = &self.endpoint {
            command
                .args(["--host", endpoint])
                .env_remove("DOCKER_CONTEXT")
                .env_remove("DOCKER_HOST");
        }
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }
    pub fn output(&self, args: &[String], timeout: Duration) -> Result<String> {
        self.run(args, None, &AtomicBool::new(false), timeout, |_| {})
    }
    pub fn run(
        &self,
        args: &[String],
        input: Option<Box<dyn Read + Send>>,
        cancel: &AtomicBool,
        timeout: Duration,
        log: impl Fn(String) + Send + Sync,
    ) -> Result<String> {
        self.run_with_env(
            args,
            input,
            cancel,
            timeout,
            &std::collections::BTreeMap::new(),
            log,
        )
    }
    pub fn run_with_env(
        &self,
        args: &[String],
        input: Option<Box<dyn Read + Send>>,
        cancel: &AtomicBool,
        timeout: Duration,
        environment: &std::collections::BTreeMap<String, String>,
        log: impl Fn(String) + Send + Sync,
    ) -> Result<String> {
        self.run_with_env_in(args, input, cancel, timeout, environment, None, log)
    }
    /// Runs a foreground project preparation command in its working directory.
    /// Its entire process group is reaped on completion or cancellation.
    #[allow(
        clippy::too_many_arguments,
        reason = "CLI IO, cancellation and execution context remain explicit"
    )]
    pub fn run_with_env_in(
        &self,
        args: &[String],
        input: Option<Box<dyn Read + Send>>,
        cancel: &AtomicBool,
        timeout: Duration,
        environment: &std::collections::BTreeMap<String, String>,
        directory: Option<&Path>,
        log: impl Fn(String) + Send + Sync,
    ) -> Result<String> {
        ensure!(!cancel.load(Ordering::Acquire), "Operation cancelled");
        let mut command = self.command(args);
        command.envs(environment);
        if let Some(directory) = directory {
            command.current_dir(directory);
        }
        if input.is_some() {
            command.stdin(Stdio::piped());
        }
        let mut child = command
            .spawn()
            .with_context(|| format!("Could not run {}", self.binary.display()))?;
        let writer = input.map(|mut input| {
            let mut stdin = child.stdin.take().expect("piped stdin");
            thread::spawn(move || -> std::io::Result<()> {
                std::io::copy(&mut input, &mut stdin)?;
                stdin.flush()
            })
        });
        let finished = std::sync::Arc::new(AtomicBool::new(false));
        let stdout = command_pipe(child.stdout.take().unwrap(), &finished)?;
        let stderr = command_pipe(child.stderr.take().unwrap(), &finished)?;
        let tail = Mutex::new(VecDeque::<String>::new());
        let started = Instant::now();
        thread::scope(|scope| -> Result<String> {
            let log = &log;
            let tail = &tail;
            let mut readers = Vec::new();
            for pipe in [Box::new(stdout) as Box<dyn Read + Send>, Box::new(stderr)] {
                readers.push(scope.spawn(move || {
                    let mut reader = BufReader::new(pipe);
                    let mut bytes = Vec::new();
                    // Preserve full logical lines for container and restore logs.
                    while let Ok(n) = reader.read_until(b'\n', &mut bytes) {
                        if n == 0 {
                            break;
                        }
                        let line = String::from_utf8_lossy(&bytes).trim_end().to_string();
                        bytes.clear();
                        log(line.clone());
                        let mut lines = tail.lock().unwrap();
                        lines.push_back(line);
                        while lines.len() > 80 {
                            lines.pop_front();
                        }
                    }
                }));
            }
            let status = loop {
                if cancel.load(Ordering::Acquire) || started.elapsed() > timeout {
                    kill_group(&mut child);
                    let _ = child.wait();
                    break None;
                }
                match child.try_wait() {
                    Ok(Some(status)) => break Some(status),
                    Ok(None) => thread::sleep(Duration::from_millis(75)),
                    Err(error) => {
                        kill_group(&mut child);
                        let _ = child.wait();
                        finished.store(true, Ordering::Release);
                        return Err(error.into());
                    }
                }
            };
            if directory.is_some() {
                kill_group(&mut child);
            }
            finished.store(true, Ordering::Release);
            let writer_result = writer.map(|writer| {
                writer
                    .join()
                    .map_err(|_| std::io::Error::other("Input writer panicked"))
                    .and_then(|result| result)
            });
            for reader in readers {
                let _ = reader.join();
            }
            let output = tail
                .lock()
                .unwrap()
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join("\n");
            match status {
                None if cancel.load(Ordering::Acquire) => bail!("Operation cancelled"),
                None => bail!(
                    "Docker command timed out after {} seconds",
                    timeout.as_secs()
                ),
                Some(status) if !status.success() => bail!("Docker command failed: {output}"),
                _ => {
                    if let Some(result) = writer_result {
                        result.context("Could not stream backup into Docker")?;
                    }
                    Ok(output)
                }
            }
        })
    }
    /// Capture structured CLI output without mixing stderr or truncating JSON.
    pub fn capture(
        &self,
        args: &[String],
        environment: &std::collections::BTreeMap<String, String>,
        cancel: &AtomicBool,
        timeout: Duration,
    ) -> Result<String> {
        ensure!(!cancel.load(Ordering::Acquire), "Operation cancelled");
        let mut child = self
            .command(args)
            .envs(environment)
            .spawn()
            .with_context(|| format!("Could not start {}", self.binary.display()))?;
        let finished = std::sync::Arc::new(AtomicBool::new(false));
        let stdout = command_pipe(child.stdout.take().unwrap(), &finished)?;
        let stderr = command_pipe(child.stderr.take().unwrap(), &finished)?;
        let started = Instant::now();
        thread::scope(|scope| -> Result<String> {
            let read = |pipe: Box<dyn Read + Send>| -> std::io::Result<Vec<u8>> {
                let mut bytes = Vec::new();
                pipe.take(16 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
                Ok(bytes)
            };
            let out = scope.spawn(move || read(Box::new(stdout)));
            let err = scope.spawn(move || read(Box::new(stderr)));
            let status = loop {
                if cancel.load(Ordering::Acquire) || started.elapsed() > timeout {
                    kill_group(&mut child);
                    break child.wait()?;
                }
                match child.try_wait() {
                    Ok(Some(status)) => break status,
                    Ok(None) => thread::sleep(Duration::from_millis(50)),
                    Err(error) => {
                        kill_group(&mut child);
                        let _ = child.wait();
                        finished.store(true, Ordering::Release);
                        return Err(error.into());
                    }
                }
            };
            finished.store(true, Ordering::Release);
            let stdout = out
                .join()
                .map_err(|_| anyhow::anyhow!("Output reader failed"))??;
            let stderr = err
                .join()
                .map_err(|_| anyhow::anyhow!("Error reader failed"))??;
            ensure!(!cancel.load(Ordering::Acquire), "Operation cancelled");
            ensure!(started.elapsed() <= timeout, "Command timed out");
            ensure!(
                stdout.len() <= 16 * 1024 * 1024 && stderr.len() <= 16 * 1024 * 1024,
                "Command output exceeds 16 MiB"
            );
            ensure!(status.success(), "{}", String::from_utf8_lossy(&stderr));
            Ok(String::from_utf8(stdout)?)
        })
    }
    /// One `docker stats` sample per named container, as its JSON records.
    pub fn stats(&self, names: &[String], cancel: &AtomicBool) -> Result<Vec<String>> {
        let mut args = strings(&["stats", "--no-stream", "--format", "{{json .}}"]);
        args.extend(names.iter().cloned());
        Ok(self
            .capture(&args, &Default::default(), cancel, Duration::from_secs(20))?
            .lines()
            .map(str::to_owned)
            .collect())
    }
    /// Filesystem usage of the engine, as the `df -Pk` records of `path`.
    /// Runs a throwaway container, so `image` must already be present locally.
    pub fn disk_usage(
        &self,
        image: &str,
        path: &str,
        cancel: &AtomicBool,
    ) -> Result<Vec<String>> {
        Ok(self
            .capture(
                &strings(&[
                    "run",
                    "--rm",
                    "--network",
                    "none",
                    "--entrypoint",
                    "/bin/sh",
                    image,
                    "-c",
                    &format!("df -Pk {path}"),
                ]),
                &Default::default(),
                cancel,
                Duration::from_secs(20),
            )?
            .lines()
            .map(str::to_owned)
            .collect())
    }
    /// Cancellable external log/event stream with a bounded record length.
    pub fn stream_bounded(
        &self,
        args: &[String],
        cancel: &AtomicBool,
        log: impl Fn(String) + Send + Sync,
    ) -> Result<()> {
        let mut child = self.command(args).spawn()?;
        let finished = std::sync::Arc::new(AtomicBool::new(false));
        let out = command_pipe(child.stdout.take().unwrap(), &finished)?;
        let err = command_pipe(child.stderr.take().unwrap(), &finished)?;
        thread::scope(|scope| -> Result<()> {
            let log = &log;
            let read = move |pipe: Box<dyn Read + Send>| {
                let mut reader = BufReader::new(pipe);
                loop {
                    let mut bytes = Vec::new();
                    match reader.by_ref().take(65536).read_until(b'\n', &mut bytes) {
                        Ok(0) | Err(_) => break,
                        _ => {}
                    }
                    if bytes.last() != Some(&b'\n') && bytes.len() == 65536 {
                        // Drain the remainder without allocating it.
                        loop {
                            let mut discard = Vec::new();
                            let n = reader
                                .by_ref()
                                .take(4096)
                                .read_until(b'\n', &mut discard)
                                .unwrap_or(0);
                            if n == 0 || discard.last() == Some(&b'\n') {
                                break;
                            }
                        }
                        bytes.extend_from_slice(b" [record exceeded 64 KiB]");
                    }
                    log(String::from_utf8_lossy(&bytes).trim_end().to_owned());
                }
            };
            let stdout = scope.spawn(move || read(Box::new(out)));
            let stderr = scope.spawn(move || read(Box::new(err)));
            let status = loop {
                if cancel.load(Ordering::Acquire) {
                    kill_group(&mut child);
                    break child.wait()?;
                }
                if let Some(status) = child.try_wait()? {
                    break status;
                }
                thread::sleep(Duration::from_millis(50));
            };
            finished.store(true, Ordering::Release);
            let _ = stdout.join();
            let _ = stderr.join();
            ensure!(
                status.success() || cancel.load(Ordering::Acquire),
                "Docker stream is unavailable; check the logging driver and container"
            );
            Ok(())
        })
    }
    pub fn check(&self) -> Result<()> {
        self.output(
            &strings(&["version", "--format", "{{.Server.Version}}"]),
            Duration::from_secs(10),
        )?;
        self.output(&strings(&["compose", "version"]), Duration::from_secs(10))?;
        Ok(())
    }
}
fn kill_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        // Every command starts its own process group; never signal the caller's group.
        unsafe {
            libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
        }
    }
    let _ = child.kill();
}
pub fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|s| (*s).into()).collect()
}
pub fn private_file(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::fs::OpenOptions;
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}
pub fn nonce() -> Result<String> {
    let mut random = [0u8; 16];
    #[cfg(unix)]
    std::fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
    #[cfg(not(unix))]
    bail!("Secure random source is not implemented on this platform");
    Ok(random.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    #[cfg(unix)]
    #[test]
    fn cancellation_reaps_descendants_holding_output_pipes() {
        let cli = Docker {
            binary: "/bin/sh".into(),
            endpoint: None,
        };
        let flag = Arc::new(AtomicBool::new(false));
        let cancel = flag.clone();
        let trigger = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            cancel.store(true, Ordering::Release);
        });
        let started = Instant::now();
        assert!(
            cli.capture(
                &strings(&["-c", "sleep 3 & wait"]),
                &std::collections::BTreeMap::new(),
                &flag,
                Duration::from_secs(5)
            )
            .is_err()
        );
        trigger.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
    }
    #[test]
    fn cancellation_reaps_the_cli_child() {
        let docker = Docker {
            binary: "/bin/sleep".into(),
            endpoint: None,
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let trigger = cancel.clone();
        let task = thread::spawn(move || {
            thread::sleep(Duration::from_millis(80));
            trigger.store(true, Ordering::Release);
        });
        let started = Instant::now();
        assert!(
            docker
                .run(
                    &strings(&["10"]),
                    None,
                    &cancel,
                    Duration::from_secs(20),
                    |_| {}
                )
                .is_err()
        );
        task.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}

#[cfg(test)]
mod stream_tests {
    use super::*;
    struct BrokenInput;
    impl Read for BrokenInput {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("damaged compressed input"))
        }
    }
    #[test]
    fn input_errors_are_not_hidden_by_a_successful_consumer() {
        let docker = Docker {
            binary: "/bin/cat".into(),
            endpoint: None,
        };
        let result = docker.run(
            &[],
            Some(Box::new(BrokenInput)),
            &AtomicBool::new(false),
            Duration::from_secs(2),
            |_| {},
        );
        assert!(result.unwrap_err().to_string().contains("stream backup"));
    }
}

#[cfg(all(test, unix))]
mod pipe_tests {
    use super::*;
    #[test]
    fn drains_output_without_waiting_for_descendants_to_close_pipe() -> std::io::Result<()> {
        use std::os::unix::net::UnixStream;
        let (read, mut writer) = UnixStream::pair()?;
        let done = std::sync::Arc::new(AtomicBool::new(false));
        writer.write_all(b"complete output\n")?;
        done.store(true, Ordering::Release);
        let mut reader = command_pipe(read, &done)?;
        let mut output = String::new();
        reader.read_to_string(&mut output)?;
        assert_eq!(output, "complete output\n");
        // Writer remains open: the command's completion, rather than EOF, ended the read.
        drop(writer);
        Ok(())
    }
}
