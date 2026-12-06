mod acp;
mod agent_config;
mod agent_mcp;
mod bug;
mod capture;
mod capture_hud;
mod cli;
mod collab;
mod customization;
mod dictation {
    pub(crate) use borg_dictation::*;
}
mod editor_preferences {
    pub(crate) use borg_ui::preferences::*;
}
mod extensions;
mod image_delivery;
mod importer;
mod inspect;
#[cfg(unix)]
mod lane_commands;
#[cfg(unix)]
mod lane_service_commands;
mod protection;
mod remote_commands;
mod session_commands;
mod sleep_inhibitor;
mod storage_commands;
mod terminal_ui {
    pub(crate) use borg_tui::*;
}
mod updater;
#[cfg(unix)]
mod worktree_commands;

use anyhow::{Context, Result};
use std::fs::{self, OpenOptions};
use std::sync::Mutex;
use tracing_subscriber::fmt::writer::BoxMakeWriter;

use crate::cli::{
    AccountsCommand, CapabilitiesArgs, Cli, Command, ExtensionCommand, ExtensionsArgs, LimitsArgs,
    LimitsCommand, LocalAgentCliArgs,
};
use crate::remote_commands::{print_local_workspaces, run_local_agent, run_remote_command};

fn main() -> Result<()> {
    // Borg locates every per-user file (credentials, config, skills, the
    // Claude authority) through HOME, which Windows does not set; its home is
    // USERPROFILE. Set HOME from it, as Git for Windows does, so those lookups
    // and the children that inherit HOME work. Still single-threaded here.
    #[cfg(windows)]
    if std::env::var_os("HOME").is_none_or(|home| home.is_empty())
        && let Some(profile) = std::env::var_os("USERPROFILE").filter(|p| !p.is_empty())
    {
        // SAFETY: no other thread exists yet to read the environment.
        unsafe { std::env::set_var("HOME", profile) };
    }
    // The Linux computer-use worker is a synchronous JSONL loop that Borg
    // re-executes itself as; it needs no async runtime.
    #[cfg(target_os = "linux")]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("__computer-use-helper"))
    {
        return borg_remote::run_linux_helper();
    }
    // ring and aws-lc-rs are both linked, so rustls cannot pick a provider itself.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    configure_allocator();
    spawn_allocator_trim();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        // The session/store/SQLx poll chain can exceed Tokio's default 2 MiB
        // worker stack while admitting a prompt (observed on SessionConfigured).
        .thread_stack_size(8 * 1024 * 1024)
        .enable_all()
        .build()
        .context("could not start the Borg async runtime")?;
    spawn_runtime_watchdog(runtime.handle().clone());
    runtime.block_on(run())
}

/// Report when the async runtime stops running timer-woken tasks.
///
/// WHY: a session host once froze for 20 minutes with every thread idle: child
/// exits went unreaped, the model stream unread and the turn watchdog silent,
/// until an interrupt woke it. Nothing inside the runtime can report that, so a
/// plain thread probes it and saves thread stacks for diagnosis.
fn spawn_runtime_watchdog(handle: tokio::runtime::Handle) {
    use std::time::{Duration, Instant};
    const STALL: Duration = Duration::from_secs(30);
    let _ = std::thread::Builder::new()
        .name("runtime-watchdog".to_string())
        .spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(5));
                let (tx, rx) = std::sync::mpsc::sync_channel(1);
                let sent = Instant::now();
                handle.spawn(async move {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                    let _ = tx.send(());
                });
                match rx.recv_timeout(STALL) {
                    Ok(()) => continue,
                    // The runtime is shutting down and dropped the probe.
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                }
                let dump = log_dir().join(format!(
                    "runtime-stall-{}.txt",
                    chrono::Utc::now().format("%Y%m%dT%H%M%SZ")
                ));
                let stacks = std::process::Command::new("eu-stack")
                    .args(["-p", &std::process::id().to_string()])
                    .output()
                    .map(|output| [output.stdout, output.stderr].concat())
                    .unwrap_or_else(|error| format!("eu-stack unavailable: {error}").into_bytes());
                let _ = fs::write(&dump, stacks);
                tracing::error!(
                    stalled_ms = sent.elapsed().as_millis() as u64,
                    dump = %dump.display(),
                    "async runtime stopped running timer tasks"
                );
                if rx.recv().is_err() {
                    return;
                }
                tracing::warn!(
                    stalled_ms = sent.elapsed().as_millis() as u64,
                    "async runtime resumed after a stall"
                );
            }
        });
}

/// Cap glibc's per-thread allocator arenas before any worker thread exists.
///
/// WHY: glibc creates up to eight arenas per core and, once a transient large
/// allocation raises its dynamic mmap threshold, absorbs later large blocks
/// into arena heaps that grow toward the 64 MiB heap limit and are never
/// returned to the OS. A long-running host is allocation-heavy across its
/// worker pool, so on a 24-core machine this was observed as hundreds of
/// 64 MiB-aligned anonymous regions: ~16 GiB of RSS on a host whose durable
/// journal is under 4 GiB, which is what turned into system-wide swap thrash.
/// Setting this from `main`, before the runtime spawns its threads, bounds the
/// number of arenas for the life of the process.
#[cfg(target_env = "gnu")]
fn configure_allocator() {
    // SAFETY: called before any thread is spawned, and `mallopt` has no
    // memory-safety preconditions.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 8);
    }
}

#[cfg(not(target_env = "gnu"))]
fn configure_allocator() {}

/// Return free allocator pages to the OS on a slow timer.
///
/// The arena cap bounds how many heaps exist; this bounds how much freed heap
/// stays resident in them, so a host that peaks during a large turn gives the
/// memory back instead of holding it until exit. A dedicated thread keeps the
/// (arena-locking) trim off the async runtime's tasks.
#[cfg(target_env = "gnu")]
fn spawn_allocator_trim() {
    let _ = std::thread::Builder::new()
        .name("allocator-trim".to_string())
        .spawn(|| {
            loop {
                std::thread::sleep(std::time::Duration::from_secs(60));
                // SAFETY: `malloc_trim` only walks the allocator's own free
                // lists and is safe to call from any thread.
                unsafe {
                    libc::malloc_trim(0);
                }
            }
        });
}

#[cfg(not(target_env = "gnu"))]
fn spawn_allocator_trim() {}

async fn run() -> Result<()> {
    let cli = Cli::parse_borg();
    let command = cli.command_or_agent();
    let writer = log_writer();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "borg=info".into()),
        )
        .with_ansi(false)
        .with_writer(writer)
        .init();
    match command {
        Command::Import(args) => importer::run(args).await,
        #[cfg(unix)]
        Command::Lane(args) => lane_commands::run(args).await,
        Command::Agent(args) => run_local_agent(args).await,
        Command::Resume { session } => run_local_agent(LocalAgentCliArgs::resume(session)).await,
        Command::Login {
            provider,
            api_key,
            auth_file,
            account,
        } => remote_commands::login_command(provider, api_key, auth_file, account).await,
        Command::Accounts { command, json } => match command {
            Some(AccountsCommand::Use { provider, account }) => {
                remote_commands::use_account_command(provider, account).await
            }
            Some(AccountsCommand::Remove { provider, account }) => {
                remote_commands::remove_account_command(provider, account).await
            }
            Some(AccountsCommand::Strategy { provider, strategy }) => {
                remote_commands::strategy_account_command(provider, strategy).await
            }
            Some(AccountsCommand::Reset {
                provider,
                account,
                id,
                confirm,
            }) => {
                remote_commands::reset_account_command(provider, account, id, confirm, json).await
            }
            None => remote_commands::accounts_command(json).await,
        },
        Command::Config { command } => agent_config::run_config(command),
        Command::Gui { session } => run_gui(session).await,
        Command::Remote { command } => run_remote_command(command).await,
        Command::Update(args) => updater::run(args).await,
        Command::Capabilities(args) => print_capabilities(args),
        Command::Image { files, session } => image_delivery::run(files, session).await,
        Command::Capture(args) => capture::run(args).await,
        Command::Tools {
            search: Some(query),
            limit,
            ..
        } => agent_mcp::search_tools(&query, limit).await,
        Command::Tools { name, .. } => agent_mcp::list_tools(name.as_deref()).await,
        Command::Call { name, arguments } => {
            agent_mcp::call_tool(&name, arguments.as_deref()).await
        }
        Command::Extensions(args) => print_extensions(args),
        Command::Customize(args) => customization::run(args),
        Command::Inspect(args) => inspect::run(args).await,
        Command::Workspaces(args) => print_local_workspaces(args.json).await,
        #[cfg(unix)]
        Command::Worktree(args) => worktree_commands::run(args).await,
        Command::Session { command } => session_commands::run(command).await,
        Command::Storage { command } => storage_commands::run(command).await,
        Command::Acp(args) => acp::run(args).await,
        Command::Collab { command } => collab::run(command).await,
        Command::Doctor { json, deep } => doctor(json, deep).await,
        Command::Bug(args) => bug::run(args).await,
        Command::Limits(LimitsArgs {
            command: LimitsCommand::Protect(args),
            json,
        }) => protection::run(args, json),
        Command::AgentMcp => agent_mcp::run().await,
    }
}

async fn run_gui(session: Option<uuid::Uuid>) -> Result<()> {
    let executable_name = if cfg!(windows) {
        "borg-gui.exe"
    } else {
        "borg-gui"
    };
    let executable = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(|parent| parent.join(executable_name)))
        .filter(|path| path.is_file())
        .unwrap_or_else(|| executable_name.into());
    let mut command = tokio::process::Command::new(&executable);
    if let Some(session) = session {
        command.args(["--session", &session.to_string()]);
    }
    let status = command
        .status()
        .await
        .with_context(|| format!("failed to start {}", executable.display()))?;
    anyhow::ensure!(status.success(), "native GUI exited with {status}");
    Ok(())
}

async fn doctor(json: bool, deep: bool) -> Result<()> {
    // `borg doctor` reports on the journal this machine is configured for, so
    // it opens through the factory like everything else. Journal only: a
    // health report must not create satellite schemas as a side effect.
    let opened = borg_remote::session_store::factory::open(
        &borg_remote::session_store::factory::SessionStoreConfig::from_env(),
    )
    .await?;
    let store = opened.session();
    let health = if deep {
        store.health().await?
    } else {
        store.readiness().await?
    };
    // Read-only: `borg doctor` reports health, it never installs. Runtimes
    // heal themselves lazily when a backend is actually used.
    let mut runtimes = Vec::new();
    for runtime in borg_provider::Runtime::ALL {
        runtimes.push((
            runtime,
            borg_provider::provider_bin::diagnose(runtime).await,
        ));
    }
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "session_store": health,
                "coding_plan": borg_provider::subscription::describe(),
                "runtimes": runtimes
                    .iter()
                    .map(|(runtime, result)| {
                        (
                            runtime.program().to_string(),
                            match result {
                                Ok(path) => serde_json::json!({
                                    "ok": true,
                                    "path": path.display().to_string(),
                                }),
                                Err(message) => serde_json::json!({
                                    "ok": false,
                                    "error": message,
                                }),
                            },
                        )
                    })
                    .collect::<serde_json::Map<_, _>>(),
            }))?
        );
    } else {
        println!(
            "Durable session store: {}",
            if health.is_ready() {
                "ready"
            } else {
                "degraded"
            }
        );
        println!(
            "  integrity: {}",
            if health.integrity_checked {
                health.integrity.as_str()
            } else {
                "not checked (run `borg doctor --deep`)"
            }
        );
        // Show the configured trade-off without calling an async store degraded.
        println!(
            "  durable commits: {}",
            if health.durable_commits {
                format!("yes ({})", health.commit_durability)
            } else {
                format!(
                    "async ({}) · recent commits can be lost on a host crash",
                    health.commit_durability
                )
            }
        );
        println!(
            "  durable rows: {} sessions · {} events · {} payloads",
            health.sessions, health.events, health.payloads
        );
        println!("  projection version: {}", health.projection_version);
        println!("{}", borg_provider::subscription::describe());
        for (runtime, result) in &runtimes {
            match result {
                Ok(path) => println!("{}: ready · {}", runtime.label(), path.display()),
                Err(message) => {
                    println!("{}: not installed", runtime.label());
                    for line in message.lines() {
                        println!("  {line}");
                    }
                }
            }
        }
    }
    // A missing runtime is not a fault: Borg installs it on first use, and a
    // user who never selects that backend never needs it. Only the durable
    // store failing is worth a non-zero exit.
    anyhow::ensure!(health.is_ready(), "durable session store is degraded");
    Ok(())
}

fn print_extensions(args: ExtensionsArgs) -> Result<()> {
    let config = agent_config::AgentConfig::load(None)?;
    let cwd = std::env::current_dir()?;
    let discover = || {
        extensions::discover(&cwd, &config.capabilities, &config.extensions)
            .map(|(catalog, _, _)| catalog)
    };
    match args.command.unwrap_or(ExtensionCommand::List) {
        ExtensionCommand::List => print_extension_catalog(&discover()?, args.json)?,
        ExtensionCommand::Info { id } => {
            let catalog = discover()?;
            let extension = catalog
                .extension(&id)
                .with_context(|| format!("Blu extension `{id}` is not installed"))?;
            if args.json {
                println!("{}", serde_json::to_string_pretty(extension)?);
            } else {
                println!("{} {}", extension.name, extension.version);
                println!("  id: {}", extension.id);
                println!("  scope: {}", extension.scope.label());
                println!("  runtime access: {}", extension.requested_access.label());
                println!("  manifest: {}", extension.manifest_path.display());
                println!(
                    "  state: {}",
                    extension.reason.as_deref().unwrap_or(if extension.active {
                        "active"
                    } else {
                        "inactive"
                    })
                );
                if !extension.workflow_names.is_empty() {
                    println!("  workflows: {}", extension.workflow_names.join(", "));
                    for (name, runtime) in &extension.workflow_runtimes {
                        println!("    {name}: {runtime}");
                    }
                }
                if let Some(description) = &extension.description {
                    println!("  description: {description}");
                }
                if !extension.dependencies.is_empty() {
                    println!("  dependencies:");
                    for (id, requirement) in &extension.dependencies {
                        println!("    {id} {requirement}");
                    }
                }
                if !extension.settings.is_empty() {
                    println!("  settings:");
                    for (key, value) in &extension.settings {
                        println!("    {key} = {value}");
                    }
                }
                for root in &extension.skill_roots {
                    println!("  skill root: {}", root.display());
                }
                for server in &extension.servers {
                    println!("  MCP server: {server}");
                }
            }
        }
        ExtensionCommand::Doctor => {
            let catalog = discover()?;
            if args.json {
                println!("{}", serde_json::to_string_pretty(&catalog)?);
            } else if catalog.diagnostics.is_empty() {
                println!(
                    "Blu is ready · {} installed · {} active · revision {}",
                    catalog.extensions.len(),
                    catalog
                        .extensions
                        .iter()
                        .filter(|extension| extension.active)
                        .count(),
                    &catalog.revision[..catalog.revision.len().min(12)]
                );
            } else {
                for diagnostic in &catalog.diagnostics {
                    eprintln!(
                        "{}: {} — {}",
                        diagnostic.level.label(),
                        diagnostic.path.display(),
                        diagnostic.message
                    );
                }
            }
            anyhow::ensure!(!catalog.has_errors(), "Blu catalog has errors");
        }
        ExtensionCommand::Enable(target) => {
            let path = extensions::set_enabled(&cwd, &target.id, target.project, true)?;
            let catalog = discover()?;
            let extension = catalog
                .extension(&target.id)
                .with_context(|| format!("Blu extension `{}` is not installed", target.id))?;
            if args.json {
                println!("{}", serde_json::to_string_pretty(extension)?);
            } else {
                println!(
                    "Enabled {} · live state written to {}",
                    target.id,
                    path.display()
                );
            }
        }
        ExtensionCommand::Disable(target) => {
            let path = extensions::set_enabled(&cwd, &target.id, target.project, false)?;
            let catalog = discover()?;
            let extension = catalog
                .extension(&target.id)
                .with_context(|| format!("Blu extension `{}` is not installed", target.id))?;
            if args.json {
                println!("{}", serde_json::to_string_pretty(extension)?);
            } else {
                println!(
                    "Disabled {} · live state written to {}",
                    target.id,
                    path.display()
                );
            }
        }
        ExtensionCommand::Config(config_args) => {
            if config_args.unset {
                anyhow::ensure!(config_args.value.is_none(), "--unset conflicts with VALUE");
            }
            if let Some(key) = config_args.key.as_deref() {
                let value = if config_args.unset {
                    None
                } else {
                    Some(extensions::parse_config_value(
                        config_args
                            .value
                            .as_deref()
                            .context("VALUE is required unless --unset is used")?,
                    ))
                };
                let path =
                    extensions::configure(&cwd, &config_args.id, key, value, config_args.project)?;
                let catalog = discover()?;
                let extension = catalog.extension(&config_args.id).with_context(|| {
                    format!(
                        "setting made extension `{}` invalid; run `borg extensions doctor` and correct or unset it",
                        config_args.id
                    )
                })?;
                if args.json {
                    println!("{}", serde_json::to_string_pretty(extension)?);
                } else {
                    println!("Configured {}.{key} · {}", config_args.id, path.display());
                }
            } else {
                anyhow::ensure!(
                    config_args.value.is_none() && !config_args.unset,
                    "KEY is required when setting or unsetting a value"
                );
                let catalog = discover()?;
                let extension = catalog.extension(&config_args.id).with_context(|| {
                    format!("Blu extension `{}` is not installed", config_args.id)
                })?;
                if args.json {
                    println!("{}", serde_json::to_string_pretty(&extension.settings)?);
                } else if extension.settings.is_empty() {
                    println!("{} has no configured settings.", config_args.id);
                } else {
                    for (key, value) in &extension.settings {
                        println!("{key} = {value}");
                    }
                }
            }
        }
        ExtensionCommand::Install(install) => {
            let id = extensions::install(&cwd, &install.source, install.project, install.force)?;
            let catalog = discover()?;
            let extension = catalog
                .extension(&id)
                .context("installed extension disappeared")?;
            if args.json {
                println!("{}", serde_json::to_string_pretty(extension)?);
            } else {
                println!(
                    "Installed {} {} · {}",
                    extension.id,
                    extension.version,
                    extension
                        .reason
                        .as_deref()
                        .unwrap_or("active at the next turn boundary")
                );
            }
        }
        ExtensionCommand::Update(update) => {
            let updated = extensions::update(&cwd, update.id.as_deref(), update.project)?;
            if args.json {
                println!("{}", serde_json::to_string_pretty(&updated)?);
            } else if updated.is_empty() {
                println!("No Git-backed Blu extensions to update.");
            } else {
                println!("Updated {}", updated.join(", "));
            }
        }
        ExtensionCommand::Remove(target) => {
            let removed = extensions::remove(&cwd, &target.id, target.project)?;
            if args.json {
                println!(
                    "{}",
                    serde_json::json!({"removed": target.id, "path": removed})
                );
            } else {
                println!("Removed {} · {}", target.id, removed.display());
            }
        }
        ExtensionCommand::New(new) => {
            let path = extensions::scaffold(&cwd, &new.id, &new.version, new.project)?;
            if args.json {
                println!("{}", serde_json::json!({"id": new.id, "path": path}));
            } else {
                println!("Created {} · {}", new.id, path.display());
                println!(
                    "Edit blu.toml and skills/{}/SKILL.md; changes load at the next turn boundary.",
                    new.id
                );
            }
        }
        ExtensionCommand::Reload => {
            let catalog = discover()?;
            anyhow::ensure!(!catalog.has_errors(), "Blu catalog has errors");
            let signal = extensions::touch_reload(&cwd)?;
            if args.json {
                println!(
                    "{}",
                    serde_json::json!({"revision": catalog.revision, "signal": signal})
                );
            } else {
                println!(
                    "Blu catalog {} validated · running sessions apply it at the next turn boundary",
                    &catalog.revision[..catalog.revision.len().min(12)]
                );
            }
        }
    }
    Ok(())
}

fn print_extension_catalog(catalog: &extensions::ExtensionCatalog, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(catalog)?);
        return Ok(());
    }
    println!("Borg extensions");
    if catalog.extensions.is_empty() {
        println!("  No extensions installed. Try `borg extensions new <id> --project`.");
    }
    for extension in &catalog.extensions {
        println!(
            "  {:<20} {:<10} {:<8} {}",
            extension.id,
            extension.version,
            if extension.active {
                "active"
            } else {
                "inactive"
            },
            extension
                .reason
                .as_deref()
                .unwrap_or(extension.scope.label())
        );
        for (name, runtime) in &extension.workflow_runtimes {
            println!("    workflow {name}: {runtime}");
        }
    }
    for diagnostic in &catalog.diagnostics {
        println!(
            "  {}: {} — {}",
            diagnostic.level.label(),
            diagnostic.path.display(),
            diagnostic.message
        );
    }
    println!(
        "  {} installed · {} active · revision {}",
        catalog.extensions.len(),
        catalog
            .extensions
            .iter()
            .filter(|extension| extension.active)
            .count(),
        &catalog.revision[..catalog.revision.len().min(12)]
    );
    Ok(())
}

fn print_capabilities(args: CapabilitiesArgs) -> Result<()> {
    let configured = agent_config::AgentConfig::load(args.config.as_deref())?;
    let effective = borg_remote::SessionCapabilities::from(&configured.capabilities).effective();
    if args.json {
        let mut report = serde_json::to_value(&effective)?;
        report["scope"] = serde_json::json!("configuration, not a running session snapshot");
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    println!("Configured capabilities (not a running session snapshot):");
    println!("Active capabilities:");
    for capability in effective.active {
        println!(
            "  {}",
            serde_json::to_string(&capability)?.trim_matches('"')
        );
    }
    println!("Inactive capabilities:");
    for capability in effective.inactive {
        println!(
            "  {} — {}",
            serde_json::to_string(&capability.capability)?.trim_matches('"'),
            capability.reason
        );
    }
    Ok(())
}

fn log_dir() -> std::path::PathBuf {
    std::env::var_os("BORG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| std::path::PathBuf::from(home).join(".borg"))
        })
        .or_else(|| dirs::home_dir().map(|home| home.join(".borg")))
        .unwrap_or_else(|| std::path::PathBuf::from(".borg"))
        .join("logs")
}

/// Above this size a starting process moves `borg.log` to `borg.log.1`
/// (replacing the previous one), so the log directory stays bounded at about
/// twice this. Processes already running keep appending to the moved file
/// until they restart.
const LOG_ROTATE_BYTES: u64 = 256 * 1024 * 1024;

fn log_writer() -> BoxMakeWriter {
    let log_dir = log_dir();
    let path = log_dir.join("borg.log");
    if fs::metadata(&path).is_ok_and(|metadata| metadata.len() > LOG_ROTATE_BYTES) {
        let _ = fs::rename(&path, log_dir.join("borg.log.1"));
    }
    let file = fs::create_dir_all(&log_dir)
        .and_then(|()| OpenOptions::new().create(true).append(true).open(&path));
    match file {
        Ok(file) => BoxMakeWriter::new(Mutex::new(file)),
        Err(_) => BoxMakeWriter::new(std::io::sink),
    }
}
