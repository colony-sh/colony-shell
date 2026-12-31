//! colony-events: Event router daemon for colony-shell.
//!
//! Polls the persistent tuple space SQLite for new tuples, matches against
//! the listener registry (shared reflection DB), and spawns handler processes
//! with tuple values injected.
//!
//! ## Usage
//!
//! Normally started automatically by `on <pattern> <handler>`:
//!
//! ```text
//! colony-events daemon          # run as background daemon (default)
//! colony-events --foreground    # run in foreground (for debugging)
//! colony-events proxy ...       # a run's allowlist proxy (see proxy.rs)
//! ```
//!
//! ## Architecture
//!
//! - Polls `~/.config/colony/tuple-space.db` every 100ms for new tuples
//! - Reads listener registry from `~/.colony/reflection/observations.db`
//! - Reloads listeners every 5s (or on SIGHUP)
//! - Max 64 concurrent handlers, 30s timeout per handler
//! - Logs executions to `event_handler_runs` table
//! - PID file at `~/.colony/events/router.pid`; one daemon per user, held by a lock on
//!   `~/.colony/events/router.lock`
//! - Graceful shutdown on SIGTERM
//! - Owns the heartbeats: replays `HeartbeatSet`/`HeartbeatPaused` from the machine's
//!   event log at start and as they are appended, and runs a heartbeat scheduler for
//!   each checklist, so beats fire with no shell open

#[allow(dead_code)]
mod dashboard;
mod handler;
mod mail;
mod proxy;

use colony_exec::agents::{self, AgentState, Agents};
use colony_exec::events::{
    daemon_pid_path, evaluate_filter, parse_filter, EventListener, EventRegistry, FilterExpr,
};
use colony_exec::factory;
use colony_exec::heartbeat::{self, HeartbeatScheduler};
use colony_tuple::EventLog;
use handler::{make_handler_run, spawn_handler};

use rusqlite::Connection;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::task::JoinSet;
use tracing::{debug, error, info, warn};

/// How often to poll for new tuples (milliseconds).
const POLL_INTERVAL_MS: u64 = 100;

/// How often to reload the listener registry (seconds).
const REGISTRY_RELOAD_INTERVAL_SECS: u64 = 5;

/// Maximum concurrent handler processes.
const MAX_CONCURRENT_HANDLERS: usize = 64;

/// How often to prune old runs (seconds).
const PRUNE_INTERVAL_SECS: u64 = 3600;

/// Default retention for handler runs in days.
const RETENTION_DAYS: i64 = 7;

#[tokio::main]
async fn main() {
    // Parse minimal CLI args
    let args: Vec<String> = std::env::args().collect();
    // `proxy` runs inside the podman VM as a run's way out, not as the daemon.
    if args.get(1).map(String::as_str) == Some("proxy") {
        if let Err(e) = proxy::main(&args[2..]).await {
            eprintln!("colony-events proxy: {e}");
            std::process::exit(1);
        }
        return;
    }
    let foreground = args.iter().any(|a| a == "--foreground" || a == "-f");

    // Initialize logging
    let filter = if foreground { "debug" } else { "info" };
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(filter)),
        )
        .with_target(false)
        .init();

    info!("colony-events daemon starting");

    // One daemon per user: a second one would fire every heartbeat twice.
    let _lock = match take_lock() {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            info!("another colony-events daemon is running; exiting");
            return;
        }
        Err(e) => {
            error!("Failed to take the daemon lock: {e}");
            std::process::exit(1);
        }
    };

    colony_graft::carry(include_bytes!(concat!(env!("OUT_DIR"), "/graft.tar.gz")));
    colony_agent::heartbeat::install();

    // The reports viewport. A daemon that cannot serve it still runs the heartbeats.
    match colony_exec::viewport::bind_addr() {
        Ok(addr) => {
            if !addr.ip().is_loopback() {
                warn!("Viewport on {addr}: reachable beyond this machine, with no login");
            }
            let db = colony_tuple::EventLog::default_path();
            tokio::spawn(async move {
                if let Err(e) = colony_exec::viewport::serve(addr, db).await {
                    warn!("Viewport not served on {addr}: {e}");
                }
            });
        }
        Err(e) => warn!("Viewport not served: {e}"),
    }
    // The ADE application's socket.
    {
        let (sock, db) = (
            colony_exec::ade::socket_path(),
            colony_tuple::EventLog::default_path(),
        );
        // A daemon whose mail cannot start still does everything else.
        let mail = mail::start()
            .map_err(|e| warn!("Mail not started: {e}"))
            .ok();
        tokio::spawn(async move {
            if let Err(e) = colony_exec::ade::serve(sock.clone(), db, mail).await {
                warn!("ADE socket not served at {}: {e}", sock.display());
            }
        });
    }
    let log = match EventLog::open_default() {
        Ok(log) => log,
        Err(e) => {
            error!("Failed to open the event log: {e}");
            std::process::exit(1);
        }
    };

    // Open the reflection DB (listener registry + run logging)
    let registry_path = EventRegistry::default_path();
    let registry = match EventRegistry::open(&registry_path) {
        Ok(r) => r,
        Err(e) => {
            error!(
                "Failed to open registry at {}: {e}",
                registry_path.display()
            );
            std::process::exit(1);
        }
    };

    // Open the persistent tuple space SQLite
    let tuple_db_path = tuple_space_db_path();
    let tuple_db = match open_tuple_db(&tuple_db_path) {
        Ok(db) => db,
        Err(e) => {
            error!(
                "Failed to open tuple space at {}: {e}",
                tuple_db_path.display()
            );
            std::process::exit(1);
        }
    };

    // Write PID file
    if let Err(e) = write_pid_file() {
        error!("Failed to write PID file: {e}");
        std::process::exit(1);
    }

    // Prune old runs on startup
    if let Err(e) = registry.prune_old_runs(RETENTION_DAYS) {
        warn!("Failed to prune old runs: {e}");
    }

    // Set up signal handling
    let shutdown = Arc::new(AtomicBool::new(false));
    let reload = Arc::new(AtomicBool::new(false));

    // Register signal handlers
    {
        let shutdown_clone = Arc::clone(&shutdown);
        let reload_clone = Arc::clone(&reload);

        // SIGTERM -> graceful shutdown
        if let Ok(mut stream) = signal_hook::iterator::Signals::new([signal_hook::consts::SIGTERM])
        {
            let flag = Arc::clone(&shutdown_clone);
            std::thread::spawn(move || {
                if stream.forever().next().is_some() {
                    flag.store(true, Ordering::SeqCst);
                }
            });
        }

        // SIGHUP -> reload listeners (can fire multiple times)
        if let Ok(mut stream) = signal_hook::iterator::Signals::new([signal_hook::consts::SIGHUP]) {
            std::thread::spawn(move || {
                for _ in stream.forever() {
                    reload_clone.store(true, Ordering::SeqCst);
                }
            });
        }

        // SIGINT -> graceful shutdown (for foreground mode)
        if foreground {
            if let Ok(mut stream) =
                signal_hook::iterator::Signals::new([signal_hook::consts::SIGINT])
            {
                let flag = Arc::clone(&shutdown_clone);
                std::thread::spawn(move || {
                    if stream.forever().next().is_some() {
                        flag.store(true, Ordering::SeqCst);
                    }
                });
            }
        }
    }

    info!(
        "Daemon started (pid {}), polling tuple space at {}",
        std::process::id(),
        tuple_db_path.display()
    );

    // Run the event loop
    run_event_loop(&registry, &tuple_db, &log, shutdown, reload).await;

    // Cleanup
    remove_pid_file();
    let _ = std::fs::remove_file(colony_exec::viewport::url_file());
    let _ = std::fs::remove_file(colony_exec::ade::socket_path());
    info!("Daemon stopped");
}

/// Main event loop: poll tuples, match listeners, spawn handlers.
async fn run_event_loop(
    registry: &EventRegistry,
    tuple_db: &Connection,
    log: &EventLog,
    shutdown: Arc<AtomicBool>,
    reload: Arc<AtomicBool>,
) {
    match heartbeat::recover(log, "daemon") {
        Ok(dead) if !dead.is_empty() => {
            info!("Recovered runs that died with the last daemon: {dead:?}")
        }
        Ok(_) => {}
        Err(e) => warn!("Failed to recover dead runs: {e}"),
    }
    // After the runs: a released piece of work finds its station asleep.
    if let Err(e) = factory::recover(log) {
        warn!("Failed to release the factory's work: {e}");
    }
    let mut heartbeats = Heartbeats::default();
    heartbeats.catch_up(log);
    let mut line = factory::Line::default();
    let mut listeners = load_listeners(registry);
    let mut compiled_filters: HashMap<String, FilterExpr> = compile_filters(&listeners);
    let mut last_seen_id: i64 = get_max_rowid(tuple_db);
    let mut last_reload = Instant::now();
    let mut last_prune = Instant::now();
    let events_processed = Arc::new(AtomicU64::new(0));

    // Track which listeners have handlers currently running (skip-if-busy)
    let mut busy_listeners: HashSet<String> = HashSet::new();

    let mut handler_set: JoinSet<(String, handler::HandlerResult, EventListener, Vec<String>)> =
        JoinSet::new();

    let poll_interval = Duration::from_millis(POLL_INTERVAL_MS);

    loop {
        if shutdown.load(Ordering::SeqCst) {
            info!("Shutdown signal received, waiting for in-flight handlers...");
            // Wait up to 5s for handlers
            let deadline = Instant::now() + Duration::from_secs(5);
            while !handler_set.is_empty() && Instant::now() < deadline {
                if let Some(result) = handler_set.join_next().await {
                    handle_completed(result, registry, &mut busy_listeners);
                }
            }
            break;
        }

        // Reload listeners periodically or on SIGHUP
        if reload.load(Ordering::SeqCst)
            || last_reload.elapsed() > Duration::from_secs(REGISTRY_RELOAD_INTERVAL_SECS)
        {
            reload.store(false, Ordering::SeqCst);
            listeners = load_listeners(registry);
            compiled_filters = compile_filters(&listeners);
            last_reload = Instant::now();
            debug!("Reloaded {} listeners", listeners.len());
        }

        heartbeats.catch_up(log);
        if let Err(e) = line.catch_up(log) {
            warn!("Factory line: {e}");
        }

        // Prune old runs periodically
        if last_prune.elapsed() > Duration::from_secs(PRUNE_INTERVAL_SECS) {
            if let Err(e) = registry.prune_old_runs(RETENTION_DAYS) {
                warn!("Failed to prune old runs: {e}");
            }
            last_prune = Instant::now();
        }

        // Poll for new tuples
        let new_tuples = poll_new_tuples(tuple_db, last_seen_id);
        for (rowid, tuple_values) in &new_tuples {
            if *rowid > last_seen_id {
                last_seen_id = *rowid;
            }

            events_processed.fetch_add(1, Ordering::Relaxed);

            let Some(tuple_key) = tuple_values.first() else {
                continue;
            };

            // Match against listeners
            for listener in &listeners {
                // Pattern matching: exact match on tuple key
                if listener.pattern != *tuple_key {
                    continue;
                }

                // Skip if this listener already has a handler running
                if busy_listeners.contains(&listener.id) {
                    debug!(
                        "Skipping listener {} (busy)",
                        &listener.id[..8.min(listener.id.len())]
                    );
                    continue;
                }

                // Check global concurrency limit
                if handler_set.len() >= MAX_CONCURRENT_HANDLERS {
                    warn!("Max concurrent handlers ({MAX_CONCURRENT_HANDLERS}) reached, skipping");
                    break;
                }

                // Evaluate filter
                if let Some(filter_expr) = compiled_filters.get(&listener.id) {
                    if !evaluate_filter(filter_expr, tuple_values) {
                        debug!(
                            "Filter rejected for listener {}",
                            &listener.id[..8.min(listener.id.len())]
                        );
                        continue;
                    }
                }

                // Spawn handler
                let listener_clone = listener.clone();
                let values_clone = tuple_values.clone();
                busy_listeners.insert(listener.id.clone());

                info!(
                    "Spawning handler for {} -> {} (listener {})",
                    tuple_key,
                    listener.handler,
                    &listener.id[..8.min(listener.id.len())]
                );

                let lid = listener.id.clone();
                handler_set.spawn(async move {
                    let result = spawn_handler(&listener_clone, &values_clone).await;
                    (lid, result, listener_clone, values_clone)
                });
            }
        }

        // Reap completed handlers (non-blocking)
        while let Some(result) = handler_set.try_join_next() {
            handle_completed(result, registry, &mut busy_listeners);
        }

        // Sleep before next poll
        tokio::time::sleep(poll_interval).await;
    }
}

/// Handle a completed handler task.
fn handle_completed(
    result: Result<
        (String, handler::HandlerResult, EventListener, Vec<String>),
        tokio::task::JoinError,
    >,
    registry: &EventRegistry,
    busy_listeners: &mut HashSet<String>,
) {
    let Ok((listener_id, handler_result, listener, tuple_values)) = result else {
        warn!("Handler task panicked");
        return;
    };

    busy_listeners.remove(&listener_id);

    let exit_code = handler_result.exit_code.unwrap_or(-1);
    let short_id = &listener_id[..8.min(listener_id.len())];

    if exit_code == 0 {
        info!(
            "Handler {} completed: exit 0, {}ms",
            short_id, handler_result.duration_ms
        );
    } else {
        warn!(
            "Handler {} completed: exit {}, {}ms",
            short_id, exit_code, handler_result.duration_ms
        );
    }

    // Log the run
    let run = make_handler_run(&listener, &tuple_values, &handler_result);
    if let Err(e) = registry.log_handler_run(&run) {
        warn!("Failed to log handler run: {e}");
    }

    // If once=true, remove the listener
    if listener.once {
        info!("Removing one-shot listener {short_id}");
        if let Err(e) = registry.remove_listener(&listener_id) {
            warn!("Failed to remove one-shot listener: {e}");
        }
    }
}

/// Load enabled listeners from the registry.
fn load_listeners(registry: &EventRegistry) -> Vec<EventListener> {
    match registry.enabled_listeners() {
        Ok(listeners) => listeners,
        Err(e) => {
            warn!("Failed to load listeners: {e}");
            Vec::new()
        }
    }
}

/// Pre-compile filter expressions for all listeners with filters.
fn compile_filters(listeners: &[EventListener]) -> HashMap<String, FilterExpr> {
    let mut filters = HashMap::new();
    for listener in listeners {
        if !listener.filter.is_empty() {
            match parse_filter(&listener.filter) {
                Ok(expr) => {
                    filters.insert(listener.id.clone(), expr);
                }
                Err(e) => {
                    warn!(
                        "Invalid filter for listener {}: {e}",
                        &listener.id[..8.min(listener.id.len())]
                    );
                }
            }
        }
    }
    filters
}

// ---------------------------------------------------------------------------
// Heartbeats
// ---------------------------------------------------------------------------

/// The heartbeats this daemon runs: the checklists the event log says have one, and the
/// named agents that are awake, each with its own scheduler.
#[derive(Default)]
struct Heartbeats {
    /// The last event read.
    seq: i64,
    /// What the log says, folded.
    wanted: BTreeSet<PathBuf>,
    /// The schedulers running now.
    running: HashMap<PathBuf, HeartbeatScheduler>,
    /// Every named agent, folded from the log.
    agents: Agents,
    /// A scheduler per awake agent.
    agents_running: HashMap<String, HeartbeatScheduler>,
    /// Parked runs going on with their answers, by agent.
    resuming: HashMap<String, tokio::task::JoinHandle<()>>,
}

impl Heartbeats {
    /// Read the events appended since the last call, then start and stop schedulers to
    /// match. The first call replays the whole log.
    fn catch_up(&mut self, log: &EventLog) {
        let before = self.resuming.len();
        self.resuming.retain(|_, task| !task.is_finished());
        let mut changed = self.resuming.len() != before;
        let mut asked = Vec::new();
        loop {
            let page = match log.after(self.seq, 1000) {
                Ok(page) => page,
                Err(e) => {
                    warn!("Failed to read the event log: {e}");
                    return;
                }
            };
            let Some(tail) = page.last() else { break };
            self.seq = tail.seq;
            for ev in &page {
                heartbeat::apply(&mut self.wanted, ev);
                self.agents.apply(ev);
                if ev.kind == agents::BEAT_REQUESTED {
                    asked.extend(ev.subject.clone());
                }
                changed |= matches!(
                    ev.kind.as_str(),
                    heartbeat::HEARTBEAT_SET
                        | heartbeat::HEARTBEAT_PAUSED
                        | agents::AGENT_CREATED
                        | agents::AGENT_STATE_CHANGED
                        | agents::ASK_ANSWERED
                        | agents::ASK_DISMISSED
                );
            }
        }
        // A requested beat: restart a sleeping agent's scheduler, so its first tick is the
        // next beat, which is now. A running one keeps its scheduler.
        for subject in asked {
            let sleeping = self
                .agents
                .iter()
                .find(|a| a.address().to_string() == subject)
                .filter(|a| a.state == AgentState::Sleeping);
            if let Some(scheduler) = sleeping.and_then(|a| self.agents_running.remove(&a.name)) {
                let _ = scheduler.stop();
                changed = true;
            }
        }
        if changed {
            self.reconcile();
        }
    }

    fn reconcile(&mut self) {
        self.reconcile_agents();
        self.running.retain(|path, scheduler| {
            let keep = self.wanted.contains(path);
            if !keep {
                let _ = scheduler.stop();
                info!("Heartbeat stopped: {}", path.display());
            }
            keep
        });
        for path in &self.wanted {
            if self.running.contains_key(path) {
                continue;
            }
            match start_heartbeat(path) {
                Ok(scheduler) => {
                    info!("Heartbeat started: {}", path.display());
                    self.running.insert(path.clone(), scheduler);
                }
                Err(e) => warn!("Heartbeat for {} not started: {e}", path.display()),
            }
        }
    }
}

impl Heartbeats {
    /// Run a scheduler for each sleeping or running agent and stop the rest; go on with
    /// each parked run with no ask open.
    // An agent running here is this daemon's own run: `heartbeat::recover` answered any left
    // by an earlier daemon before the first reconcile.
    fn reconcile_agents(&mut self) {
        for agent in self.agents.iter().filter(|a| a.ready_to_resume()) {
            if self.resuming.contains_key(&agent.name) {
                continue;
            }
            let name = agent.name.clone();
            info!("Agent {name}: no ask open, going on from its run");
            let task = tokio::task::spawn_blocking({
                let name = name.clone();
                move || {
                    if let Err(e) = heartbeat::resume_agent(&name, "daemon") {
                        warn!("Agent {name}: resume failed: {e}");
                    }
                }
            });
            self.resuming.insert(name, task);
        }
        let resuming = &self.resuming;
        let awake = |a: &agents::AgentRecord| {
            matches!(a.state, AgentState::Sleeping | AgentState::Running)
                // A station of the factory line runs when there is work, not on a beat.
                && !a.spec.on_work
                && !resuming.contains_key(&a.name)
        };
        let agents = &self.agents;
        self.agents_running.retain(|name, scheduler| {
            let keep = agents.get(name).is_some_and(awake);
            if !keep {
                let _ = scheduler.stop();
                info!("Agent {name}: heartbeat stopped");
            }
            keep
        });
        for agent in self.agents.iter().filter(|a| awake(a)) {
            if self.agents_running.contains_key(&agent.name) {
                continue;
            }
            let now = chrono::Utc::now().timestamp_millis();
            let due = agent.next_beat_ms().unwrap_or(now);
            let first = Duration::from_millis(u64::try_from(due - now).unwrap_or(0));
            match start_agent(&agent.name, first) {
                Ok(scheduler) => {
                    info!("Agent {}: next beat in {}s", agent.name, first.as_secs());
                    self.agents_running.insert(agent.name.clone(), scheduler);
                }
                Err(e) => warn!("Agent {}: heartbeat not started: {e}", agent.name),
            }
        }
    }
}

fn start_agent(
    name: &str,
    first: Duration,
) -> Result<HeartbeatScheduler, heartbeat::HeartbeatError> {
    let path = agents::checklist_path(name);
    let scheduler = HeartbeatScheduler::new("daemon");
    scheduler.set_agent(name);
    let found = scheduler.discover(path.parent().unwrap_or(&path))?;
    if found != path {
        return Err(heartbeat::HeartbeatError::NotFound);
    }
    scheduler.start_after(first)?;
    Ok(scheduler)
}

fn start_heartbeat(path: &Path) -> Result<HeartbeatScheduler, heartbeat::HeartbeatError> {
    let scheduler = HeartbeatScheduler::new("daemon");
    let found = scheduler.discover(path.parent().unwrap_or(path))?;
    if found != path {
        // The checklist is gone and discovery walked up to another one.
        return Err(heartbeat::HeartbeatError::NotFound);
    }
    scheduler.start()?;
    Ok(scheduler)
}

/// Take the per-user daemon lock. `None` when another daemon holds it. The lock lasts
/// as long as the returned file is open, and the OS drops it if the daemon dies.
fn take_lock() -> std::io::Result<Option<std::fs::File>> {
    use std::os::unix::io::AsRawFd;
    let path = daemon_pid_path().with_file_name("router.lock");
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)?;
    // SAFETY: flock on a file descriptor we own and keep open; it has no other effect.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(Some(file));
    }
    let err = std::io::Error::last_os_error();
    if err.kind() == std::io::ErrorKind::WouldBlock {
        Ok(None)
    } else {
        Err(err)
    }
}

// ---------------------------------------------------------------------------
// Tuple space SQLite polling
// ---------------------------------------------------------------------------

/// Default path to the persistent tuple space database.
fn tuple_space_db_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    std::path::Path::new(&home).join(".config/colony/tuple-space.db")
}

/// Open the tuple space SQLite database (read-only).
fn open_tuple_db(path: &PathBuf) -> Result<Connection, rusqlite::Error> {
    if !path.exists() {
        // Create the database if it does not exist yet
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
    }

    let db = Connection::open(path)?;
    // Ensure the tuples table exists (in case the tuple space has not been used yet)
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS tuples (
            id TEXT PRIMARY KEY,
            fields TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            expires_at INTEGER,
            source TEXT,
            length INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_length ON tuples(length);",
    )?;
    Ok(db)
}

/// Get the maximum rowid from the tuples table (for tracking "last seen").
fn get_max_rowid(db: &Connection) -> i64 {
    db.query_row("SELECT COALESCE(MAX(rowid), 0) FROM tuples", [], |row| {
        row.get(0)
    })
    .unwrap_or(0)
}

/// Poll for tuples with rowid greater than `last_seen`.
///
/// Returns a list of (rowid, tuple_values) pairs where tuple_values
/// is the parsed JSON fields array converted to strings.
fn poll_new_tuples(db: &Connection, last_seen: i64) -> Vec<(i64, Vec<String>)> {
    let mut stmt =
        match db.prepare("SELECT rowid, fields FROM tuples WHERE rowid > ?1 ORDER BY rowid") {
            Ok(s) => s,
            Err(e) => {
                warn!("Failed to prepare tuple poll query: {e}");
                return Vec::new();
            }
        };

    let mut results = Vec::new();
    let rows = match stmt.query_map(rusqlite::params![last_seen], |row| {
        let rowid: i64 = row.get(0)?;
        let fields_json: String = row.get(1)?;
        Ok((rowid, fields_json))
    }) {
        Ok(r) => r,
        Err(e) => {
            warn!("Failed to poll tuples: {e}");
            return Vec::new();
        }
    };

    for row in rows {
        let Ok((rowid, fields_json)) = row else {
            continue;
        };

        // Parse JSON fields array into string values
        let values = parse_tuple_fields(&fields_json);
        if !values.is_empty() {
            results.push((rowid, values));
        }
    }

    results
}

/// Parse the JSON fields array into a flat list of string values.
///
/// Tuple fields are stored as a JSON array of `colony_tuple::Value` variants.
/// We extract the string representation of each field.
fn parse_tuple_fields(fields_json: &str) -> Vec<String> {
    let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(fields_json) else {
        return Vec::new();
    };

    arr.iter()
        .map(|v| {
            // colony_tuple::Value serializes as {"Str": "value"} etc.
            if let Some(obj) = v.as_object() {
                if let Some(s) = obj.get("Str").and_then(|v| v.as_str()) {
                    return s.to_string();
                }
                if let Some(n) = obj.get("Int").and_then(|v| v.as_i64()) {
                    return n.to_string();
                }
                if let Some(n) = obj.get("Float").and_then(|v| v.as_f64()) {
                    return n.to_string();
                }
                if let Some(b) = obj.get("Bool").and_then(|v| v.as_bool()) {
                    return b.to_string();
                }
                if obj.contains_key("Null") {
                    return String::new();
                }
            }
            // Fallback: use raw JSON representation
            v.to_string()
        })
        .collect()
}

// ---------------------------------------------------------------------------
// PID file management
// ---------------------------------------------------------------------------

/// Write the current process PID to the PID file.
fn write_pid_file() -> Result<(), std::io::Error> {
    let path = daemon_pid_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, std::process::id().to_string())
}

/// Remove the PID file.
fn remove_pid_file() {
    let _ = std::fs::remove_file(daemon_pid_path());
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use colony_exec::events::HandlerType;

    #[test]
    fn test_parse_tuple_fields_str() {
        let json = r#"[{"Str":"http_request"},{"Str":"GET"},{"Str":"/api"},{"Str":"200"}]"#;
        let values = parse_tuple_fields(json);
        assert_eq!(values, vec!["http_request", "GET", "/api", "200"]);
    }

    #[test]
    fn test_parse_tuple_fields_mixed() {
        let json = r#"[{"Str":"event"},{"Int":42},{"Float":3.14},{"Bool":true},{"Null":null}]"#;
        let values = parse_tuple_fields(json);
        assert_eq!(values, vec!["event", "42", "3.14", "true", ""]);
    }

    #[test]
    fn test_parse_tuple_fields_empty() {
        let values = parse_tuple_fields("[]");
        assert!(values.is_empty());
    }

    #[test]
    fn test_parse_tuple_fields_invalid() {
        let values = parse_tuple_fields("not json");
        assert!(values.is_empty());
    }

    #[test]
    fn test_tuple_space_db_path() {
        let path = tuple_space_db_path();
        let path_str = path.to_string_lossy();
        assert!(path_str.contains("colony/tuple-space.db"));
    }

    #[test]
    fn test_compile_filters_empty() {
        let filters = compile_filters(&[]);
        assert!(filters.is_empty());
    }

    #[test]
    fn test_compile_filters_with_filter() {
        let listener = EventListener {
            id: "test-id".to_string(),
            pattern: "http_request".to_string(),
            handler: "echo".to_string(),
            handler_type: HandlerType::CommandEval,
            filter: "$4 >= 500".to_string(),
            once: false,
            enabled: true,
            description: String::new(),
            created_at: 0,
        };
        let filters = compile_filters(&[listener]);
        assert_eq!(filters.len(), 1);
        assert!(filters.contains_key("test-id"));
    }
}
