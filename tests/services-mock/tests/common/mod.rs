#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::Arc;

use mock_provider::clock::RecordingClock;
use mock_provider::controller::Controller;
use mock_provider::provider::{Invoke, Lookup, Provider};
use mock_provider::worker::{Worker, WorkerLock};
use serde_json::{Value, json};
use tempfile::TempDir;

pub const TING: &str = "t-12345";
pub const CALLER: &str = "iam-def23";
pub const IAM: &str = "iam-k2p9x";

pub struct Env {
    pub dir: TempDir,
    pub provider: Provider,
    pub faults: PathBuf,
    pub clock: Arc<RecordingClock>,
}

impl Env {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let provider = Provider::new(dir.path(), IAM);
        Provider::init(&provider.provider_path, IAM).unwrap();
        let faults = dir.path().join("faults.json");
        Self {
            dir,
            provider,
            faults,
            clock: Arc::new(RecordingClock::default()),
        }
    }

    pub fn set_faults(&self, faults: Value) {
        std::fs::write(&self.faults, faults.to_string()).unwrap();
    }

    pub fn controller(&self) -> Controller {
        Controller::open(&self.provider.controller_path).unwrap()
    }

    /// A worker holding the lock. Panics if someone else holds it.
    pub fn worker(&self) -> Worker {
        let lock = WorkerLock::try_acquire(&self.provider.worker_lock_path())
            .unwrap()
            .expect("worker lock is free");
        Worker::new(
            self.provider.clone(),
            Some(self.faults.clone()),
            Box::new(self.clock.clone()),
            lock,
        )
    }

    pub fn spawn_args(name: &str) -> Value {
        json!({"name": name, "brief": format!("Summarize /README.md for {name}")})
    }

    pub fn invoke(
        &self,
        key: &str,
        command: &str,
        args: Value,
    ) -> Result<Value, mock_provider::error::RpcError> {
        self.invoke_as(TING, CALLER, key, command, args)
    }

    pub fn invoke_as(
        &self,
        ting: &str,
        caller: &str,
        key: &str,
        command: &str,
        args: Value,
    ) -> Result<Value, mock_provider::error::RpcError> {
        self.provider.invoke(&Invoke {
            ting: ting.into(),
            caller: caller.into(),
            key: key.into(),
            command: command.into(),
            args,
        })
    }

    pub fn spawn(&self, key: &str, name: &str) -> Value {
        self.invoke(key, "spawn", Self::spawn_args(name)).unwrap()
    }

    pub fn lookup(&self, key: &str) -> Value {
        self.lookup_as(TING, CALLER, key)
    }

    pub fn lookup_as(&self, ting: &str, caller: &str, key: &str) -> Value {
        self.provider
            .lookup(&Lookup {
                ting: ting.into(),
                caller: caller.into(),
                key: key.into(),
            })
            .unwrap()
    }

    pub fn count(&self, table: &str) -> i64 {
        let conn = self.provider.open().unwrap();
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }
}

pub const K1: &str = "Qm3vT8kLp2XcR7nW4yZa9B";
pub const K2: &str = "Aa3vT8kLp2XcR7nW4yZa9B";
pub const K3: &str = "Bb3vT8kLp2XcR7nW4yZa9B";
