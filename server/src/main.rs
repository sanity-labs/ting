mod actors;
mod api;
mod auth;
mod catalog;
mod federation;
mod identity;
mod live;
mod messages;
mod policy;
mod query;
mod restricted;
mod router;
mod service;
mod sessions;
mod shutdown;
mod slugs;
#[path = "../../shared/ssh_target.rs"]
mod ssh_target;
mod tree;
mod workers;

use axum::{
    Json, Router,
    extract::DefaultBodyLimit,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use clap::{Parser, Subcommand};
use rand::{Rng, rngs::OsRng};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use ting_skills::Audience;
use tokio::sync::Semaphore;

#[derive(Parser)]
#[command(
    version,
    about = "Serve Ting on loopback. Set TING_ADMIN_TOKEN before startup.",
    args_conflicts_with_subcommands = true,
    after_help = "Run tingd skill admin for setup and token rotation. See tingd skill providers for model configuration.\nRun tingd skill federation for SSH and HTTPS links."
)]
struct Cli {
    /// Loopback address and port
    #[arg(long, default_value = "127.0.0.1:7744")]
    listen: SocketAddr,
    /// Limit outbound SSH to this exact ssh:// URL (repeatable), or none to disable
    #[arg(long, value_name = "URL|none")]
    ssh_peer: Vec<String>,
    /// Private SQLite directory, owned by one running daemon
    #[arg(long, default_value = "data")]
    data_dir: PathBuf,
    /// Host provider catalogue (defaults to TING_MODELS_FILE, otherwise disabled)
    #[arg(long)]
    models_file: Option<PathBuf>,
    /// Days to retain superseded file revisions
    #[arg(long, default_value_t = 30)]
    retention_days: u32,
    /// Close idle database connections after this many seconds
    #[arg(long, default_value_t = 60)]
    idle_seconds: u64,
    /// Maximum JSON request size in bytes. Raw transfers stream separately
    #[arg(long, default_value_t = 32 * 1024 * 1024)]
    max_request_bytes: usize,
    #[command(subcommand)]
    command: Option<Local>,
}

#[derive(Subcommand)]
enum Local {
    /// Relay signed SSH federation frames to a running loopback daemon
    #[command(
        after_help = "For use over SSH, not an interactive shell. See tingd skill federation."
    )]
    PeerStdio {
        /// Numeric loopback address and port of the origin daemon
        #[arg(long, default_value = "127.0.0.1:7744")]
        connect: SocketAddr,
    },
    /// List or read built-in guides offline
    #[command(
        args_conflicts_with_subcommands = true,
        mut_subcommands = |cmd| Audience::Server.help(cmd),
        subcommand_value_name = "TOPIC",
        subcommand_help_heading = "Topics"
    )]
    Skill {
        #[command(flatten)]
        lookup: ting_skills::find::Lookup,
        /// Print JSON including the topic URI
        #[arg(long, global = true)]
        json: bool,
        #[command(subcommand)]
        topic: Option<ting_skills::Topic>,
    },
    /// Serve built-in guides as read-only MCP resources over stdio
    Mcp,
}

#[derive(Clone)]
struct App {
    links: federation::Links,
    structures: tree::Cache,
    models: tree::models::Catalogue,
    retention: i64,
    feed_commits: router::Commits,
    registry: Arc<Mutex<Connection>>,
    nonces: Arc<Mutex<identity::Nonces>>,
    workers: workers::Pool,
    routers: workers::Pool,
    admin: [u8; 32],
    live: live::Signals,
    live_connections: live::Connections,
    waits: api::Waits,
    transfers: tree::Transfers,
    shells: Arc<Semaphore>,
    manual_scans: Arc<Semaphore>,
    dispatch: Arc<Semaphore>,
    automations: tree::automation::Scheduler,
    shutdown: shutdown::Shutdown,
}
impl App {
    fn db(&self) -> Result<std::sync::MutexGuard<'_, Connection>> {
        self.registry.lock().map_err(|_| unavailable())
    }
    fn wake(&self) {
        self.live.registry();
        self.waits.all();
    }
}

#[derive(Debug)]
struct Error(u16, &'static str, String);
type Result<T = Value> = std::result::Result<T, Error>;
fn invalid(msg: impl Into<String>) -> Error {
    Error(422, "invalid_input", msg.into())
}
fn conflict(msg: &str) -> Error {
    Error(409, "conflict", msg.into())
}
fn missing() -> Error {
    Error(404, "not_found", "Not found or inaccessible".into())
}
fn unavailable() -> Error {
    Error(
        503,
        "unavailable",
        "Storage unavailable. Retry shortly.".into(),
    )
}
impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        if matches!(e, rusqlite::Error::QueryReturnedNoRows) {
            return missing();
        }
        eprintln!("SQLite error: {e}");
        unavailable()
    }
}
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        if self.1 == "structure" {
            let mut report: Value = serde_json::from_str(&self.2).unwrap_or_default();
            report["message"] = json!(ting_skills::structure::diagnostics(&report));
            return (StatusCode::UNPROCESSABLE_ENTITY, Json(report)).into_response();
        }
        if self.1 == "edit_conflict" {
            let changes = serde_json::from_str::<Value>(&self.2).unwrap_or_default();
            let names = changes
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v["path"].as_str())
                .collect::<Vec<_>>()
                .join(", ");
            return (StatusCode::CONFLICT,Json(json!({"error":self.1,"message":format!("Conflict. No changes committed. Changed paths: {names}"),"conflicts":changes}))).into_response();
        }
        if self.1 == "precondition_failed" {
            let failed = serde_json::from_str::<Value>(&self.2).unwrap_or_default();
            let names = failed
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v["path"].as_str())
                .collect::<Vec<_>>()
                .join(", ");
            return (
                StatusCode::PRECONDITION_FAILED,
                Json(json!({
                    "error": self.1,
                    "message": format!("Precondition failed. No changes committed. Failed paths: {names}"),
                    "failed": failed,
                })),
            )
                .into_response();
        }
        (
            StatusCode::from_u16(self.0).unwrap(),
            Json(json!({"error":self.1,"message":self.2})),
        )
            .into_response()
    }
}
fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}
fn hash(s: &str) -> [u8; 32] {
    Sha256::digest(s.as_bytes()).into()
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
fn secret() -> String {
    hex(&OsRng.r#gen::<[u8; 32]>())
}
fn id(prefix: &str, len: usize) -> String {
    let mut s = prefix.to_owned();
    for _ in 0..len {
        s.push(b"abcdefghijklmnopqrstuvwxyz0123456789"[OsRng.gen_range(0..36)] as char)
    }
    s
}
fn valid(s: &str, prefix: &str, n: usize) -> bool {
    s.strip_prefix(prefix).is_some_and(|v| {
        v.len() == n
            && v.bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
    })
}
fn check_text(s: &str, max: usize, field: &str) -> Result<()> {
    if s.trim().is_empty() || s.chars().count() > max {
        return Err(invalid(format!(
            "{field} must be nonblank and at most {max} characters"
        )));
    }
    Ok(())
}
fn strings(db: &Connection, sql: &str, args: impl rusqlite::Params) -> Result<Vec<String>> {
    Ok(db
        .prepare_cached(sql)?
        .query_map(args, |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

fn main() -> anyhow::Result<()> {
    let args = Cli::parse();
    match args.command {
        Some(Local::Skill {
            topic,
            json,
            lookup,
        }) => Ok(Audience::Server.show(topic, &lookup, json)?),
        Some(Local::PeerStdio { connect }) => federation::wire::delegate::run(connect),
        Some(Local::Mcp) => Ok(ting_skills::serve(Audience::Server)?),
        None => serve(args),
    }
}

fn init_registry(db: &mut Connection) -> anyhow::Result<()> {
    let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    anyhow::ensure!(
        matches!(version, 0 | 10..=17),
        "Incompatible registry schema. Start tingd with a fresh data directory."
    );
    db.execute_batch("PRAGMA journal_mode=WAL;")?;
    // Schema 11 on main added slugs. Earlier identity builds used 11
    // for separate keys and 12 for reusable selectors, both without slugs.
    let separate_keys = version == 11 && db.table_exists(None, "identity_keys")?;
    let upgrade = matches!(version, 10 | 11);
    // Rebuild the old unconditional selector constraints in one transaction.
    // Keep the referenced IAMs and check every foreign key before committing.
    if upgrade {
        db.execute_batch("PRAGMA foreign_keys=OFF;")?;
    }
    let tx = db.transaction()?;
    if matches!(version, 10 | 12) || separate_keys {
        tx.execute_batch("ALTER TABLE tings ADD COLUMN slug TEXT;")?;
    }
    if upgrade {
        tx.execute_batch("CREATE TEMP TABLE old_agents AS
            SELECT session_id,agent_id,scope_id,harness,external_id,display_name,description,kind FROM agents;
            DROP TABLE agents;")?;
        if separate_keys {
            tx.execute_batch(
                "DROP TRIGGER remember_join;
                ALTER TABLE identity_tings RENAME TO old_tings;",
            )?;
        }
    }
    tx.execute_batch(include_str!("registry.sql"))?;
    tx.execute_batch(include_str!("federation/schema.sql"))?;
    tx.execute_batch(include_str!("federation/wire.sql"))?;
    tx.execute_batch(include_str!("federation/profiles.sql"))?;
    // Existing local-only registries stay readable by pre-link daemons.
    // Creating an installation identity fences out those older binaries.
    tx.pragma_update(None, "user_version", version.max(16))?;
    if upgrade {
        tx.execute_batch("INSERT INTO agents(session_id,agent_id,scope_id,harness,external_id,display_name,description,kind)
            SELECT * FROM old_agents;
            DROP TABLE old_agents;")?;
        if separate_keys {
            tx.execute_batch(
                "UPDATE agents SET keys=k.keys, closed_ms=k.closed_ms, reason=k.reason
                FROM identity_keys AS k WHERE agents.agent_id=k.agent_id;
                INSERT INTO identity_tings SELECT * FROM old_tings;
                DROP TABLE old_tings;
                DROP TABLE identity_keys;
                DROP TABLE IF EXISTS identity_nonces;",
            )?;
        }
        anyhow::ensure!(
            !tx.prepare("PRAGMA foreign_key_check")?.exists([])?,
            "Invalid registry references"
        );
    }
    tx.commit()?;
    db.execute_batch("PRAGMA foreign_keys=ON;")?;
    Ok(())
}

/// How long SIGTERM waits for in-flight work before exiting anyway.
const DRAIN: Duration = Duration::from_secs(30);

#[tokio::main]
async fn serve(args: Cli) -> anyhow::Result<()> {
    let token = std::env::var("TING_ADMIN_TOKEN").unwrap_or_default();
    anyhow::ensure!(
        !token.trim().is_empty() && token.bytes().all(|b| b.is_ascii_graphic()),
        "Set TING_ADMIN_TOKEN to a random token without whitespace"
    );
    anyhow::ensure!(
        args.listen.ip().is_loopback(),
        "Bind to loopback and use a TLS reverse proxy for remote access"
    );
    let ssh_peers = federation::wire::SshPeers::parse(&args.ssh_peer)?;
    let models = tree::models::Catalogue::load(
        args.models_file
            .or_else(|| std::env::var_os("TING_MODELS_FILE").map(PathBuf::from)),
    )?;
    let mut directories = fs::DirBuilder::new();
    directories.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        directories.mode(0o700);
    }
    directories.create(&args.data_dir)?;
    let lock = fs::File::create(args.data_dir.join("server.lock"))?;
    lock.try_lock()
        .map_err(|_| anyhow::anyhow!("Another tingd owns the data directory"))?;
    let mut db = Connection::open(args.data_dir.join("registry.sqlite"))?;
    init_registry(&mut db)?;
    directories.create(args.data_dir.join("tings"))?;
    directories.create(args.data_dir.join("actors"))?;
    let idle = Duration::from_secs(args.idle_seconds.max(1));
    let pool = workers::Pool::new(args.data_dir.join("tings"), idle);
    for ting_id in strings(&db, "SELECT id FROM tings WHERE state='creating'", [])
        .map_err(|e| anyhow::anyhow!("{e:?}"))?
    {
        pool.initialize(&ting_id, None)
            .map_err(|_| anyhow::anyhow!("Cannot recover {ting_id}"))?;
        db.execute("UPDATE tings SET state='live' WHERE id=?", [ting_id])?;
    }
    let links = federation::Links::load(&db, federation::wire::State::with_peers(ssh_peers))?;
    let mut live_tings = strings(&db, "SELECT id FROM tings WHERE state='live'", [])
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    live_tings.retain(|id| !links.is_linked(id));
    let app = App {
        links,
        structures: Default::default(),
        models,
        retention: i64::from(args.retention_days) * 86400000,
        nonces: Default::default(),
        feed_commits: router::Commits::install(&db)?,
        registry: Arc::new(Mutex::new(db)),
        workers: pool,
        routers: workers::Pool::actors(args.data_dir.join("actors"), idle),
        admin: hash(&token),
        live: Default::default(),
        live_connections: Default::default(),
        waits: Default::default(),
        transfers: Default::default(),
        automations: Default::default(),
        manual_scans: Arc::new(Semaphore::new(4)),
        shells: Arc::new(Semaphore::new(8)),
        dispatch: Arc::new(Semaphore::new(32)),
        shutdown: Default::default(),
    };
    identity::recover(&app)
        .map_err(|e| anyhow::anyhow!("Cannot finish identity closure: {e:?}"))?;
    let recovery = app.clone();
    tokio::spawn(async move {
        loop {
            if recovery.links.any() {
                let Some(guard) = recovery.shutdown.guard() else {
                    break;
                };
                let app = recovery.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let _guard = guard;
                    identity::retry_closures(&app);
                    let _ = federation::profiles::flush_all(&app);
                })
                .await;
            }
            tokio::select! {
                _=recovery.shutdown.wait()=>break,
                _=tokio::time::sleep(Duration::from_secs(60))=>{},
            }
        }
    });
    let pools = [app.workers.clone(), app.routers.clone()];
    let registry = app.registry.clone();
    let nonces = app.nonces.clone();
    // Keep the sweep delay small relative to short idle intervals.
    let sweep = (idle / 10).min(Duration::from_secs(1));
    std::thread::Builder::new()
        .name("sqlite-idle".into())
        .spawn(move || {
            loop {
                std::thread::sleep(sweep);
                for pool in &pools {
                    pool.retire();
                }
                if let Ok(mut seen) = nonces.lock() {
                    seen.expire(now() as u64 / 1000);
                }
                // Discard abandoned transient offers even if an actor never returns.
                if let Ok(reg) = registry.try_lock() {
                    let _ = reg.execute("DELETE FROM leases WHERE expires<=?", [now()]);
                }
            }
        })?;
    app.automations
        .start(&app, live_tings)
        .map_err(|e| anyhow::anyhow!("Automation recovery: {e:?}"))?;
    app.transfers.start(&app.workers, app.shutdown.clone())?;
    let (shutdown, waits) = (app.shutdown.clone(), app.waits.clone());
    let wire = app.links.wire.clone();
    let router = http_router(app, args.max_request_bytes);
    let listener = tokio::net::TcpListener::bind(args.listen).await?;
    eprintln!("tingd listening on http://{}", listener.local_addr()?);
    let stop = shutdown.clone();
    let server = axum::serve(listener, router).with_graceful_shutdown(async move {
        shutdown::signal().await;
        eprintln!("tingd shutting down, draining for up to {DRAIN:?}");
        stop.begin();
        wire.shutdown();
        waits.all();
    });
    let drain = async {
        server.await?;
        shutdown.drained().await;
        anyhow::Ok(())
    };
    tokio::select! {
        r = drain => r?,
        _ = async {
            shutdown.wait().await;
            tokio::time::sleep(DRAIN).await
        } => eprintln!("tingd drain deadline passed, exiting"),
    }
    Ok(())
}

fn http_router(app: App, max_request_bytes: usize) -> Router {
    Router::new()
        .route(
            "/v1/tings/{ting}/transfers/{id}/data",
            axum::routing::get(tree::raw).patch(tree::raw),
        )
        .route(
            "/v1/tings/{ting}/files/{*path}",
            axum::routing::get(tree::file)
                .put(tree::file)
                .delete(tree::file),
        )
        .route(
            "/v1/tings/{ting}/files/",
            axum::routing::get(tree::file)
                .put(tree::file)
                .delete(tree::file),
        )
        .route("/v1/peer", axum::routing::post(federation::wire::receive))
        .route("/v1/live", axum::routing::get(live::upgrade))
        .fallback(api::handle)
        .layer(DefaultBodyLimit::max(max_request_bytes))
        .with_state(app)
}

#[cfg(test)]
mod limit_tests;
#[cfg(test)]
mod tests;

#[cfg(test)]
#[path = "../../tests/cli.rs"]
mod cli_tests;
