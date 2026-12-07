use std::sync::{Arc, Mutex};
use stoat::{
    app::Stoat,
    git_jobs::{GitJob, GitJobKey, GitLanding, GitWork, enqueue, idle_job},
    test_harness::TestHarness,
    workspace::WorkspaceId,
};

type Log = Arc<Mutex<Vec<String>>>;

/// A job whose work and landing each append their name to `log`.
fn recorded(log: &Log, name: &'static str, key: Option<GitJobKey>) -> GitJob {
    let log = Arc::clone(log);
    GitJob::new("test", key, move |_| {
        Some(Box::new(move || {
            log.lock()
                .expect("log poisoned")
                .push(format!("{name} work"));
            Box::new(move |_: &mut Stoat| {
                log.lock()
                    .expect("log poisoned")
                    .push(format!("{name} landing"));
            }) as GitLanding
        }) as GitWork)
    })
}

#[test]
fn jobs_run_one_at_a_time_in_press_order() {
    let mut h = TestHarness::with_size(80, 24);
    let log = Log::default();

    enqueue(&mut h.stoat, recorded(&log, "first", None));
    let refused = Arc::clone(&log);
    enqueue(
        &mut h.stoat,
        GitJob::new("test", None, move |_| {
            refused.lock().unwrap().push("refused start".to_string());
            None
        }),
    );
    enqueue(&mut h.stoat, recorded(&log, "second", None));
    h.settle();

    assert_eq!(
        *log.lock().unwrap(),
        [
            "first work",
            "first landing",
            "refused start",
            "second work",
            "second landing"
        ]
    );
}

#[test]
fn a_queued_keyed_job_gives_its_place_to_a_later_one() {
    let mut h = TestHarness::with_size(80, 24);
    let log = Log::default();
    let walk = Some(GitJobKey::WalkLanding);

    enqueue(&mut h.stoat, recorded(&log, "running", walk));
    enqueue(&mut h.stoat, recorded(&log, "stale", walk));
    enqueue(&mut h.stoat, recorded(&log, "unkeyed", None));
    enqueue(&mut h.stoat, recorded(&log, "fresh", walk));
    h.settle();

    assert_eq!(
        *log.lock().unwrap(),
        [
            "running work",
            "running landing",
            "fresh work",
            "fresh landing",
            "unkeyed work",
            "unkeyed landing"
        ],
        "the fresh job waits where the stale one did, and the running one lands"
    );
}

#[test]
fn holds_answers_for_running_and_queued_jobs() {
    let mut h = TestHarness::with_size(80, 24);
    let held = |h: &TestHarness| {
        (
            h.stoat.git_jobs.holds(GitJobKey::RebaseStep),
            h.stoat.git_jobs.holds(GitJobKey::WalkLanding),
        )
    };
    let mut seen = Vec::new();

    enqueue(&mut h.stoat, idle_job(Some(GitJobKey::RebaseStep)));
    seen.push(held(&h));
    enqueue(&mut h.stoat, idle_job(Some(GitJobKey::WalkLanding)));
    seen.push(held(&h));
    h.stoat.git_jobs.drop_queued(GitJobKey::WalkLanding);
    seen.push(held(&h));
    h.settle();
    seen.push(held(&h));

    assert_eq!(
        seen,
        [(true, false), (true, true), (true, false), (false, false)]
    );
}

#[test]
fn a_job_starts_and_lands_in_the_workspace_that_queued_it() {
    let mut h = TestHarness::with_size(80, 24);
    let queued_in = h.stoat.active_workspace;
    let other = h.create_workspace();
    let records: Arc<Mutex<Vec<(&'static str, WorkspaceId)>>> = Arc::default();

    enqueue(&mut h.stoat, idle_job(None));
    let job = {
        let records = Arc::clone(&records);
        GitJob::new("test", None, move |stoat| {
            records
                .lock()
                .unwrap()
                .push(("start", stoat.active_workspace));
            Some(Box::new(move || {
                Box::new(move |stoat: &mut Stoat| {
                    records
                        .lock()
                        .unwrap()
                        .push(("landing", stoat.active_workspace));
                }) as GitLanding
            }) as GitWork)
        })
    };
    enqueue(&mut h.stoat, job);
    h.set_active_workspace(other);
    h.settle();

    assert_eq!(
        (records.lock().unwrap().clone(), h.stoat.active_workspace),
        (vec![("start", queued_in), ("landing", queued_in)], other),
        "the job acts on its own workspace and leaves the reader where they went"
    );
}
