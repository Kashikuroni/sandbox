use crate::{
    contracts::*,
    test_support::{TestExecutor, TestTaskManager},
};
use sandbox_checks::{CheckPlan, CheckSpec};
use sandbox_client::{Client, ClientError, ConnectionState, test_support::TestClient};
use sandbox_core::tasks::{TaskError, TaskSpec};
use sandbox_protocol::*;
use std::sync::Mutex;

fn wire<T: serde::Serialize + serde::de::DeserializeOwned + Eq + std::fmt::Debug>(value: T) -> T {
    let decoded = serde_json::from_slice(&serde_json::to_vec(&value).unwrap()).unwrap();
    assert_eq!(value, decoded);
    decoded
}

fn attempt(id: &str) -> Attempt {
    Attempt {
        run: RunId::try_from("run-1".to_owned()).unwrap(),
        id: AttemptId::try_from(id.to_owned()).unwrap(),
    }
}

fn task() -> TaskSpec {
    TaskSpec {
        id: TaskId::try_from("build".to_owned()).unwrap(),
        name: "Build".into(),
        dependencies: vec![],
        resources: vec![],
    }
}

fn context(path: &str, selection: Selection) -> CheckContext {
    CheckContext {
        request: CheckRequest {
            project: "demo".into(),
            worktree: path.into(),
            selection,
            only: vec![],
        },
        branch: Some("main".into()),
        revision: Some("abc".into()),
        worktree_digest: "digest".into(),
    }
}

fn plan(attempt: Attempt, context: &CheckContext) -> CheckPlan {
    let check = CheckSpec {
        command: CommandSpec {
            program: "demo".into(),
            args: vec!["check".into()],
            cwd: context.request.worktree.clone(),
        },
        timeout: None,
        required_env: vec![],
    };
    CheckPlan::new(attempt, [(task(), check)]).unwrap()
}

fn metadata(context: CheckContext) -> RunMetadata {
    RunMetadata {
        context: RunContext::Checks(context),
        created_at_ms: 100,
        finished_at_ms: None,
    }
}

fn request(id: &str, command: Command) -> Request {
    Request {
        version: VERSION,
        id: RequestId::try_from(id.to_owned()).unwrap(),
        command,
    }
}

fn info() -> DaemonInfo {
    DaemonInfo {
        pid: 1,
        status: DaemonStatus::Ready,
        version: VERSION,
        endpoint: DaemonEndpoint {
            socket: "/demo.sock".into(),
        },
    }
}

fn report(snapshot: Snapshot) -> CheckReport {
    let RunContext::Checks(context) = snapshot.metadata.context;
    let results = snapshot
        .tasks
        .into_iter()
        .map(|task| {
            let TaskState::Finished { result } = task.state else {
                panic!("unfinished task")
            };
            CheckResult {
                task: task.id,
                name: task.name,
                outcome: result,
                diagnostics: vec![],
                log_id: None,
            }
        })
        .collect();
    CheckReport {
        context,
        attempt: snapshot.attempt,
        stale: snapshot.stale,
        results,
        omitted: 0,
    }
}

#[test]
fn start_executes_bound_check_and_replays_its_actual_result() {
    let manager = TestTaskManager::default();
    let run = attempt("first");
    let ctx = context("/example", Selection::Full);
    let worker = TestExecutor {
        chunks: vec![ProcessOutput::Stderr(b"missing field".to_vec())],
        result: ProcessResult::Exited(1),
    };
    let accepted = Mutex::new(None::<Request>);
    let subscription = Mutex::new(None::<tokio::sync::mpsc::Receiver<Event>>);
    let client = TestClient {
        state: ConnectionState::Connected(info()),
        handler: |input: Request| {
            let response = wire(input.clone()).respond(|command| match command {
                Command::Checks(ChecksCommand::Start(start)) => {
                    let mut previous = accepted.lock().unwrap();
                    if let Some(sent) = previous.as_ref().filter(|sent| sent.id == input.id) {
                        if sent != &input {
                            return Err(TaskError::Conflict("Request ID reused".into()));
                        }
                        return Ok(Reply::Accepted(run.clone()));
                    }
                    let ctx = CheckContext {
                        request: start,
                        ..ctx.clone()
                    };
                    let bound = plan(run.clone(), &ctx);
                    manager.submit(bound.graph().clone(), metadata(ctx))?;
                    *previous = Some(input);
                    let id = &bound.graph().tasks[0].id;
                    let check = bound.resolve(&run, id)?;
                    let spec = ProcessSpec::from_check(check, &Default::default())?;
                    let cancel = manager.start(&run, id)?;
                    let result = worker
                        .execute(&spec, cancel, &mut |chunk| {
                            if let ProcessOutput::Stderr(bytes) = chunk {
                                manager
                                    .publish(
                                        &run,
                                        Update::Log {
                                            task: id.clone(),
                                            stream: OutputStream::Stderr,
                                            text: String::from_utf8(bytes).unwrap(),
                                        },
                                    )
                                    .unwrap();
                            }
                        })
                        .unwrap();
                    let ProcessResult::Exited(code) = result else {
                        panic!("expected exit")
                    };
                    let outcome = if code == 0 {
                        TaskOutcome::Succeeded
                    } else {
                        TaskOutcome::Failed(format!("exit {code}"))
                    };
                    manager.finish(&run, id, outcome)?;
                    Ok(Reply::Accepted(run.clone()))
                }
                Command::Tasks(TaskCommand::Subscribe { attempt, after }) => {
                    *subscription.lock().unwrap() = Some(manager.subscribe(&attempt, after)?);
                    Ok(Reply::Subscribed)
                }
                Command::Tasks(TaskCommand::Status(attempt)) => {
                    Ok(Reply::Snapshot(manager.snapshot(&attempt)?))
                }
                Command::Checks(ChecksCommand::Report(attempt)) => {
                    Ok(Reply::Report(report(manager.snapshot(&attempt)?)))
                }
                _ => Err(TaskError::Invalid("Unsupported fixture command".into())),
            });
            Ok(wire(response))
        },
        events: || {
            Ok(subscription
                .lock()
                .unwrap()
                .as_mut()
                .and_then(|rx| rx.try_recv().ok())
                .map(wire))
        },
    };
    let call = |id: &str, command| {
        client
            .request(request(id, command))
            .unwrap()
            .result
            .unwrap()
    };
    let start = Command::Checks(ChecksCommand::Start(ctx.request.clone()));
    assert_eq!(call("start", start.clone()), Reply::Accepted(run.clone()));
    assert_eq!(call("start", start), Reply::Accepted(run.clone()));
    let different = Command::Checks(ChecksCommand::Start(
        context("/other", Selection::Full).request,
    ));
    let duplicate = client.request(request("start", different)).unwrap();
    assert_eq!(duplicate.result.unwrap_err().code, ErrorCode::Conflict);
    let subscribe = |after: EventSequence| {
        call(
            &format!("subscribe-{}", after.0),
            Command::Tasks(TaskCommand::Subscribe {
                attempt: run.clone(),
                after,
            }),
        )
    };
    assert_eq!(subscribe(EventSequence(0)), Reply::Subscribed);
    let first = client.try_event().unwrap().unwrap();
    subscribe(first.sequence);
    let mut last = first.sequence;
    let mut saw_error = false;
    while let Some(event) = client.try_event().unwrap() {
        assert_eq!(event.sequence.0, last.0 + 1);
        last = event.sequence;
        if let Update::Log {
            text,
            stream: OutputStream::Stderr,
            ..
        } = event.update
        {
            assert_eq!(text, "missing field");
            saw_error = true;
        }
    }
    assert!(saw_error);
    let Reply::Snapshot(snapshot) =
        call("status", Command::Tasks(TaskCommand::Status(run.clone())))
    else {
        panic!()
    };
    assert_eq!(snapshot.sequence, last);
    manager.cancel(&run).unwrap();
    assert_eq!(manager.snapshot(&run).unwrap(), snapshot);
    let Reply::Report(result) = call(
        "report",
        Command::Checks(ChecksCommand::Report(run.clone())),
    ) else {
        panic!()
    };
    assert_eq!(result.context, ctx);
    assert_eq!(
        result.results[0].outcome,
        TaskOutcome::Failed("exit 1".into())
    );
}

#[test]
fn retries_and_worktrees_resolve_only_their_own_operation() {
    let first = attempt("one");
    let retry = attempt("two");
    let other = Attempt {
        run: RunId::try_from("other".to_string()).unwrap(),
        ..first.clone()
    };
    let a = context("/a", Selection::Full);
    let b = context("/b", Selection::Affected { base: None });
    let retried = wire(context(
        "/a",
        Selection::Failed {
            source: first.clone(),
        },
    ));
    let id = task().id;
    let original = plan(first.clone(), &a);
    let second = plan(other.clone(), &b);
    assert_eq!(
        original.resolve(&first, &id).unwrap().command.cwd,
        a.request.worktree
    );
    assert_eq!(
        second.resolve(&other, &id).unwrap().command.cwd,
        b.request.worktree
    );
    assert_eq!(original.resolve(&other, &id), Err(TaskError::NotFound));
    assert_eq!(
        plan(retry, &retried).resolve(&first, &id),
        Err(TaskError::NotFound)
    );
    let check = original.resolve(&first, &id).unwrap().clone();
    assert!(CheckPlan::new(first, [(task(), check.clone()), (task(), check)]).is_err());
}

#[test]
fn cancellation_stops_output_between_chunks() {
    let worker = TestExecutor {
        chunks: vec![
            ProcessOutput::Stdout(vec![1]),
            ProcessOutput::Stdout(vec![2]),
        ],
        result: ProcessResult::Exited(0),
    };
    let run = attempt("cancel");
    let ctx = context("/a", Selection::Full);
    let plan = plan(run.clone(), &ctx);
    let manager = TestTaskManager::default();
    manager.submit(plan.graph().clone(), metadata(ctx)).unwrap();
    let id = task().id;
    let cancel = manager.start(&run, &id).unwrap();
    let spec =
        ProcessSpec::from_check(plan.resolve(&run, &id).unwrap(), &Default::default()).unwrap();
    let mut chunks = Vec::new();
    let result = worker
        .execute(&spec, cancel, &mut |chunk| {
            chunks.push(chunk);
            manager.cancel(&run).unwrap();
        })
        .unwrap();
    assert_eq!(result, ProcessResult::Cancelled);
    assert_eq!(chunks, [ProcessOutput::Stdout(vec![1])]);
    manager.finish(&run, &id, TaskOutcome::Cancelled).unwrap();
    assert!(manager.finish(&run, &id, TaskOutcome::Succeeded).is_err());
}

#[test]
fn version_and_correlation_are_checked_before_accepting_a_reply() {
    let client = TestClient {
        state: ConnectionState::Connected(info()),
        handler: |input: Request| Ok(input.respond(|_| panic!("invalid version reached handler"))),
        events: || Ok(None),
    };
    let mut input = request("mine", Command::Daemon(DaemonCommand::Status));
    input.version = ProtocolVersion(99);
    assert_eq!(
        client.request(input.clone()),
        Err(ClientError::UnsupportedVersion(VERSION))
    );
    let wrong = TestClient {
        state: client.state(),
        handler: |_: Request| {
            Ok(request("other", Command::Daemon(DaemonCommand::Stop))
                .respond(|_| Ok(Reply::Daemon(info()))))
        },
        events: || Ok(None),
    };
    input.version = VERSION;
    assert_eq!(wrong.request(input), Err(ClientError::InvalidResponse));
}

#[test]
fn remaining_commands_and_replies_round_trip() {
    for command in [
        DaemonCommand::Status,
        DaemonCommand::Stop,
        DaemonCommand::Restart,
    ] {
        wire(request("daemon", Command::Daemon(command)));
    }
    wire(Command::Checks(ChecksCommand::History(
        HistoryFilter::default(),
    )));
    wire(Command::Tasks(TaskCommand::Cancel(attempt("a"))));
    wire(Command::Tasks(TaskCommand::ReadLog(LogRequest {
        attempt: attempt("a"),
        task: task().id,
        stream: OutputStream::Stdout,
        offset: 2,
        limit: 3.try_into().unwrap(),
    })));
    wire(Reply::Log(LogPage {
        bytes: vec![0, 255, 1],
        next_offset: 5,
        eof: true,
    }));
    wire(Reply::History(vec![]));
    wire(Reply::Daemon(info()));
}

#[test]
fn accepted_cancellation_wins_over_a_late_worker_result() {
    let run = attempt("cancel-race");
    let ctx = context("/example", Selection::Full);
    let plan = plan(run.clone(), &ctx);
    let id = &plan.graph().tasks[0].id;
    for (outcome, cancel_first) in [
        (TaskOutcome::Succeeded, true),
        (TaskOutcome::Failed("exit 1".into()), true),
        (TaskOutcome::Succeeded, false),
    ] {
        let manager = TestTaskManager::default();
        manager
            .submit(plan.graph().clone(), metadata(ctx.clone()))
            .unwrap();
        let cancel = manager.start(&run, id).unwrap();
        let expected = if cancel_first {
            manager.cancel(&run).unwrap();
            assert!(*cancel.borrow());
            assert_eq!(manager.snapshot(&run).unwrap().state, RunState::Cancelling);
            TaskOutcome::Cancelled
        } else {
            outcome.clone()
        };
        let terminal = RunState::Finished { result: expected };
        assert_eq!(manager.finish(&run, id, outcome).unwrap(), terminal);
        manager.cancel(&run).unwrap();
        let snapshot = manager.snapshot(&run).unwrap();
        assert_eq!(snapshot.state, terminal);
        assert_eq!(snapshot.tasks[0].state, terminal);
    }
}

#[test]
fn identifiers_reject_invalid_wire_data() {
    for value in ["", "../file", "a b", &"x".repeat(129)] {
        let json = serde_json::to_string(value).unwrap();
        assert!(serde_json::from_str::<TaskId>(&json).is_err());
        assert!(serde_json::from_str::<RunId>(&json).is_err());
        assert!(serde_json::from_str::<AttemptId>(&json).is_err());
        assert!(serde_json::from_str::<RequestId>(&json).is_err());
    }
}

#[test]
fn missed_events_require_a_snapshot_and_interrupt_preserves_progress() {
    let manager = TestTaskManager::default();
    let run = attempt("live");
    let ctx = context("/example", Selection::Full);
    manager
        .submit(plan(run.clone(), &ctx).graph().clone(), metadata(ctx))
        .unwrap();
    let id = task().id;
    let cancel = manager.start(&run, &id).unwrap();
    for completed in 1..=64 {
        manager
            .progress(
                &run,
                &id,
                TaskProgress {
                    completed,
                    total: None,
                    unit: "cases".into(),
                },
            )
            .unwrap();
    }
    let mut stale = manager.subscribe(&run, EventSequence(0)).unwrap();
    assert_eq!(stale.try_recv().unwrap().update, Update::ResyncRequired);
    let snapshot = manager.snapshot(&run).unwrap();
    assert_eq!(snapshot.tasks[0].progress.as_ref().unwrap().completed, 64);
    let mut live = manager.subscribe(&run, snapshot.sequence).unwrap();
    manager.interrupt(&run).unwrap();
    assert!(*cancel.borrow());
    assert_eq!(live.try_recv().unwrap().sequence.0, snapshot.sequence.0 + 1);
    let latest = manager.snapshot(&run).unwrap();
    assert_eq!(
        latest.state,
        TaskState::Finished {
            result: TaskOutcome::Interrupted
        }
    );
    assert_eq!(latest.tasks[0].progress, snapshot.tasks[0].progress);
}

#[test]
fn process_binding_requires_declared_environment_and_preserves_timeout() {
    let bound = plan(attempt("env"), &context("/demo", Selection::Full));
    let mut spec = bound.resolve(&attempt("env"), &task().id).unwrap().clone();
    spec.required_env.push("SELECTED".into());
    spec.timeout = Some(std::time::Duration::from_secs(2));
    assert!(ProcessSpec::from_check(&spec, &Default::default()).is_err());
    let available = [
        ("SELECTED".into(), "value".into()),
        ("OTHER".into(), "private".into()),
    ]
    .into();
    let process = ProcessSpec::from_check(&spec, &available).unwrap();
    assert_eq!(process.env.len(), 1);
    assert_eq!(process.env["SELECTED"], "value");
    assert_eq!(process.timeout, spec.timeout);
}
