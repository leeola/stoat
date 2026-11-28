//! The one queue every git write the run loop starts goes through.
//!
//! A git write on the blocking pool does not hold the frame, but two writes on
//! the pool race. If an amend runs while a walk checkout moves HEAD, the amend
//! goes to the wrong commit. So every write the loop starts waits its turn
//! here, one job at a time in press order.
//!
//! A job has three parts. Its start runs on the loop after every earlier job
//! lands, so it reads the state those jobs left. Its work runs on the blocking
//! pool. Its landing runs on the loop in [`pump`].

use crate::app::Stoat;
use std::{
    collections::VecDeque,
    sync::mpsc::{self, TryRecvError},
    time::Instant,
};
use stoat_scheduler::Task;

/// The change to the editor that a job's work hands back when the write is
/// done.
pub type GitLanding = Box<dyn FnOnce(&mut Stoat) + Send>;

/// A job's git work, which runs on the blocking pool.
pub type GitWork = Box<dyn FnOnce() -> GitLanding + Send>;

/// A job's start, which runs on the loop and returns `None` to refuse.
type GitStart = Box<dyn FnOnce(&mut Stoat) -> Option<GitWork>>;

/// One git write the loop started.
pub struct GitJob {
    label: &'static str,
    key: Option<GitJobKey>,
    start: GitStart,
}

impl GitJob {
    /// A job whose `start` runs on the loop after every earlier job lands.
    ///
    /// `start` returns `None` to refuse, and the queue moves on to the next
    /// job. A job with a `key` takes the place of a queued job with the same
    /// key, since the later press makes the earlier one stale.
    ///
    /// `label` names the write in the session log. When the job lands, the log
    /// gets one line with the label, the time the job waited in the queue, and
    /// the time its work ran.
    pub fn new(
        label: &'static str,
        key: Option<GitJobKey>,
        start: impl FnOnce(&mut Stoat) -> Option<GitWork> + 'static,
    ) -> Self {
        Self {
            label,
            key,
            start: Box::new(start),
        }
    }
}

/// The kinds of job a later press makes stale while it waits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GitJobKey {
    /// A review-walk step or a rebase edit-pause checkout. The later one names
    /// where the reader stands now.
    WalkLanding,
    /// A rebase step. The later one reads the state every earlier step left.
    RebaseStep,
}

/// The git writes the loop started, held in press order until each one lands.
#[derive(Default)]
pub struct GitJobs {
    queue: VecDeque<QueuedGitJob>,
    running: Option<RunningGitJob>,
}

impl GitJobs {
    /// Whether a job with `key` runs or waits in the queue.
    pub fn holds(&self, key: GitJobKey) -> bool {
        self.running
            .as_ref()
            .is_some_and(|job| job.key == Some(key))
            || self.queue.iter().any(|queued| queued.job.key == Some(key))
    }

    /// Drop every queued job with `key`. A running one still lands.
    pub fn drop_queued(&mut self, key: GitJobKey) {
        self.queue.retain(|queued| queued.job.key != Some(key));
    }
}

/// A job that waits in the queue for its turn.
struct QueuedGitJob {
    job: GitJob,
    /// When the job entered the queue, which starts its wait.
    queued: Instant,
}

/// The job whose work is out on the pool.
struct RunningGitJob {
    label: &'static str,
    key: Option<GitJobKey>,
    queued: Instant,
    /// When the work went out to the pool, which ends the job's wait in the
    /// queue.
    started: Instant,
    rx: mpsc::Receiver<GitLanding>,
    _task: Task<()>,
}

/// Queue `job` behind every git write the loop started before it.
///
/// A keyed job overwrites the first queued job with the same key in place, and
/// any other job goes to the back.
///
/// The job starts and lands in the workspace active at this call, even after
/// the reader goes to another workspace. If that workspace closes before the
/// job starts, the job does nothing. If it closes while the work runs, the git
/// write completes and the landing does nothing.
pub fn enqueue(stoat: &mut Stoat, job: GitJob) {
    let workspace = stoat.active_workspace;
    let GitJob { label, key, start } = job;
    let job = GitJob::new(label, key, move |stoat: &mut Stoat| {
        let work = stoat.in_workspace(workspace, start).flatten()?;
        Some(Box::new(move || {
            let landing = work();
            Box::new(move |stoat: &mut Stoat| {
                stoat.in_workspace(workspace, landing);
            }) as GitLanding
        }) as GitWork)
    });
    let job = QueuedGitJob {
        job,
        queued: stoat.executor.now(),
    };

    let queue = &mut stoat.git_jobs.queue;
    match key.and_then(|key| queue.iter_mut().find(|queued| queued.job.key == Some(key))) {
        Some(queued) => {
            *queued = job;
            tracing::debug!(target: "stoat::git", label, ?key, "git job replaced a queued job");
        },
        None => {
            queue.push_back(job);
            tracing::debug!(
                target: "stoat::git",
                label,
                ?key,
                queued = queue.len(),
                "git job queued"
            );
        },
    }
    if stoat.git_jobs.running.is_none() {
        start_next(stoat);
    }
}

/// Land the running job when its work is done, and start the next one.
///
/// Returns whether anything moved, which is what [`Stoat::drive_pumps`] reads
/// to decide whether another pass is worth making. Work that panicked lands
/// nothing, and the queue moves on.
pub(crate) fn pump(stoat: &mut Stoat) -> bool {
    let Some(running) = &stoat.git_jobs.running else {
        return false;
    };
    let landing = match running.rx.try_recv() {
        Ok(landing) => Some(landing),
        Err(TryRecvError::Empty) => return false,
        Err(TryRecvError::Disconnected) => None,
    };
    tracing::info!(
        target: "stoat::git",
        label = running.label,
        queued_ms = running.started.duration_since(running.queued).as_millis() as u64,
        work_ms = stoat.executor.now().duration_since(running.started).as_millis() as u64,
        "git job landed"
    );

    // The job's work is done, so the slot clears before its landing runs. A job
    // the landing queues then starts at once, before the landing returns.
    stoat.git_jobs.running = None;
    if let Some(landing) = landing {
        landing(stoat);
    }
    start_next(stoat);
    true
}

/// Start queued jobs until one hands work to the pool or the queue is empty.
fn start_next(stoat: &mut Stoat) {
    while stoat.git_jobs.running.is_none() {
        let Some(QueuedGitJob { job, queued }) = stoat.git_jobs.queue.pop_front() else {
            return;
        };
        let Some(work) = (job.start)(stoat) else {
            continue;
        };

        let (tx, rx) = mpsc::channel();
        let redraw = stoat.redraw_notify.clone();
        let task = stoat.executor.spawn_blocking(move || {
            let _ = tx.send(work());
            redraw.notify_one();
        });
        // A job queued from inside a start starts at once, since the slot is
        // still empty. This job then overwrites it, and its landing never runs.
        debug_assert!(
            stoat.git_jobs.running.is_none(),
            "a git job's start queued another job"
        );
        stoat.git_jobs.running = Some(RunningGitJob {
            label: job.label,
            key: job.key,
            queued,
            started: stoat.executor.now(),
            rx,
            _task: task,
        });
    }
}

/// A job whose work and landing do nothing, for a test that holds later jobs
/// behind a running one.
#[cfg(any(test, feature = "test-support"))]
pub fn idle_job(key: Option<GitJobKey>) -> GitJob {
    GitJob::new("test", key, |_| {
        Some(Box::new(|| Box::new(|_: &mut Stoat| {}) as GitLanding) as GitWork)
    })
}
