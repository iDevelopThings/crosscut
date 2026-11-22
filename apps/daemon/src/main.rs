//! Wires the service to its concrete adapters and owns the daemon process lifetime.
//!
//! The bridge starts this process when no daemon answers on the pipe. It claims the pipe
//! first, so a second daemon exits before touching the state directory, then opens the store,
//! composes the registry and serves until idle or stopped (ADR 0002, section 2).

mod admission;
#[cfg(test)]
mod analysis_layer_tests;
#[cfg(test)]
mod analysis_scale_tests;
#[cfg(test)]
mod corpus_tests;
#[cfg(test)]
mod edge_tests;
#[cfg(test)]
mod edit_tests;
mod extractor;
#[cfg(test)]
mod freshness_tests;
#[cfg(test)]
mod indexing_tests;
#[cfg(test)]
mod isolation_tests;
mod log;
#[cfg(test)]
mod maintenance_tests;
#[cfg(test)]
mod outline_tests;
mod pipe;
mod plugins;
#[cfg(test)]
mod rank_scale_tests;
#[cfg(test)]
mod read_bounds_tests;
#[cfg(test)]
mod restart_tests;
#[cfg(test)]
mod scenario_tests;
#[cfg(test)]
mod search_tests;
#[cfg(test)]
mod semantic_tests;
mod server;
#[cfg(test)]
mod shipped_tests;
#[cfg(test)]
mod spawned;
#[cfg(test)]
mod structural_tests;

mod usage;

use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use crosscut_contracts::evidence::ProviderInfo;
use crosscut_contracts::resource::RequestContext;
use crosscut_host::{
    Accounting, BaseCheckoutOptions, BaseCheckoutStore, CheckoutWalker, FileWriter,
    GitCheckoutProbe, GitSourceReader, JobProcessHost, MachineBudget, RandomIds, SystemClock,
};
use crosscut_protocol::{DaemonConfig, WireSetting, endpoint};
use crosscut_service::edit::{EditParts, Edits};
use crosscut_service::graph::StoredGraph;
use crosscut_service::indexer::{Indexer, IndexerOptions, IndexerParts};
use crosscut_service::maintenance::{Maintenance, MaintenanceOptions};
use crosscut_service::registry::{Registry, RegistryOptions};
use crosscut_service::semantic::{Semantic, SemanticOptions, SemanticParts};
use crosscut_sqlite::SqliteStore;

use server::{ClaimError, Exit};

/// Seconds without connections or running calls before the daemon exits.
const IDLE_ENV: &str = "CROSSCUT_IDLE_EXIT_SECS";
const IDLE_DEFAULT: Duration = Duration::from_secs(15 * 60);

/// The Git executable the daemon runs, when `git` on the PATH is not the one to use.
const GIT_ENV: &str = "CROSSCUT_GIT";

/// The disk budget for base checkouts, in GiB, when the default is not the one to use.
const BASE_DISK_ENV: &str = "CROSSCUT_BASE_CHECKOUT_DISK_GIB";

/// The memory helper processes may claim together, in GiB, when half the machine's memory is
/// not the one to use.
const MEMORY_ENV: &str = "CROSSCUT_MEMORY_BUDGET_GIB";

/// What each setting the daemon reads from its environment sets, for `daemon.config`.
const SETTINGS: [(&str, &str); 5] = [
    (
        endpoint::HOME_ENV,
        "the state directory, which names the pipe and holds the database",
    ),
    (
        IDLE_ENV,
        "seconds without connections or calls before the daemon exits",
    ),
    (GIT_ENV, "the Git executable the daemon runs"),
    (BASE_DISK_ENV, "the disk budget for base checkouts, in GiB"),
    (
        MEMORY_ENV,
        "the memory helper processes may claim together, in GiB",
    ),
];

/// Most bytes of memory the budget defaults to when the machine does not say how much it has.
const MEMORY_FALLBACK: u64 = 8 << 30;

/// Most bytes of parse trees, with their source, the extractor keeps for incremental parses.
const TREE_CACHE_BYTES: usize = 256 << 20;

/// Exit code of a daemon that found another one already listening.
const ALREADY_RUNNING: u8 = 3;

fn idle_period() -> Result<Duration, String> {
    match std::env::var(IDLE_ENV) {
        Err(_) => Ok(IDLE_DEFAULT),
        Ok(text) => text
            .trim()
            .parse::<u64>()
            .map(Duration::from_secs)
            .map_err(|e| format!("{IDLE_ENV} must be a number of seconds: {e}")),
    }
}

fn memory_budget() -> Result<u64, String> {
    match std::env::var(MEMORY_ENV) {
        Err(_) => Ok(MachineBudget::default_total().unwrap_or(MEMORY_FALLBACK)),
        Ok(text) => text
            .trim()
            .parse::<u64>()
            .map(|gib| gib.saturating_mul(1 << 30))
            .map_err(|e| format!("{MEMORY_ENV} must be a whole number of GiB: {e}")),
    }
}

/// What `daemon.config` reports: the settings as the daemon resolved them, and what the
/// environment held for each.
fn config(
    state: &std::path::Path,
    idle: Duration,
    bases: &BaseCheckoutOptions,
    memory: u64,
) -> DaemonConfig {
    DaemonConfig {
        state_dir: state.display().to_string(),
        idle_exit_secs: idle.as_secs(),
        git_executable: std::env::var_os(GIT_ENV)
            .filter(|git| !git.is_empty())
            .map(|git| git.to_string_lossy().into_owned()),
        base_checkout_disk_budget_bytes: bases.disk_budget_bytes,
        memory_budget_bytes: memory,
        environment: SETTINGS
            .iter()
            .map(|(name, meaning)| WireSetting {
                name: (*name).into(),
                value: std::env::var_os(name).map(|v| v.to_string_lossy().into_owned()),
                meaning: (*meaning).into(),
            })
            .collect(),
    }
}

fn base_options() -> Result<BaseCheckoutOptions, String> {
    let mut options = BaseCheckoutOptions::default();
    if let Ok(text) = std::env::var(BASE_DISK_ENV) {
        let gib = text
            .trim()
            .parse::<u64>()
            .map_err(|e| format!("{BASE_DISK_ENV} must be a whole number of GiB: {e}"))?;
        options.disk_budget_bytes = gib.saturating_mul(1 << 30);
    }
    Ok(options)
}

/// What answers structural queries: facts the Tree-sitter extractor produced, read back from
/// the store. The version names both builds, since either changes an answer.
fn provenance() -> ProviderInfo {
    ProviderInfo {
        name: "tree-sitter".into(),
        version: format!(
            "crosscutd {} extractor {}",
            env!("CARGO_PKG_VERSION"),
            crosscut_graph_tree_sitter::EXTRACTOR_VERSION
        ),
    }
}

fn probe() -> GitCheckoutProbe {
    match std::env::var_os(GIT_ENV).filter(|git| !git.is_empty()) {
        Some(git) => GitCheckoutProbe::new().with_git_executable(git),
        None => GitCheckoutProbe::new(),
    }
}

fn main() -> ExitCode {
    // First, so every process the daemon starts is in the job the usage is measured by.
    let measurer = crosscut_host::ProcessTreeMeter::join()
        .and_then(|meter| usage::Measurer::new(Arc::new(meter)))
        .map_err(|e| {
            eprintln!("crosscutd: usage will not be measured: {e}");
            e.to_string()
        });
    let started = (|| {
        let state = endpoint::state_dir()?;
        let idle = idle_period()?;
        let bases = base_options()?;
        let memory = memory_budget()?;
        Ok::<_, String>((state, idle, bases, memory))
    })();
    let (state, idle, base_options, memory) = match started {
        Ok(started) => started,
        Err(e) => {
            eprintln!("crosscutd: {e}");
            return ExitCode::FAILURE;
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("crosscutd: cannot start the runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    let name = endpoint::pipe_name(&state);
    // The listening instance, held until the process ends.
    let mut held = None;
    let code = runtime.block_on(async {
        let (first, security) = match server::claim(&name) {
            Ok(claimed) => claimed,
            Err(ClaimError::AlreadyRunning) => {
                eprintln!("crosscutd: another daemon is listening on {name}");
                return ExitCode::from(ALREADY_RUNNING);
            }
            Err(ClaimError::Failed(e)) => {
                eprintln!("crosscutd: cannot create {name}: {e}");
                return ExitCode::FAILURE;
            }
        };
        if let Err(e) = std::fs::create_dir_all(&state) {
            eprintln!("crosscutd: cannot create {}: {e}", state.display());
            return ExitCode::FAILURE;
        }
        let database = server::database(&state);
        let store = match SqliteStore::open(&database) {
            Ok(store) => Arc::new(store),
            Err(e) => {
                eprintln!("crosscutd: cannot open {}: {e:?}", database.display());
                return ExitCode::FAILURE;
            }
        };
        let plugins = plugins::with_logs(state.join("logs"));
        let config = config(&state, idle, &base_options, memory);
        // Every helper the daemon starts claims from one budget and is labelled in its usage.
        let accounting = Accounting::new(MachineBudget::new(memory));
        let host = || Arc::new(JobProcessHost::new().accounted(accounting.clone()));
        let base_directory = state.join("base-checkouts");
        let bases = match BaseCheckoutStore::open(
            base_directory.clone(),
            host(),
            plugins.clone(),
            tokio::runtime::Handle::current(),
            base_options,
        ) {
            Ok(bases) => Arc::new(bases),
            Err(e) => {
                eprintln!("crosscutd: cannot open {}: {e}", base_directory.display());
                return ExitCode::FAILURE;
            }
        };
        // The pipe is claimed: clients connect and wait from here on.
        eprintln!(
            "crosscutd {}: listening on {name} for {}",
            env!("CARGO_PKG_VERSION"),
            state.display()
        );
        let indexer = Indexer::new(
            IndexerParts {
                walker: Arc::new(CheckoutWalker::new()),
                reader: Arc::new(GitSourceReader::new()),
                settings: Arc::new(crosscut_host::FileSettings),
                extractor: Arc::new(extractor::Deferred::start(
                    plugins.clone(),
                    TREE_CACHE_BYTES,
                )),
                facts: store.clone(),
                views: store.clone(),
                hashes: store.clone(),
                registry: store.clone(),
                symbols: store.clone(),
                plugins: plugins.clone(),
                clock: Arc::new(SystemClock),
                watcher: Arc::new(crosscut_host::DirectoryWatcher::default()),
            },
            IndexerOptions::default(),
        );
        let graph = Arc::new(StoredGraph::new(
            store.clone(),
            store.clone(),
            provenance(),
            &plugins,
        ));
        // Workers start at the first semantic call that needs one.
        let semantic = Semantic::new(
            SemanticParts {
                indexer: indexer.clone(),
                plugins: plugins.clone(),
                settings: Arc::new(crosscut_host::FileSettings),
                bases: bases.clone(),
                host: host(),
                runtime: tokio::runtime::Handle::current(),
            },
            SemanticOptions::default(),
        );
        let edits = Edits::new(EditParts {
            indexer: indexer.clone(),
            semantic: semantic.clone(),
            reader: Arc::new(GitSourceReader::new()),
            writer: Arc::new(FileWriter),
            journal: store.clone(),
            ids: Arc::new(RandomIds),
        });
        let registry = Arc::new(
            Registry::new(
                Arc::new(probe()),
                store,
                Arc::new(RandomIds),
                Arc::new(SystemClock),
                plugins,
                RegistryOptions::default(),
            )
            .with_indexer(indexer.clone())
            .with_graph(graph.clone())
            .with_analysis(graph)
            .with_semantic(semantic.clone())
            .with_edits(edits),
        );
        let changes = server::Changes::new();
        registry.notify_to(changes.clone());
        // Edit applications a stop interrupted are finished before any call is served
        // (ADR 0007 §4).
        let (recovered, failures) = registry.recover_edits(&RequestContext::background());
        if recovered > 0 {
            eprintln!("crosscutd: recovered {recovered} interrupted edit applications");
        }
        for failure in failures {
            eprintln!("crosscutd: an interrupted edit application was not recovered: {failure}");
        }
        // Store upkeep runs beside the requests, never in them.
        let maintenance = match Maintenance::start(
            registry.clone(),
            Some(indexer.clone()),
            MaintenanceOptions::default(),
        ) {
            Ok(maintenance) => {
                maintenance.notify_to(changes.clone());
                registry.scheduled_by(&maintenance);
                Some(maintenance)
            }
            Err(e) => {
                eprintln!("crosscutd: {e}; the store will not be maintained");
                None
            }
        };
        let about = server::About {
            state_dir: state.display().to_string(),
            idle,
            started: std::time::Instant::now(),
            config,
            accounting,
            changes,
        };
        let served = server::run(&name, first, security, registry, about, measurer, bases).await;
        indexer.stop();
        if let Some(maintenance) = &maintenance {
            // A step is bounded and stops at its next check; the pipe stays claimed until it
            // has, so no new daemon writes the store beside it.
            maintenance.stop();
            if !maintenance.wait_stopped(Duration::from_secs(5)) {
                eprintln!("crosscutd: maintenance did not stop in time");
            }
        }
        match served {
            Ok((exit, listening)) => {
                if matches!(exit, Exit::Idle) {
                    eprintln!("crosscutd: idle for {idle:?}, exiting");
                }
                held = Some(listening);
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("crosscutd: the listener failed: {e}");
                ExitCode::FAILURE
            }
        }
    });
    // Calls still on the blocking pool were cancelled; give them a moment to notice. The
    // pipe name stays claimed until they have, so no new daemon opens the database early.
    runtime.shutdown_timeout(Duration::from_secs(5));
    drop(held);
    code
}
