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
use mock_provider::{enrol, keys::MockKeys};

const USAGE: &str = "usage:
  mock-provider init   --dir DIR --iam IAM
  mock-provider worker --dir DIR --iam IAM       (job worker only; MOCK_FAULTS names the faults file)
  mock-provider seed-session --dir DIR --name NAME [--role ROLE] [--state STATE]
  mock-provider seed-stranded --dir DIR --iam IAM --ting T --caller C --key K [--command spawn] [--args JSON]
  mock-provider enrol  --dir DIR [--name NAME] [--join TING]
      enrols the mock's IAM with its own keys (DIR/mock.key), prints the iam id, then runs init.
      Environment: TING_URL (http://host:port), TING_TOKEN (a general token).
  mock-provider run    --dir DIR [--iam IAM]
      connects to tingd and serves until replaced or the login is refused. Environment: TING_URL,
      TING_TOKEN, MOCK_FAULTS (optional). Reads the key, identity and iam that `enrol` wrote in DIR.
      Writes trace.jsonl in DIR.";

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
        "enrol" => {
            let dir = PathBuf::from(flags.need("--dir")?);
            std::fs::create_dir_all(&dir)?;
            let env = |k: &str| std::env::var(k).with_context(|| format!("{k} is not set"));
            let name = flags.get("--name").unwrap_or_else(|| "session-mock".into());
            let identity = format!("mock:{name}");
            let keys = MockKeys::load_or_create(&dir.join(enrol::KEY_FILE))?;
            let iam = enrol::enrol(
                &env("TING_URL")?,
                &env("TING_TOKEN")?,
                &identity,
                &name,
                &keys,
            )?;
            std::fs::write(dir.join(enrol::IDENTITY_FILE), &identity)?;
            std::fs::write(dir.join(enrol::IAM_FILE), &iam)?;
            if let Some(ting) = flags.get("--join") {
                enrol::join(
                    &env("TING_URL")?,
                    &env("TING_TOKEN")?,
                    &identity,
                    &ting,
                    &keys,
                )?;
            }
            Provider::init(&dir.join("provider.sqlite"), &iam)?;
            println!("{iam}");
            Ok(())
        }
        "run" => {
            let dir = PathBuf::from(flags.need("--dir")?);
            let read = |f: &str| std::fs::read_to_string(dir.join(f)).map(|s| s.trim().to_string());
            let iam = match flags.get("--iam") {
                Some(i) => i,
                None => {
                    read(enrol::IAM_FILE).context("no --iam and no iam.txt: run `enrol` first")?
                }
            };
            let identity = read(enrol::IDENTITY_FILE).context("identity.txt: run `enrol` first")?;
            let keys = MockKeys::load_or_create(&dir.join(enrol::KEY_FILE))?;
            let service = Service::new(
                Provider::new(&dir, &iam),
                faults,
                Some(Trace::new(dir.join("trace.jsonl"))),
            );
            let env = |k: &str| std::env::var(k).with_context(|| format!("{k} is not set"));
            let authority = env("TING_URL")?
                .trim_start_matches("http://")
                .trim_end_matches('/')
                .to_string();
            let cfg = wire::Config {
                authority,
                credentials: wire::Credentials {
                    token: env("TING_TOKEN")?,
                    identity,
                    key: keys.signing,
                    encryption: keys.encryption_public,
                },
                backoff_start: Duration::from_secs(1),
                backoff_max: Duration::from_secs(30),
            };
            let stop = std::sync::atomic::AtomicBool::new(false);
            match wire::run(&cfg, &wire::Wire::new(service), &stop)? {
                wire::Closed::LoginRefused(reason) => bail!(
                    "tingd refused the login for good ({reason}): check the token, identity and keys. Enrol the mock with `mock-provider enrol`, not by hand"
                ),
                wire::Closed::Replaced => {
                    bail!("replaced by another copy of this service; not reconnecting")
                }
                other => bail!("ended: {other:?}"),
            }
        }
        _ => bail!("{USAGE}"),
    }
}
