use std::path::PathBuf;
use std::{env, ffi::OsString};

use clap::{Args, Parser, Subcommand, ValueEnum};
use uuid::Uuid;

fn quickstart() -> String {
    format!(
        "\
Quickstart:
  borg                       start a session in the current directory
  borg login codex           connect a ChatGPT/Codex subscription (or: claude, opencode)
  borg login claude --api-key   bill Claude to an Anthropic API key (login kept)
  borg login anthropic       store an Anthropic API key for the separate API lane
  borg --provider claude     start with a specific provider (codex, claude, anthropic, opencode, kimi, glm, openrouter)
  borg resume                pick up the latest session; `borg resume <id>` for a specific one
  borg config init           write a commented agent.toml; `borg config path` shows where
  borg doctor                check durable storage and provider readiness
  borg bug --output b.json   collect a local-only diagnostic bundle to attach to a report

Inside a session: type a request, `/help` lists controls, {} twice exits (the session stays resumable).",
        borg_ui::control_shortcut('c')
    )
}

#[derive(Debug, Parser)]
#[command(name = "borg")]
#[command(about = "A high-performance, open-source agent harness and orchestrator")]
#[command(version)]
#[command(after_help = quickstart())]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub(crate) command: Option<Command>,
}

impl Cli {
    pub(crate) fn parse_borg() -> Self {
        Self::parse_from(Self::agent_default_args(env::args_os()))
    }

    fn agent_default_args(args: impl IntoIterator<Item = OsString>) -> Vec<OsString> {
        let mut args = args.into_iter().collect::<Vec<_>>();
        if args.len() <= 1 {
            return args;
        }
        let Some(command) = args.get(1).and_then(|arg| arg.to_str()) else {
            return args;
        };
        let is_command = matches!(
            command,
            "__agent"
                | "resume"
                | "login"
                | "accounts"
                | "config"
                | "gui"
                | "remote"
                | "update"
                | "install"
                | "capabilities"
                | "image"
                | "capture"
                | "tools"
                | "call"
                | "extensions"
                | "customize"
                | "import"
                | "inspect"
                | "workspaces"
                | "worktree"
                | "session"
                | "storage"
                | "acp"
                | "collab"
                | "doctor"
                | "bug"
                | "limits"
                | "lane"
                | "help"
                | "__agent-mcp"
                | "-h"
                | "--help"
                | "-V"
                | "--version"
        );
        if !is_command {
            args.insert(1, OsString::from("__agent"));
        }
        args
    }

    pub(crate) fn command_or_agent(self) -> Command {
        self.command
            .unwrap_or_else(|| Command::Agent(LocalAgentCliArgs::interactive()))
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Copy threads and memory from another assistant.
    Import(crate::importer::ImportArgs),
    /// Start a local agent session.
    #[command(name = "__agent", hide = true, bin_name = "borg")]
    Agent(LocalAgentCliArgs),
    /// Resume the latest local session, or a specific session by id.
    Resume { session: Option<Uuid> },
    /// Connect a provider: a subscription sign-in, or an API key with --api-key.
    Login {
        /// Provider to connect. Omit to list providers and their status.
        #[arg(value_enum)]
        provider: Option<RemoteProviderArg>,
        /// Store an API key instead of signing in to a subscription.
        #[arg(long)]
        api_key: bool,
        /// Use an existing ChatGPT auth file in place, without copying rotating tokens.
        #[arg(long, conflicts_with = "api_key", requires = "provider")]
        auth_file: Option<PathBuf>,
        /// Connect this named subscription login instead of the current one.
        /// Every subscription lane keeps several logins side by side.
        #[arg(
            long,
            value_name = "NAME",
            conflicts_with = "api_key",
            requires = "provider"
        )]
        account: Option<String>,
    },
    /// List connected subscription logins with usage, resets and switching policy.
    Accounts {
        #[command(subcommand)]
        command: Option<AccountsCommand>,
        /// Emit machine-readable JSON output.
        #[arg(long, global = true)]
        json: bool,
    },
    /// Locate, create, open, or validate the agent configuration file.
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    /// Open the native GPUI frontend.
    Gui {
        /// Open a specific durable session by id.
        #[arg(long)]
        session: Option<Uuid>,
    },
    /// Enrol and operate this machine through Borg Remote.
    Remote {
        #[command(subcommand)]
        command: RemoteCommand,
    },
    /// Queue and supervise engine-neutral jobs and resource leases.
    #[cfg(unix)]
    Lane(crate::lane_commands::LaneArgs),
    /// Check for or install the latest Borg Agent release.
    #[command(visible_alias = "install")]
    Update(UpdateArgs),
    /// Show configured and effective optional runtime capabilities.
    Capabilities(CapabilitiesArgs),
    /// Deliver selected PNG or JPEG files as model-visible images.
    Image {
        #[arg(required = true, num_args = 1..=4)]
        files: Vec<PathBuf>,
        /// Send to a running local session, including an older session owner.
        #[arg(long)]
        session: Option<Uuid>,
    },
    /// Capture a screenshot or multi-frame sequence, dictate a voice note, and send to a live session.
    Capture(crate::capture::CaptureArgs),
    /// List session-scoped Borg and Blu capabilities as JSON.
    Tools {
        /// Show one capability by name.
        name: Option<String>,
        /// Rank capabilities for a query and print compact signatures.
        #[arg(long, conflicts_with = "name")]
        search: Option<String>,
        /// How many search results to print.
        #[arg(long, default_value_t = 10, requires = "search")]
        limit: u64,
    },
    /// Invoke one session-scoped Borg or Blu capability with JSON arguments.
    Call {
        /// Capability name from `borg tools`.
        name: String,
        /// JSON object, or `-` to read the object from stdin.
        arguments: Option<String>,
    },
    /// Manage Blu live extensions.
    Extensions(ExtensionsArgs),
    /// Inspect, export, and import the complete customization profile.
    Customize(CustomizeArgs),
    /// Inspect live local session owners and opt-in runtime profiling data.
    Inspect(InspectArgs),
    /// List local multiplayer workspaces available to this OS user.
    Workspaces(WorkspacesArgs),
    /// Create, inspect and safely reclaim Git worktrees.
    #[cfg(unix)]
    Worktree(WorktreeArgs),
    /// Inspect, branch, export, and restore local durable sessions.
    Session {
        #[command(subcommand)]
        command: SessionCommand,
    },
    /// Measure, archive and compact the session database.
    Storage {
        #[command(subcommand)]
        command: StorageCommand,
    },
    /// Serve Borg as an Agent Client Protocol agent over stdio.
    Acp(AcpArgs),
    /// Share or join an end-to-end encrypted live session.
    Collab {
        #[command(subcommand)]
        command: CollabCommand,
    },
    /// Check durable storage and runtime readiness.
    Doctor {
        #[arg(long)]
        json: bool,
        /// Include the exhaustive full-database integrity scan.
        #[arg(long)]
        deep: bool,
    },
    /// Collect a local-only diagnostic bundle to attach to a bug report.
    Bug(BugArgs),
    /// Keep important user services restartable and favored under memory pressure.
    Limits(LimitsArgs),
    #[command(name = "__agent-mcp", hide = true)]
    AgentMcp,
}

#[derive(Debug, Args)]
pub(crate) struct CustomizeArgs {
    #[command(subcommand)]
    pub(crate) command: CustomizeCommand,
}

#[derive(Debug, Subcommand)]
pub(crate) enum CustomizeCommand {
    /// Show effective editor settings, extension authority, and contributing files.
    Inspect {
        #[arg(long)]
        json: bool,
    },
    /// Export user and project customization settings as one portable JSON file.
    Export {
        output: PathBuf,
        #[arg(long)]
        force: bool,
    },
    /// Validate and import a customization profile.
    Import {
        input: PathBuf,
        /// Replace customization files that already exist.
        #[arg(long)]
        force: bool,
    },
}

/// `borg bug` collects diagnostics and stops there.
///
/// There is no `--upload` and no relay flag by design: the bundle is a local
/// file the user reads and decides about. The transcript flag can only be used
/// together with `--output`, because conversation text must land in a file
/// whose permissions can be restricted, never on a terminal or a pipe.
#[derive(Debug, Args)]
pub(crate) struct BugArgs {
    /// Write the bundle here. Omit to print a summary without collecting a file.
    #[arg(long, short)]
    pub(crate) output: Option<PathBuf>,
    /// Describe this session; omit for the most recent local session.
    #[arg(long)]
    pub(crate) session: Option<Uuid>,
    /// Include recent conversation text. Off by default: this is your conversation.
    #[arg(long, requires = "output")]
    pub(crate) include_transcript: bool,
    /// Replace an existing bundle file.
    #[arg(long)]
    pub(crate) force: bool,
    /// Emit machine-readable JSON output.
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct LimitsArgs {
    #[command(subcommand)]
    pub(crate) command: LimitsCommand,
    /// Emit machine-readable JSON output.
    #[arg(long, global = true)]
    pub(crate) json: bool,
}

#[derive(Debug, Subcommand)]
pub(crate) enum LimitsCommand {
    /// Keep important user services restartable and favored under pressure.
    Protect(LimitsProtectArgs),
}

#[derive(Debug, Args)]
pub(crate) struct LimitsProtectArgs {
    #[command(subcommand)]
    pub(crate) command: Option<LimitsProtectCommand>,
}

#[derive(Debug, Subcommand)]
pub(crate) enum LimitsProtectCommand {
    /// Protect a user service without interrupting it.
    Add {
        /// A systemd user service such as dms.service.
        service: String,
    },
    /// Show configured services and whether protection is effective.
    List,
    /// Remove Borg's protection without interrupting the service.
    Remove {
        /// The systemd user service to stop protecting.
        service: String,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum SessionCommand {
    /// Show the local session tree or one session's ancestry.
    Tree {
        session: Option<Uuid>,
        #[arg(long)]
        json: bool,
    },
    /// Create a child branch before a durable event sequence.
    Fork {
        session: Uuid,
        #[arg(long)]
        before: u64,
        #[arg(long)]
        json: bool,
    },
    /// Undo the latest completed user prompt by creating a child branch.
    Undo {
        session: Uuid,
        #[arg(long)]
        before: Option<u64>,
        #[arg(long)]
        json: bool,
    },
    /// Re-branch from the full parent of an undo/fork child.
    Redo {
        session: Uuid,
        #[arg(long)]
        json: bool,
    },
    /// Export a portable, conversation-only JSON archive.
    Export {
        session: Option<Uuid>,
        #[arg(short, long)]
        output: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Import a conversation archive as a new local session.
    Import {
        input: PathBuf,
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Capture a bounded workspace snapshot for later restore.
    Snapshot {
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Restore a bounded workspace snapshot; keep extra files unless pruned.
    Restore {
        input: PathBuf,
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(long)]
        prune: bool,
        #[arg(long)]
        json: bool,
    },
    /// Report, or with --apply delete online, the workspace delivery rows
    /// releases up to 0.16.5 wrote for every workspace-wide event. Deletes
    /// run in bounded per-workspace batches and resume where they stopped.
    /// Postgres reuses the space but the files do not shrink; see
    /// reclaim-deliveries.
    PruneDeliveries {
        #[arg(long)]
        apply: bool,
        /// Events per delete transaction.
        #[arg(long, default_value_t = 1000)]
        batch_events: i64,
        #[arg(long)]
        json: bool,
    },
    /// Report, or with --apply return to the filesystem, the space of those
    /// rows: truncate the delivery table and restore only message deliveries.
    /// Holds an exclusive lock on the table while it runs (seconds), blocking
    /// workspace traffic; run it while sessions are idle.
    ReclaimDeliveries {
        #[arg(long)]
        apply: bool,
        /// Give up if the table lock is not granted within this many seconds.
        #[arg(long, default_value_t = 5)]
        lock_timeout_secs: u64,
        #[arg(long)]
        json: bool,
    },
    /// List, or with --apply drop, borg_test_* scratch databases that test
    /// runs left on the session server. Databases with connections are kept.
    DropTestDatabases {
        #[arg(long)]
        apply: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum StorageCommand {
    /// Break the database down by table, event kind, payload kind, session
    /// and age. Read-only; large tables are block-sampled.
    Report {
        /// Percent of each large table's pages to sample.
        #[arg(long, default_value_t = 1.0)]
        sample_percent: f64,
        #[arg(long)]
        json: bool,
    },
    /// Apply retention online, in short batched transactions: compress
    /// mirrored subagent events, rewrite raw payloads as deduplicated
    /// compressed blobs, drop the remote view and search index of sessions
    /// idle over 7 days (rebuilt when next opened or searched), and delete
    /// workspace session-event pointers older than a day (keeping each
    /// session's newest). Takes no exclusive locks; freed space is reused by
    /// Postgres and returned to the filesystem by `borg storage compact`.
    /// Run it only once every Borg process runs this release: older ones
    /// cannot read rewritten payloads. After it, background maintenance
    /// rewrites payloads and archives too. Without --apply it only reports
    /// what each step would touch.
    Prune {
        #[arg(long)]
        apply: bool,
        /// Run even without a backup from the last 24 hours.
        #[arg(long)]
        no_backup_check: bool,
    },
    /// Move sessions idle for --older-than-days (default 30) out of the hot
    /// tables into compressed, content-addressed archive files. A session
    /// goes only when it and every descendant (owned children and forks)
    /// is idle and not running, so active sessions and their ancestors stay.
    /// Archived sessions stay listed and are restored automatically when
    /// read. Without --apply it lists what would be archived.
    Archive {
        #[arg(long, default_value_t = 30)]
        older_than_days: i64,
        /// Archive directory (default: $BORG_ARCHIVE_DIR or ~/.borg/archive).
        #[arg(long)]
        archive_dir: Option<PathBuf>,
        /// Stop after this many sessions.
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        apply: bool,
        #[arg(long)]
        no_backup_check: bool,
    },
    /// Bring an archived session back into the hot tables now.
    Restore { session: Uuid },
    /// Dump the whole session database with pg_dump into the archive
    /// directory's backups/ folder (directory format, zstd, parallel).
    Backup {
        #[arg(long)]
        archive_dir: Option<PathBuf>,
        #[arg(long, default_value_t = 4)]
        jobs: u32,
    },
    /// Return freed space to the filesystem, table by table, with pg_repack
    /// when installed or else VACUUM FULL. Checks free disk space and that no
    /// session is running first. VACUUM FULL locks each table exclusively
    /// while it is rewritten, so run it in a quiet window. Without --apply it
    /// prints the plan: commands, locks and rough durations.
    Compact {
        /// Only these tables (default: every table over 256 MiB).
        #[arg(long = "table")]
        tables: Vec<String>,
        #[arg(long)]
        apply: bool,
        /// Proceed even when sessions are running or free space looks short.
        #[arg(long)]
        force: bool,
        #[arg(long)]
        no_backup_check: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum CollabCommand {
    /// Share an active local session through an untrusted relay.
    Host {
        session: Uuid,
        #[arg(long, default_value = "ws://127.0.0.1:8787")]
        relay: String,
    },
    /// Join a collaboration link from this terminal.
    Join { link: String },
    /// Run a stateless, opaque WebSocket relay.
    Relay {
        #[arg(long, default_value = "127.0.0.1:8787")]
        listen: String,
    },
}

#[derive(Debug, Args, Clone)]
pub(crate) struct AcpArgs {
    /// Default provider for newly created ACP sessions.
    #[arg(long, value_enum, default_value_t = RemoteProviderArg::Codex)]
    pub(crate) provider: RemoteProviderArg,
    /// Default model for newly created ACP sessions.
    #[arg(long)]
    pub(crate) model: Option<String>,
    /// Default reasoning effort for newly created ACP sessions.
    #[arg(long)]
    pub(crate) effort: Option<String>,
    /// Permission policy used before the ACP client answers tool requests.
    #[arg(long, value_enum, default_value_t = RemotePermissionArg::Manual)]
    pub(crate) permission: RemotePermissionArg,
    /// Read Borg runtime capabilities from this configuration file.
    #[arg(long)]
    pub(crate) config: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub(crate) struct ExtensionsArgs {
    #[command(subcommand)]
    pub(crate) command: Option<ExtensionCommand>,
    /// Emit machine-readable JSON output.
    // Parent-level and global preserves `borg extensions --json` while also
    // accepting `borg extensions info <id> --json`.
    #[arg(long, global = true)]
    pub(crate) json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct InspectArgs {
    #[command(subcommand)]
    pub(crate) command: Option<InspectCommand>,
    /// Emit machine-readable JSON output.
    #[arg(long, global = true)]
    pub(crate) json: bool,
}

#[derive(Debug, Subcommand)]
pub(crate) enum InspectCommand {
    /// Show live local session owners and their profiling snapshot.
    Live {
        /// Inspect only this session; omit to list every local owner.
        #[arg(long)]
        session: Option<Uuid>,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum ExtensionCommand {
    /// List the effective project and user Blu catalog.
    List,
    /// Show one extension, its activation decision, dependencies, and settings.
    Info { id: String },
    /// Validate every manifest, dependency, path, and configured server.
    Doctor,
    /// Enable an installed extension without editing its manifest.
    Enable(ExtensionTargetArgs),
    /// Disable an installed extension without editing its manifest.
    Disable(ExtensionTargetArgs),
    /// Set or inspect one extension setting.
    Config(ExtensionConfigArgs),
    /// Install an extension package from a local path or Git URL.
    Install(ExtensionInstallArgs),
    /// Update one Git-backed extension, or every Git-backed extension.
    Update(ExtensionUpdateArgs),
    /// Remove an installed extension package and its local state.
    Remove(ExtensionTargetArgs),
    /// Scaffold a new extension package.
    New(ExtensionNewArgs),
    /// Revalidate the catalog. Running sessions notice the filesystem change
    /// and apply the last-known-good catalog at the next turn boundary.
    Reload,
}

#[derive(Debug, Args)]
pub(crate) struct ExtensionTargetArgs {
    pub(crate) id: String,
    /// Target project-local state under .borg instead of the user catalog.
    #[arg(long)]
    pub(crate) project: bool,
}

#[derive(Debug, Args)]
pub(crate) struct ExtensionConfigArgs {
    pub(crate) id: String,
    /// Setting name. Omit with no value to list configured settings.
    pub(crate) key: Option<String>,
    /// TOML value (for example `true`, `42`, or `"text"`). Plain text is
    /// accepted as a string for shell-friendly use.
    pub(crate) value: Option<String>,
    #[arg(long)]
    pub(crate) unset: bool,
    #[arg(long)]
    pub(crate) project: bool,
}

#[derive(Debug, Args)]
pub(crate) struct ExtensionInstallArgs {
    /// Local package directory, manifest path, or Git URL.
    pub(crate) source: String,
    #[arg(long)]
    pub(crate) project: bool,
    /// Replace an existing package with the same id after validation.
    #[arg(long)]
    pub(crate) force: bool,
}

#[derive(Debug, Args)]
pub(crate) struct ExtensionUpdateArgs {
    pub(crate) id: Option<String>,
    #[arg(long)]
    pub(crate) project: bool,
}

#[derive(Debug, Args)]
pub(crate) struct ExtensionNewArgs {
    pub(crate) id: String,
    #[arg(long)]
    pub(crate) project: bool,
    #[arg(long, default_value = "0.1.0")]
    pub(crate) version: String,
}

#[derive(Debug, Args)]
pub(crate) struct WorkspacesArgs {
    /// Emit the local workspace catalog as JSON.
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct CapabilitiesArgs {
    /// Read capabilities from this agent configuration file.
    #[arg(long)]
    pub(crate) config: Option<PathBuf>,
    /// Emit the provider-neutral capability descriptor as JSON.
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct UpdateArgs {
    /// Hand off obsolete local session workers, including busy workers.
    #[arg(long, conflicts_with = "check")]
    pub(crate) force: bool,
    #[arg(long, hide = true, conflicts_with = "check")]
    pub(crate) handoff_only: bool,
    /// Report whether an update is available without installing it.
    #[arg(long)]
    pub(crate) check: bool,
}

#[derive(Debug, Args)]
pub(crate) struct LocalAgentCliArgs {
    /// Initial prompt. Omit it to enter interactive mode.
    pub(crate) prompt: Vec<String>,
    /// Project directory. On resume, omit this to reuse the recorded directory.
    #[arg(long)]
    pub(crate) cwd: Option<PathBuf>,
    /// Provider for this session. Omitted, prefer Claude subscription, then
    /// Codex subscription; other providers require an explicit selection.
    #[arg(long, value_enum)]
    pub(crate) provider: Option<RemoteProviderArg>,
    #[arg(long)]
    pub(crate) model: Option<String>,
    #[arg(long)]
    pub(crate) effort: Option<String>,
    /// Start one provider peer in the same durable team thread.
    #[arg(long, value_enum, requires = "prompt", conflicts_with_all = ["resume", "continue_latest"])]
    pub(crate) peer_provider: Option<RemoteProviderArg>,
    /// Model override for --peer-provider.
    #[arg(long, requires = "peer_provider")]
    pub(crate) peer_model: Option<String>,
    /// Reasoning effort override for --peer-provider.
    #[arg(long, requires = "peer_provider")]
    pub(crate) peer_effort: Option<String>,
    /// Request provider priority mode.
    #[arg(long, conflicts_with = "ultrafast")]
    pub(crate) fast: bool,
    /// Request the Codex/OpenAI premium, access-dependent ultrafast tier.
    #[arg(long, conflicts_with = "fast")]
    pub(crate) ultrafast: bool,
    #[arg(long)]
    pub(crate) config: Option<PathBuf>,
    #[arg(long, value_enum, default_value_t = RemotePermissionArg::FullAccess)]
    pub(crate) permission: RemotePermissionArg,
    #[arg(long)]
    pub(crate) json: bool,
    /// Print only the final response to stdout.
    #[arg(short = 'p', long, requires = "prompt", conflicts_with = "json")]
    pub(crate) print: bool,
    #[arg(long, conflicts_with = "continue_latest")]
    pub(crate) resume: Option<Uuid>,
    #[arg(long = "continue", conflicts_with = "resume")]
    pub(crate) continue_latest: bool,
    /// Start a new session in this local multiplayer workspace.
    #[arg(long, conflicts_with_all = ["resume", "continue_latest"])]
    pub(crate) workspace: Option<Uuid>,
    #[arg(long)]
    pub(crate) local_only: bool,
    /// Use a temporary local session store and discard it when this process exits.
    #[arg(long, conflicts_with_all = ["resume", "continue_latest"])]
    pub(crate) ephemeral: bool,
    /// Run without a terminal frontend while a native GUI owns this session.
    #[arg(long, hide = true)]
    pub(crate) gui_owner: bool,
    /// Run the detached owner process for one local session.
    #[arg(long, hide = true)]
    pub(crate) session_host: Option<Uuid>,
}

/// Bare sessions start on a connected subscription: Claude, then Codex, then
/// the other subscription plans. Pay-per-use routes (the Anthropic API,
/// OpenRouter, Vercel) stay available via `--provider`, never as a fallback.
pub(crate) const DEFAULT_PROVIDER_PREFERENCE: [RemoteProviderArg; 9] = [
    RemoteProviderArg::Claude,
    RemoteProviderArg::Codex,
    RemoteProviderArg::Gemini,
    RemoteProviderArg::Glm,
    RemoteProviderArg::Kimi,
    RemoteProviderArg::Qwen,
    RemoteProviderArg::OpenCode,
    RemoteProviderArg::Grok,
    RemoteProviderArg::Muse,
];

/// The provider a fresh session starts on when the user did not name one.
/// Only a usable subscription can become the automatic provider. A stored
/// API key must not quietly turn a bare `borg` invocation into paid API usage.
pub(crate) fn default_provider() -> RemoteProviderArg {
    default_provider_with(default_subscription_ready)
}

pub(crate) fn default_subscription_ready(candidate: RemoteProviderArg) -> bool {
    match candidate {
        RemoteProviderArg::Claude => {
            borg_remote::provider_subscription_credentials_present(candidate.into())
                && !borg_provider::credentials::claude_uses_api_key()
        }
        RemoteProviderArg::Codex => {
            borg_remote::provider_subscription_credentials_present(candidate.into())
                && !borg_provider::credentials::openai_uses_api_key()
        }
        RemoteProviderArg::Glm => coding_plan_ready(borg_provider::Plan::GlmCoding),
        RemoteProviderArg::Kimi => coding_plan_ready(borg_provider::Plan::KimiCode),
        RemoteProviderArg::Qwen => coding_plan_ready(borg_provider::Plan::QwenCoding),
        RemoteProviderArg::OpenCode => {
            borg_remote::provider_subscription_credentials_present(candidate.into())
                || borg_provider::credentials::opencode_go_api_key().is_some()
        }
        RemoteProviderArg::Grok | RemoteProviderArg::Muse => {
            borg_remote::provider_subscription_credentials_present(candidate.into())
        }
        RemoteProviderArg::Gemini
        | RemoteProviderArg::Anthropic
        | RemoteProviderArg::OpenRouter
        | RemoteProviderArg::OpenAiCompatible => false,
    }
}

/// A coding plan's own key, not a pay-per-use key from the environment.
fn coding_plan_ready(plan: borg_provider::Plan) -> bool {
    borg_provider::subscription::active_for(plan)
        .and_then(|plan| plan.api_key())
        .is_some()
}

fn default_provider_with(
    credentials_present: impl Fn(RemoteProviderArg) -> bool,
) -> RemoteProviderArg {
    DEFAULT_PROVIDER_PREFERENCE
        .into_iter()
        .find(|candidate| credentials_present(*candidate))
        // No subscription is connected: choose Codex for explicit sign-in
        // guidance, but never proceed on API-key billing.
        .unwrap_or(RemoteProviderArg::Codex)
}

impl LocalAgentCliArgs {
    /// The explicit `--provider`, or the preferred subscription provider.
    pub(crate) fn provider(&self) -> RemoteProviderArg {
        self.provider.unwrap_or_else(default_provider)
    }

    fn interactive() -> Self {
        Self {
            prompt: Vec::new(),
            cwd: None,
            provider: None,
            model: None,
            effort: None,
            peer_provider: None,
            peer_model: None,
            peer_effort: None,
            fast: false,
            ultrafast: false,
            config: None,
            permission: RemotePermissionArg::FullAccess,
            json: false,
            print: false,
            resume: None,
            continue_latest: false,
            workspace: None,
            local_only: false,
            ephemeral: false,
            gui_owner: false,
            session_host: None,
        }
    }

    pub(crate) fn resume(session: Option<Uuid>) -> Self {
        Self {
            prompt: Vec::new(),
            cwd: None,
            provider: None,
            model: None,
            effort: None,
            peer_provider: None,
            peer_model: None,
            peer_effort: None,
            fast: false,
            ultrafast: false,
            config: None,
            permission: RemotePermissionArg::FullAccess,
            json: false,
            print: false,
            resume: session,
            continue_latest: session.is_none(),
            workspace: None,
            local_only: false,
            ephemeral: false,
            gui_owner: false,
            session_host: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // This is the public opt-in boundary for interrupting active workers;
    // compiler checks cannot protect clap's runtime defaults/conflicts.
    #[test]
    fn update_requires_explicit_force_to_interrupt_workers() {
        let parsed = try_parse_direct(["borg", "update"])
            .unwrap()
            .command_or_agent();
        assert!(matches!(parsed, Command::Update(args) if !args.force && !args.handoff_only));
        let parsed = try_parse_direct(["borg", "update", "--force"])
            .unwrap()
            .command_or_agent();
        assert!(matches!(parsed, Command::Update(args) if args.force && !args.check));
        assert!(try_parse_direct(["borg", "update", "--check", "--force"]).is_err());
    }

    #[test]
    fn import_is_a_command_with_both_categories_selected_by_default() {
        let parsed = try_parse_direct(["borg", "import", "codex"])
            .unwrap()
            .command_or_agent();
        assert!(matches!(parsed, Command::Import(args) if !args.no_threads && !args.no_memory));
        let parsed = try_parse_direct(["borg", "import", "claude-code", "--no-threads"])
            .unwrap()
            .command_or_agent();
        assert!(matches!(parsed, Command::Import(args) if args.no_threads && !args.no_memory));
    }

    fn try_parse_direct<const N: usize>(args: [&str; N]) -> clap::error::Result<Cli> {
        Cli::try_parse_from(Cli::agent_default_args(
            args.into_iter().map(OsString::from),
        ))
    }

    #[test]
    fn no_subcommand_launches_the_interactive_agent() {
        let command = Cli::try_parse_from(["borg"])
            .expect("plain borg command parses")
            .command_or_agent();

        let Command::Agent(args) = command else {
            panic!("plain borg must launch the agent");
        };
        assert!(args.prompt.is_empty());
        assert!(!args.continue_latest);
        assert!(args.resume.is_none());
    }

    #[test]
    fn agent_options_and_prompts_do_not_require_the_agent_subcommand() {
        let args = Cli::agent_default_args(
            [
                "borg",
                "--cwd",
                "/tmp/project",
                "--ephemeral",
                "--model",
                "gpt-5.6-luna",
                "write the message",
            ]
            .into_iter()
            .map(OsString::from),
        );
        let command = Cli::try_parse_from(args)
            .expect("direct agent invocation parses")
            .command_or_agent();
        let Command::Agent(args) = command else {
            panic!("agent command expected");
        };
        assert_eq!(
            args.cwd.as_deref(),
            Some(std::path::Path::new("/tmp/project"))
        );
        assert!(args.ephemeral);
        assert_eq!(args.model.as_deref(), Some("gpt-5.6-luna"));
        assert_eq!(args.prompt, ["write the message"]);
    }

    #[test]
    fn print_mode_requires_a_prompt_and_conflicts_with_json_events() {
        let command = try_parse_direct(["borg", "-p", "write the message"])
            .expect("print mode with a prompt parses")
            .command_or_agent();
        let Command::Agent(args) = command else {
            panic!("agent command expected");
        };
        assert!(args.print);
        assert_eq!(args.prompt, ["write the message"]);
        assert!(try_parse_direct(["borg", "-p"]).is_err());
        assert!(try_parse_direct(["borg", "-p", "--json", "write the message"]).is_err());
    }

    #[test]
    fn explicit_commands_stay_explicit_without_the_agent_subcommand() {
        let args = Cli::agent_default_args(
            ["borg", "capabilities", "--json"]
                .into_iter()
                .map(OsString::from),
        );
        let cli = Cli::try_parse_from(args).expect("explicit command parses");
        assert!(matches!(cli.command, Some(Command::Capabilities(_))));

        let session = "22222222-2222-2222-2222-222222222222";
        let args = Cli::agent_default_args(
            ["borg", "gui", "--session", session]
                .into_iter()
                .map(OsString::from),
        );
        let cli = Cli::try_parse_from(args).expect("native GUI command parses");
        assert!(matches!(
            cli.command,
            Some(Command::Gui { session: Some(_) })
        ));
    }

    #[test]
    fn capabilities_command_accepts_machine_readable_output() {
        let command = Cli::try_parse_from(["borg", "capabilities", "--json"])
            .expect("capabilities command parses")
            .command_or_agent();
        let Command::Capabilities(args) = command else {
            panic!("capabilities command must not launch an agent");
        };
        assert!(args.json);
        assert!(args.config.is_none());
    }

    #[test]
    fn capability_commands_are_not_rewritten_as_agent_prompts() {
        let tools = try_parse_direct(["borg", "tools", "get_goal"])
            .expect("tools command parses")
            .command_or_agent();
        assert!(matches!(
            tools,
            Command::Tools { name: Some(name), .. } if name == "get_goal"
        ));

        let call = try_parse_direct(["borg", "call", "get_goal", "{}"])
            .expect("call command parses")
            .command_or_agent();
        assert!(matches!(
            call,
            Command::Call {
                name,
                arguments: Some(arguments),
            } if name == "get_goal" && arguments == "{}"
        ));
    }

    #[test]
    fn workspaces_command_accepts_machine_readable_output() {
        let command = Cli::try_parse_from(["borg", "workspaces", "--json"])
            .expect("workspaces command parses")
            .command_or_agent();
        let Command::Workspaces(args) = command else {
            panic!("workspaces command must not launch an agent");
        };
        assert!(args.json);
    }

    #[test]
    fn inspect_live_accepts_an_optional_session_target() {
        let session = "22222222-2222-2222-2222-222222222222";
        let command =
            Cli::try_parse_from(["borg", "inspect", "live", "--session", session, "--json"])
                .expect("inspect live command parses")
                .command_or_agent();
        assert!(matches!(
            command,
            Command::Inspect(InspectArgs {
                command: Some(InspectCommand::Live { session: Some(_) }),
                json: true,
            })
        ));
    }

    #[test]
    fn protected_services_parse() {
        let command = Cli::try_parse_from(["borg", "limits", "protect", "add", "dms"])
            .expect("protected service parses")
            .command_or_agent();
        assert!(matches!(
            command,
            Command::Limits(LimitsArgs {
                command: LimitsCommand::Protect(LimitsProtectArgs {
                    command: Some(LimitsProtectCommand::Add { service }),
                }),
                json: false,
            }) if service == "dms"
        ));
    }

    #[test]
    fn session_branch_and_snapshot_commands_have_explicit_targets() {
        let session = "22222222-2222-2222-2222-222222222222";
        let command = Cli::try_parse_from(["borg", "session", "undo", session, "--json"])
            .expect("session undo parses")
            .command_or_agent();
        assert!(matches!(
            command,
            Command::Session {
                command: SessionCommand::Undo {
                    json: true,
                    before: None,
                    ..
                }
            }
        ));
        assert!(
            Cli::try_parse_from(["borg", "session", "snapshot", "--output", "workspace.json",])
                .is_ok()
        );
    }

    #[test]
    fn blu_extension_commands_keep_json_global_and_scope_explicit() {
        let command = Cli::try_parse_from([
            "borg",
            "extensions",
            "install",
            "./my-blu",
            "--project",
            "--json",
        ])
        .expect("Blu install command parses")
        .command_or_agent();
        let Command::Extensions(args) = command else {
            panic!("extensions command must not launch an agent");
        };
        assert!(args.json);
        assert!(matches!(
            args.command,
            Some(ExtensionCommand::Install(ExtensionInstallArgs {
                project: true,
                force: false,
                ..
            }))
        ));

        assert!(Cli::try_parse_from(["borg", "extensions", "--json"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "borg",
                "extensions",
                "config",
                "docs",
                "token",
                "--unset",
                "--project",
            ])
            .is_ok()
        );
    }

    #[test]
    fn image_command_is_not_an_agent_prompt_and_bounds_file_count() {
        let session = "22222222-2222-2222-2222-222222222222";
        let args = Cli::agent_default_args(
            ["borg", "image", "capture.png", "--session", session].map(OsString::from),
        );
        let Command::Image {
            files,
            session: target,
        } = Cli::try_parse_from(args).unwrap().command_or_agent()
        else {
            panic!("image must remain a command, not an agent prompt");
        };
        assert_eq!(files, vec![PathBuf::from("capture.png")]);
        assert_eq!(target, Some(Uuid::parse_str(session).unwrap()));
        assert!(Cli::try_parse_from(["borg", "image"]).is_err());
        assert!(Cli::try_parse_from(["borg", "image", "a", "b", "c", "d", "e"]).is_err());
    }

    #[test]
    fn collaboration_and_acp_commands_have_stable_cli_shapes() {
        let session = "22222222-2222-2222-2222-222222222222";
        assert!(matches!(
            Cli::try_parse_from(["borg", "collab", "host", session])
                .unwrap()
                .command_or_agent(),
            Command::Collab {
                command: CollabCommand::Host { .. }
            }
        ));
        assert!(matches!(
            Cli::try_parse_from(["borg", "collab", "relay", "--listen", "127.0.0.1:9999"])
                .unwrap()
                .command_or_agent(),
            Command::Collab {
                command: CollabCommand::Relay { .. }
            }
        ));
        assert!(matches!(
            Cli::try_parse_from(["borg", "acp", "--permission", "manual"])
                .unwrap()
                .command_or_agent(),
            Command::Acp(_)
        ));
        assert!(matches!(
            Cli::try_parse_from(["borg", "doctor", "--json"])
                .unwrap()
                .command_or_agent(),
            Command::Doctor {
                json: true,
                deep: false
            }
        ));
        assert!(matches!(
            Cli::try_parse_from(["borg", "doctor", "--deep"])
                .unwrap()
                .command_or_agent(),
            Command::Doctor {
                json: false,
                deep: true
            }
        ));
        assert!(matches!(
            Cli::try_parse_from(["borg", "bug", "--output", "bundle.json"])
                .unwrap()
                .command_or_agent(),
            Command::Bug(_)
        ));
    }

    /// A transcript may only be written somewhere its permissions can be set.
    /// Enforced by the parser so there is no path through the command that
    /// prints conversation text to a terminal or a pipe.
    #[test]
    fn a_transcript_cannot_be_collected_without_a_file_to_restrict() {
        assert!(Cli::try_parse_from(["borg", "bug", "--include-transcript"]).is_err());
        assert!(
            Cli::try_parse_from([
                "borg",
                "bug",
                "--include-transcript",
                "--output",
                "bundle.json"
            ])
            .is_ok()
        );
    }

    #[test]
    fn ephemeral_agents_cannot_claim_a_persistent_resume_target() {
        assert!(try_parse_direct(["borg", "--ephemeral"]).is_ok());
        assert!(
            try_parse_direct([
                "borg",
                "--ephemeral",
                "--resume",
                "00000000-0000-0000-0000-000000000000"
            ])
            .is_err()
        );
    }

    #[test]
    fn a_new_agent_can_join_a_selected_workspace_but_a_resume_cannot_move() {
        let workspace = "11111111-1111-1111-1111-111111111111";
        let session = "22222222-2222-2222-2222-222222222222";
        let command = try_parse_direct(["borg", "--workspace", workspace])
            .expect("selected workspace parses")
            .command_or_agent();
        let Command::Agent(args) = command else {
            panic!("agent command expected");
        };
        assert_eq!(args.workspace, Some(Uuid::parse_str(workspace).unwrap()));
        assert!(try_parse_direct(["borg", "--workspace", workspace, "--resume", session]).is_err());
    }

    #[test]
    fn the_default_provider_skips_providers_without_credentials() {
        assert!(matches!(
            default_provider_with(|candidate| matches!(candidate, RemoteProviderArg::Claude)),
            RemoteProviderArg::Claude
        ));
        assert!(matches!(
            default_provider_with(|candidate| matches!(
                candidate,
                RemoteProviderArg::Codex | RemoteProviderArg::Claude
            )),
            RemoteProviderArg::Claude
        ));
        assert!(matches!(
            default_provider_with(|candidate| matches!(candidate, RemoteProviderArg::Codex)),
            RemoteProviderArg::Codex
        ));
        assert!(matches!(
            default_provider_with(|candidate| matches!(candidate, RemoteProviderArg::Glm)),
            RemoteProviderArg::Glm
        ));
        assert!(matches!(
            default_provider_with(|candidate| matches!(candidate, RemoteProviderArg::OpenRouter)),
            RemoteProviderArg::Codex
        ));
        assert!(matches!(
            default_provider_with(|_| false),
            RemoteProviderArg::Codex
        ));
    }

    #[test]
    fn mixed_provider_peer_requires_a_new_thread_prompt() {
        let command = try_parse_direct([
            "borg",
            "--provider",
            "codex",
            "--peer-provider",
            "claude",
            "compare",
            "approaches",
        ])
        .expect("mixed-provider launch parses")
        .command_or_agent();
        let Command::Agent(args) = command else {
            panic!("agent command expected");
        };
        assert!(matches!(args.provider, Some(RemoteProviderArg::Codex)));
        assert!(matches!(
            args.peer_provider,
            Some(RemoteProviderArg::Claude)
        ));
        assert_eq!(args.prompt, ["compare", "approaches"]);

        assert!(
            try_parse_direct([
                "borg",
                "--peer-provider",
                "claude",
                "--resume",
                "00000000-0000-0000-0000-000000000000"
            ])
            .is_err()
        );
    }

    #[test]
    fn openrouter_accepts_arbitrary_root_and_peer_model_slugs() {
        let command = try_parse_direct([
            "borg",
            "--provider",
            "open-router",
            "--model",
            "vendor/future-model",
            "--peer-provider",
            "open-router",
            "--peer-model",
            "another/vendor-model",
            "compare",
        ])
        .expect("arbitrary OpenRouter slugs parse")
        .command_or_agent();
        let Command::Agent(args) = command else {
            panic!("agent command expected");
        };
        assert_eq!(args.model.as_deref(), Some("vendor/future-model"));
        assert_eq!(args.peer_model.as_deref(), Some("another/vendor-model"));
    }

    #[test]
    fn remote_enroll_can_read_the_token_from_stdin() {
        let command = Cli::try_parse_from([
            "borg",
            "remote",
            "enroll",
            "--server",
            "https://borg.ml",
            "--token-stdin",
            "--root",
            "/srv/borg-worker",
        ])
        .expect("stdin enrollment parses")
        .command_or_agent();
        let Command::Remote {
            command: RemoteCommand::Enroll {
                token, token_stdin, ..
            },
        } = command
        else {
            panic!("remote enroll command expected");
        };
        assert!(token.is_none());
        assert!(token_stdin);

        assert!(
            Cli::try_parse_from([
                "borg",
                "remote",
                "enroll",
                "--server",
                "https://borg.ml",
                "--token",
                "argv-token",
                "--token-stdin",
                "--root",
                "/srv/borg-worker",
            ])
            .is_err()
        );
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum RemoteCommand {
    /// Connect this machine to your Borg account in a browser.
    Connect {
        #[arg(long, default_value = "https://borg.ml")]
        server: String,
        #[arg(long = "root")]
        roots: Vec<PathBuf>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Enrol using a one-time token from Borg's Remote page.
    Enroll {
        #[arg(long)]
        server: String,
        #[arg(
            long,
            conflicts_with = "token_stdin",
            required_unless_present = "token_stdin"
        )]
        token: Option<String>,
        /// Read the one-time enrollment token from stdin instead of argv.
        #[arg(long, conflicts_with = "token")]
        token_stdin: bool,
        #[arg(long)]
        name: Option<String>,
        #[arg(long = "root", required = true)]
        roots: Vec<PathBuf>,
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Run the outbound host connection and accept remote sessions.
    Host {
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Install and start the outbound host (Linux systemd or macOS LaunchAgent).
    Install {
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Refresh remote discovery and the agent inbox without restarting a session.
    Sync {
        /// Replay private outgoing messages through the idempotent relay.
        #[arg(long)]
        send_pending: bool,
        #[arg(long)]
        session: Uuid,
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Log in through a provider's native subscription flow.
    Login {
        #[arg(value_enum)]
        provider: RemoteProviderArg,
    },
    /// Inspect installed providers, auth, enrolled roots and trusted devices.
    Status {
        #[arg(long = "root")]
        roots: Vec<PathBuf>,
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Mirror every interactive local session to Borg Remote (off for new
    /// enrollments). `/remote` inside a session shares just that session.
    Mirror {
        #[arg(value_enum)]
        state: RemoteSwitchArg,
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Pin the device keys this host trusts. While any key is pinned, the host
    /// verifies device proofs and command signatures itself instead of
    /// trusting the relay, and refuses unsigned owner commands.
    Devices {
        #[command(subcommand)]
        command: RemoteDevicesCommand,
        #[arg(long, global = true)]
        config: Option<PathBuf>,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum RemoteSwitchArg {
    On,
    Off,
}

#[derive(Debug, Subcommand)]
pub(crate) enum RemoteDevicesCommand {
    /// List pinned devices with fingerprints.
    List,
    /// Pin a device public key (base64url Ed25519, shown on the device).
    Trust {
        public_key: String,
        #[arg(long)]
        label: Option<String>,
    },
    /// Remove a pinned device by public key or fingerprint.
    Untrust { key: String },
}

#[derive(Debug, Subcommand)]
pub(crate) enum ConfigCommand {
    /// Print the agent configuration path.
    Path,
    /// Write a commented starter agent.toml at the configuration path.
    Init {
        /// Replace an existing file.
        #[arg(long)]
        force: bool,
    },
    /// Open the agent configuration in $VISUAL or $EDITOR.
    Edit,
    /// Parse and validate the agent configuration.
    Validate,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum RemoteProviderArg {
    #[value(alias = "openai")]
    Codex,
    Claude,
    /// Official Google Antigravity agent via ACP.
    #[value(alias = "google", alias = "antigravity", alias = "agy")]
    Gemini,
    /// The Anthropic API lane, billed to a configured API key.
    Anthropic,
    #[value(name = "opencode", alias = "open-code")]
    OpenCode,
    Grok,
    Muse,
    Kimi,
    Glm,
    Qwen,
    #[value(name = "openrouter", alias = "open-router")]
    OpenRouter,
    OpenAiCompatible,
}

impl From<RemoteProviderArg> for borg_remote::CodingProvider {
    fn from(value: RemoteProviderArg) -> Self {
        match value {
            RemoteProviderArg::Codex => Self::Codex,
            RemoteProviderArg::Claude => Self::Claude,
            RemoteProviderArg::Gemini => Self::Gemini,
            RemoteProviderArg::Anthropic => Self::Anthropic,
            RemoteProviderArg::OpenCode => Self::OpenCode,
            RemoteProviderArg::Grok => Self::Grok,
            RemoteProviderArg::Muse => Self::Muse,
            RemoteProviderArg::Kimi => Self::Kimi,
            RemoteProviderArg::Glm => Self::Glm,
            RemoteProviderArg::Qwen => Self::Qwen,
            RemoteProviderArg::OpenRouter => Self::OpenRouter,
            RemoteProviderArg::OpenAiCompatible => Self::OpenAiCompatible,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum SubscriptionProviderArg {
    Claude,
    #[value(alias = "chatgpt", alias = "openai")]
    Codex,
    #[value(alias = "google")]
    Gemini,
    #[value(alias = "go")]
    Opencode,
    Glm,
    Kimi,
    Qwen,
}

impl From<SubscriptionProviderArg> for borg_provider::subscriptions::Lane {
    fn from(value: SubscriptionProviderArg) -> Self {
        use borg_provider::subscriptions::Lane;
        match value {
            SubscriptionProviderArg::Claude => Lane::Claude,
            SubscriptionProviderArg::Codex => Lane::Codex,
            SubscriptionProviderArg::Gemini => Lane::Gemini,
            SubscriptionProviderArg::Opencode => Lane::OpenCode,
            SubscriptionProviderArg::Glm => Lane::Glm,
            SubscriptionProviderArg::Kimi => Lane::Kimi,
            SubscriptionProviderArg::Qwen => Lane::Qwen,
        }
    }
}

impl From<SubscriptionProviderArg> for borg_remote::CodingProvider {
    fn from(value: SubscriptionProviderArg) -> Self {
        match value {
            SubscriptionProviderArg::Claude => Self::Claude,
            SubscriptionProviderArg::Codex => Self::Codex,
            SubscriptionProviderArg::Gemini => Self::Gemini,
            SubscriptionProviderArg::Opencode => Self::OpenCode,
            SubscriptionProviderArg::Glm => Self::Glm,
            SubscriptionProviderArg::Kimi => Self::Kimi,
            SubscriptionProviderArg::Qwen => Self::Qwen,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum AccountStrategyArg {
    /// Spend the login whose remaining quota expires first, so nothing is
    /// wasted at a reset. This is the default.
    #[value(alias = "auto", alias = "soonest")]
    Drain,
    /// Spend the login of the same provider with the most quota left.
    Headroom,
    /// Keep using the selected login until it is changed by hand.
    Manual,
}

impl From<AccountStrategyArg> for borg_provider::subscriptions::Strategy {
    fn from(value: AccountStrategyArg) -> Self {
        match value {
            AccountStrategyArg::Drain => Self::Drain,
            AccountStrategyArg::Headroom => Self::Headroom,
            AccountStrategyArg::Manual => Self::Manual,
        }
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum AccountsCommand {
    /// Use a connected account for this provider's next turns.
    Use {
        #[arg(value_enum)]
        provider: SubscriptionProviderArg,
        /// Account name as shown by `borg accounts`.
        account: String,
    },
    /// Forget a connected account and the credentials Borg stored for it.
    Remove {
        #[arg(value_enum)]
        provider: SubscriptionProviderArg,
        /// Account name as shown by `borg accounts`.
        account: String,
    },
    /// Choose whether turns may switch between this provider's logins.
    Strategy {
        #[arg(value_enum)]
        provider: SubscriptionProviderArg,
        #[arg(value_enum)]
        strategy: AccountStrategyArg,
    },
    /// Inspect or redeem a banked quota reset on a connected subscription login.
    Reset {
        #[arg(value_enum)]
        provider: SubscriptionProviderArg,
        /// Account name as shown by `borg accounts` (defaults to the active login).
        account: Option<String>,
        /// Specific banked reset credit or grant id to redeem (defaults to the next usable reset).
        #[arg(long)]
        id: Option<String>,
        /// Redeem the banked reset immediately (irreversible). Without --confirm, previews available resets.
        #[arg(long)]
        confirm: bool,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum RemotePermissionArg {
    FullAccess,
    Auto,
    #[value(alias = "read-only", alias = "workspace-write")]
    Manual,
}

impl From<RemotePermissionArg> for borg_remote::PermissionMode {
    fn from(value: RemotePermissionArg) -> Self {
        match value {
            RemotePermissionArg::FullAccess => Self::FullAccess,
            RemotePermissionArg::Auto => Self::Auto,
            RemotePermissionArg::Manual => Self::Manual,
        }
    }
}

#[cfg(unix)]
#[derive(Debug, Args)]
pub(crate) struct WorktreeArgs {
    #[arg(long, default_value = ".")]
    pub(crate) project: PathBuf,
    #[arg(long)]
    pub(crate) root: Option<PathBuf>,
    #[command(subcommand)]
    pub(crate) command: WorktreeCommand,
}

#[cfg(unix)]
#[derive(Debug, Subcommand)]
pub(crate) enum WorktreeCommand {
    /// Create a task worktree in --root (default: sibling borg-wt).
    New {
        task: String,
        #[arg(long)]
        owner: Option<Uuid>,
        #[arg(long)]
        shared_cargo: bool,
    },
    /// List ownership, branch, merge status, activity and size.
    List,
    /// Preview eligible worktrees; --apply requires a journal-confirmed exited owner.
    Gc {
        #[arg(long)]
        apply: bool,
        #[arg(long)]
        force: bool,
    },
    /// Show disk and RAM headroom against lane admission reserves.
    Budget,
    /// Read-only per-worktree Cargo target usage and cap breaches.
    TargetStatus {
        #[arg(long, default_value_t = 24)]
        cap_gib: u64,
    },
    /// Emit pressure to a Borg command watch; timer checks without agent polling.
    Monitor {
        #[arg(long, default_value_t = 60)]
        interval_secs: u64,
    },
    /// Read-only snapshot of uncommitted files matching the given globs in all worktrees.
    FreezePreview {
        #[arg(required = true)]
        globs: Vec<String>,
    },
    /// Request a local freeze linked to an already claimed shared-work item.
    Freeze {
        #[arg(long)]
        work_id: Uuid,
        #[arg(long)]
        owner: Uuid,
        #[arg(long)]
        reason: String,
        #[arg(long, default_value_t = 1800)]
        deadline_secs: u64,
        #[arg(required = true)]
        globs: Vec<String>,
    },
    FreezeStatus,
    FreezeAck {
        id: Uuid,
        participant: Uuid,
    },
    /// Land only after every ack and all protected edits are committed.
    FreezeLand {
        id: Uuid,
        owner: Uuid,
        #[arg(long)]
        note: String,
    },
    FreezeRelease {
        id: Uuid,
        owner: Uuid,
        #[arg(long)]
        abort: bool,
    },
}
