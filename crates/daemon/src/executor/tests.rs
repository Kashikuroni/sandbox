use super::*;
use sandbox_core::tasks::CommandSpec;
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::sync::watch;

static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

struct Scratch(PathBuf);

impl Scratch {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "sandbox executor {label} {} {}",
            std::process::id(),
            NEXT_PATH.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn spec(program: &str, args: &[&str]) -> ProcessSpec {
    ProcessSpec {
        command: CommandSpec {
            program: program.into(),
            args: args.iter().map(|arg| (*arg).into()).collect(),
            cwd: PathBuf::from("/"),
        },
        env: BTreeMap::new(),
        timeout: Some(Duration::from_secs(10)),
    }
}

fn shell(script: &str) -> ProcessSpec {
    spec("/bin/sh", &["-c", script])
}

fn run(spec: ProcessSpec) -> (ProcessResult, Vec<ProcessOutput>) {
    let mut output = Vec::new();
    let (_sender, cancel) = watch::channel(false);
    let result = ProcessExecutor
        .execute(&spec, cancel, &mut |chunk| output.push(chunk))
        .unwrap();
    (result, output)
}

#[test]
fn streams_large_stdout_and_stderr_without_buffering_the_log() {
    let (result, output) = run(shell(
        "i=0; while [ $i -lt 10000 ]; do echo stdout-$i; echo stderr-$i >&2; i=$((i + 1)); done",
    ));
    assert_eq!(result, ProcessResult::Exited(0));
    assert!(output.len() > 2);
    let stdout: Vec<_> = output
        .iter()
        .filter_map(|chunk| match chunk {
            ProcessOutput::Stdout(bytes) => Some(bytes.len()),
            ProcessOutput::Stderr(_) => None,
        })
        .collect();
    let stderr: Vec<_> = output
        .iter()
        .filter_map(|chunk| match chunk {
            ProcessOutput::Stderr(bytes) => Some(bytes.len()),
            ProcessOutput::Stdout(_) => None,
        })
        .collect();
    assert!(stdout.iter().sum::<usize>() > 64 * 1024);
    assert!(stderr.iter().sum::<usize>() > 64 * 1024);
}

#[test]
fn preserves_invalid_utf8_and_reports_exit_codes_and_signals() {
    let (_, output) = run(shell("printf '\\377'"));
    assert_eq!(output, [ProcessOutput::Stdout(vec![255])]);
    assert_eq!(run(shell("exit 7")).0, ProcessResult::Exited(7));
    assert_eq!(
        run(shell("kill -TERM $$")).0,
        ProcessResult::Signalled(libc::SIGTERM)
    );
}

#[test]
fn missing_program_is_a_launch_error() {
    let scratch = Scratch::new("missing");
    let mut spec = spec("definitely-not-a-sandbox-program", &[]);
    spec.command.cwd = scratch.0.clone();
    let (_sender, cancel) = watch::channel(false);
    let error = ProcessExecutor
        .execute(&spec, cancel, &mut |_| {})
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
}

#[test]
fn uses_exact_arguments_cwd_and_selected_environment() {
    let scratch = Scratch::new("paths");
    let script = scratch.0.join("program with spaces.sh");
    fs::write(
        &script,
        "#!/bin/sh\nprintf '%s|%s|%s|%s' \"$1\" \"$2\" \"$SELECTED\" \"${OTHER-unset}\"\npwd\n",
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    let mut spec = spec(
        script.to_str().unwrap(),
        &["first argument", "second argument"],
    );
    spec.command.cwd = scratch.0.clone();
    spec.env.insert("SELECTED".into(), "yes".into());
    let (result, output) = run(spec);
    assert_eq!(result, ProcessResult::Exited(0));
    let bytes: Vec<u8> = output
        .into_iter()
        .flat_map(|chunk| match chunk {
            ProcessOutput::Stdout(bytes) => bytes,
            ProcessOutput::Stderr(_) => vec![],
        })
        .collect();
    let text = String::from_utf8(bytes).unwrap();
    assert!(text.starts_with("first argument|second argument|yes|unset"));
    assert!(text.trim_end().ends_with(scratch.0.to_str().unwrap()));
}

fn wait_for_file(path: &Path) {
    for _ in 0..500 {
        if path.exists() {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("child did not start");
}

fn wait_for_exit(pid: i32) {
    for _ in 0..500 {
        // SAFETY: signal zero only checks whether the process still exists.
        if unsafe { libc::kill(pid, 0) } == -1
            && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("descendant process {pid} survived group cancellation");
}

#[test]
fn cancellation_kills_descendants_after_the_grace_period() {
    let scratch = Scratch::new("cancel");
    let pid_file = scratch.0.join("child.pid");
    let spec = shell(&format!(
        "trap '' TERM; (trap '' TERM; while :; do sleep 1; done) & echo $! > '{}'; wait",
        pid_file.display()
    ));
    let (sender, cancel) = watch::channel(false);
    let output = Arc::new(Mutex::new(Vec::new()));
    let worker_output = output.clone();
    let worker = thread::spawn(move || {
        ProcessExecutor.execute(&spec, cancel, &mut |chunk| {
            worker_output.lock().unwrap().push(chunk)
        })
    });
    wait_for_file(&pid_file);
    let pid: i32 = fs::read_to_string(pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    sender.send(true).unwrap();
    assert_eq!(worker.join().unwrap().unwrap(), ProcessResult::Cancelled);
    wait_for_exit(pid);
}

#[test]
fn timeout_terminates_a_process_that_ignores_sigterm() {
    let mut spec = shell("trap '' TERM; while :; do sleep 1; done");
    spec.timeout = Some(Duration::from_millis(50));
    let started = Instant::now();
    assert_eq!(run(spec).0, ProcessResult::TimedOut);
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn cancellation_kills_a_descendant_that_closed_output_before_sigkill() {
    let scratch = Scratch::new("detached-cancel");
    let pid_file = scratch.0.join("child.pid");
    let spec = shell(&format!(
        "(trap '' TERM; exec </dev/null >/dev/null 2>&1; while :; do sleep 1; done) & echo $! > '{}'; wait",
        pid_file.display()
    ));
    let (sender, cancel) = watch::channel(false);
    let worker = thread::spawn(move || ProcessExecutor.execute(&spec, cancel, &mut |_| {}));
    wait_for_file(&pid_file);
    let pid: i32 = fs::read_to_string(pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    sender.send(true).unwrap();
    assert_eq!(worker.join().unwrap().unwrap(), ProcessResult::Cancelled);
    wait_for_exit(pid);
}
