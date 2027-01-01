//! The single job worker.
//!
//! Exactly one process runs jobs at a time: it holds an exclusive `flock` on
//! `provider.sqlite.worker` for its whole life, and the kernel releases the
//! lock when the process dies. A paused holder still holds it, so no second
//! worker can start and later be overwritten by a stale one.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use fs2::FileExt;
use serde_json::Value;

use crate::clock::Clock;
use crate::controller::{Controller, CreateError, StartupError};
use crate::faults::{Faults, STARTUP_BUDGET_MS};
use crate::provider::{Job, Provider};
use crate::states;

/// Proof of holding the worker lock. Dropping it (or dying) releases the lock.
pub struct WorkerLock {
    _file: File,
    path: PathBuf,
}

impl WorkerLock {
    /// Takes the lock without waiting. `None` means another process holds it.
    pub fn try_acquire(path: &Path) -> std::io::Result<Option<Self>> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)?;
        match file.try_lock_exclusive() {
            Ok(()) => Ok(Some(Self {
                _file: file,
                path: path.to_path_buf(),
            })),
            Err(e) if e.kind() == fs2::lock_contended_error().kind() => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Why a job run stopped early.
#[derive(Debug)]
pub enum WorkerError {
    /// A crash fault fired: the process is to exit now, mid-job.
    Crash(&'static str),
    Other(anyhow::Error),
}

impl From<anyhow::Error> for WorkerError {
    fn from(e: anyhow::Error) -> Self {
        Self::Other(e)
    }
}

impl From<rusqlite::Error> for WorkerError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Other(e.into())
    }
}

impl std::fmt::Display for WorkerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Crash(at) => write!(f, "simulated crash {at}"),
            Self::Other(e) => write!(f, "{e:#}"),
        }
    }
}

/// Called with the name of a step just before it runs.
pub type StepHook = Box<dyn Fn(&str) + Send + Sync>;

pub struct Worker {
    provider: Provider,
    faults_path: Option<PathBuf>,
    clock: Box<dyn Clock>,
    hook: Option<StepHook>,
    _lock: WorkerLock,
}

impl Worker {
    /// A worker can only be built from the lock it runs under.
    pub fn new(
        provider: Provider,
        faults_path: Option<PathBuf>,
        clock: Box<dyn Clock>,
        lock: WorkerLock,
    ) -> Self {
        Self {
            provider,
            faults_path,
            clock,
            hook: None,
            _lock: lock,
        }
    }

    pub fn with_hook(mut self, hook: StepHook) -> Self {
        self.hook = Some(hook);
        self
    }

    fn step_point(&self, step: &str) {
        if let Some(hook) = &self.hook {
            hook(step);
        }
    }

    fn faults(&self) -> anyhow::Result<Faults> {
        Faults::load(self.faults_path.as_deref())
    }

    /// Runs the oldest job to completion. Returns whether there was one.
    pub fn run_next(&self) -> Result<bool, WorkerError> {
        let Some(job) = self.provider.next_job()? else {
            return Ok(false);
        };
        self.run_job(&job)?;
        Ok(true)
    }

    /// Runs jobs until none are left.
    pub fn drain(&self) -> Result<usize, WorkerError> {
        let mut n = 0;
        while self.run_next()? {
            n += 1;
        }
        Ok(n)
    }

    /// Runs one job from its last committed step.
    pub fn run_job(&self, job: &Job) -> Result<(), WorkerError> {
        let controller = Controller::open(&self.provider.controller_path)?;
        let rank = |s: &str| match s {
            "claimed" => 0,
            "create" => 1,
            "startup" => 2,
            _ => 3,
        };
        let done_through = rank(&job.step);

        // 1. create: the saved alias; continue on an existing session or on
        //    ALREADY_EXISTS.
        let session = if done_through < 1 {
            self.step_point("create");
            let faults = self.faults()?;
            let (session, created) = match controller.create(&job.alias, &job.name, &job.role) {
                Ok(s) => (s, true),
                Err(CreateError::AlreadyExists) => (
                    controller
                        .by_alias(&job.alias)?
                        .ok_or_else(|| anyhow::anyhow!("session vanished after ALREADY_EXISTS"))?,
                    false,
                ),
                Err(CreateError::Other(e)) => return Err(e.into()),
            };
            // The crash fires between the controller create and the commit of
            // the step, the window that resume has to cover. A session that
            // already existed was not created by this process.
            if created && faults.crash_after_create {
                return Err(WorkerError::Crash("after create"));
            }
            self.provider.commit_step(job, "create")?;
            session
        } else {
            controller
                .by_alias(&job.alias)?
                .ok_or_else(|| anyhow::anyhow!("job has no session"))?
        };

        // 2. startup: wait for `running`, with a 30 s budget.
        if done_through < 2 {
            self.step_point("startup");
            let faults = self.faults()?;
            match controller.await_running(
                session.id,
                faults.startup_ms,
                STARTUP_BUDGET_MS,
                &*self.clock,
            ) {
                Ok(()) => {}
                Err(StartupError::Timeout | StartupError::Failed) => {
                    return self.finish(
                        job,
                        states::failed(
                            "spawn",
                            "startup",
                            &format!("{} did not start within 30 s.", job.name),
                        ),
                    );
                }
            }
            self.provider.commit_step(job, "startup")?;
        }

        // 3. submit: one conditional step, request_id = the key. A recorded
        //    delivery is checked before any newly configured failure applies.
        if done_through < 3 {
            self.step_point("submit");
            let delivered = controller.submitted(session.id, &job.key)?.is_some();
            if !delivered {
                let faults = self.faults()?;
                if faults.fail_submit {
                    return self.finish(
                        job,
                        states::failed(
                            "spawn",
                            "submit",
                            &format!("{} was created but its brief was not delivered.", job.name),
                        ),
                    );
                }
                let newly = controller.submit(session.id, &job.key, &job.brief)?;
                if newly && faults.crash_after_submit {
                    return Err(WorkerError::Crash("after submit"));
                }
            }
            self.provider.commit_step(job, "submit")?;
        }

        // 4. completion.
        self.step_point("complete");
        self.finish(
            job,
            states::done("spawn", &format!("{} is running.", job.name)),
        )
    }

    fn finish(&self, job: &Job, result: Value) -> Result<(), WorkerError> {
        self.provider.complete(job, &result)?;
        Ok(())
    }
}
