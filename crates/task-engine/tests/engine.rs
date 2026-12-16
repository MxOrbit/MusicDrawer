use std::{
    num::NonZeroUsize,
    sync::{
        Arc,
        atomic::{AtomicI64, AtomicUsize, Ordering},
    },
};

use task_engine::{
    Attempt, CancelScope, Claim, Clock, Dependency, Dispatch, Effects, Engine, ExecutionMode,
    Executor, Failure, FailureKind, GraphError, MemoryStore, Report, Requirement, ResourceReason,
    ResourceWait, RetryClass, Status, Terminal, Timestamp, Verification, Wait, Wake, WorkId,
    WorkSpec,
};
use tokio::sync::Barrier;

const START: Timestamp = 100_000;

#[derive(Clone)]
struct TestClock(Arc<AtomicI64>);

impl Clock for TestClock {
    fn now(&self) -> Timestamp {
        self.0.load(Ordering::Relaxed)
    }
}

impl TestClock {
    fn set(&self, time: Timestamp) {
        self.0.store(time, Ordering::Relaxed);
    }
}

type TestEngine = Engine<MemoryStore, TestClock>;

fn setup(slots: usize) -> (MemoryStore, TestClock, TestEngine) {
    let store = MemoryStore::default();
    let clock = TestClock(Arc::new(AtomicI64::new(START)));
    let engine = Engine::new(
        store.clone(),
        clock.clone(),
        NonZeroUsize::new(slots).unwrap(),
    );
    (store, clock, engine)
}

fn work(step: &str, item: &str) -> WorkSpec {
    WorkSpec {
        id: WorkId {
            run: "run".into(),
            step: step.into(),
            stage: "stage".into(),
            item: item.into(),
        },
        input_version: "frozen-version".into(),
        dependencies: Vec::new(),
        discovery_deadline: None,
    }
}

fn after(spec: &WorkSpec, requirement: Requirement) -> Dependency {
    Dependency {
        predecessor: spec.id.clone(),
        requirement,
    }
}

async fn claim(engine: &TestEngine, id: &WorkId) -> Claim {
    let Dispatch::Claimed(claim) = engine.claim_next().await.unwrap() else {
        panic!("expected a claim for {id:?}");
    };
    assert_eq!(claim.id(), id);
    assert_eq!(claim.input_version(), "frozen-version");
    claim
}

async fn idle(engine: &TestEngine, expected: Option<Timestamp>) {
    match engine.claim_next().await.unwrap() {
        Dispatch::Idle { next_wake_at } => assert_eq!(next_wake_at, expected),
        Dispatch::Claimed(claim) => panic!("unexpected claim {claim:?}"),
    }
}

struct TestExecutor {
    result: Attempt,
    verification: Option<Verification>,
    verifies: AtomicUsize,
}

impl TestExecutor {
    fn returns(result: Attempt) -> Self {
        Self {
            result,
            verification: None,
            verifies: AtomicUsize::new(0),
        }
    }
}

impl Executor for TestExecutor {
    async fn execute(&self, _: &Claim) -> Attempt {
        self.result.clone()
    }

    async fn verify(&self, _: &Claim, _: &Failure) -> Verification {
        self.verifies.fetch_add(1, Ordering::Relaxed);
        self.verification.clone().expect("unexpected verification")
    }
}

fn failure(kind: FailureKind, effects: Effects) -> Attempt {
    Attempt::Failed {
        failure: Failure {
            kind,
            detail: "synthetic fault".into(),
        },
        effects,
    }
}

async fn complete(engine: &TestEngine, claim: Claim, result: Attempt) -> Report {
    let report = engine.execute(claim, &TestExecutor::returns(result)).await;
    assert!(engine.complete(&report).await.unwrap());
    report
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_reports_and_claims_advance_each_successor_once() {
    let (store, _, engine) = setup(2);
    let engine = Arc::new(engine);
    let predecessor = work("first", "unit");
    let mut successor = work("second", "unit");
    successor
        .dependencies
        .push(after(&predecessor, Requirement::Completion));
    store
        .submit(vec![successor.clone(), predecessor.clone()])
        .unwrap();
    let first = claim(&engine, &predecessor.id).await;
    idle(&engine, None).await;

    let report = Arc::new(
        engine
            .execute(first, &TestExecutor::returns(Attempt::Succeeded))
            .await,
    );
    let barrier = Arc::new(Barrier::new(2));
    let finish = || {
        let (engine, report, barrier) = (engine.clone(), report.clone(), barrier.clone());
        tokio::spawn(async move {
            barrier.wait().await;
            engine.complete(&report).await.unwrap()
        })
    };
    let (first, second) = tokio::join!(finish(), finish());
    assert_ne!(first.unwrap(), second.unwrap());

    let take = || {
        let (engine, barrier) = (engine.clone(), barrier.clone());
        tokio::spawn(async move {
            barrier.wait().await;
            engine.claim_next().await.unwrap()
        })
    };
    let (first, second) = tokio::join!(take(), take());
    let mut claims =
        [first.unwrap(), second.unwrap()]
            .into_iter()
            .filter_map(|result| match result {
                Dispatch::Claimed(claim) => Some(claim),
                Dispatch::Idle { .. } => None,
            });
    let next = claims.next().unwrap();
    assert_eq!(next.id(), &successor.id);
    assert!(claims.next().is_none());
    complete(&engine, next, Attempt::Succeeded).await;
    idle(&engine, None).await;
}

#[tokio::test]
async fn discovered_dependencies_hold_dispatch_and_reject_invalid_graph_changes_atomically() {
    let (store, clock, engine) = setup(2);
    let mut decision = work("archive", "winner");
    decision.discovery_deadline = Some(START + 500);
    let comparison = work("archive", "comparison");
    let unknown = work("archive", "unknown");
    let mut invalid = comparison.clone();
    invalid
        .dependencies
        .push(after(&unknown, Requirement::Success));
    assert_eq!(
        store.submit(vec![decision.clone(), invalid]),
        Err(GraphError::Missing(unknown.id))
    );
    assert!(store.get(&decision.id).is_none());
    let mut inverse = comparison.clone();
    inverse
        .dependencies
        .push(after(&decision, Requirement::Success));
    store.submit(vec![decision.clone(), inverse]).unwrap();
    assert!(matches!(
        store.extend_dependencies(
            &decision.id,
            vec![after(&comparison, Requirement::Success)],
            true,
            START
        ),
        Err(GraphError::Cycle(_))
    ));
    idle(&engine, decision.discovery_deadline).await;

    let evidence = work("archive", "evidence");
    store.submit(vec![evidence.clone()]).unwrap();
    store
        .extend_dependencies(
            &decision.id,
            vec![after(&evidence, Requirement::Success)],
            false,
            START,
        )
        .unwrap();
    let input = claim(&engine, &evidence.id).await;
    complete(&engine, input, Attempt::Succeeded).await;
    idle(&engine, decision.discovery_deadline).await;
    store
        .extend_dependencies(&decision.id, Vec::new(), true, START)
        .unwrap();
    let winner = claim(&engine, &decision.id).await;
    complete(&engine, winner, Attempt::Succeeded).await;
    assert!(matches!(
        store.extend_dependencies(&decision.id, Vec::new(), true, START),
        Err(GraphError::DiscoveryClosed(_))
    ));

    let mut unsealed = work("archive", "unsealed");
    unsealed.discovery_deadline = Some(START + 600);
    store.submit(vec![unsealed.clone()]).unwrap();
    clock.set(START + 600);
    let child = claim(&engine, &comparison.id).await;
    complete(&engine, child, Attempt::Succeeded).await;
    idle(&engine, None).await;
    assert_eq!(
        store.get(&unsealed.id).unwrap().status(),
        &Status::Finished(Terminal::DiscoveryTimedOut)
    );
}

#[tokio::test]
async fn ordinary_failure_blocks_only_work_requiring_its_success() {
    let (store, _, engine) = setup(1);
    let conflict = work("archive", "conflict");
    let mut decision = work("archive", "decision");
    decision
        .dependencies
        .push(after(&conflict, Requirement::Success));
    let mut publish = work("archive", "publish");
    publish
        .dependencies
        .push(after(&decision, Requirement::Success));
    let mut next_step = work("later", "scan");
    next_step
        .dependencies
        .push(after(&publish, Requirement::Completion));
    let unrelated = work("archive", "other-group");
    store
        .submit(vec![
            publish.clone(),
            decision.clone(),
            conflict.clone(),
            unrelated.clone(),
            next_step.clone(),
        ])
        .unwrap();

    let bad = claim(&engine, &conflict.id).await;
    complete(&engine, bad, failure(FailureKind::Permanent, Effects::None)).await;
    let independent = claim(&engine, &unrelated.id).await;
    complete(&engine, independent, Attempt::Succeeded).await;
    let later = claim(&engine, &next_step.id).await;
    complete(&engine, later, Attempt::Succeeded).await;
    idle(&engine, None).await;
    for blocked in [decision, publish] {
        assert_eq!(
            store.get(&blocked.id).unwrap().status(),
            &Status::Finished(Terminal::Blocked {
                by: conflict.id.clone(),
                interrupted: false,
            })
        );
    }
    assert_eq!(store.get(&conflict.id).unwrap().retry_budget().total(), 0);
}

#[tokio::test]
async fn retry_after_releases_the_slot_preserves_the_deadline_and_can_be_cancelled() {
    let (store, clock, engine) = setup(1);
    let remote = work("metadata", "waiting");
    let unrelated = work("scan", "local");
    store
        .submit(vec![remote.clone(), unrelated.clone()])
        .unwrap();
    let deadline = START + 86_400_000;
    let wait = ResourceWait {
        reason: ResourceReason::RateLimited("metadata-provider".into()),
        wake: Wake::At(deadline),
    };
    let first = claim(&engine, &remote.id).await;
    complete(&engine, first, Attempt::Wait(wait.clone())).await;
    let independent = claim(&engine, &unrelated.id).await;
    complete(&engine, independent, Attempt::Succeeded).await;
    assert_eq!(
        store.get(&remote.id).unwrap().status(),
        &Status::Waiting(Wait::Resource(wait))
    );
    assert_eq!(store.get(&remote.id).unwrap().retry_budget().total(), 0);
    clock.set(deadline - 1);
    idle(&engine, Some(deadline)).await;
    assert!(
        engine
            .cancel(&CancelScope::Work(remote.id.clone()))
            .await
            .unwrap()
            .is_empty()
    );
    clock.set(deadline);
    idle(&engine, None).await;
    assert_eq!(store.get(&remote.id).unwrap().status(), &Status::Cancelled);
}

#[tokio::test]
async fn resource_signal_between_probe_and_commit_is_observed_and_silent_resources_expire() {
    let (store, clock, engine) = setup(1);
    let waiting = work("archive", "waiting");
    store.submit(vec![waiting.clone()]).unwrap();
    let first = claim(&engine, &waiting.id).await;
    let reason = ResourceReason::Contention("destination".into());
    let wait = |observed| {
        Attempt::Wait(ResourceWait {
            reason: reason.clone(),
            wake: Wake::Signal {
                key: "destination".into(),
                observed,
                deadline: Some(START + 500),
            },
        })
    };
    let observed = store.signal_version("destination");
    store.signal("destination");
    complete(&engine, first, wait(observed)).await;
    let second = claim(&engine, &waiting.id).await;
    complete(&engine, second, wait(store.signal_version("destination"))).await;
    idle(&engine, Some(START + 500)).await;
    clock.set(START + 500);
    idle(&engine, None).await;
    assert_eq!(
        store.get(&waiting.id).unwrap().status(),
        &Status::Finished(Terminal::ResourceTimedOut(reason))
    );
}

#[tokio::test]
async fn a_resource_woken_before_commit_shares_its_slot_with_ready_work_after_reopen() {
    let (store, clock, engine) = setup(1);
    let waiting = work("archive", "waiting");
    let ready = work("archive", "ready");
    store.submit(vec![waiting.clone(), ready.clone()]).unwrap();
    let first = claim(&engine, &waiting.id).await;
    let observed = store.signal_version("destination");
    store.signal("destination");
    complete(
        &engine,
        first,
        Attempt::Wait(ResourceWait {
            reason: ResourceReason::Contention("destination".into()),
            wake: Wake::Signal {
                key: "destination".into(),
                observed,
                deadline: None,
            },
        }),
    )
    .await;

    let state = serde_json::to_vec(&store.snapshot()).unwrap();
    let store = MemoryStore::restore(serde_json::from_slice(&state).unwrap()).unwrap();
    let engine = Engine::new(store, clock, NonZeroUsize::new(1).unwrap());
    let independent = claim(&engine, &ready.id).await;
    complete(&engine, independent, Attempt::Succeeded).await;
    let resumed = claim(&engine, &waiting.id).await;
    complete(&engine, resumed, Attempt::Succeeded).await;
    idle(&engine, None).await;
}

#[tokio::test]
async fn continuous_submissions_cannot_postpone_a_woken_resources_turn() {
    let (store, _, engine) = setup(1);
    let waiting = work("archive", "waiting");
    let first_ready = work("scan", "first");
    let second_ready = work("scan", "second");
    store
        .submit(vec![
            waiting.clone(),
            first_ready.clone(),
            second_ready.clone(),
        ])
        .unwrap();
    let first = claim(&engine, &waiting.id).await;
    let observed = store.signal_version("destination");
    complete(
        &engine,
        first,
        Attempt::Wait(ResourceWait {
            reason: ResourceReason::Contention("destination".into()),
            wake: Wake::Signal {
                key: "destination".into(),
                observed,
                deadline: None,
            },
        }),
    )
    .await;
    store.signal("destination");

    for ready in [first_ready, second_ready] {
        let active = claim(&engine, &ready.id).await;
        store
            .submit(vec![work("scan", &format!("new-after-{}", ready.id.item))])
            .unwrap();
        complete(&engine, active, Attempt::Succeeded).await;
    }
    let resumed = claim(&engine, &waiting.id).await;
    assert_eq!(resumed.generation(), 2);
    complete(&engine, resumed, Attempt::Succeeded).await;
}

#[tokio::test]
async fn resource_deadline_still_wakes_dispatch_after_signal_while_the_slot_is_busy() {
    let (store, clock, engine) = setup(1);
    let waiting = work("archive", "waiting");
    let other = work("archive", "other");
    store.submit(vec![waiting.clone(), other.clone()]).unwrap();
    let first = claim(&engine, &waiting.id).await;
    let deadline = START + 500;
    let reason = ResourceReason::Contention("destination".into());
    complete(
        &engine,
        first,
        Attempt::Wait(ResourceWait {
            reason: reason.clone(),
            wake: Wake::Signal {
                key: "destination".into(),
                observed: store.signal_version("destination"),
                deadline: Some(deadline),
            },
        }),
    )
    .await;

    let active = claim(&engine, &other.id).await;
    store.signal("destination");
    idle(&engine, Some(deadline)).await;
    clock.set(deadline);
    idle(&engine, None).await;
    assert_eq!(
        store.get(&waiting.id).unwrap().status(),
        &Status::Finished(Terminal::ResourceTimedOut(reason))
    );
    complete(&engine, active, Attempt::Succeeded).await;
    idle(&engine, None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn persisted_retry_keeps_its_budget_and_old_receipt_cannot_complete_a_new_claim() {
    use RetryClass::{DatabaseConnection, FileChanged, FileIo, Network, Upstream};

    let (store, clock, engine) = setup(2);
    let failing = work("archive", "transient");
    store.submit(vec![failing.clone()]).unwrap();
    let first = claim(&engine, &failing.id).await;
    let old = complete(
        &engine,
        first,
        failure(FailureKind::Retry(FileChanged), Effects::None),
    )
    .await;
    let saved = serde_json::to_vec(&store.snapshot()).unwrap();
    drop(engine);
    drop(store);

    let store = MemoryStore::restore(serde_json::from_slice(&saved).unwrap()).unwrap();
    let engine = Engine::new(store.clone(), clock.clone(), NonZeroUsize::new(2).unwrap());
    let pending = store.get(&failing.id).unwrap();
    let due = pending.last_retry().unwrap().not_before;
    assert!((START + 1_000..=START + 1_100).contains(&due));
    assert_eq!(pending.retry_budget().used(FileChanged), 1);
    clock.set(due - 1);
    idle(&engine, Some(due)).await;
    clock.set(due);
    let mut running = claim(&engine, &failing.id).await;
    assert_eq!(running.generation(), 2);
    assert_eq!(running.mode(), ExecutionMode::Revalidate);
    assert!(!engine.complete(&old).await.unwrap());

    for (index, class) in [DatabaseConnection, Network, FileIo, Upstream]
        .into_iter()
        .enumerate()
    {
        complete(
            &engine,
            running,
            failure(FailureKind::Retry(class), Effects::None),
        )
        .await;
        let retry = store.get(&failing.id).unwrap();
        assert_eq!(usize::from(retry.retry_budget().total()), index + 2);
        let due = retry.last_retry().unwrap().not_before;
        idle(&engine, Some(due)).await;
        clock.set(due);
        running = claim(&engine, &failing.id).await;
        assert_eq!(running.mode(), ExecutionMode::Revalidate);
    }
    complete(
        &engine,
        running,
        failure(FailureKind::Retry(Network), Effects::None),
    )
    .await;
    clock.set(clock.now() + 300_000);
    idle(&engine, None).await;
    assert!(matches!(
        store.get(&failing.id).unwrap().status(),
        Status::Finished(Terminal::RetryExhausted(_))
    ));
}

#[tokio::test]
async fn unknown_failures_use_readback_and_ambiguous_mutations_need_review() {
    let (store, clock, engine) = setup(1);
    for (item, verification) in [
        ("applied", Verification::Applied),
        (
            "unknown-state",
            Verification::Uncertain("receipt cannot be read".into()),
        ),
        ("untouched", Verification::Unchanged),
    ] {
        let unit = work("archive", item);
        store.submit(vec![unit.clone()]).unwrap();
        let executor = TestExecutor {
            verification: Some(verification.clone()),
            ..TestExecutor::returns(failure(
                FailureKind::Retry(RetryClass::Unknown),
                Effects::None,
            ))
        };
        let first = claim(&engine, &unit.id).await;
        let report = engine.execute(first, &executor).await;
        assert!(engine.complete(&report).await.unwrap());
        assert!(!engine.complete(&report).await.unwrap());
        assert_eq!(executor.verifies.load(Ordering::Relaxed), 1);
        let pending = store.get(&unit.id).unwrap();
        match verification {
            Verification::Applied => {
                assert_eq!(pending.status(), &Status::Finished(Terminal::Succeeded))
            }
            Verification::Uncertain(_) => assert!(matches!(
                pending.status(),
                Status::Finished(Terminal::NeedsReview { .. })
            )),
            Verification::Unchanged => {
                let due = pending.last_retry().unwrap().not_before;
                assert_eq!(pending.retry_budget().used(RetryClass::Unknown), 1);
                clock.set(due);
                let second = claim(&engine, &unit.id).await;
                let report = engine.execute(second, &executor).await;
                assert!(engine.complete(&report).await.unwrap());
                assert!(matches!(
                    store.get(&unit.id).unwrap().status(),
                    Status::Finished(Terminal::RetryExhausted(_))
                ));
            }
        }
        idle(&engine, None).await;
    }
}

#[tokio::test]
async fn verified_publication_releases_successors_after_a_permanent_acknowledgement_error() {
    let (store, _, engine) = setup(1);
    let publication = work("archive", "publish");
    let mut cleanup = work("archive", "cleanup");
    cleanup
        .dependencies
        .push(after(&publication, Requirement::Success));
    store
        .submit(vec![publication.clone(), cleanup.clone()])
        .unwrap();
    let active = claim(&engine, &publication.id).await;
    let executor = TestExecutor {
        verification: Some(Verification::Applied),
        ..TestExecutor::returns(failure(FailureKind::Permanent, Effects::Uncertain))
    };
    let report = engine.execute(active, &executor).await;
    assert!(engine.complete(&report).await.unwrap());
    assert_eq!(executor.verifies.load(Ordering::Relaxed), 1);
    assert_eq!(
        store.get(&publication.id).unwrap().status(),
        &Status::Finished(Terminal::Succeeded)
    );
    claim(&engine, &cleanup.id).await;
}

#[tokio::test]
async fn cancellation_drains_running_work_and_preserves_already_confirmed_results() {
    let (store, _, engine) = setup(1);
    let mutation = work("archive", "mutation");
    let downstream = work("cleanup", "downstream");
    store
        .submit(vec![mutation.clone(), downstream.clone()])
        .unwrap();
    let active = claim(&engine, &mutation.id).await;
    let scope = CancelScope::Run(mutation.id.run.clone());
    assert_eq!(
        engine.cancel(&scope).await.unwrap(),
        vec![mutation.id.clone()]
    );
    assert!(matches!(
        store.get(&mutation.id).unwrap().status(),
        Status::Running {
            cancel_requested: true,
            ..
        }
    ));
    assert_eq!(
        store.get(&downstream.id).unwrap().status(),
        &Status::Cancelled
    );
    let mut independent = work("scan", "independent");
    independent.id.run = "other-run".into();
    store.submit(vec![independent.clone()]).unwrap();
    idle(&engine, None).await;
    complete(&engine, active, Attempt::Succeeded).await;
    assert_eq!(
        store.get(&mutation.id).unwrap().status(),
        &Status::Finished(Terminal::Succeeded)
    );
    assert!(matches!(
        store.submit(vec![work("archive", "late")]),
        Err(GraphError::CancelledScope(_))
    ));
    claim(&engine, &independent.id).await;
}

#[tokio::test]
async fn panic_after_writing_records_manual_review_without_requeue() {
    struct PanickingWorker(AtomicUsize);
    impl Executor for PanickingWorker {
        async fn execute(&self, _: &Claim) -> Attempt {
            self.0.fetch_add(1, Ordering::Relaxed);
            tokio::task::yield_now().await;
            panic!("synthetic panic");
        }
        async fn verify(&self, _: &Claim, _: &Failure) -> Verification {
            unreachable!()
        }
    }

    let (store, clock, engine) = setup(1);
    let crashing = work("archive", "panics");
    let corrupt = work("archive", "corrupt");
    let mut decision = work("archive", "decision");
    decision.dependencies = vec![
        after(&corrupt, Requirement::Success),
        after(&crashing, Requirement::Success),
    ];
    let mut next = work("next-step", "file");
    next.dependencies
        .push(after(&decision, Requirement::Completion));
    store
        .submit(vec![
            corrupt.clone(),
            decision.clone(),
            next.clone(),
            crashing.clone(),
        ])
        .unwrap();
    let first = claim(&engine, &corrupt.id).await;
    complete(
        &engine,
        first,
        failure(FailureKind::Permanent, Effects::None),
    )
    .await;
    let active = claim(&engine, &crashing.id).await;
    idle(&engine, None).await;
    assert_eq!(store.get(&decision.id).unwrap().status(), &Status::Pending);
    let worker = PanickingWorker(AtomicUsize::new(0));
    let report = engine.execute(active, &worker).await;
    assert!(engine.complete(&report).await.unwrap());
    clock.set(START + 300_000);
    idle(&engine, None).await;
    let stopped = store.get(&crashing.id).unwrap();
    assert!(
        matches!(stopped.status(), Status::Finished(Terminal::NeedsReview { failure: Failure { kind: FailureKind::Panic, detail }, .. }) if detail.contains("synthetic panic"))
    );
    assert_eq!(stopped.retry_budget().total(), 0);
    assert_eq!(worker.0.load(Ordering::Relaxed), 1);
    for blocked in [decision, next] {
        assert_eq!(
            store.get(&blocked.id).unwrap().status(),
            &Status::Finished(Terminal::Blocked {
                by: crashing.id.clone(),
                interrupted: true,
            })
        );
    }
}
