mod api;
mod auth;
mod catalog;
mod messages;
mod policy;
mod restricted;
mod router;
mod sessions;
mod tree;
mod workers;

use axum::{
    Json, Router,
    extract::DefaultBodyLimit,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use clap::{Parser, Subcommand};
use nuum_skills::Audience;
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
use tokio::sync::Semaphore;

#[derive(Parser)]
#[command(
    version,
    about = "Serve Nuum on loopback. Set NUUM_ADMIN_TOKEN before startup.",
    args_conflicts_with_subcommands = true,
    after_help = "Run nuumd skill admin for setup and token rotation."
)]
struct Cli {
    /// Loopback address and port
    #[arg(long, default_value = "127.0.0.1:7744")]
    listen: SocketAddr,
    /// Private SQLite directory, owned by one running daemon
    #[arg(long, default_value = "data")]
    data_dir: PathBuf,
    /// Days to retain superseded text revisions
    #[arg(long, default_value_t = 30)]
    retention_days: u32,
    /// Close idle database connections after this many seconds
    #[arg(long, default_value_t = 60)]
    idle_seconds: u64,
    /// Maximum HTTP request body size including JSON encoding
    #[arg(long, default_value_t = 32 * 1024 * 1024)]
    max_request_bytes: usize,
    #[command(subcommand)]
    command: Option<Local>,
}

#[derive(Subcommand)]
enum Local {
    /// List or read built-in guides offline
    #[command(
        mut_subcommands = |cmd| Audience::Server.help(cmd),
        subcommand_value_name = "TOPIC",
        subcommand_help_heading = "Topics"
    )]
    Skill {
        /// Print JSON including the topic URI
        #[arg(long, global = true)]
        json: bool,
        #[command(subcommand)]
        topic: Option<nuum_skills::Topic>,
    },
    /// Serve built-in guides as read-only MCP resources over stdio
    Mcp,
}

#[derive(Clone)]
struct App {
    retention: i64,
    registry: Arc<Mutex<Connection>>,
    workers: workers::Pool,
    routers: workers::Pool,
    admin: [u8; 32],
    waits: api::Waits,
    dispatch: Arc<Semaphore>,
}
impl App {
    fn db(&self) -> Result<std::sync::MutexGuard<'_, Connection>> {
        self.registry.lock().map_err(|_| unavailable())
    }
    fn wake(&self) {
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
        Some(Local::Skill { topic, json }) => Ok(Audience::Server.show(topic, json)?),
        Some(Local::Mcp) => Ok(nuum_skills::serve(Audience::Server)?),
        None => serve(args),
    }
}

#[tokio::main]
async fn serve(args: Cli) -> anyhow::Result<()> {
    let token = std::env::var("NUUM_ADMIN_TOKEN").unwrap_or_default();
    anyhow::ensure!(
        !token.trim().is_empty() && token.bytes().all(|b| b.is_ascii_graphic()),
        "Set NUUM_ADMIN_TOKEN to a random token without whitespace"
    );
    anyhow::ensure!(
        args.listen.ip().is_loopback(),
        "Bind to loopback and use a TLS reverse proxy for remote access"
    );
    let mut directories = fs::DirBuilder::new();
    directories.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        directories.mode(0o700);
    }
    directories.create(args.data_dir.join("nuums"))?;
    directories.create(args.data_dir.join("actors"))?;
    let lock = fs::File::create(args.data_dir.join("server.lock"))?;
    lock.try_lock()
        .map_err(|_| anyhow::anyhow!("Another nuumd owns the data directory"))?;
    let db = Connection::open(args.data_dir.join("registry.sqlite"))?;
    let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    anyhow::ensure!(version <= 4, "This server cannot open a newer registry");
    if version == 1 {
        db.execute_batch(
            "BEGIN;
            ALTER TABLE agents ADD COLUMN kind TEXT NOT NULL DEFAULT 'agent'
                CHECK(kind IN ('agent','human'));
            PRAGMA user_version=2;
            COMMIT;",
        )?;
    }
    if matches!(version, 1 | 2) {
        db.execute_batch(include_str!("upgrade_registry.sql"))?;
    }
    if version != 0 && version < 4 {
        db.execute_batch("BEGIN;
          ALTER TABLE agents ADD COLUMN identity TEXT GENERATED ALWAYS AS
            (CASE harness WHEN 'manual' THEN session_id WHEN 'identity' THEN external_id ELSE harness||':'||external_id END) VIRTUAL;
          CREATE UNIQUE INDEX by_identity ON agents(scope_id,identity);
          ALTER TABLE pending_subscriptions ADD COLUMN body TEXT;
          CREATE TABLE legacy_actors(actor TEXT PRIMARY KEY) STRICT;
          INSERT INTO legacy_actors SELECT agent_id FROM agents;
          PRAGMA user_version=4;
          COMMIT;")?;
    }
    db.execute_batch(include_str!("registry.sql"))?;
    let idle = Duration::from_secs(args.idle_seconds.max(1));
    let pool = workers::Pool::new(args.data_dir.join("nuums"), idle);
    for uu in strings(&db, "SELECT id FROM nuums WHERE state='creating'", [])
        .map_err(|e| anyhow::anyhow!("{e:?}"))?
    {
        pool.initialize(&uu, None)
            .map_err(|_| anyhow::anyhow!("Cannot recover {uu}"))?;
        db.execute("UPDATE nuums SET state='live' WHERE id=?", [uu])?;
    }
    let app = App {
        retention: i64::from(args.retention_days) * 86400000,
        registry: Arc::new(Mutex::new(db)),
        workers: pool,
        routers: workers::Pool::actors(args.data_dir.join("actors"), idle),
        admin: hash(&token),
        waits: Default::default(),
        dispatch: Arc::new(Semaphore::new(32)),
    };
    router::upgrade(&app).map_err(|e| anyhow::anyhow!("Cannot upgrade inboxes: {e:?}"))?;
    let pools = [app.workers.clone(), app.routers.clone()];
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
            }
        })?;
    let router = Router::new()
        .fallback(api::handle)
        .layer(DefaultBodyLimit::max(args.max_request_bytes))
        .with_state(app);
    let listener = tokio::net::TcpListener::bind(args.listen).await?;
    eprintln!("nuumd listening on http://{}", listener.local_addr()?);
    axum::serve(listener, router).await?;
    Ok(())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
#[path = "../../tests/cli.rs"]
mod cli_tests;
