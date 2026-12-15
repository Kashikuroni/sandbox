use super::*;
use sandbox_core::tasks::{AttemptId, ResourceClaim, RunId};
use std::num::NonZeroU32;

fn id(s: &str) -> TaskId {
    s.to_string().try_into().unwrap()
}
fn attempt(s: &str) -> Attempt {
    Attempt {
        run: RunId::try_from(s.to_string()).unwrap(),
        id: AttemptId::try_from("attempt".to_string()).unwrap(),
    }
}
fn task(name: &str, deps: &[&str], resources: &[&str]) -> TaskSpec {
    TaskSpec {
        id: id(name),
        name: name.into(),
        dependencies: deps.iter().map(|d| id(d)).collect(),
        resources: resources
            .iter()
            .map(|r| ResourceClaim {
                key: (*r).into(),
                units: NonZeroU32::new(1).unwrap(),
            })
            .collect(),
    }
}
fn plan(a: &Attempt, tasks: Vec<TaskSpec>) -> ExecutionPlan {
    ExecutionPlan {
        attempt: a.clone(),
        tasks,
    }
}
fn complete(s: &mut GraphScheduler, a: &Attempt, task: &str, result: TaskOutcome) {
    s.finish(
        a,
        &TaskSnapshot {
            id: id(task),
            name: task.into(),
            started_at_ms: None,
            finished_at_ms: None,
            state: TaskState::Finished { result },
            progress: None,
        },
    )
    .unwrap();
}

#[test]
fn shared_target_and_global_limit_across_worktrees() {
    let (a, b) = (attempt("a"), attempt("b"));
    let mut s = GraphScheduler::new(2, BTreeMap::new()).unwrap();
    s.enqueue(plan(
        &a,
        vec![
            task("build-a", &[], &["target:shared", "worktree:a"]),
            task("other-a", &[], &[]),
        ],
    ))
    .unwrap();
    s.enqueue(plan(
        &b,
        vec![
            task("build-b", &[], &["target:shared", "worktree:b"]),
            task("other-b", &[], &[]),
        ],
    ))
    .unwrap();
    assert_eq!(s.next_ready(), Some((a.clone(), id("build-a"))));
    assert_eq!(s.next_ready(), Some((a.clone(), id("other-a"))));
    assert_eq!(s.next_ready(), None);
    complete(&mut s, &a, "other-a", TaskOutcome::Succeeded);
    assert_eq!(s.next_ready(), Some((b.clone(), id("other-b"))));
    complete(
        &mut s,
        &a,
        "build-a",
        TaskOutcome::Failed("compiler".into()),
    );
    assert_eq!(s.next_ready(), Some((b.clone(), id("build-b"))));
    complete(&mut s, &b, "build-b", TaskOutcome::Cancelled);
    complete(&mut s, &b, "other-b", TaskOutcome::Succeeded);
}

#[test]
fn cancellation_in_queue_and_running_release() {
    let (a, b) = (attempt("a"), attempt("b"));
    let mut s = GraphScheduler::new(1, BTreeMap::new()).unwrap();
    s.enqueue(plan(
        &a,
        vec![task("running", &[], &["target"]), task("queued", &[], &[])],
    ))
    .unwrap();
    s.enqueue(plan(&b, vec![task("next", &[], &["target"])]))
        .unwrap();
    assert_eq!(s.next_ready(), Some((a.clone(), id("running"))));
    s.cancel_pending(&a).unwrap();
    assert_eq!(s.next_ready(), None);
    complete(&mut s, &a, "running", TaskOutcome::Cancelled);
    assert_eq!(s.next_ready(), Some((b, id("next"))));
}

#[test]
fn failure_blocks_transitive_dependents_and_independent_runs() {
    let a = attempt("a");
    let mut s = GraphScheduler::new(2, BTreeMap::new()).unwrap();
    s.enqueue(plan(
        &a,
        vec![
            task("root", &[], &[]),
            task("child", &["root"], &[]),
            task("grandchild", &["child"], &[]),
            task("independent", &[], &[]),
        ],
    ))
    .unwrap();
    assert_eq!(s.next_ready(), Some((a.clone(), id("root"))));
    complete(&mut s, &a, "root", TaskOutcome::Failed("bad".into()));
    let (_, child, reason) = s.take_blocked().unwrap();
    assert_eq!(child, id("child"));
    assert!(reason.contains("root") && reason.contains("bad"));
    let (_, child, reason) = s.take_blocked().unwrap();
    assert_eq!(child, id("grandchild"));
    assert!(reason.contains("child"));
    assert_eq!(s.next_ready(), Some((a, id("independent"))));
}

#[test]
fn rejects_cycles_and_invalid_capacity_before_dispatch() {
    let a = attempt("a");
    let mut s = GraphScheduler::new(1, BTreeMap::new()).unwrap();
    assert!(
        s.enqueue(plan(
            &a,
            vec![task("one", &["two"], &[]), task("two", &["one"], &[])]
        ))
        .is_err()
    );
    assert!(
        s.enqueue(plan(&a, vec![task("one", &[], &["target", "target"])]))
            .is_err()
    );
    assert_eq!(s.next_ready(), None);
}

#[test]
fn deep_blocked_chain_stays_bounded_and_can_be_forgotten() {
    let a = attempt("deep");
    let mut tasks = vec![task("t0", &[], &[])];
    for i in 1..100 {
        let name = format!("t{i}");
        let dep = format!("t{}", i - 1);
        tasks.push(task(&name, &[&dep], &[]));
    }
    let mut s = GraphScheduler::new(1, BTreeMap::new()).unwrap();
    s.enqueue(plan(&a, tasks)).unwrap();
    assert_eq!(s.next_ready(), Some((a.clone(), id("t0"))));
    complete(&mut s, &a, "t0", TaskOutcome::Failed("x".repeat(10000)));
    assert!(s.forget_attempt(&a).is_err());
    let mut count = 0;
    while let Some((_, _, reason)) = s.take_blocked() {
        assert!(reason.len() < 400);
        count += 1;
    }
    assert_eq!(count, 99);
    s.forget_attempt(&a).unwrap();
    assert!(matches!(s.cancel_pending(&a), Err(TaskError::NotFound)));
}

#[test]
fn capacities_are_reserved_atomically_and_terminal_state_is_required() {
    let a = attempt("capacity");
    let mut s = GraphScheduler::new(3, BTreeMap::from([("cpu".into(), 2)])).unwrap();
    s.enqueue(plan(
        &a,
        vec![
            task("one", &[], &["cpu", "target"]),
            task("two", &[], &["cpu", "target"]),
            task("three", &[], &["cpu"]),
        ],
    ))
    .unwrap();
    assert_eq!(s.next_ready(), Some((a.clone(), id("one"))));
    assert_eq!(s.next_ready(), Some((a.clone(), id("three"))));
    assert_eq!(s.next_ready(), None);
    complete(&mut s, &a, "one", TaskOutcome::Succeeded);
    assert_eq!(s.next_ready(), Some((a.clone(), id("two"))));
    assert!(matches!(
        s.finish(
            &a,
            &TaskSnapshot {
                id: id("one"),
                name: String::new(),
                started_at_ms: None,
                finished_at_ms: None,
                state: TaskState::Finished {
                    result: TaskOutcome::Succeeded
                },
                progress: None
            }
        ),
        Err(TaskError::Conflict(_))
    ));
}
