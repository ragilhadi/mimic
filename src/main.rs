mod collections;
mod cors;
mod faker;
mod handler;
mod loader;
mod matcher;
mod openapi;
mod proxy;
mod regex_cache;
mod template;
mod types;
mod validate;

use axum::{
    routing::{any, get, post, put},
    Router,
};
use handler::{
    admin_dashboard, clear_requests, configured_active_tags, configured_bind_address,
    configured_port_checked, count_requests, create_runtime_mock, delete_runtime_mock,
    disable_runtime_mock, enable_runtime_mock, export_har, force_reload, get_scenario,
    handle_request, health_check, list_mocks, list_requests, list_sequences, max_body_size,
    max_log_entries, reset_all, reset_sequences, set_scenario, update_runtime_mock, AppState,
};
use loader::load_mocks;
use std::collections::{HashMap, HashSet};
use std::env;
use std::net::SocketAddr;
use tower_http::trace::TraceLayer;
use tracing::{debug, error, info, warn};
use tracing_subscriber::{fmt, prelude::*, EnvFilter};

/// What the command line asks `mimic` to do.
#[derive(Debug, PartialEq, Eq)]
enum Command {
    /// `mimic import-openapi ...` (arguments after the subcommand)
    Import(Vec<String>),
    /// `mimic validate ...` (arguments after the subcommand)
    Validate(Vec<String>),
    Help,
    Version,
    /// An argument that is not a subcommand or flag Mimic knows. Starting a
    /// server for it would turn a typo (`mimic --hlep`) into a listening port.
    Unknown(String),
    Server,
}

/// Decide what `args` (as from `env::args()`, program name first) asks for.
fn parse_command(args: &[String]) -> Command {
    match args.get(1).map(String::as_str) {
        None => Command::Server,
        Some("import-openapi") => Command::Import(args[2..].to_vec()),
        Some("validate") => Command::Validate(args[2..].to_vec()),
        Some("--help" | "-h" | "help") => Command::Help,
        Some("--version" | "-V" | "version") => Command::Version,
        Some(other) => Command::Unknown(other.to_string()),
    }
}

/// Usage text for the top-level command.
const USAGE: &str = "\
Usage: mimic [COMMAND]

Run with no arguments to start the mock server (configured through MIMIC_*
environment variables, PORT and RUST_LOG).

Commands:
  import-openapi <spec>   Generate mock files from an OpenAPI 3.x spec
  validate [dir]          Check a mocks directory without starting the server
  help, --help, -h        Print this help
  version, --version, -V  Print the version
";

/// Application entry point.
///
/// Dispatches the one-off subcommands (`import-openapi`, `validate`) if one
/// was asked for, otherwise starts the mock server. The subcommand checks
/// happen before the async runtime spins up: both are plain blocking file
/// I/O and have no business starting a server.
fn main() {
    let args: Vec<String> = env::args().collect();
    match parse_command(&args) {
        Command::Import(rest) => std::process::exit(run_import(&rest)),
        Command::Validate(rest) => std::process::exit(validate::run_validate(&rest)),
        Command::Help => print!("{USAGE}"),
        Command::Version => println!("mimic {}", env!("CARGO_PKG_VERSION")),
        Command::Unknown(arg) => {
            eprintln!("error: unrecognized argument '{arg}'\n");
            eprint!("{USAGE}");
            std::process::exit(2);
        }
        Command::Server => run_server(),
    }
}

/// Run the `import-openapi` subcommand, returning the process exit code.
fn run_import(args: &[String]) -> i32 {
    match openapi::run_import(args) {
        Ok((written, base_path)) => {
            for path in &written {
                println!("{}", path.display());
            }
            if base_path.is_empty() {
                println!("✅ Generated {} mock file(s)", written.len());
            } else {
                // The prefix is never a surprise discovered at request time.
                println!(
                    "✅ Generated {} mock file(s) under {base_path}",
                    written.len()
                );
            }
            if let Some(out_dir) = written.first().and_then(|p| p.parent()) {
                print_serve_hint(out_dir);
            }
            0
        }
        Err(openapi::ImportError::Usage(message)) => {
            // An empty message means `--help`, which isn't an error.
            if message.is_empty() {
                print!("{}", openapi::USAGE);
                return 0;
            }
            eprintln!("error: {}", message);
            eprint!("\n{}", openapi::USAGE);
            2
        }
        Err(e) => {
            eprintln!("error: {}", e);
            1
        }
    }
}

/// Tell the operator how to make the server serve what the importer just
/// wrote.
///
/// The default output directory sits under `./mocks`, which the server reads
/// by default on a local run — but not when it resolves the Docker mount or a
/// directory named by `MIMIC_MOCKS_DIR`, and not when `--out` pointed
/// somewhere else entirely. Rather than assume, this prints whichever of the
/// two statements is true right now.
fn print_serve_hint(out_dir: &std::path::Path) {
    let resolved = loader::resolve_mocks_dir();
    let already_served = std::path::Path::new(&resolved.path)
        .canonicalize()
        .ok()
        .zip(out_dir.canonicalize().ok())
        .is_some_and(|(root, out)| out.starts_with(root));

    if already_served {
        println!(
            "   {} is already the directory Mimic reads — start it with: mimic",
            resolved.path
        );
    } else {
        println!(
            "   Serve them with: {}={} mimic",
            loader::MOCKS_DIR_ENV,
            out_dir.display()
        );
    }
}

/// Initializes logging, loads mock configurations, sets up the HTTP server,
/// and starts listening for incoming requests.
#[tokio::main]
async fn run_server() {
    // Initialize tracing/logging
    init_logging();

    info!("🧩 Starting Mimic Mock API Server");

    // Where mocks are read from: MIMIC_MOCKS_DIR, else /app/mocks when it
    // exists (the Docker image), else ./mocks.
    let mocks_dir = loader::resolve_mocks_dir();

    // Get port from environment variable
    let port = configured_port_checked().unwrap_or_else(|e| fatal(&e));

    // Address to bind to: MIMIC_BIND_ADDRESS, else 0.0.0.0 (every interface),
    // unchanged from before this setting existed. A value that's set but
    // doesn't parse fails startup rather than silently falling back — binding
    // wider than the operator asked for is the one outcome this setting
    // exists to prevent.
    let bind_address = configured_bind_address().unwrap_or_else(|e| fatal(&e));

    // Scenario selection: which tagged mock groups start out matchable
    let active_tags = configured_active_tags();

    // Which method+path pairs Mimic answers itself, and therefore can't serve
    // from a mock.
    let reserved = handler::ReservedRoutes::from_env();

    // What is scrubbed from the bodies the request log keeps, and whether the
    // admin API that serves them is behind a token.
    let redaction = handler::BodyRedaction::from_env();
    let admin_token = handler::configured_admin_token();

    info!("Configuration:");
    info!(
        "  Mocks directory: {} ({})",
        mocks_dir.path,
        mocks_dir.origin.describe()
    );
    info!("  Bind address: {}", bind_address);
    info!("  Port: {}", port);
    info!("  Max request body: {} bytes", max_body_size());
    match active_tags.as_ref() {
        Some(tags) => {
            let mut names: Vec<&str> = tags.iter().map(String::as_str).collect();
            names.sort();
            info!("  Active scenario tags: {}", names.join(", "));
        }
        None => info!("  Active scenario tags: (none — all mocks matchable)"),
    }
    match max_log_entries() {
        0 => info!("  Request log: unbounded"),
        n => info!("  Request log: last {} request(s)", n),
    }
    info!(
        "  Health check: {}",
        reserved.health.as_deref().unwrap_or("(disabled)")
    );
    info!(
        "  Admin API: {}{}",
        reserved
            .admin_prefix
            .as_deref()
            .map_or("(disabled)".to_string(), |prefix| format!("{}/*", prefix)),
        if admin_token.is_some() {
            " (bearer token required)"
        } else {
            " (unauthenticated)"
        }
    );
    if redaction.disabled {
        info!(
            "  Stored bodies: none ({}=true)",
            handler::DISABLE_BODY_LOG_ENV
        );
    } else if redaction.fields.is_empty() {
        info!(
            "  Stored bodies: verbatim, no field redaction ({}= is empty)",
            handler::REDACT_BODY_FIELDS_ENV
        );
    } else {
        let mut fields: Vec<&str> = redaction.fields.iter().map(String::as_str).collect();
        fields.sort();
        info!("  Redacted body fields: {}", fields.join(", "));
    }
    // Logged at startup because a CORS setup that isn't taking effect is
    // otherwise diagnosed from the browser console, which only ever says the
    // header was missing.
    match cors::configured() {
        Some(config) => {
            let origins = match &config.origins {
                cors::OriginRule::Any => "*".to_string(),
                cors::OriginRule::List(list) => list.join(", "),
            };
            info!(
                "  CORS: enabled (origins: {}; methods: {}; credentials: {}; max-age: {}s)",
                origins,
                config.methods.join(", "),
                config.credentials,
                config.max_age
            );
        }
        None => info!("  CORS: disabled (set MIMIC_CORS=true to enable)"),
    }

    // Proxy/passthrough: forward a request that matches no local mock to a
    // real upstream instead of 404ing, optionally recording it as a new mock.
    let proxy_config = proxy::configured_proxy_config(port).map(std::sync::Arc::new);
    match proxy_config.as_ref() {
        Some(cfg) => info!(
            "  Proxy upstream: {} (record={}, timeout={}ms)",
            cfg.upstream, cfg.record, cfg.timeout_ms
        ),
        None => info!("  Proxy upstream: (none — unmatched requests return 404)"),
    }

    // Load mock configurations
    let mocks = load_mocks(&mocks_dir.path);
    let mut shadowed = {
        let m = mocks.read().await;
        info!("Loaded {} mock(s)", m.len());
        if m.is_empty() {
            warn_empty_mock_set(&mocks_dir);
        }
        let shadowed = shadowed_mocks(&m, &reserved);
        warn_about_shadowed_mocks(&shadowed);
        shadowed
    };

    // Create application state
    let state = AppState::with_active_tags(mocks.clone(), active_tags)
        .with_reserved(reserved)
        .with_redaction(redaction)
        .with_admin_token(admin_token)
        .with_mocks_dir(mocks_dir.path.clone())
        .with_proxy_config(proxy_config);

    // Spawn background task for hot-reloading mock files
    const RELOAD_INTERVAL_SECS: u64 = 2;
    let reload_mocks = mocks;
    // The reloader watches the directory that was actually resolved, not a
    // second copy of the resolution rule that could disagree with it.
    let reload_dir = mocks_dir.path.clone();
    // Per-mock state the reloader has to reconcile against the new mock set.
    let reload_counters = state.sequence_counters.clone();
    let reload_hits = state.mock_hits.clone();
    let reload_reserved = state.reserved.clone();
    // The runtime layer the install merges back in (#153): cloned before the
    // spawn so the loop can read it without owning all of `state`.
    let reload_runtime = state.runtime_mocks.clone();
    // Woken by `POST /admin/reload` to install a cycle immediately instead of
    // waiting out the polling interval (#149).
    let reload_trigger = std::sync::Arc::new(tokio::sync::Notify::new());
    let state_for_router = state.with_reload_trigger(reload_trigger.clone());
    tokio::spawn(async move {
        let mut interval =
            tokio::time::interval(std::time::Duration::from_secs(RELOAD_INTERVAL_SECS));
        // tokio::time::interval fires immediately on creation; skip the first
        // tick to avoid redundantly reloading mocks that were just loaded at startup.
        interval.tick().await;
        // Carries fingerprints and fixture bytes across cycles, so an idle
        // server with unchanged mock files does no re-reading and no
        // re-parsing after startup — see #110. Owned by this loop and moved
        // into and back out of each `spawn_blocking` call.
        let mut cache = loader::LoaderCache::new();
        // Whether the last cycle ended with per-file errors, i.e. whether the
        // installed store holds routes carried forward by `apply_reload`.
        let mut had_errors = false;
        loop {
            // Wake on the timer or on `POST /admin/reload` — either runs one
            // full reload cycle, so a forced reload never races the timer:
            // both paths converge on the same install.
            tokio::select! {
                _ = interval.tick() => {}
                _ = reload_trigger.notified() => {
                    // `notify_one` from the admin endpoint. A notify that
                    // arrives while a cycle is running is coalesced by
                    // `Notify`; the next pass picks it up.
                    debug!("🔄 Hot reload: forced by admin endpoint");
                }
            }
            let mocks_dir = reload_dir.clone();
            // Run blocking file I/O off the async runtime to avoid stalling request handling
            let (outcome, returned_cache) = tokio::task::spawn_blocking(move || {
                let outcome = loader::load_mocks_map_hot_reload(&mocks_dir, &mut cache);
                (outcome, cache)
            })
            .await
            .unwrap_or_else(|e| {
                warn!("Hot reload task panicked: {}", e);
                (
                    loader::ReloadOutcome {
                        result: loader::LoadResult {
                            mocks: std::collections::HashMap::new(),
                            errors: vec![loader::LoadError {
                                file: reload_dir.clone().into(),
                                element: None,
                                message: "hot-reload task panicked".to_string(),
                            }],
                            files: 0,
                        },
                        changed: true,
                    },
                    loader::LoaderCache::new(),
                )
            });
            cache = returned_cache;

            // A cycle that finds nothing new still has to install its result
            // when the previous one carried routes forward past a broken file:
            // the error clearing (the file fixed *or deleted*) is itself the
            // change, and skipping it left deleted mocks being served.
            let has_errors = !outcome.result.errors.is_empty();
            let install = reload_needs_install(outcome.changed, has_errors, had_errors);
            had_errors = has_errors;
            if !install {
                // Nothing added, removed, or edited since last cycle: no
                // write lock, no shadow-mock diff, no counter pruning.
                debug!("🔄 Hot reload: no changes detected");
                continue;
            }
            let result = outcome.result;

            // The mock lock is released before the counter locks are taken:
            // `list_sequences` reads counters and then mocks, so holding both
            // in the opposite order here would be a deadlock waiting to happen.
            let live = {
                let mut store = reload_mocks.write().await;
                let old_len = store.len();
                let runtime_mocks = {
                    let runtime = reload_runtime.read().await;
                    runtime.clone()
                };
                *store = apply_reload(&store, result, &runtime_mocks);
                let new_len = store.len();
                if old_len != new_len {
                    info!(
                        "🔄 Hot reload: mocks updated ({} -> {} endpoint(s))",
                        old_len, new_len
                    );
                } else {
                    debug!(
                        "🔄 Hot reload: mocks reloaded ({} endpoint(s), no changes)",
                        new_len
                    );
                }
                // Warn only when the set changes: this loop runs every two
                // seconds, and a collision that has already been reported does
                // not need reporting 30 times a minute.
                let current = shadowed_mocks(&store, &reload_reserved);
                if current != shadowed {
                    warn_about_shadowed_mocks(&current);
                    shadowed = current;
                }
                live_identities(&store)
            };

            prune_stale_state(&reload_counters, &reload_hits, &live).await;
        }
    });

    // Read before `create_router` takes the state: the banner below has to
    // name the health path that was actually registered.
    let health_path = state_for_router.reserved.health.clone();

    // Build router
    let app = create_router(state_for_router);

    // Create server address
    let addr = SocketAddr::new(bind_address, port);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .unwrap_or_else(|e| fatal(&format!("Failed to bind to {}: {}", addr, e)));

    info!("🚀 Server listening on http://{}", addr);
    if let Some(path) = health_path {
        info!("📋 Health check available at http://{}{}", addr, path);
    }
    info!("🔄 Hot reload enabled (checking every 2s)");

    // Start server. On SIGTERM/SIGINT it stops accepting connections and lets
    // in-flight requests finish, bounded by `SHUTDOWN_GRACE`.
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .unwrap_or_else(|e| fatal(&format!("Server error: {}", e)));
    info!("Server stopped");
}

/// How long in-flight requests get to finish after a shutdown signal before
/// the process exits anyway. A `delay_ms` mock or a stuck client must not be
/// able to hold a container past its orchestrator's grace period.
const SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// Resolves on the first SIGINT or (on Unix) SIGTERM, then arms the forced-exit
/// timer. Without a handler a process running as PID 1 ignores SIGTERM, so
/// `docker stop` waited out its grace period and killed the server mid-request.
async fn shutdown_signal() {
    let ctrl_c = async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut stream) => {
                stream.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }

    info!(
        "Shutdown signal received: draining in-flight requests (up to {}s)",
        SHUTDOWN_GRACE.as_secs()
    );
    tokio::spawn(async {
        tokio::time::sleep(SHUTDOWN_GRACE).await;
        warn!("Shutdown grace period elapsed; exiting with requests still in flight");
        std::process::exit(1);
    });
}

/// Report a startup configuration error in one line and exit non-zero.
///
/// Used instead of `panic!`, which prints a thread name and a source location
/// where the operator needed to read "PORT is set to 'abc'".
fn fatal(message: &str) -> ! {
    error!("{}", message);
    eprintln!("error: {}", message);
    std::process::exit(1);
}

/// One mock that will never serve a request because Mimic answers its
/// method+path itself: the file it came from, and what claims the route.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ShadowedMock {
    method: String,
    path: String,
    source: String,
    owner: &'static str,
}

/// Every loaded mock a reserved route shadows, sorted so the set can be
/// compared between reloads.
fn shadowed_mocks(
    store: &HashMap<String, Vec<types::MockConfig>>,
    reserved: &handler::ReservedRoutes,
) -> Vec<ShadowedMock> {
    let mut found: Vec<ShadowedMock> = store
        .values()
        .flatten()
        .filter_map(|mock| {
            reserved
                .reservation_for(&mock.method, &mock.path)
                .map(|owner| ShadowedMock {
                    method: mock.method.clone(),
                    path: mock.path.clone(),
                    source: mock
                        .source_label()
                        .unwrap_or_else(|| "(built in-process)".to_string()),
                    owner,
                })
        })
        .collect();
    found.sort();
    found
}

/// Say out loud that a mock is loaded and unreachable.
///
/// Explicit routes are matched ahead of the fallback by design, so such a mock
/// parses, registers, is listed by `/admin/mocks`, and then sits at `hits: 0`
/// forever. Nothing else in the system can report it: the request never
/// reaches `handle_request`, so it is never recorded, and the dashboard —
/// whose whole premise is reading *why* a request didn't match — is blind to
/// precisely this one.
fn warn_about_shadowed_mocks(shadowed: &[ShadowedMock]) {
    for mock in shadowed {
        warn!(
            "{} declares {} {}, which is reserved by {} and will never be served. \
             Move it, or free the route (see MIMIC_HEALTH_PATH / MIMIC_ADMIN_PREFIX / \
             MIMIC_DISABLE_ADMIN).",
            mock.source, mock.method, mock.path, mock.owner
        );
    }
}

/// Every mock identity a mock map currently registers.
fn live_identities(
    store: &HashMap<String, Vec<types::MockConfig>>,
) -> HashSet<types::MockIdentity> {
    store
        .iter()
        .flat_map(|(key, list)| {
            list.iter()
                .enumerate()
                .map(move |(index, mock)| types::MockIdentity::of(mock, key, index))
        })
        .collect()
}

/// Drop per-mock state belonging to mocks the latest reload no longer loads.
///
/// A counter for a deleted mock used to be left behind indefinitely: harmless
/// on its own, except that its key was a *position*, so the next mock to land
/// in that slot inherited a half-consumed sequence and someone else's hit
/// count. Identities are stable now, which stops the misattribution — but an
/// orphan still has to go, or `/admin/sequences` accumulates rows for files
/// that no longer exist and `/admin/mocks` reports totals nothing can explain.
///
/// A mock that merely stops parsing keeps its state: `apply_reload` carries
/// its last-known-good route forward, so it's still registered and still live.
async fn prune_stale_state(
    counters: &types::SequenceCounters,
    hits: &handler::MockHits,
    live: &HashSet<types::MockIdentity>,
) {
    let dropped = {
        let mut counters = counters.write().await;
        let before = counters.len();
        counters.retain(|identity, _| live.contains(identity));
        before - counters.len()
    };

    {
        let mut hits = hits.write().await;
        hits.retain(|identity, _| live.contains(identity));
    }

    if dropped > 0 {
        info!(
            "🔄 Hot reload: dropped {} sequence counter(s) for mocks that are no longer loaded",
            dropped
        );
    }
}

/// Explain a startup that registered no mocks at all.
///
/// A server answering `404 mock not found` for everything is indistinguishable
/// from a server that loaded fine, so the two ways of getting there are named
/// separately: the directory isn't there, or it is there and holds no mock
/// files. Previously both produced the same near-silence.
fn warn_empty_mock_set(dir: &loader::ResolvedMocksDir) {
    if !dir.exists {
        warn!(
            "No mocks loaded: '{}' does not exist. Point Mimic at your mocks with {}=<dir>, \
             or create '{}' next to the working directory.",
            dir.path,
            loader::MOCKS_DIR_ENV,
            dir.path
        );
    } else {
        warn!(
            "No mocks loaded: '{}' exists but contains no readable *.json/*.yaml/*.yml mock \
             files (subdirectories are searched too). Every request will answer 404 mock not found.",
            dir.path
        );
    }
}

/// Whether a hot-reload cycle's result must be installed.
///
/// `changed` is the loader's own verdict; errors force an install because
/// `apply_reload` merges last-known-good routes in for them; and a cycle that
/// *had* errors before but has none now must install too, to replace that merge
/// with the clean result.
fn reload_needs_install(changed: bool, has_errors: bool, had_errors: bool) -> bool {
    changed || has_errors || had_errors
}

/// Build the mock map a hot-reload cycle should install, given what's
/// currently registered and what the cycle managed to load.
///
/// A clean cycle replaces the map outright. A cycle with per-file errors —
/// one file mid-save, one teammate's typo — applies every mock that *did*
/// parse, so unrelated edits still take effect, and carries forward the
/// previously-registered mocks **of the files that failed**. That keeps a broken
/// file's own route serving its last-known-good response instead of
/// disappearing and reappearing as the file is fixed.
///
/// The carry is element-aware for array files: an error naming element `i`
/// (`orders.json#2`) carries forward only that element's own last-known-good
/// mock, so its siblings are replaced by their fresh versions instead of
/// being duplicated alongside them. Only the failed files' mocks are carried:
/// a mock whose file was deleted, or whose `path` was edited, is not "broken"
/// and must go, whether or not some other file happens to be failing at the
/// same time.
///
/// Also the installer `POST /admin/reload` runs when no background reloader
/// exists — one implementation, two callers.
///
/// Runtime mocks (#153) survive every cycle: `runtime` names the mocks
/// registered via `POST /admin/mocks`, and the install re-merges them under
/// their stable ids after the file-backed map is replaced, whatever the
/// cycle's errors did. The `current` map (with its runtime mocks in place)
/// is what the failed-file carry reads — the runtime layer must not be
/// double-carried as "failed files" too.
pub fn apply_reload(
    current: &HashMap<String, Vec<types::MockConfig>>,
    result: loader::LoadResult,
    runtime: &HashMap<String, types::MockConfig>,
) -> HashMap<String, Vec<types::MockConfig>> {
    let mut merged = reload_file_layer(current, result);
    // A persisted runtime mock also appears in the file scan. Keep one
    // live entry, and ignore a scan result whose backing file was deleted
    // while the scan was running.
    merged.retain(|_, bucket| {
        bucket.retain(|mock| {
            let Some(path) = mock.source.as_deref().map(std::path::Path::new) else {
                return true;
            };
            let Some(id) = path.file_stem().and_then(|id| id.to_str()) else {
                return true;
            };
            if path.parent().and_then(|parent| parent.file_name())
                == Some(std::ffi::OsStr::new(loader::RUNTIME_DIR))
                && path.extension() == Some(std::ffi::OsStr::new("json"))
                && handler::is_runtime_id_shaped(id)
            {
                return !runtime.contains_key(id) && path.exists();
            }
            true
        });
        !bucket.is_empty()
    });
    for mock in runtime.values() {
        let key = types::create_mock_key(&mock.method, &mock.path);
        merged.entry(key).or_default().push(mock.clone());
    }
    merged
}

/// The file-backed half of [`apply_reload`]: install the cycle's result,
/// carrying last-known-good routes for the files that failed.
fn reload_file_layer(
    current: &HashMap<String, Vec<types::MockConfig>>,
    result: loader::LoadResult,
) -> HashMap<String, Vec<types::MockConfig>> {
    if result.errors.is_empty() {
        return result.mocks;
    }
    let applied = result.mocks.len();
    let mut merged = result.mocks;
    let mut touched: HashSet<String> = HashSet::new();
    for (key, mocks) in current {
        for mock in mocks {
            // A failed path may be a directory (unreadable, or gone), in which
            // case everything under it is carried.
            let from_failed = mock.source.as_deref().is_some_and(|source| {
                result.errors.iter().any(|error| {
                    std::path::Path::new(source).starts_with(error.file.as_path())
                        && match error.element {
                            // The whole file failed: everything it
                            // registered last cycle is carried.
                            None => true,
                            // Only element `element` failed: carry its
                            // own mock and nothing else.
                            Some(index) => mock.source_index == Some(index),
                        }
                })
            });
            if from_failed {
                merged.entry(key.clone()).or_default().push(mock.clone());
                touched.insert(key.clone());
            }
        }
    }
    // Same order the loader produces: by source file, then element within a
    // file. The numeric element index matters — `orders.json#2` sorts before
    // `orders.json#10` only as a number — and it must not fall back to the
    // HashMap's iteration order for mocks that share a source file.
    for key in &touched {
        if let Some(bucket) = merged.get_mut(key) {
            bucket.sort_by(|a, b| {
                (a.source.as_deref(), a.source_index).cmp(&(b.source.as_deref(), b.source_index))
            });
        }
    }
    let retained = merged.len() - applied;

    // The loader no longer logs per-file failures itself — the result carries
    // them — so this summary names each target and why it failed. A line
    // saying "1 file failed" sent someone scrolling; name the file.
    warn!(
        "🔄 Hot reload: {} load error(s); applied {} endpoint(s) that parsed, \
         kept {} previously-registered endpoint(s)",
        result.errors.len(),
        applied,
        retained
    );
    for error in &result.errors {
        warn!(
            "🔄 Hot reload: failed to load {}: {}",
            error.target(),
            error.message
        );
    }

    merged
}

/// Build the HTTP router.
///
/// Every built-in route carries `.fallback(handle_request)`: a method the
/// route doesn't declare — `POST /health`, `PUT /admin/requests` — used to get
/// a bare `405 Method Not Allowed` from axum's method router, a response shape
/// Mimic doesn't document and never records in the request log. Those requests
/// now reach the normal pipeline, so they can be mocked, and are answered with
/// the documented `mock not found` body when they aren't.
///
/// Which routes exist at all comes from `state.reserved`, so `MIMIC_HEALTH_PATH`
/// and `MIMIC_ADMIN_PREFIX` / `MIMIC_DISABLE_ADMIN` can hand these paths back
/// to an API that genuinely owns them.
fn create_router(state: AppState) -> Router {
    let reserved = state.reserved.clone();
    let mut router = Router::new();

    if let Some(health_path) = reserved.health.as_deref() {
        router = router.route(health_path, get(health_check).fallback(handle_request));
    }

    if let Some(prefix) = reserved.admin_prefix.as_deref() {
        let at = |suffix: &str| format!("{}{}", prefix, suffix);
        router = router
            // Admin dashboard and request history API
            .route(
                &at("/dashboard"),
                get(admin_dashboard).fallback(handle_request),
            )
            .route(
                &at("/requests"),
                get(list_requests)
                    .delete(clear_requests)
                    .fallback(handle_request),
            )
            // Verification API (#149): assert counts, reset state, force a
            // reload, export the log as HAR. All token-guarded by the same
            // `ADMIN_ROUTES` rules as the endpoints above.
            .route(
                &at("/requests/count"),
                get(count_requests).fallback(handle_request),
            )
            .route(
                &at("/requests.har"),
                get(export_har).fallback(handle_request),
            )
            .route(&at("/reset"), post(reset_all).fallback(handle_request))
            .route(&at("/reload"), post(force_reload).fallback(handle_request))
            .route(
                &at("/sequences"),
                get(list_sequences).fallback(handle_request),
            )
            .route(
                &at("/sequences/reset"),
                post(reset_sequences).fallback(handle_request),
            )
            // Scenario switching: which tagged mock groups are currently matchable
            .route(
                &at("/scenario"),
                get(get_scenario)
                    .post(set_scenario)
                    .fallback(handle_request),
            );
        let mocks = get(list_mocks);
        if reserved.admin_readonly {
            router = router.route(&at("/mocks"), mocks.fallback(handle_request));
        } else {
            router = router
                .route(
                    &at("/mocks"),
                    mocks.post(create_runtime_mock).fallback(handle_request),
                )
                .route(
                    &at("/mocks/{id}"),
                    put(update_runtime_mock)
                        .delete(delete_runtime_mock)
                        .fallback(handle_request),
                )
                .route(
                    &at("/mocks/{id}/disable"),
                    post(disable_runtime_mock).fallback(handle_request),
                )
                .route(
                    &at("/mocks/{id}/enable"),
                    post(enable_runtime_mock).fallback(handle_request),
                );
        }
    }

    let app = router
        // Catch-all route for mock requests
        .fallback(any(handle_request))
        // Add state
        .with_state(state.clone())
        // Add tracing middleware
        //
        // The request-body cap is enforced in `handle_request` rather than by
        // a `tower_http` `RequestBodyLimitLayer` here: the layer's rejection
        // carries a plain-text body, which would answer the same condition two
        // different ways depending on whether the client declared a
        // Content-Length. `Limited` in the handler caps the stream just as
        // hard and always returns the documented JSON shape.
        .layer(TraceLayer::new_for_http());

    // The admin token guard is attached only when a token is configured, so a
    // default run doesn't pay a per-request check for a feature it isn't
    // using. The middleware itself decides which requests it applies to, from
    // the same `ReservedRoutes` the routes above were registered from.
    if state.admin_token.is_some() {
        app.layer(axum::middleware::from_fn_with_state(
            state,
            handler::require_admin_token,
        ))
    } else {
        app
    }
}

fn init_logging() {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,mimic=debug"));

    tracing_subscriber::registry()
        .with(filter)
        .with(
            fmt::layer()
                .with_target(true)
                .with_level(true)
                .with_thread_ids(false)
                .with_line_number(false),
        )
        .init();
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use std::collections::HashMap;
    use std::sync::Arc;
    use tower::util::ServiceExt;

    #[path = "collection_tests.rs"]
    mod collections_tests;
    #[path = "runtime_mock_tests.rs"]
    mod runtime_mocks;
    #[path = "verification_tests.rs"]
    mod verification;

    fn test_state() -> AppState {
        AppState::new(Arc::new(tokio::sync::RwLock::new(HashMap::new())))
    }

    #[tokio::test]
    async fn test_health_endpoint() {
        let app = create_router(test_state());

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_fallback_route() {
        let app = create_router(test_state());

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/undefined")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        // Should return 404 from mock handler
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_admin_requests_endpoint() {
        let app = create_router(test_state());

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/admin/requests")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["count"], 0);
    }

    #[tokio::test]
    async fn test_admin_scenario_endpoint_is_routed() {
        let app = create_router(test_state());

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/admin/scenario")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["filtering"], false);
    }

    /// `curl -X POST /admin/scenario -d '{"tags": [...]}'` sends a form
    /// content type. The endpoint reads the raw body precisely so that
    /// documented one-liner works instead of 415-ing.
    #[tokio::test]
    async fn test_admin_scenario_post_accepts_a_body_without_a_json_content_type() {
        let state = test_state();
        let app = create_router(state.clone());

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/scenario")
                    .body(Body::from(r#"{"tags": ["error-scenario"]}"#))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["active_tags"], serde_json::json!(["error-scenario"]));

        let active = state.active_tags.read().await;
        assert_eq!(
            active.as_ref().map(|tags| tags.len()),
            Some(1),
            "the POST should have taken effect on the shared state"
        );
    }

    #[tokio::test]
    async fn test_admin_requests_delete() {
        let app = create_router(test_state());

        let response = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/admin/requests")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn test_admin_dashboard_endpoint() {
        let app = create_router(test_state());

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/admin/dashboard")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body_str = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(body_str.contains("Mimic"));
        assert!(body_str.contains("/admin/requests"));
    }

    #[tokio::test]
    async fn test_admin_sequences_reset_endpoint() {
        let app = create_router(test_state());

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/sequences/reset")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["reset"], 0);
    }

    #[tokio::test]
    async fn test_admin_sequences_reset_with_path() {
        let app = create_router(test_state());

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/sequences/reset?path=/api/submit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["reset"], 0);
    }

    // ------------------------------------------------------------------
    // Reserved routes (#87)
    // ------------------------------------------------------------------

    fn state_serving(mocks: Vec<MockConfig>) -> AppState {
        AppState::new(Arc::new(tokio::sync::RwLock::new(map(mocks))))
    }

    async fn call(app: Router, method: &str, uri: &str) -> (StatusCode, Vec<u8>) {
        let response = app
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, bytes.to_vec())
    }

    #[tokio::test]
    async fn test_unsupported_method_on_a_reserved_path_is_not_a_bare_405() {
        // axum's method router answered `POST /health` with an empty 405 —
        // a shape Mimic doesn't document and never records.
        let app = create_router(test_state());
        let (status, body) = call(app, "POST", "/health").await;

        assert_eq!(status, StatusCode::NOT_FOUND);
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["error"], "mock not found");
        assert_eq!(json["path"], "/health");
    }

    #[tokio::test]
    async fn test_a_method_the_admin_api_does_not_declare_reaches_the_mock_handler() {
        let app = create_router(state_serving(vec![mock("PUT", "/admin/requests", "mine")]));
        let (status, body) = call(app, "PUT", "/admin/requests").await;

        assert_eq!(status, StatusCode::OK);
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["source"], "mine");
    }

    #[tokio::test]
    async fn test_a_mock_cannot_shadow_the_health_check_by_default() {
        // The behavior this issue documents rather than changes: /health stays
        // Mimic's until someone frees it. The loader warning and the
        // `reachable: false` flag on /admin/mocks are what make it visible.
        let app = create_router(state_serving(vec![mock("GET", "/health", "mine")]));
        let (status, body) = call(app, "GET", "/health").await;

        assert_eq!(status, StatusCode::OK);
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["status"], "healthy");
    }

    #[tokio::test]
    async fn test_freeing_the_health_path_lets_a_mock_serve_it() {
        let state = state_serving(vec![mock("GET", "/health", "mine")]).with_reserved(
            handler::ReservedRoutes {
                health: None,
                admin_prefix: Some("/admin".to_string()),
                admin_readonly: false,
            },
        );
        let (status, body) = call(create_router(state), "GET", "/health").await;

        assert_eq!(status, StatusCode::OK);
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["source"], "mine", "the mock should win now");
    }

    #[tokio::test]
    async fn test_moving_the_admin_prefix_moves_every_admin_route() {
        let state = state_serving(vec![mock("GET", "/admin/mocks", "mine")]).with_reserved(
            handler::ReservedRoutes {
                health: Some("/health".to_string()),
                admin_prefix: Some("/_mimic".to_string()),
                admin_readonly: false,
            },
        );
        let app = create_router(state.clone());

        let (status, body) = call(app, "GET", "/_mimic/mocks").await;
        assert_eq!(status, StatusCode::OK);
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(json["mocks"].is_array(), "the admin API moved here");

        // …and the old prefix is now the mock set's to use.
        let (status, body) = call(create_router(state), "GET", "/admin/mocks").await;
        assert_eq!(status, StatusCode::OK);
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["source"], "mine");
    }

    #[tokio::test]
    async fn test_disabling_the_admin_api_removes_all_of_its_routes() {
        let state = state_serving(vec![]).with_reserved(handler::ReservedRoutes {
            health: Some("/health".to_string()),
            admin_prefix: None,
            admin_readonly: false,
        });
        let (status, body) = call(create_router(state), "GET", "/admin/requests").await;

        assert_eq!(status, StatusCode::NOT_FOUND);
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["error"], "mock not found");
    }

    // ------------------------------------------------------------------
    // Admin API authentication (#88)
    // ------------------------------------------------------------------

    async fn call_with_auth(
        app: Router,
        method: &str,
        uri: &str,
        auth: Option<&str>,
    ) -> (StatusCode, Vec<u8>) {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(value) = auth {
            builder = builder.header("authorization", value);
        }
        let response = app
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, bytes.to_vec())
    }

    fn token_state(mocks: Vec<MockConfig>) -> AppState {
        state_serving(mocks).with_admin_token(Some("s3cret".to_string()))
    }

    #[tokio::test]
    async fn test_admin_api_is_open_when_no_token_is_configured() {
        // The default has to stay exactly as it was, or every existing user's
        // dashboard stops working on upgrade.
        let (status, _) = call(create_router(test_state()), "GET", "/admin/requests").await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn test_a_configured_token_is_required_on_the_admin_api() {
        let app = create_router(token_state(vec![]));
        let (status, body) = call_with_auth(app, "GET", "/admin/requests", None).await;

        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["error"], "unauthorized");
    }

    #[tokio::test]
    async fn test_the_right_token_gets_through_and_a_wrong_one_does_not() {
        let (status, _) = call_with_auth(
            create_router(token_state(vec![])),
            "GET",
            "/admin/requests",
            Some("Bearer s3cret"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        for wrong in ["Bearer nope", "s3cret", "Basic s3cret", "Bearer "] {
            let (status, _) = call_with_auth(
                create_router(token_state(vec![])),
                "GET",
                "/admin/requests",
                Some(wrong),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "'{}' must not be accepted",
                wrong
            );
        }
    }

    #[tokio::test]
    async fn test_the_token_does_not_guard_the_health_check() {
        // Liveness probes call /health and carry no credentials; requiring a
        // token there would fail every deployment that turned auth on.
        let (status, _) =
            call_with_auth(create_router(token_state(vec![])), "GET", "/health", None).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn test_the_token_does_not_guard_ordinary_mocks_under_the_admin_prefix() {
        // `GET /admin/users` is a mock path, not an admin endpoint — the same
        // distinction #87 drew for reserved routes.
        let app = create_router(token_state(vec![mock("GET", "/admin/users", "mine")]));
        let (status, body) = call_with_auth(app, "GET", "/admin/users", None).await;

        assert_eq!(status, StatusCode::OK);
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["source"], "mine");
    }

    #[tokio::test]
    async fn test_the_dashboard_shell_loads_even_when_a_token_is_set() {
        // #113: the shell has to reach the browser before it can present a
        // token. It is a compiled-in constant with no request-specific
        // content, so serving it unauthenticated leaks nothing.
        let (status, body) = call_with_auth(
            create_router(token_state(vec![])),
            "GET",
            "/admin/dashboard",
            None,
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        let html = String::from_utf8(body).unwrap();
        assert!(html.contains("Admin Dashboard"), "the real dashboard ships");
        assert!(
            html.contains("token-input"),
            "the page carries the prompt it presents on 401"
        );
    }

    #[tokio::test]
    async fn test_the_shell_is_the_only_route_a_401_frees_up() {
        let app = create_router(token_state(vec![]));

        // Every data answer stays behind the token...
        let (status, _) = call_with_auth(app.clone(), "GET", "/admin/requests", None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = call_with_auth(app.clone(), "DELETE", "/admin/requests", None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // ...including when the query string offers a token — that is a
        // convenience for the page load only, and `?token=` in a URL is
        // exactly what this feature strips from the address bar.
        let (status, _) =
            call_with_auth(app.clone(), "GET", "/admin/requests?token=s3cret", None).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "the query is not a credential"
        );
    }

    #[test]
    fn test_shadowed_mocks_names_the_file_and_what_claims_the_route() {
        let mut health = mock("GET", "/health", "down");
        health.source = Some("mocks/health_down.json".to_string());
        let store = map(vec![health, mock("GET", "/users", "users")]);

        let found = shadowed_mocks(&store, &handler::ReservedRoutes::default());

        assert_eq!(found.len(), 1, "only the reserved path collides");
        assert_eq!(found[0].path, "/health");
        assert_eq!(found[0].source, "mocks/health_down.json");
    }

    #[test]
    fn test_nothing_is_shadowed_once_the_routes_are_freed() {
        let store = map(vec![
            mock("GET", "/health", "down"),
            mock("GET", "/admin/mocks", "mine"),
        ]);
        let freed = handler::ReservedRoutes {
            health: None,
            admin_prefix: None,
            admin_readonly: false,
        };

        assert!(shadowed_mocks(&store, &freed).is_empty());
    }

    // ------------------------------------------------------------------
    // Body limit through the full router (#50)
    // ------------------------------------------------------------------

    /// A Content-Length-less body that keeps producing chunks, so the limit
    /// has to be enforced mid-stream rather than from a declared size.
    struct ChunkedBody {
        remaining: usize,
    }

    impl http_body::Body for ChunkedBody {
        type Data = bytes::Bytes;
        type Error = std::convert::Infallible;

        fn poll_frame(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Result<http_body::Frame<bytes::Bytes>, Self::Error>>> {
            if self.remaining == 0 {
                return std::task::Poll::Ready(None);
            }
            let chunk = 64 * 1024;
            self.remaining = self.remaining.saturating_sub(chunk);
            std::task::Poll::Ready(Some(Ok(http_body::Frame::data(bytes::Bytes::from(vec![
                    b'x';
                    chunk
                ])))))
        }
    }

    /// Both shapes must produce the same documented JSON body, not one JSON
    /// and one plain-text rejection.
    async fn assert_413_json(body: Body) {
        let app = create_router(test_state());
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/upload")
                    .header("content-type", "text/plain")
                    .body(body)
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["error"], "payload too large");
        assert_eq!(json["max_body_size"], handler::max_body_size());
    }

    #[tokio::test]
    async fn test_router_rejects_oversized_sized_body_with_413() {
        assert_413_json(Body::from(vec![b'x'; handler::max_body_size() + 1])).await;
    }

    #[tokio::test]
    async fn test_router_rejects_oversized_chunked_body_with_413() {
        assert_413_json(Body::new(ChunkedBody {
            remaining: handler::max_body_size() * 2,
        }))
        .await;
    }

    // ------------------------------------------------------------------
    // Hot-reload failure isolation (#57)
    // ------------------------------------------------------------------

    use loader::LoadResult;
    use types::MockConfig;

    fn mock(method: &str, path: &str, marker: &str) -> MockConfig {
        MockConfig {
            method: method.to_string(),
            path: path.to_string(),
            status: 200,
            response: serde_json::json!({"source": marker}),
            consume_body: false,
            query_params: None,
            headers: None,
            body: None,
            delay_ms: None,
            response_headers: None,
            source: None,
            source_index: None,
            disabled: None,
            collection: None,
            sequence: None,
            tags: Vec::new(),
            response_file: None,
            template: None,
            response_bytes: None,
            template_escape: None,
            fault: None,
        }
    }

    fn map(mocks: Vec<MockConfig>) -> HashMap<String, Vec<MockConfig>> {
        let mut out: HashMap<String, Vec<MockConfig>> = HashMap::new();
        for m in mocks {
            out.entry(types::create_mock_key(&m.method, &m.path))
                .or_default()
                .push(m);
        }
        out
    }

    fn write_mock(dir: &std::path::Path, name: &str, contents: &str) {
        std::fs::write(dir.join(name), contents).unwrap();
    }

    /// A [`LoadResult`] with `errors`/`files` filled in the way a load with
    /// no fixture claims would produce them.
    fn load_result(mocks: HashMap<String, Vec<types::MockConfig>>, failures: usize) -> LoadResult {
        LoadResult {
            mocks,
            errors: (0..failures)
                .map(|i| loader::LoadError {
                    file: std::path::PathBuf::from(format!("broken-{i}.json")),
                    element: None,
                    message: "x".to_string(),
                })
                .collect(),
            files: 0,
        }
    }

    #[test]
    fn test_clean_reload_replaces_the_map() {
        let current = map(vec![mock("GET", "/old", "old")]);
        let result = load_result(map(vec![mock("GET", "/new", "new")]), 0);

        let next = apply_reload(&current, result, &HashMap::new());

        assert!(next.contains_key("GET:/new"));
        assert!(
            !next.contains_key("GET:/old"),
            "a clean reload must not resurrect deleted routes"
        );
    }

    #[test]
    fn test_broken_file_does_not_block_unrelated_changes() {
        // /a was already registered; /b is new and parsed fine this cycle;
        // some third file failed to parse.
        let current = map(vec![mock("GET", "/a", "a")]);
        let result = load_result(map(vec![mock("GET", "/a", "a"), mock("GET", "/b", "b")]), 1);

        let next = apply_reload(&current, result, &HashMap::new());

        assert!(
            next.contains_key("GET:/b"),
            "a valid file's route must register even when another file is broken"
        );
        assert_eq!(next["GET:/a"][0].response["source"], "a");
    }

    #[test]
    fn test_broken_files_route_keeps_its_last_good_response() {
        // /broken parsed last cycle but not this one. Its route must keep
        // serving rather than flap out of existence while the file is fixed.
        let mut last_good = mock("GET", "/broken", "last-good");
        last_good.source = Some("broken-0.json".to_string());
        let current = map(vec![last_good, mock("GET", "/ok", "ok")]);
        let result = load_result(map(vec![mock("GET", "/ok", "ok-updated")]), 1);

        let next = apply_reload(&current, result, &HashMap::new());

        assert_eq!(next["GET:/broken"][0].response["source"], "last-good");
        assert_eq!(next["GET:/ok"][0].response["source"], "ok-updated");
    }

    // ------------------------------------------------------------------
    // Per-mock state survives a reload that reorders the bucket (#86)
    // ------------------------------------------------------------------

    /// A mock for `POST /orders` whose three steps announce which file they
    /// came from, so a step served by the wrong mock is visible in the body.
    fn sequenced_orders_mock(who: &str) -> String {
        let step = |n: u8| {
            format!(
                r#"{{"status":200,"response":{{"who":"{}","step":{}}}}}"#,
                who, n
            )
        };
        format!(
            r#"{{"method":"POST","path":"/orders","status":200,"response":{{}},
                 "sequence":[{},{},{}]}}"#,
            step(1),
            step(2),
            step(3)
        )
    }

    async fn post_orders(state: &AppState) -> serde_json::Value {
        let response = handle_request(
            axum::http::Method::POST,
            "/orders".parse().unwrap(),
            axum::http::HeaderMap::new(),
            axum::extract::State(state.clone()),
            Body::empty(),
        )
        .await;
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    /// Run one hot-reload cycle against a directory, exactly as the background
    /// task does: reload, install, then reconcile per-mock state.
    async fn reload_cycle(state: &AppState, store: &types::MockStore, dir: &std::path::Path) {
        let result = loader::load_mocks_map(dir.to_str().unwrap());
        let live = {
            let mut current = store.write().await;
            *current = apply_reload(&current, result, &HashMap::new());
            live_identities(&current)
        };
        prune_stale_state(&state.sequence_counters, &state.mock_hits, &live).await;
    }

    #[tokio::test]
    async fn test_adding_a_sibling_mock_does_not_move_an_existing_sequence() {
        // The issue's repro: a sequence half-consumed by one mock must not be
        // adopted by a file that lands ahead of it in the bucket.
        let dir = tempfile::tempdir().unwrap();
        write_mock(dir.path(), "b_orders.json", &sequenced_orders_mock("b"));

        let store = load_mocks(dir.path().to_str().unwrap());
        let state = AppState::new(store.clone());

        assert_eq!(post_orders(&state).await["step"], 1);
        assert_eq!(post_orders(&state).await["step"], 2);

        // A teammate adds a second scenario for the same endpoint. Its name
        // sorts first, so it takes bucket position 0 — the position the
        // half-consumed counter used to be keyed by.
        write_mock(dir.path(), "a_orders.json", &sequenced_orders_mock("a"));
        reload_cycle(&state, &store, dir.path()).await;

        // The new mock wins the tie-break and serves. It must start at its own
        // first step; keyed by position it would have inherited the other
        // mock's two calls and served step 3 on its first-ever request.
        let served = post_orders(&state).await;
        assert_eq!(served["who"], "a");
        assert_eq!(
            served["step"], 1,
            "a fresh mock must start its own sequence"
        );

        // And the original mock's position is untouched, not restarted.
        let counters = state.sequence_counters.read().await;
        let step_of = |file: &str| {
            counters
                .iter()
                .find(|(identity, _)| {
                    identity
                        .source()
                        .is_some_and(|source| source.ends_with(file))
                })
                .map(|(_, step)| *step)
        };
        assert_eq!(step_of("b_orders.json"), Some(2));
        assert_eq!(step_of("a_orders.json"), Some(1));
    }

    #[tokio::test]
    async fn test_hit_counts_stay_with_their_mock_across_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        write_mock(
            dir.path(),
            "b_orders.json",
            r#"{"method":"POST","path":"/orders","status":200,"response":{"who":"b"}}"#,
        );

        let store = load_mocks(dir.path().to_str().unwrap());
        let state = AppState::new(store.clone());
        post_orders(&state).await;
        post_orders(&state).await;

        write_mock(
            dir.path(),
            "a_orders.json",
            r#"{"method":"POST","path":"/orders","status":200,"response":{"who":"a"}}"#,
        );
        reload_cycle(&state, &store, dir.path()).await;

        let hits = state.mock_hits.read().await;
        let hits_for = |file: &str| {
            hits.iter()
                .find(|(identity, _)| identity.source().is_some_and(|s| s.ends_with(file)))
                .map(|(_, count)| *count)
        };
        assert_eq!(hits_for("b_orders.json"), Some(2));
        assert_eq!(
            hits_for("a_orders.json"),
            None,
            "a mock that has served nothing must not inherit another's count"
        );
    }

    // ------------------------------------------------------------------
    // Array files: independent, positional state (#142)
    // ------------------------------------------------------------------

    /// `POST /orders` twice through the pipeline, as `post_orders` does, but
    /// against a directory whose whole mock set lives in one array file —
    /// the shape #142 introduced. `order` is who sits at element #0.
    fn sequenced_orders_array_in(first: &str, second: &str) -> String {
        let element = |who: &str| {
            let step = |n: u8| {
                format!(
                    r#"{{"status":200,"response":{{"who":"{}","step":{}}}}}"#,
                    who, n
                )
            };
            format!(
                r#"{{"method":"POST","path":"/orders","status":200,"response":{{}},
                     "sequence":[{},{}]}}"#,
                step(1),
                step(2)
            )
        };
        format!("[{},{}]", element(first), element(second))
    }

    /// The step of a counter keyed to an identity whose source ends with
    /// `needle` — `orders.json#0` names one element, `a_orders.json` a file.
    /// Both forms are what `MockIdentity::source` reports.
    async fn counter_step_of(state: &AppState, needle: &str) -> Option<usize> {
        state
            .sequence_counters
            .read()
            .await
            .iter()
            .find(|(identity, _)| identity.source().is_some_and(|s| s.ends_with(needle)))
            .map(|(_, step)| *step)
    }

    async fn hit_count_of(state: &AppState, needle: &str) -> Option<u64> {
        state
            .mock_hits
            .read()
            .await
            .iter()
            .find(|(identity, _)| identity.source().is_some_and(|s| s.ends_with(needle)))
            .map(|(_, count)| *count)
    }

    #[tokio::test]
    async fn test_two_sequence_elements_in_one_file_keep_independent_counters() {
        // Two sequence mocks share one file, and would share one counter if
        // identity were keyed by the file alone — exactly the collision #142
        // calls out.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("orders.json"),
            sequenced_orders_array_in("first", "second"),
        )
        .unwrap();

        let store = load_mocks(dir.path().to_str().unwrap());
        let state = AppState::new(store.clone());

        // Both requests match bucket position 0 — element #0. Its identity
        // is the file *plus the index*, so only its counter moves.
        post_orders(&state).await;
        post_orders(&state).await;
        assert_eq!(
            counter_step_of(&state, "orders.json#0").await,
            Some(2),
            "element #0 counted its own calls"
        );
        assert_eq!(
            counter_step_of(&state, "orders.json#1").await,
            None,
            "element #1 has served nothing and owns no counter"
        );

        // A sibling file sorts ahead of the array; nothing about the
        // elements' identities changes, so their state stays put.
        write_mock(dir.path(), "a_orders.json", &sequenced_orders_mock("a"));
        reload_cycle(&state, &store, dir.path()).await;

        assert_eq!(
            counter_step_of(&state, "orders.json#0").await,
            Some(2),
            "a sibling joining the bucket must not move an element's counter"
        );
        assert_eq!(counter_step_of(&state, "a_orders.json").await, None);
    }

    #[tokio::test]
    async fn test_hit_counts_stay_with_array_elements_across_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("orders.json"),
            sequenced_orders_array_in("first", "second"),
        )
        .unwrap();

        let store = load_mocks(dir.path().to_str().unwrap());
        let state = AppState::new(store.clone());
        post_orders(&state).await;
        post_orders(&state).await;
        assert_eq!(hit_count_of(&state, "orders.json#0").await, Some(2));

        write_mock(dir.path(), "a_orders.json", &sequenced_orders_mock("a"));
        reload_cycle(&state, &store, dir.path()).await;

        assert_eq!(
            hit_count_of(&state, "orders.json#0").await,
            Some(2),
            "element #0's hit count survives the reload it always used to"
        );
        assert_eq!(hit_count_of(&state, "orders.json#1").await, None);
        assert_eq!(hit_count_of(&state, "a_orders.json").await, None);
    }

    #[tokio::test]
    async fn test_reordering_array_elements_resets_their_state() {
        // The index is the identity, and it is positional within the file:
        // swap two elements and each sits where the other's state was, the
        // way renaming a file resets a whole file's. Documented, best-possible
        // behavior — not a bug.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("orders.json"),
            sequenced_orders_array_in("first", "second"),
        )
        .unwrap();

        let store = load_mocks(dir.path().to_str().unwrap());
        let state = AppState::new(store.clone());
        post_orders(&state).await;
        post_orders(&state).await;
        assert_eq!(counter_step_of(&state, "orders.json#0").await, Some(2));

        // Swap: "second" now sits at #0 and "first" at #1.
        std::fs::write(
            dir.path().join("orders.json"),
            sequenced_orders_array_in("second", "first"),
        )
        .unwrap();
        reload_cycle(&state, &store, dir.path()).await;

        // The counter keyed #0 survives (a live mock still holds that
        // identity) — but it now names the *other* mock: "first" moved to #1
        // and owns no state, the semantic the README documents.
        assert_eq!(counter_step_of(&state, "orders.json#0").await, Some(2));
        assert_eq!(counter_step_of(&state, "orders.json#1").await, None);
    }

    #[tokio::test]
    async fn test_reload_drops_counters_for_a_deleted_mock() {
        let dir = tempfile::tempdir().unwrap();
        write_mock(dir.path(), "orders.json", &sequenced_orders_mock("b"));

        let store = load_mocks(dir.path().to_str().unwrap());
        let state = AppState::new(store.clone());
        post_orders(&state).await;
        assert_eq!(state.sequence_counters.read().await.len(), 1);

        std::fs::remove_file(dir.path().join("orders.json")).unwrap();
        reload_cycle(&state, &store, dir.path()).await;

        assert!(
            state.sequence_counters.read().await.is_empty(),
            "an orphaned counter must be dropped, not left for the next mock to adopt"
        );
        assert!(state.mock_hits.read().await.is_empty());
    }

    #[tokio::test]
    async fn test_a_file_that_stops_parsing_keeps_its_counter() {
        // `apply_reload` carries a broken file's last-known-good route
        // forward, so the mock is still loaded and still serving — pruning
        // must not treat "failed to parse this cycle" as "deleted".
        let dir = tempfile::tempdir().unwrap();
        write_mock(dir.path(), "orders.json", &sequenced_orders_mock("b"));

        let store = load_mocks(dir.path().to_str().unwrap());
        let state = AppState::new(store.clone());
        assert_eq!(post_orders(&state).await["step"], 1);

        write_mock(dir.path(), "orders.json", "{ mid-save");
        reload_cycle(&state, &store, dir.path()).await;

        assert_eq!(
            post_orders(&state).await["step"],
            2,
            "the sequence should resume, not restart, while the file is being fixed"
        );
    }

    #[test]
    fn test_reload_from_disk_with_one_invalid_file() {
        let dir = tempfile::tempdir().unwrap();
        write_mock(
            dir.path(),
            "a.json",
            r#"{"method":"GET","path":"/a","status":200,"response":{}}"#,
        );
        let current = loader::load_mocks_map(dir.path().to_str().unwrap());
        assert_eq!(current.errors.len(), 0);
        assert!(current.mocks.contains_key("GET:/a"));

        // A second valid mock lands at the same time as a file mid-save.
        write_mock(
            dir.path(),
            "b.json",
            r#"{"method":"GET","path":"/b","status":200,"response":{}}"#,
        );
        write_mock(dir.path(), "c.json", "{invalid json");

        let result = loader::load_mocks_map(dir.path().to_str().unwrap());
        assert_eq!(result.errors.len(), 1);

        let next = apply_reload(&current.mocks, result, &HashMap::new());

        assert!(next.contains_key("GET:/a"));
        assert!(
            next.contains_key("GET:/b"),
            "/b is independently valid and must become available"
        );
    }

    // ------------------------------------------------------------------
    // Hot reload must not resurrect deleted mocks (#137)
    // ------------------------------------------------------------------

    fn sourced(method: &str, path: &str, marker: &str, source: &str) -> MockConfig {
        let mut m = mock(method, path, marker);
        m.source = Some(source.to_string());
        m
    }

    #[test]
    fn test_a_deleted_mock_is_dropped_even_while_another_file_is_broken() {
        // a.json was deleted; broken.json is failing to parse this cycle.
        let current = map(vec![
            sourced("GET", "/gone", "gone", "m/a.json"),
            sourced("GET", "/broken", "last-good", "m/broken.json"),
            sourced("GET", "/stay", "stay", "m/b.json"),
        ]);
        let result = LoadResult {
            mocks: map(vec![sourced("GET", "/stay", "stay", "m/b.json")]),
            errors: vec![loader::LoadError {
                file: "m/broken.json".into(),
                element: None,
                message: "bad".to_string(),
            }],
            files: 2,
        };

        let next = apply_reload(&current, result, &HashMap::new());

        assert!(
            !next.contains_key("GET:/gone"),
            "a deleted file's route must not be carried forward"
        );
        assert_eq!(next["GET:/broken"][0].response["source"], "last-good");
        assert!(next.contains_key("GET:/stay"));
    }

    #[test]
    fn test_editing_a_mocks_path_does_not_leave_the_old_route_while_a_sibling_is_broken() {
        let current = map(vec![sourced("GET", "/old", "v1", "m/a.json")]);
        let result = LoadResult {
            mocks: map(vec![sourced("GET", "/new", "v2", "m/a.json")]),
            errors: vec![loader::LoadError {
                file: "m/broken.json".into(),
                element: None,
                message: "bad".to_string(),
            }],
            files: 2,
        };

        let next = apply_reload(&current, result, &HashMap::new());

        assert!(next.contains_key("GET:/new"));
        assert!(!next.contains_key("GET:/old"));
    }

    #[test]
    fn test_a_failed_directory_carries_forward_everything_under_it() {
        let current = map(vec![
            sourced("GET", "/a", "a", "m/sub/a.json"),
            sourced("GET", "/b", "b", "m/other/b.json"),
        ]);
        let result = LoadResult {
            mocks: HashMap::new(),
            errors: vec![loader::LoadError {
                file: "m/sub".into(),
                element: None,
                message: "unreadable".to_string(),
            }],
            files: 0,
        };

        let next = apply_reload(&current, result, &HashMap::new());

        assert!(next.contains_key("GET:/a"));
        assert!(!next.contains_key("GET:/b"));
    }

    #[test]
    fn test_carried_forward_mocks_keep_the_loaders_bucket_order() {
        let current = map(vec![
            sourced("GET", "/x", "a", "m/a.json"),
            sourced("GET", "/x", "c", "m/c.json"),
        ]);
        let result = LoadResult {
            mocks: map(vec![sourced("GET", "/x", "b", "m/b.json")]),
            errors: vec![loader::LoadError {
                file: "m/c.json".into(),
                element: None,
                message: "bad".to_string(),
            }],
            files: 3,
        };

        let next = apply_reload(&current, result, &HashMap::new());

        let order: Vec<_> = next["GET:/x"]
            .iter()
            .map(|m| m.response["source"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            order,
            ["b", "c"],
            "a.json was deleted, c.json is carried, sorted by path"
        );
    }

    // ------------------------------------------------------------------
    // Element-aware carry-forward across an array file (#142)
    // ------------------------------------------------------------------

    /// A mock from an array file, at `index` within it.
    fn array_sourced(method: &str, path: &str, marker: &str, index: usize) -> MockConfig {
        let mut m = mock(method, path, marker);
        m.source = Some("m/orders.json".to_string());
        m.source_index = Some(index);
        m
    }

    #[test]
    fn test_a_failed_array_element_carries_forward_only_itself() {
        // orders.json holds two mocks under POST /orders; this cycle element
        // 0 failed validation while its sibling loaded fresh. Element 0's
        // own last-known-good mock is carried; the sibling is not, or the
        // fresh registration would be duplicated.
        let current = map(vec![
            array_sourced("POST", "/orders", "last-good", 0),
            array_sourced("POST", "/orders", "stale", 1),
        ]);
        let result = LoadResult {
            mocks: map(vec![array_sourced("POST", "/orders", "fresh", 1)]),
            errors: vec![loader::LoadError {
                file: "m/orders.json".into(),
                element: Some(0),
                message: "bad".to_string(),
            }],
            files: 1,
        };

        let next = apply_reload(&current, result, &HashMap::new());

        let markers: Vec<_> = next["POST:/orders"]
            .iter()
            .map(|m| m.response["source"].as_str().unwrap())
            .collect();
        assert_eq!(
            markers,
            ["last-good", "fresh"],
            "the failed element is carried ahead of the fresh sibling, in element order"
        );
    }

    #[test]
    fn test_a_freshly_loaded_array_element_replaces_it_without_duplication() {
        // The whole-file failure case already carries everything; the
        // element case's discipline is that loading siblings replace
        // themselves. An error on element 1 must not resurrect its
        // last-known-good copy when element 0 re-loads fine.
        let current = map(vec![
            array_sourced("POST", "/orders", "old", 0),
            array_sourced("POST", "/orders", "old", 1),
        ]);
        let result = LoadResult {
            mocks: map(vec![array_sourced("POST", "/orders", "new", 0)]),
            errors: vec![loader::LoadError {
                file: "m/orders.json".into(),
                element: Some(1),
                message: "bad".to_string(),
            }],
            files: 1,
        };

        let next = apply_reload(&current, result, &HashMap::new());

        let markers: Vec<_> = next["POST:/orders"]
            .iter()
            .map(|m| m.response["source"].as_str().unwrap())
            .collect();
        assert_eq!(
            markers,
            ["new", "old"],
            "element 0 fresh; element 1 carried — and only carried once"
        );
        assert_eq!(next["POST:/orders"].len(), 2, "no duplicated sibling");
    }

    #[test]
    fn test_an_array_carry_sorts_elements_numerically_within_the_file() {
        // The carried bucket sorts by (source, element): `#2` ahead of
        // `#10`, which a lexicographic string sort of the label would get
        // backwards. With >9 elements this order is what the dashboard and
        // the tie-break see.
        let current = map(vec![
            array_sourced("POST", "/orders", "e2", 2),
            array_sourced("POST", "/orders", "e10", 10),
        ]);
        let result = LoadResult {
            mocks: map(vec![array_sourced("GET", "/other", "ok", 0)]),
            errors: vec![loader::LoadError {
                file: "m/orders.json".into(),
                element: None,
                message: "bad".to_string(),
            }],
            files: 1,
        };

        let next = apply_reload(&current, result, &HashMap::new());

        let markers: Vec<_> = next["POST:/orders"]
            .iter()
            .map(|m| m.response["source"].as_str().unwrap())
            .collect();
        assert_eq!(
            markers,
            ["e2", "e10"],
            "numeric element order, not string order"
        );
    }

    #[test]
    fn test_a_whole_file_array_failure_carries_every_element() {
        // The array file stops parsing mid-save: all of its last-known-good
        // elements keep serving, exactly like a single-object file's mock.
        let current = map(vec![
            array_sourced("GET", "/orders", "a", 0),
            array_sourced("POST", "/orders", "b", 1),
        ]);
        let result = LoadResult {
            mocks: HashMap::new(),
            errors: vec![loader::LoadError {
                file: "m/orders.json".into(),
                element: None,
                message: "Failed to parse".to_string(),
            }],
            files: 1,
        };

        let next = apply_reload(&current, result, &HashMap::new());

        assert!(next.contains_key("GET:/orders"));
        assert!(next.contains_key("POST:/orders"));
        assert_eq!(next["GET:/orders"][0].response["source"], "a");
        assert_eq!(next["POST:/orders"][0].response["source"], "b");
    }

    #[test]
    fn test_clearing_errors_forces_an_install() {
        assert!(!reload_needs_install(false, false, false));
        assert!(reload_needs_install(true, false, false));
        assert!(reload_needs_install(false, true, false));
        assert!(
            reload_needs_install(false, false, true),
            "the cycle after the last error clears must replace the carried-forward store"
        );
    }

    /// The whole story of the report, through the real loader: delete a mock
    /// while a sibling is broken, then remove the broken file.
    #[test]
    fn test_deleting_the_broken_file_afterwards_replaces_the_stale_store() {
        let dir = tempfile::tempdir().unwrap();
        write_mock(
            dir.path(),
            "a.json",
            r#"{"method":"GET","path":"/gone","status":200,"response":"x"}"#,
        );
        write_mock(
            dir.path(),
            "b.json",
            r#"{"method":"GET","path":"/stay","status":200,"response":"y"}"#,
        );
        let path = dir.path().to_str().unwrap();
        let mut cache = loader::LoaderCache::new();

        // Startup.
        let first = loader::load_mocks_map_hot_reload(path, &mut cache);
        let mut store = first.result.mocks;
        let mut had_errors = false;

        // A broken file appears, and a.json is deleted in the same window.
        write_mock(dir.path(), "broken.json", "{bad");
        std::fs::remove_file(dir.path().join("a.json")).unwrap();
        let outcome = loader::load_mocks_map_hot_reload(path, &mut cache);
        let has_errors = !outcome.result.errors.is_empty();
        assert!(reload_needs_install(
            outcome.changed,
            has_errors,
            had_errors
        ));
        had_errors = has_errors;
        store = apply_reload(&store, outcome.result, &HashMap::new());
        assert!(!store.contains_key("GET:/gone"));

        // The broken file is removed: nothing else changed.
        std::fs::remove_file(dir.path().join("broken.json")).unwrap();
        let outcome = loader::load_mocks_map_hot_reload(path, &mut cache);
        let has_errors = !outcome.result.errors.is_empty();
        assert!(reload_needs_install(
            outcome.changed,
            has_errors,
            had_errors
        ));
        store = apply_reload(&store, outcome.result, &HashMap::new());
        assert!(store.contains_key("GET:/stay"));
        assert!(!store.contains_key("GET:/gone"));
    }

    // ------------------------------------------------------------------
    // Command line (#137)
    // ------------------------------------------------------------------

    fn argv(args: &[&str]) -> Vec<String> {
        std::iter::once("mimic")
            .chain(args.iter().copied())
            .map(String::from)
            .collect()
    }

    #[test]
    fn test_parse_command() {
        assert_eq!(parse_command(&argv(&[])), Command::Server);
        assert_eq!(parse_command(&argv(&["--help"])), Command::Help);
        assert_eq!(parse_command(&argv(&["-h"])), Command::Help);
        assert_eq!(parse_command(&argv(&["--version"])), Command::Version);
        assert_eq!(parse_command(&argv(&["-V"])), Command::Version);
        assert_eq!(
            parse_command(&argv(&["validate", "./m"])),
            Command::Validate(vec!["./m".to_string()])
        );
        assert_eq!(
            parse_command(&argv(&["import-openapi", "s.yaml", "--force"])),
            Command::Import(vec!["s.yaml".to_string(), "--force".to_string()])
        );
        assert_eq!(
            parse_command(&argv(&["--hlep"])),
            Command::Unknown("--hlep".to_string())
        );
    }

    // ------------------------------------------------------------------
    // `mimic validate` shares one truth with the server (issue #117)
    // ------------------------------------------------------------------

    /// The validator's verdicts are the server's behavior, not an opinion:
    /// a mock it calls a lie is one `handle_request` really cannot serve as
    /// declared, and a file it refuses is one no request can reach.
    #[tokio::test]
    async fn the_validator_and_the_server_agree_on_what_a_mock_will_do() {
        // A mock declaring status 1000: the validator — via `is_valid_status`,
        // the same predicate the loader and dashboard consult — errors on it,
        // and the server registers the mock but cannot put the status on the
        // wire: it answers 200 OK.
        let declared_wrong = map(vec![mock("GET", "/declared", "wrong-status")]);
        assert!(
            !types::is_valid_status(1000),
            "the shared predicate rejects the range the handler cannot serve"
        );
        let state = AppState::new(Arc::new(tokio::sync::RwLock::new(declared_wrong)));
        let app = create_router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/declared")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "the mock is registered, but its declared status never reaches the wire"
        );

        // A mock setting both `response` and `response_file`: the loader —
        // i.e. server startup — refuses the file entirely, and no request
        // reaches anything.
        let dir = tempfile::tempdir().unwrap();
        write_mock(
            dir.path(),
            "both.json",
            r#"{"method":"GET","path":"/both","status":200,
                "response":{"a":1},"response_file":"body.txt"}"#,
        );
        let result = loader::load_mocks_map_with_limit(
            dir.path().to_str().unwrap(),
            loader::DEFAULT_MAX_RESPONSE_FILE,
        );
        assert_eq!(
            result.errors.len(),
            1,
            "the loader refuses the file: {:?}",
            result.errors
        );
        assert!(result.mocks.is_empty(), "nothing of it is registered");

        let state = AppState::new(Arc::new(tokio::sync::RwLock::new(result.mocks)));
        let app = create_router(state);
        let response = app
            .oneshot(Request::builder().uri("/both").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "a mock the loader refuses serves nothing"
        );
    }
}
