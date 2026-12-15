//! In-memory scheduling across attempts. A single owner serializes calls to this type.
use std::collections::{BTreeMap, VecDeque};

use crate::contracts::Scheduler;
use sandbox_core::tasks::{
    Attempt, ExecutionPlan, TaskError, TaskId, TaskOutcome, TaskSnapshot, TaskSpec, TaskState,
};

#[derive(Clone)]
enum State {
    Pending,
    Running,
    Done(TaskOutcome),
}
struct Node {
    spec: TaskSpec,
    claims: BTreeMap<String, u32>,
    state: State,
    dependencies: Vec<usize>,
    dependents: Vec<usize>,
}
struct Run {
    attempt: Attempt,
    nodes: Vec<Node>,
}

/// The caller must deliver each blocked decision to TaskManager and call `finish`
/// for every dispatched task, including failures and accepted cancellations.
/// Capacity defaults to one unit for keys omitted from `capacities`.
pub struct GraphScheduler {
    limit: usize,
    capacities: BTreeMap<String, u32>,
    used: BTreeMap<String, u32>,
    running: usize,
    runs: Vec<Run>,
    blocked: VecDeque<(Attempt, TaskId, String)>,
}

impl GraphScheduler {
    pub fn new(limit: usize, capacities: BTreeMap<String, u32>) -> Result<Self, TaskError> {
        if limit == 0 || capacities.values().any(|&v| v == 0) {
            return Err(TaskError::Invalid(
                "Scheduler capacities must be positive".into(),
            ));
        }
        Ok(Self {
            limit,
            capacities,
            used: BTreeMap::new(),
            running: 0,
            runs: Vec::new(),
            blocked: VecDeque::new(),
        })
    }

    /// Drain these decisions before considering an attempt complete.
    pub fn take_blocked(&mut self) -> Option<(Attempt, TaskId, String)> {
        self.blocked.pop_front()
    }

    /// Release a fully terminal graph after its blocked decisions have been delivered.
    /// The caller must enforce attempt uniqueness in its persistent registry.
    pub fn forget_attempt(&mut self, attempt: &Attempt) -> Result<(), TaskError> {
        let index = self
            .runs
            .iter()
            .position(|run| run.attempt == *attempt)
            .ok_or(TaskError::NotFound)?;
        if self.runs[index]
            .nodes
            .iter()
            .any(|node| !matches!(node.state, State::Done(_)))
            || self.blocked.iter().any(|(a, _, _)| a == attempt)
        {
            return Err(TaskError::Conflict(
                "Attempt still has outstanding work or decisions".into(),
            ));
        }
        self.runs.remove(index);
        Ok(())
    }

    fn propagate_blocked(
        run: &mut Run,
        blocked: &mut VecDeque<(Attempt, TaskId, String)>,
        failed: usize,
    ) {
        let mut queue = VecDeque::from([failed]);
        while let Some(index) = queue.pop_front() {
            let node = &run.nodes[index];
            let State::Done(outcome) = &node.state else {
                unreachable!()
            };
            let detail = match outcome {
                TaskOutcome::Failed(reason) => {
                    format!("failed: {}", reason.chars().take(256).collect::<String>())
                }
                TaskOutcome::Blocked(_) => "was blocked".into(),
                TaskOutcome::Skipped(_) => "was skipped".into(),
                TaskOutcome::Cancelled => "was cancelled".into(),
                TaskOutcome::Interrupted => "was interrupted".into(),
                TaskOutcome::Succeeded => continue,
            };
            let reason = format!("Dependency {} {detail}", node.spec.id);
            let dependents = node.dependents.clone();
            for dependent in dependents {
                let node = &mut run.nodes[dependent];
                if matches!(node.state, State::Pending) {
                    node.state = State::Done(TaskOutcome::Blocked(reason.clone()));
                    blocked.push_back((run.attempt.clone(), node.spec.id.clone(), reason.clone()));
                    queue.push_back(dependent);
                }
            }
        }
    }
}

impl Scheduler for GraphScheduler {
    fn enqueue(&mut self, plan: ExecutionPlan) -> Result<(), TaskError> {
        if self.runs.iter().any(|r| r.attempt == plan.attempt) {
            return Err(TaskError::Conflict("Attempt already enqueued".into()));
        }
        let mut ids = BTreeMap::new();
        for (index, task) in plan.tasks.iter().enumerate() {
            if ids.insert(task.id.clone(), index).is_some() {
                return Err(TaskError::Invalid("Duplicate task".into()));
            }
        }
        let mut nodes = Vec::new();
        for spec in plan.tasks {
            if spec.dependencies.iter().any(|d| !ids.contains_key(d)) {
                return Err(TaskError::Invalid(format!(
                    "Unknown dependency of {}",
                    spec.id
                )));
            }
            let mut claims = BTreeMap::<String, u32>::new();
            for claim in &spec.resources {
                let units = claims.entry(claim.key.clone()).or_default();
                *units = units
                    .checked_add(claim.units.get())
                    .ok_or_else(|| TaskError::Invalid("Resource claim overflow".into()))?;
                if *units > self.capacities.get(&claim.key).copied().unwrap_or(1) {
                    return Err(TaskError::Invalid(format!(
                        "Resource claim exceeds capacity: {}",
                        claim.key
                    )));
                }
            }
            nodes.push(Node {
                spec,
                claims,
                state: State::Pending,
                dependencies: Vec::new(),
                dependents: Vec::new(),
            });
        }
        for index in 0..nodes.len() {
            let dependencies: Vec<_> = nodes[index]
                .spec
                .dependencies
                .iter()
                .map(|id| ids[id])
                .collect();
            for &dependency in &dependencies {
                nodes[dependency].dependents.push(index);
            }
            nodes[index].dependencies = dependencies;
        }
        let mut remaining: Vec<_> = nodes.iter().map(|node| node.dependencies.len()).collect();
        let mut ready: VecDeque<_> = remaining
            .iter()
            .enumerate()
            .filter_map(|(i, count)| (*count == 0).then_some(i))
            .collect();
        let mut visited = 0;
        while let Some(index) = ready.pop_front() {
            visited += 1;
            for &dependent in &nodes[index].dependents {
                remaining[dependent] -= 1;
                if remaining[dependent] == 0 {
                    ready.push_back(dependent);
                }
            }
        }
        if visited != nodes.len() {
            return Err(TaskError::Invalid("Dependency cycle".into()));
        }
        self.runs.push(Run {
            attempt: plan.attempt,
            nodes,
        });
        Ok(())
    }

    fn next_ready(&mut self) -> Option<(Attempt, TaskId)> {
        if self.running == self.limit {
            return None;
        }
        for run in &mut self.runs {
            for i in 0..run.nodes.len() {
                let node = &run.nodes[i];
                if !matches!(node.state, State::Pending)
                    || !node
                        .dependencies
                        .iter()
                        .all(|&d| matches!(run.nodes[d].state, State::Done(TaskOutcome::Succeeded)))
                {
                    continue;
                }
                if !node.claims.iter().all(|(key, units)| {
                    self.used.get(key).copied().unwrap_or(0)
                        <= self.capacities.get(key).copied().unwrap_or(1) - units
                }) {
                    continue;
                }
                let node = &mut run.nodes[i];
                for (key, units) in &node.claims {
                    *self.used.entry(key.clone()).or_default() += units;
                }
                node.state = State::Running;
                self.running += 1;
                return Some((run.attempt.clone(), node.spec.id.clone()));
            }
        }
        None
    }

    fn finish(&mut self, attempt: &Attempt, task: &TaskSnapshot) -> Result<(), TaskError> {
        let outcome = match &task.state {
            TaskState::Finished { result } => result.clone(),
            _ => return Err(TaskError::Invalid("Expected terminal task snapshot".into())),
        };
        let run = self
            .runs
            .iter_mut()
            .find(|r| r.attempt == *attempt)
            .ok_or(TaskError::NotFound)?;
        let index = run
            .nodes
            .iter()
            .position(|n| n.spec.id == task.id)
            .ok_or(TaskError::NotFound)?;
        let node = &mut run.nodes[index];
        if !matches!(node.state, State::Running) {
            return Err(TaskError::Conflict("Task was not dispatched".into()));
        }
        for (key, units) in &node.claims {
            let used = self.used.get_mut(key).expect("reserved resource");
            *used -= units;
            if *used == 0 {
                self.used.remove(key);
            }
        }
        self.running -= 1;
        node.state = State::Done(outcome);
        Self::propagate_blocked(run, &mut self.blocked, index);
        Ok(())
    }

    fn cancel_pending(&mut self, attempt: &Attempt) -> Result<(), TaskError> {
        let run = self
            .runs
            .iter_mut()
            .find(|r| r.attempt == *attempt)
            .ok_or(TaskError::NotFound)?;
        for node in &mut run.nodes {
            if matches!(node.state, State::Pending) {
                node.state = State::Done(TaskOutcome::Cancelled);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
