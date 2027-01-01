use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, bail};
use mock_provider::clock::SystemClock;
use mock_provider::controller::Controller;
use mock_provider::provider::Provider;
use mock_provider::worker::{Worker, WorkerError, WorkerLock};

const USAGE: &str = "usage:
  mock-provider init   --dir DIR --iam IAM
  mock-provider worker --dir DIR --iam IAM       (job worker only; MOCK_FAULTS names the faults file)
  mock-provider seed-session --dir DIR --name NAME [--role ROLE] [--state STATE]
  mock-provider seed-stranded --dir DIR --iam IAM --ting T --caller C --key K [--command spawn] [--args JSON]
  mock-provider run    (socket layer: not built yet)";

struct Flags(Vec<String>);

impl Flags {
    fn get(&self, name: &str) -> Option<String> {
        self.0
            .iter()
            .position(|a| a == name)
            .and_then(|i| self.0.get(i + 1).cloned())
    }

    fn need(&self, name: &str) -> anyhow::Result<String> {
        self.get(name)
            .with_context(|| format!("missing {name}\n{USAGE}"))
    }
}

fn main() -> anyhow::Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        bail!("{USAGE}");
    }
    let sub = args.remove(0);
    let flags = Flags(args);
    let faults = std::env::var_os("MOCK_FAULTS").map(PathBuf::from);
    match sub.as_str() {
        "init" => {
            let dir = PathBuf::from(flags.need("--dir")?);
            std::fs::create_dir_all(&dir)?;
            Provider::init(&dir.join("provider.sqlite"), &flags.need("--iam")?)
        }
        "worker" => {
            let dir = PathBuf::from(flags.need("--dir")?);
            let provider = Provider::new(&dir, &flags.need("--iam")?);
            // Wait for the lock; instances without it never run jobs.
            let lock = loop {
                if let Some(lock) = WorkerLock::try_acquire(&provider.worker_lock_path())? {
                    break lock;
                }
                std::thread::sleep(Duration::from_millis(100));
            };
            let worker = Worker::new(provider, faults, Box::new(SystemClock), lock);
            loop {
                match worker.run_next() {
                    Ok(true) => {}
                    Ok(false) => std::thread::sleep(Duration::from_millis(100)),
                    Err(WorkerError::Crash(at)) => {
                        eprintln!("simulated crash {at}");
                        std::process::exit(86);
                    }
                    Err(WorkerError::Other(e)) => {
                        eprintln!("worker: {e:#}");
                        std::thread::sleep(Duration::from_millis(500));
                    }
                }
            }
        }
        "seed-session" => {
            let dir = PathBuf::from(flags.need("--dir")?);
            let c = Controller::open(&dir.join("controller.sqlite"))?;
            c.seed(
                &flags.need("--name")?,
                &flags.get("--role").unwrap_or_else(|| "worker".into()),
                &flags.get("--state").unwrap_or_else(|| "running".into()),
            )?;
            Ok(())
        }
        "seed-stranded" => {
            let dir = PathBuf::from(flags.need("--dir")?);
            let provider = Provider::new(&dir, &flags.need("--iam")?);
            let args = flags.get("--args").unwrap_or_else(|| "{}".into());
            provider.insert_stranded_claim(
                &flags.need("--ting")?,
                &flags.need("--caller")?,
                &flags.need("--key")?,
                &flags.get("--command").unwrap_or_else(|| "spawn".into()),
                &serde_json::from_str(&args)?,
            )
        }
        "run" => bail!("the socket layer is not built yet"),
        _ => bail!("{USAGE}"),
    }
}
