use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, bail};
use mock_provider::clock::SystemClock;
use mock_provider::controller::Controller;
use mock_provider::provider::Provider;
use mock_provider::service::Service;
use mock_provider::trace::Trace;
use mock_provider::wire;
use mock_provider::worker::{Worker, WorkerError, WorkerLock};

const USAGE: &str = "usage:
  mock-provider init   --dir DIR --iam IAM
  mock-provider worker --dir DIR --iam IAM       (job worker only; MOCK_FAULTS names the faults file)
  mock-provider seed-session --dir DIR --name NAME [--role ROLE] [--state STATE]
  mock-provider seed-stranded --dir DIR --iam IAM --ting T --caller C --key K [--command spawn] [--args JSON]
  mock-provider run    --dir DIR --iam IAM
      connects to tingd and serves until replaced. Environment: TING_URL (http://host:port),
      TING_TOKEN (a general token), MOCK_IDENTITY, MOCK_KEY_SEED (64 hex digits, the IAM's
      ed25519 seed), MOCK_FAULTS (optional). Writes trace.jsonl in DIR.";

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
        "run" => {
            let dir = PathBuf::from(flags.need("--dir")?);
            let provider = Provider::new(&dir, &flags.need("--iam")?);
            let service = Service::new(provider, faults, Some(Trace::new(dir.join("trace.jsonl"))));
            let env = |k: &str| std::env::var(k).with_context(|| format!("{k} is not set"));
            let url = env("TING_URL")?;
            let authority = url
                .trim_start_matches("http://")
                .trim_end_matches('/')
                .to_string();
            let seed_hex = env("MOCK_KEY_SEED")?;
            let seed: Vec<u8> = (0..seed_hex.len() / 2)
                .map(|i| u8::from_str_radix(&seed_hex[2 * i..2 * i + 2], 16))
                .collect::<Result<_, _>>()
                .context("MOCK_KEY_SEED is hex")?;
            let key = ring::signature::Ed25519KeyPair::from_seed_unchecked(&seed)
                .map_err(|e| anyhow::anyhow!("MOCK_KEY_SEED: {e}"))?;
            let encryption =
                <[u8; 32]>::try_from(ring::digest::digest(&ring::digest::SHA256, &seed).as_ref())?;
            let cfg = wire::Config {
                authority,
                credentials: wire::Credentials {
                    token: env("TING_TOKEN")?,
                    identity: env("MOCK_IDENTITY")?,
                    key,
                    encryption,
                },
                backoff_start: Duration::from_secs(1),
                backoff_max: Duration::from_secs(30),
            };
            let stop = std::sync::atomic::AtomicBool::new(false);
            let ended = wire::run(&cfg, &wire::Wire::new(service), &stop)?;
            eprintln!("ended: {ended:?}");
            Ok(())
        }
        _ => bail!("{USAGE}"),
    }
}
