use crate::{contracts::*, test_support::TestExecutor};
use sandbox_client::{Client, ClientError, test_support::TestClient};
use sandbox_protocol::*;
use tokio::sync::watch;

fn wire<T: serde::Serialize + serde::de::DeserializeOwned>(value: T) -> T {
    serde_json::from_slice(&serde_json::to_vec(&value).unwrap()).unwrap()
}

fn process() -> ProcessSpec {
    ProcessSpec {
        command: CommandSpec {
            program: "demo".into(),
            args: vec!["check".into()],
            cwd: "/example".into(),
        },
        env: Default::default(),
        timeout: None,
    }
}

#[test]
fn client_receives_a_typed_report_from_a_test_worker() {
    let attempt = Attempt {
        run: RunId("run-1".into()),
        id: AttemptId("retry-2".into()),
    };
    let task = TaskId("build".into());
    let worker = TestExecutor {
        chunks: vec![ProcessOutput::Stderr(b"missing field".to_vec())],
        result: ProcessResult::Exited(1),
    };
    let (_sender, cancel) = watch::channel(false);
    let mut output = Vec::new();
    let result = worker
        .execute(&process(), cancel, &mut |chunk| output.push(chunk))
        .unwrap();
    assert_eq!(result, ProcessResult::Exited(1));
    let [ProcessOutput::Stderr(bytes)] = output.as_slice() else {
        panic!("expected stderr")
    };
    let outcome = TaskOutcome::Failed(String::from_utf8(bytes.clone()).unwrap());
    let event = Event {
        attempt: attempt.clone(),
        sequence: EventSequence(4),
        update: Update::Task(TaskSnapshot {
            id: task.clone(),
            state: TaskState::Finished {
                result: outcome.clone(),
            },
            progress: None,
        }),
    };
    let client = TestClient::new(
        |request: Request| {
            let request = wire(request);
            assert_eq!(request.command, Command::Report(attempt.clone()));
            Ok(wire(Response {
                id: request.id,
                version: VERSION,
                result: Ok(Reply::Report(CheckReport {
                    attempt: attempt.clone(),
                    stale: true,
                    results: vec![CheckResult {
                        task: task.clone(),
                        name: "build".into(),
                        outcome: outcome.clone(),
                        diagnostics: vec![],
                        log_id: None,
                    }],
                    omitted: 0,
                })),
            }))
        },
        [wire(event.clone())],
    );
    assert_eq!(client.try_event().unwrap(), Some(event));
    assert_eq!(client.try_event().unwrap(), None);
    let response = client
        .request(Request {
            version: VERSION,
            id: RequestId("read-1".into()),
            command: Command::Report(attempt.clone()),
        })
        .unwrap();
    let Reply::Report(report) = response.result.unwrap() else {
        panic!("expected report")
    };
    assert!(report.stale);
    assert_eq!(report.attempt, attempt);
    assert_eq!(
        report.results[0].outcome,
        TaskOutcome::Failed("missing field".into())
    );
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
    let (sender, cancel) = watch::channel(false);
    let mut chunks = Vec::new();
    let result = worker
        .execute(&process(), cancel, &mut |chunk| {
            chunks.push(chunk);
            sender.send_replace(true);
        })
        .unwrap();
    assert_eq!(result, ProcessResult::Cancelled);
    assert_eq!(chunks, [ProcessOutput::Stdout(vec![1])]);
}

#[test]
fn client_rejects_unrelated_response() {
    let client = TestClient::new(
        |_| {
            Ok(Response {
                id: RequestId("other".into()),
                version: VERSION,
                result: Ok(Reply::Subscribed),
            })
        },
        [],
    );
    assert_eq!(
        client.request(Request {
            id: RequestId("mine".into()),
            version: VERSION,
            command: Command::History {
                worktree: "/example".into()
            },
        }),
        Err(ClientError::InvalidResponse)
    );
}
