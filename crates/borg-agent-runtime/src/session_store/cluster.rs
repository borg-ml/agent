//! Borg's own PostgreSQL cluster, provisioned and supervised on this machine.
//!
//! WHY THIS EXISTS: Borg's default posture is several agents running at once on
//! one machine, and Postgres serialises writers per session row rather than
//! machine-wide. Serving that as the default is only useful if it needs no
//! setup, so this module does the setup.
//!
//! WHAT IT DOES NOT DO: it never installs PostgreSQL. It locates the `initdb`
//! and `pg_ctl` that a PostgreSQL installation already provides, and creates a
//! cluster under Borg's own home directory. When those binaries are absent it
//! fails with the install command for this platform rather than silently
//! journalling somewhere else -- a silent fallback would split one machine's
//! history across two databases, which is the failure the store factory exists
//! to prevent.
//!
//! CONCURRENCY: several Borg processes routinely start at the same moment, and
//! all of them run this. Provisioning and starting are serialised by an
//! advisory lock on the Borg home, because those two steps have a window that
//! idempotence alone cannot close: `initdb` creates `PG_VERSION` partway
//! through its work, so a second process checking whether a cluster exists can
//! see one that is not finished yet. The lock is held only for the duration of
//! [`ManagedCluster::ensure_running`], never across a caller's use of the
//! journal.
//!
//! Past the lock, each step is still written so that losing a race is
//! indistinguishable from having had nothing to do: `initdb` refuses a
//! populated directory, a start refuses a cluster that is already running, and
//! both outcomes are re-checked against live state before being treated as
//! failures. The lock removes a corruption window; it does not make this the
//! only process that can be doing any of this.
//!
//! A cluster is also a thing that starts and stops underneath us. Whoever
//! stops it -- a crash, a session-scope cleanup, an operator -- leaves a window
//! in which the postmaster is alive and holds a valid `postmaster.pid` while
//! refusing every connection. Every step here is a single pass that can lose to
//! that window; recovering from it means re-running the whole sequence, up to
//! and including opening the journal, so the retry loop belongs to the one
//! caller that spans all of it. This module supplies the two things that loop
//! needs to make its decision -- [`is_between_states`] and [`TRANSITION_BUDGET`]
//! -- and `session_store::factory::open` owns the loop itself.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::process::Command;

mod systemd;

/// The port the managed cluster listens on.
///
/// Deliberately not 5432: a developer machine frequently already runs a system
/// PostgreSQL there, and adopting someone else's cluster is not Borg's call to
/// make.
const DEFAULT_PORT: u16 = 5433;

/// Override for the managed cluster's port.
pub const PORT_ENV: &str = "BORG_SESSIONS_PORT";

/// The superuser the managed cluster is initialised with.
const ROLE: &str = "borg";

/// The database holding the journal.
const DATABASE: &str = "borg_sessions";

/// How long a caller should keep working a cluster that is between states
/// before calling it broken.
///
/// This bounds a shutdown plus the start that follows it, not a single
/// connection: the point of the budget is to outlast a transition, and a
/// cluster carrying a large journal can take seconds to shut down cleanly and
/// seconds more to recover on the way back up. It is a single budget spanning
/// the whole open, so that a process cannot spend it twice over and turn a
/// bounded wait into a multiple of itself.
pub(crate) const TRANSITION_BUDGET: Duration = Duration::from_secs(30);

/// How long a postmaster may fail every connection the way [`is_wedged`]
/// describes before it counts as wedged.
///
/// The post-crash reset only waits for the crashed cluster's children to exit,
/// which takes well under a second. A child blocked on a full disk can hold it
/// open indefinitely, and the postmaster never retries once space returns.
/// Short enough that the restart still fits inside [`TRANSITION_BUDGET`].
const WEDGE_GRACE: Duration = Duration::from_secs(10);

/// Every Borg process keeps its own pool (up to 64 connections, see
/// `POSTGRES_MAX_CONNECTIONS`), and an update briefly runs old and new workers
/// side by side. PostgreSQL's default of 100 made a dozen busy sessions refuse
/// new ones with "too many clients". A connection slot costs roughly 20 KB of
/// shared memory, so this is cheap headroom rather than a tuning knob.
const MAX_CONNECTIONS: u32 = 1000;

/// How long a start may take before Borg reports what it waited for instead of
/// blocking the terminal. Recovery of a small journal cluster takes about a
/// second; anything near this bound is a postmaster that is holding the port
/// without serving it. Inside [`TRANSITION_BUDGET`], which bounds the whole
/// open, so this message is the one reported rather than a bare timeout.
const STARTUP_BUDGET: Duration = Duration::from_secs(20);

/// Where `initdb` and `pg_ctl` live when they are not on `PATH`.
///
/// Distributions keep server binaries off the default `PATH` on purpose, since
/// they are administrative rather than client tools. A user who installed
/// PostgreSQL through their package manager should not have to discover that.
const BINARY_SEARCH_PREFIXES: &[&str] = &[
    "/usr/lib/postgresql",
    "/usr/pgsql",
    "/usr/local/pgsql/bin",
    // Homebrew's versioned formulae (`postgresql@17`) are keg-only, so their
    // binaries are never linked into `bin`; expanding `opt` finds them.
    "/opt/homebrew/opt",
    "/usr/local/opt",
    "/Applications/Postgres.app/Contents/Versions",
    "/opt/homebrew/bin",
    "/usr/local/bin",
    "/usr/bin",
];

/// A PostgreSQL cluster owned by this machine's Borg installation.
#[derive(Debug, Clone)]
pub struct ManagedCluster {
    data_dir: PathBuf,
    socket_dir: PathBuf,
    log_path: PathBuf,
    start_lock: PathBuf,
    port: u16,
}

impl ManagedCluster {
    /// The cluster belonging to a Borg home directory.
    pub fn in_home(home: impl AsRef<Path>) -> Self {
        let home = home.as_ref();
        Self {
            data_dir: home.join("pgdata"),
            socket_dir: home.to_path_buf(),
            log_path: home.join("logs").join("postgres.log"),
            start_lock: home.join("cluster-start.lock"),
            port: port_from_env().unwrap_or(DEFAULT_PORT),
        }
    }

    /// The connection string for this cluster's journal database.
    pub fn url(&self) -> String {
        format!("postgres://{ROLE}@127.0.0.1:{}/{DATABASE}", self.port)
    }

    /// Where this cluster lives, for diagnostics.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Whether a cluster has already been initialised here.
    ///
    /// `PG_VERSION` rather than the directory itself: `initdb` requires an
    /// empty or absent directory, and a directory that exists but holds no
    /// cluster is the state left behind by an interrupted first run.
    pub fn is_initialized(&self) -> bool {
        self.data_dir.join("PG_VERSION").is_file()
    }

    /// Provision if necessary, start if necessary, and return the journal URL.
    ///
    /// One pass, and a pass can legitimately lose. `pg_ctl status` answers from
    /// `postmaster.pid`, so a postmaster that is shutting down is still alive,
    /// still holds the file, and still reports as running -- this skips
    /// starting it and hands back a URL that will refuse the next connection.
    /// That is not a failure worth handling here, because handling it means
    /// running this whole sequence again: once a shutdown completes, nobody has
    /// restarted the cluster, so waiting and reconnecting finds nothing
    /// listening. Only re-entry starts it again.
    ///
    /// `session_store::factory::open` is where that re-entry happens, because
    /// its loop also covers the connection and the ownership claim that follow.
    pub async fn ensure_running(&self) -> Result<String> {
        let pg_ctl = locate_binary("pg_ctl")?;
        {
            // Serialize cluster and database provisioning. `initdb` writes
            // `PG_VERSION` before it has finished, so without this a second
            // process can read a half-built cluster as a built one and start
            // a postmaster on it.
            let _guard = self.lock_startup().await?;
            if !self.is_initialized() {
                let initdb = locate_binary("initdb")?;
                self.initialize(&initdb).await?;
            }
            #[cfg(target_os = "linux")]
            self.remove_preboot_locks()?;
            if !self.is_running(&pg_ctl).await? {
                self.start(&pg_ctl).await?;
            }
            match self.ensure_database().await {
                Err(error)
                    if (is_wedged(&error) || self.is_stopping()) && self.stays_wedged().await =>
                {
                    self.restart_wedged(&pg_ctl).await?;
                    self.ensure_database().await?;
                }
                result => result?,
            }
        }
        // Here rather than in `start`, so it covers the cluster that was
        // already running when we arrived -- the case we did not create and
        // the one most likely to be supervised wrongly -- and so it reports
        // only once the server has actually answered.
        self.report_supervision();
        Ok(self.url())
    }

    /// Take the advisory lock that serialises provisioning and starting.
    ///
    /// Polled rather than blocking, so a caller's timeout can still cut this
    /// short; the holder only ever keeps it for one provision-and-start.
    async fn lock_startup(&self) -> Result<StartupGuard> {
        use std::fs::{OpenOptions, TryLockError};

        if let Some(parent) = self.start_lock.parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("could not create {} for the cluster lock", parent.display())
            })?;
        }
        let mut options = OpenOptions::new();
        options.create(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options
            .open(&self.start_lock)
            .with_context(|| format!("could not open {}", self.start_lock.display()))?;
        let mut attempt: u32 = 0;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(StartupGuard { _file: file }),
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Error(error)) => {
                    return Err(error)
                        .with_context(|| format!("could not lock {}", self.start_lock.display()));
                }
            }
            tokio::time::sleep(Duration::from_millis(50 << attempt.min(3))).await;
            attempt += 1;
        }
    }

    /// Create the cluster, in a sibling directory that is renamed into place.
    ///
    /// Never `initdb -D` straight at the data directory. `initdb` writes
    /// `PG_VERSION` partway through its work, so an interrupted run -- and it
    /// can be interrupted, since the child is killed when a cancelled caller
    /// drops this future -- leaves a directory that every later run reads as a
    /// finished cluster. Building in a sibling and renaming makes the cluster
    /// appear in one step or not at all.
    ///
    /// The directory passed to `-D` must not exist yet. `initdb` fixes the
    /// permissions of an existing empty directory before writing anything, and
    /// on Windows that `chmod` fails with `Permission denied` when the process
    /// runs under an administrator token (PostgreSQL bug #17164) -- which is how
    /// GitHub's Windows runners run. A directory it creates itself is not
    /// chmodded, so the cluster is built one level below the staging directory
    /// and only that level is renamed into place.
    async fn initialize(&self, initdb: &Path) -> Result<()> {
        let Some(parent) = self.data_dir.parent() else {
            bail!("{} has no parent directory", self.data_dir.display());
        };
        std::fs::create_dir_all(parent).with_context(|| {
            format!(
                "could not create {} for the session cluster",
                parent.display()
            )
        })?;
        // A private directory with a random name, so nothing here can collide
        // with, or delete, a path some other run owns. Dropping it removes it,
        // which covers every failure and cancellation below.
        let staging_root = tempfile::Builder::new()
            .prefix(".pgdata-initdb-")
            .tempdir_in(parent)
            .with_context(|| {
                format!(
                    "could not create a staging directory in {} for the session cluster",
                    parent.display()
                )
            })?;
        // Absent, so `initdb` creates it; the guard above removes it with
        // everything in it on any failure or cancellation below.
        let staging = staging_root.path().join("data");
        tracing::info!(data_dir = %self.data_dir.display(), "initialising the Borg session cluster");
        // Trust auth is safe here and only here: the cluster listens on
        // loopback and a unix socket inside Borg's own home directory, and it
        // is owned by the user running Borg. A password would be stored beside
        // the socket it protects, which protects nothing.
        let output = server_command(initdb)?
            // A cancelled caller must not leave initdb running against a
            // directory nobody is waiting for. Safe because it can only ever
            // interrupt the staging directory, which the guard then removes.
            .kill_on_drop(true)
            .arg("-D")
            .arg(&staging)
            .arg("-U")
            .arg(ROLE)
            .arg("--auth-local=trust")
            .arg("--auth-host=trust")
            .arg("--encoding=UTF8")
            .stdin(Stdio::null())
            .output()
            .await
            .with_context(|| format!("could not run {}", initdb.display()))?;
        if !output.status.success() {
            bail!(
                "initdb failed for {}: {}",
                self.data_dir.display(),
                last_error_line(&output.stderr)
            );
        }
        // Fails rather than overwrites when another process got there first,
        // which is the outcome we wanted and is re-checked as such. An
        // existing data directory is never removed: it may be a cluster this
        // Borg does not know about, and losing it is unrecoverable.
        if let Err(error) = std::fs::rename(&staging, &self.data_dir) {
            if self.is_initialized() {
                return Ok(());
            }
            return Err(error).with_context(|| {
                format!(
                    "could not move the new cluster into {}",
                    self.data_dir.display()
                )
            });
        }
        Ok(())
    }

    /// Whether this cluster is currently accepting connections.
    async fn is_running(&self, pg_ctl: &Path) -> Result<bool> {
        let output = server_command(pg_ctl)?
            .kill_on_drop(true)
            .arg("-D")
            .arg(&self.data_dir)
            .arg("status")
            .stdin(Stdio::null())
            .output()
            .await
            .with_context(|| format!("could not run {}", pg_ctl.display()))?;
        // pg_ctl reports 0 for running, 3 for stopped and 4 for an
        // unusable data directory. Only 0 means we can skip starting.
        Ok(output.status.success())
    }

    async fn start(&self, pg_ctl: &Path) -> Result<()> {
        let log_start = match std::fs::metadata(&self.log_path) {
            Ok(metadata) => Some(metadata.len()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(0),
            Err(_) => None,
        };
        self.start_once(pg_ctl)
            .await
            .map_err(|error| startup_error(error, &self.log_path, log_start))
    }

    async fn start_once(&self, pg_ctl: &Path) -> Result<()> {
        if let Some(parent) = self.log_path.parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("could not create {} for the cluster log", parent.display())
            })?;
        }
        std::fs::create_dir_all(&self.socket_dir).with_context(|| {
            format!(
                "could not create {} for the cluster socket",
                self.socket_dir.display()
            )
        })?;
        // A host with a user manager gets a unit, and gets nothing else. The
        // pg_ctl path leaves the postmaster in the cgroup of whichever Borg
        // process started it, which is the defect the unit exists to fix, so
        // falling back to it here would quietly reintroduce that defect on
        // exactly the machines the fix was written for.
        if systemd::available().await? {
            return self.start_under_unit(pg_ctl).await;
        }
        match self.spawn_postmaster(pg_ctl).await? {
            Ok(()) => Ok(()),
            Err(failure) => {
                // Losing the start race to another Borg process is success.
                if self.is_running(pg_ctl).await? {
                    return Ok(());
                }
                bail!(
                    "could not start the Borg session cluster at {}: {failure}\nits log is {}",
                    self.data_dir.display(),
                    self.log_path.display()
                )
            }
        }
    }

    /// Start the postmaster under its own unit, or say why it could not be.
    async fn start_under_unit(&self, pg_ctl: &Path) -> Result<()> {
        let postgres = locate_binary("postgres")?;
        let failure = match systemd::spawn(&systemd::Launch {
            postgres: &server_argv(&postgres)?,
            data_dir: &self.data_dir,
            socket_dir: &self.socket_dir,
            log_path: &self.log_path,
            port: self.port,
        })
        .await?
        {
            Ok(()) => return Ok(()),
            Err(failure) => failure,
        };
        // The unit name is derived from the data directory, so two processes
        // starting one cluster contend for one name and the loser is told the
        // unit already exists. That is the outcome it wanted, but the winner's
        // postmaster has not necessarily written its pid file yet, so a single
        // check can miss a cluster that is seconds from being up. Give it a
        // short grace before concluding the failure was ours.
        if self.became_running(pg_ctl).await? {
            return Ok(());
        }
        let unit = systemd::unit_name(&self.data_dir);
        bail!(
            "could not start the Borg session cluster under its own systemd unit: {failure}\n\n\
             Borg will not fall back to starting it unsupervised, because a postmaster \
             outside its own unit is stopped by whichever Borg service or session scope \
             started it.\n\n\
             Inspect the unit:\n  systemctl --user status {unit}\n\n\
             The cluster's log is {}\n\n\
             Or point Borg at a server you already run:\n  \
             BORG_SESSIONS_URL=postgres://user@host/db",
            self.log_path.display()
        )
    }

    /// Whether the cluster comes up within a short grace period.
    ///
    /// This only has to outlast another process's postmaster writing its pid
    /// file, so the grace is deliberately small. Waiting for the server to be
    /// *ready* is the recovery budget's job, not this one's.
    async fn became_running(&self, pg_ctl: &Path) -> Result<bool> {
        for attempt in 0..3 {
            if self.is_running(pg_ctl).await? {
                return Ok(true);
            }
            tokio::time::sleep(Duration::from_millis(100 << attempt)).await;
        }
        self.is_running(pg_ctl).await
    }

    /// Say so when the cluster is running somewhere Borg's own teardown
    /// reaches, and do nothing else about it.
    ///
    /// Reported from the postmaster's cgroup rather than from what we just
    /// tried to do, because a cluster that was already running when this
    /// process arrived is exactly the case that matters and we did not start
    /// it. Restarting it to improve its supervision would cause the outage
    /// this avoids, so a warning is the whole of the response; it moves to its
    /// own unit the next time something starts it.
    fn report_supervision(&self) {
        let Some(pid) = self.postmaster_pid() else {
            return;
        };
        let supervision = systemd::classify(
            systemd::cgroup_of(pid).as_deref(),
            systemd::cgroup_of(std::process::id() as i32).as_deref(),
            &systemd::unit_name(&self.data_dir),
        );
        if let Some(warning) = supervision.warning() {
            tracing::warn!("{warning}");
        }
    }

    /// The PID the running postmaster recorded, if there is one.
    fn postmaster_pid(&self) -> Option<i32> {
        std::fs::read_to_string(self.data_dir.join("postmaster.pid"))
            .ok()?
            .lines()
            .next()?
            .trim()
            .parse()
            .ok()
    }

    #[cfg(target_os = "linux")]
    fn remove_preboot_locks(&self) -> Result<()> {
        let Some(boot) = std::fs::read_to_string("/proc/stat").ok().and_then(|stat| {
            stat.lines()
                .find_map(|line| line.strip_prefix("btime "))?
                .parse::<u64>()
                .ok()
        }) else {
            return Ok(());
        };
        for path in [
            self.data_dir.join("postmaster.pid"),
            self.socket_dir.join(format!(".s.PGSQL.{}.lock", self.port)),
        ] {
            remove_preboot_lock(&path, boot)?;
        }
        Ok(())
    }

    /// Run `pg_ctl start`, distinguishing a failed launch from a failed call.
    ///
    /// Two things this must not do:
    ///
    /// - Wait for the child's stdout/stderr to close. The postmaster inherits
    ///   those handles on Windows, so the pipe stays open for as long as the
    ///   server runs: Borg froze at "starting the Borg session cluster" until
    ///   the cluster it had just started went away. Both streams go to a file.
    /// - Hold the server log open. On Windows pg_ctl starts the postmaster
    ///   through cmd.exe, whose `>>` redirect opens the `-l` file without write
    ///   sharing and fails against any handle Borg still has on it. pg_ctl's
    ///   own output goes to a sibling file instead.
    /// - Trust the log to say the server is ready. PostgreSQL logs that line in
    ///   the server's own locale, so a French or Japanese server never matched
    ///   it. Readiness is asked of the server itself.
    async fn spawn_postmaster(&self, pg_ctl: &Path) -> Result<std::result::Result<(), String>> {
        tracing::info!(port = self.port, "starting the Borg session cluster");
        if let Some(parent) = self.log_path.parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("could not create {} for the cluster log", parent.display())
            })?;
        }
        let output_path = self.log_path.with_file_name("pg_ctl.log");
        let output = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&output_path)
            .with_context(|| format!("could not open {}", output_path.display()))?;
        let output_start = output.metadata().map_or(0, |metadata| metadata.len());
        #[cfg(windows)]
        stop_children_inheriting_std_handles();
        let mut command = server_command(pg_ctl)?;
        // Its own hidden console, so closing or interrupting this Borg's
        // terminal does not stop a postmaster other Borg processes share.
        #[cfg(windows)]
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let mut child = command
            .kill_on_drop(true)
            .arg("-D")
            .arg(&self.data_dir)
            .arg("-l")
            .arg(&self.log_path)
            .arg("-o")
            .arg(format!(
                "-p {} -k {} -h 127.0.0.1 -c max_connections={MAX_CONNECTIONS}",
                self.port,
                self.socket_dir.display()
            ))
            // Wait for the server to accept connections rather than returning
            // the moment the process exists, so the caller's first connection
            // is not a race against startup.
            .arg("-w")
            .arg("start")
            .stdin(Stdio::null())
            .stdout(Stdio::from(
                output.try_clone().context("duplicate pg_ctl output")?,
            ))
            .stderr(Stdio::from(output))
            .spawn()
            .with_context(|| format!("could not run {}", pg_ctl.display()))?;
        let deadline = tokio::time::Instant::now() + STARTUP_BUDGET;
        loop {
            if self.accepts_connections().await {
                // Ready before pg_ctl said so; it has nothing left to report.
                child.kill().await.ok();
                return Ok(Ok(()));
            }
            match child.try_wait() {
                Ok(Some(status)) if status.success() => return Ok(Ok(())),
                Ok(Some(status)) => {
                    return Ok(Err(format!(
                        "pg_ctl exited with {status}: {}",
                        appended_last_line(&output_path, output_start)
                    )));
                }
                Ok(None) => {}
                Err(error) => return Ok(Err(format!("could not wait for pg_ctl: {error}"))),
            }
            if tokio::time::Instant::now() >= deadline {
                child.kill().await.ok();
                return Ok(Err(format!(
                    "the cluster did not accept connections within {}s; a postmaster may be holding port {} without serving it",
                    STARTUP_BUDGET.as_secs(),
                    self.port
                )));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Whether the server is accepting connections.
    ///
    /// `pg_isready` asks the server, so the answer does not depend on the
    /// locale its log is written in. A host without the helper falls back to
    /// `pg_ctl`'s own wait: it means the same thing, only later.
    async fn accepts_connections(&self) -> bool {
        let Ok(pg_isready) = locate_binary("pg_isready") else {
            return false;
        };
        Command::new(pg_isready)
            .args(["-h", "127.0.0.1", "-p", &self.port.to_string(), "-q"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await
            .is_ok_and(|status| status.success())
    }

    /// Whether the live postmaster has recorded that it is shutting down.
    ///
    /// A shutdown that never finishes is a wedge too. earlyoom SIGTERMs a
    /// postmaster in crash recovery, which PostgreSQL reads as a smart
    /// shutdown; the recovery process exits and the postmaster then sits in
    /// `stopping` indefinitely, ignoring even a fast shutdown. The pid file's
    /// status line is read rather than the server's reply, so this holds in
    /// any server locale.
    fn is_stopping(&self) -> bool {
        std::fs::read_to_string(self.data_dir.join("postmaster.pid"))
            .is_ok_and(|raw| raw.lines().nth(7).map(str::trim) == Some("stopping"))
    }

    /// Whether the postmaster still fails every connection as wedged after
    /// [`WEDGE_GRACE`]. Any other answer means it moved on by itself.
    async fn stays_wedged(&self) -> bool {
        use sqlx::{Connection, postgres::PgConnection};

        let maintenance = format!("postgres://{ROLE}@127.0.0.1:{}/postgres", self.port);
        let deadline = tokio::time::Instant::now() + WEDGE_GRACE;
        while tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(500)).await;
            match PgConnection::connect(&maintenance).await {
                Err(error) if is_wedged_reply(&error) || self.is_stopping() => {}
                Ok(connection) => {
                    connection.close().await.ok();
                    return false;
                }
                Err(_) => return false,
            }
        }
        true
    }

    /// Stop a wedged postmaster and start it again.
    ///
    /// Nothing can connect to it, so an immediate stop loses no work a client
    /// could still finish; the start replays WAL as any crash recovery does.
    async fn restart_wedged(&self, pg_ctl: &Path) -> Result<()> {
        tracing::warn!(
            data_dir = %self.data_dir.display(),
            "the Borg session cluster is running but not serving connections; restarting it"
        );
        let output = server_command(pg_ctl)?
            .kill_on_drop(true)
            .arg("-D")
            .arg(&self.data_dir)
            .args(["-m", "immediate", "-w", "stop"])
            .stdin(Stdio::null())
            .output()
            .await
            .with_context(|| format!("could not run {}", pg_ctl.display()))?;
        if !output.status.success() && self.is_running(pg_ctl).await? {
            bail!(
                "could not stop the wedged Borg session cluster at {}: {}",
                self.data_dir.display(),
                last_error_line(&output.stderr)
            );
        }
        self.start(pg_ctl).await
    }

    /// Create the journal database if this is a fresh cluster.
    async fn ensure_database(&self) -> Result<()> {
        use sqlx::{Connection, Executor, postgres::PgConnection};

        let maintenance = format!("postgres://{ROLE}@127.0.0.1:{}/postgres", self.port);
        let mut connection = PgConnection::connect(&maintenance).await.with_context(|| {
            format!("could not reach the Borg session cluster on {maintenance}")
        })?;
        let exists: Option<(i32,)> = sqlx::query_as("select 1 from pg_database where datname = $1")
            .bind(DATABASE)
            .fetch_optional(&mut connection)
            .await
            .context("could not inspect the session cluster's databases")?;
        if exists.is_none() {
            // The name is this module's own constant, never user input.
            match connection
                .execute(sqlx::AssertSqlSafe(format!("create database {DATABASE}")))
                .await
            {
                Ok(_) => {}
                // Another Borg process created it between the check and here.
                Err(error) if is_duplicate_database(&error) => {}
                Err(error) => {
                    return Err(error).context("could not create the session journal database");
                }
            }
        }
        // Acknowledged journal commits must survive a crash. Older managed
        // clusters installed an asynchronous policy; migrate that policy too.
        let asynchronous: bool = sqlx::query_scalar(
            "select setting = 'off' from pg_settings where name = 'synchronous_commit'",
        )
        .fetch_one(&mut connection)
        .await
        .context("could not inspect the session cluster's commit policy")?;
        let mut reload = asynchronous;
        if asynchronous {
            connection
                .execute("alter system set synchronous_commit = on")
                .await
                .context("could not restore durable commits for the session cluster")?;
        }
        // Client startup options protect new journal pools, not older hosts
        // already holding connections. Enforce these on the owned server too:
        // its timers still run when an actor is blocked behind its watchdog.
        for setting in ["idle_in_transaction_session_timeout", "lock_timeout"] {
            let unbounded: bool = sqlx::query_scalar(
                "select setting::bigint = 0 or setting::bigint > 60000 \
                 from pg_settings where name = $1",
            )
            .bind(setting)
            .fetch_one(&mut connection)
            .await
            .context("could not inspect the session cluster's journal timeouts")?;
            if unbounded {
                connection
                    .execute(sqlx::AssertSqlSafe(format!(
                        "alter system set {setting} = '60s'"
                    )))
                    .await
                    .context("could not bound the session cluster's journal waits")?;
                reload = true;
            }
        }
        if reload {
            let reloaded: bool = sqlx::query_scalar("select pg_reload_conf()")
                .fetch_one(&mut connection)
                .await
                .context("could not reload the session cluster's journal policy")?;
            anyhow::ensure!(
                reloaded,
                "the session cluster refused to reload its journal policy"
            );
        }
        connection.close().await.ok();
        Ok(())
    }
}

/// Whether a failure means the cluster is changing state rather than broken.
///
/// Matched on SQLSTATE and error kind rather than message text, so it holds
/// under a non-English server locale. Three conditions make up the window:
///
/// - `57P03` (`cannot_connect_now`) is the live postmaster refusing work, and
///   covers both "the database system is shutting down" and "the database
///   system is starting up".
/// - `57P01` (`admin_shutdown`) and `57P02` (`crash_shutdown`) are a shutdown
///   or a backend crash reaching a connection this call had already opened.
///   The cluster comes back from both, and from `57P02` by recovering, which
///   is the case the caller most needs to wait through rather than report.
/// - A refused connection is the gap after a shutdown completes and before
///   anything has started the cluster again.
/// - Startup closes the listening socket on clients mid-handshake, which
///   surfaces as an unexpected end of file rather than a refusal.
///
/// Disk-full errors (53100 or StorageFull) can recover after space is reclaimed.
/// `53300` (`too_many_connections`) clears as soon as other processes release
/// pooled connections, typically while an update overlaps old and new workers.
/// These conditions permit another bounded startup attempt, not replay of writes.
/// A rejected role, missing database or corrupt data directory must stay loud.
pub(crate) fn is_between_states(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        if cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::StorageFull)
        {
            return true;
        }
        let Some(error) = cause.downcast_ref::<sqlx::Error>() else {
            return false;
        };
        if error
            .as_database_error()
            .and_then(|error| error.code())
            .is_some_and(|code| {
                matches!(
                    code.as_ref(),
                    "57P01" | "57P02" | "57P03" | "53100" | "53300"
                )
            })
        {
            return true;
        }
        matches!(
            error,
            sqlx::Error::Io(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::ConnectionRefused
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::UnexpectedEof
                )
        )
    })
}

/// A live postmaster that cannot serve: either it refuses connections while it
/// resets after a crash, or it drops every handshake because it cannot start a
/// backend. The second is how a Windows postmaster looping on "could not
/// reserve shared memory region ... error code 487" looks to a client, and it
/// carries no SQLSTATE, so it is matched in any server locale.
///
/// `57P03` alone also covers starting up and shutting down, and only the
/// message separates the crash reset. A server logging in another locale is
/// never matched there, which leaves it with the plain transitional wait.
fn is_wedged(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.downcast_ref().is_some_and(is_wedged_reply))
}

fn is_wedged_reply(error: &sqlx::Error) -> bool {
    if let sqlx::Error::Io(error) = error {
        return matches!(
            error.kind(),
            std::io::ErrorKind::UnexpectedEof
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::ConnectionAborted
        );
    }
    error.as_database_error().is_some_and(|error| {
        error.code().as_deref() == Some("57P03") && error.message().contains("in recovery mode")
    })
}

// pg_ctl/systemd report launch failures as text. Only bytes appended during
// this attempt may identify a storage outage; historical errors are not evidence.
fn startup_error(error: anyhow::Error, log_path: &Path, log_start: Option<u64>) -> anyhow::Error {
    use std::io::{Read, Seek, SeekFrom};

    let fresh_log = || -> std::io::Result<String> {
        let start = log_start.ok_or_else(|| std::io::Error::other("unknown log offset"))?;
        let mut file = std::fs::File::open(log_path)?;
        let end = file.metadata()?.len();
        file.seek(SeekFrom::Start(start.max(end.saturating_sub(64 * 1024))))?;
        let mut bytes = Vec::new();
        file.take(64 * 1024).read_to_end(&mut bytes)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    };
    if fresh_log().is_ok_and(|log| log.contains("No space left on device")) {
        return std::io::Error::new(
            std::io::ErrorKind::StorageFull,
            error.context("PostgreSQL startup ran out of disk space"),
        )
        .into();
    }
    error
}

fn is_duplicate_database(error: &sqlx::Error) -> bool {
    // Concurrent CREATE DATABASE can also report the catalog name collision.
    // Older Borg processes do not hold our startup lock, so accept that exact
    // constraint, not arbitrary unique violations.
    error
        .as_database_error()
        .is_some_and(|error| match error.code().as_deref() {
            Some("42P04") => true,
            Some("23505") => error.constraint() == Some("pg_database_datname_index"),
            _ => false,
        })
}

/// Open the cluster, waiting out one that is merely changing state.
///
/// One deadline governs the whole operation. Every await is bounded by that
/// same absolute instant -- the attempt itself as well as the pause between
/// attempts -- so a subprocess that never returns or a connect that hangs
/// cannot outlive the budget the way a deadline consulted only between
/// attempts would allow.
///
/// On expiry the last transitional failure is reported rather than a bare
/// timeout, because "the database system is shutting down" is what an
/// operator needs to see; the timeout only says we stopped waiting for it.
pub(crate) async fn recover_transitional<T, F, Fut>(mut open: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let deadline = tokio::time::Instant::now() + TRANSITION_BUDGET;
    let mut last: Option<anyhow::Error> = None;
    let mut attempt: u32 = 0;
    loop {
        match tokio::time::timeout_at(deadline, open()).await {
            Ok(Ok(value)) => return Ok(value),
            // Anything that is not the cluster changing state is a settled
            // fact, and waiting only delays reporting it.
            Ok(Err(error)) if !is_between_states(&error) => return Err(error),
            Ok(Err(error)) => last = Some(error),
            Err(_) => return Err(gave_up(last)),
        }
        attempt += 1;
        tracing::warn!(
            attempt,
            "the Borg session cluster is between states; re-opening it"
        );
        // Capped early: a transition resolves in seconds, and the budget buys
        // more by being spent on attempts than on longer sleeps.
        let pause =
            tokio::time::Instant::now() + Duration::from_millis(100 << (attempt - 1).min(3));
        tokio::time::sleep_until(pause.min(deadline)).await;
        if tokio::time::Instant::now() >= deadline {
            return Err(gave_up(last));
        }
    }
}

fn gave_up(last: Option<anyhow::Error>) -> anyhow::Error {
    let waited = TRANSITION_BUDGET.as_secs();
    match last {
        Some(error) => error.context(format!(
            "the Borg session cluster did not settle within {waited}s"
        )),
        None => anyhow::anyhow!("opening the Borg session cluster timed out after {waited}s"),
    }
}

// PID reuse after reboot fools both pg_ctl status and PostgreSQL's kill(pid, 0)
// check. Only discard a previous boot's lock, under the Borg startup lock.
#[cfg(target_os = "linux")]
fn remove_preboot_lock(path: &Path, boot: u64) -> Result<()> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Ok(());
    };
    let mut lines = raw.lines();
    let Some(pid) = lines.next().and_then(|line| line.parse::<u32>().ok()) else {
        return Ok(());
    };
    let Some(started) = lines.nth(1).and_then(|line| line.parse::<u64>().ok()) else {
        return Ok(());
    };
    if pid == 0 || started == 0 || started >= boot {
        return Ok(());
    }
    if !pid_may_hold_lock(path, pid) {
        tracing::warn!(path = %path.display(), "removing a PostgreSQL lock from a previous boot");
        return std::fs::remove_file(path)
            .with_context(|| format!("could not remove pre-boot lock {}", path.display()));
    }
    Ok(())
}

/// Whether `pid` could be the postmaster that wrote the lock at `path`.
///
/// Fails closed (answers yes) whenever /proc cannot settle it, which also
/// protects a live server after a clock jump.
///
/// `/proc/{pid}/exe` is only readable for our own processes, so a reused PID
/// that belongs to root or a system user cannot be inspected that way. Early
/// boot hands out PIDs in nearly the same order each time, so that reuse is
/// the common case after a crash. The owner check covers it: a postmaster runs
/// as its data directory's owner, and the lock file is created by it, so a
/// process owned by anyone else cannot be the one holding this lock.
#[cfg(target_os = "linux")]
fn pid_may_hold_lock(path: &Path, pid: u32) -> bool {
    use std::os::unix::fs::MetadataExt;

    let proc_dir = match std::fs::metadata(format!("/proc/{pid}")) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    let Ok(lock) = std::fs::metadata(path) else {
        return true;
    };
    if proc_dir.uid() != lock.uid() {
        return false;
    }
    match std::fs::read_link(format!("/proc/{pid}/exe")) {
        Ok(exe) => exe.file_name().is_none_or(|name| name == "postgres"),
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    }
}

/// Holds the startup lock. Releasing it is the file closing.
struct StartupGuard {
    _file: std::fs::File,
}

fn port_from_env() -> Option<u16> {
    std::env::var(PORT_ENV)
        .ok()
        .and_then(|value| value.trim().parse().ok())
}

/// The last meaningful line written to `path` past `offset`.
fn appended_last_line(path: &Path, offset: u64) -> String {
    use std::io::{Read, Seek, SeekFrom};

    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|mut file| {
            file.seek(SeekFrom::Start(offset))?;
            file.take(64 * 1024).read_to_end(&mut bytes)
        })
        .ok();
    last_error_line(&bytes)
}

/// The last meaningful line of a failed command's stderr.
fn last_error_line(stderr: &[u8]) -> String {
    String::from_utf8_lossy(stderr)
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .unwrap_or("no error output")
        .to_string()
}

/// Keep this process's own stdin/stdout/stderr out of every child it spawns.
///
/// Windows hands a child every inheritable handle the parent holds, not just
/// the three it is given, and `pg_ctl` passes them on to the postmaster. When
/// Borg's output is a pipe (`borg doctor | more`, a script, CI), the
/// postmaster then holds the caller's pipe open for as long as the cluster
/// runs, so the caller never sees end-of-file and hangs after Borg exits.
/// Clearing the flag is safe for every other child: `Stdio::inherit`
/// duplicates the handle as inheritable for that child alone.
#[cfg(windows)]
fn stop_children_inheriting_std_handles() {
    const STD_INPUT_HANDLE: u32 = -10i32 as u32;
    const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
    const STD_ERROR_HANDLE: u32 = -12i32 as u32;
    const HANDLE_FLAG_INHERIT: u32 = 1;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(which: u32) -> *mut std::ffi::c_void;
        fn SetHandleInformation(handle: *mut std::ffi::c_void, mask: u32, flags: u32) -> i32;
    }
    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: GetStdHandle has no preconditions. A null or invalid handle
        // (no console, detached service) makes SetHandleInformation fail
        // harmlessly, and there is nothing to un-inherit in that case.
        unsafe {
            let handle = GetStdHandle(which);
            if !handle.is_null() && handle as isize != -1 {
                SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

/// Find a PostgreSQL server binary, or explain how to install one.
fn locate_binary(name: &str) -> Result<PathBuf> {
    #[cfg(windows)]
    let name = &format!("{name}.exe");
    if let Some(found) = search_path(name).or_else(|| search_prefixes(name)) {
        return Ok(found);
    }
    bail!(
        "Borg defaults to PostgreSQL so several agents can write at once, but `{name}` \
         was not found on this machine.\n\n\
         Re-run the Borg installer, which sets PostgreSQL up:\n{}\n\n\
         Or point Borg at a server you already run:\n  \
         BORG_SESSIONS_URL=postgres://user@host/db",
        install_hint()
    )
}

/// A command for a PostgreSQL server binary (`initdb`, `pg_ctl`, `postgres`).
fn server_command(program: &Path) -> Result<Command> {
    let argv = server_argv(program)?;
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]);
    Ok(command)
}

/// The argv that runs a PostgreSQL server binary as this user.
///
/// The server binaries refuse to run as root. On Linux, root runs them in a
/// user namespace where they are `nobody`; that user maps back to root, so the
/// cluster's files stay root's and stay under root's Borg home, which `nobody`
/// itself could not even enter.
fn server_argv(program: &Path) -> Result<Vec<std::ffi::OsString>> {
    #[cfg(unix)]
    if unsafe { libc::geteuid() } == 0 {
        #[cfg(target_os = "linux")]
        {
            let Some(unshare) = search_path("unshare").or_else(|| {
                let fallback = PathBuf::from("/usr/bin/unshare");
                is_executable(&fallback).then_some(fallback)
            }) else {
                bail!(
                    "PostgreSQL refuses to run as root, and Borg runs it for root through \
                     util-linux `unshare`, which was not found. Install util-linux or run Borg \
                     as a normal user."
                );
            };
            return Ok(vec![
                unshare.into(),
                "--user".into(),
                "--map-user=nobody".into(),
                "--map-group=nobody".into(),
                "--".into(),
                program.into(),
            ]);
        }
        #[cfg(not(target_os = "linux"))]
        bail!(
            "Borg cannot run its session database as root on this platform: PostgreSQL \
             refuses to run as root. Run Borg as a normal user, or point it at a server you \
             already run with BORG_SESSIONS_URL=postgres://user@host/db"
        );
    }
    Ok(vec![program.into()])
}

fn search_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|directory| directory.join(name))
        .find(|candidate| is_executable(candidate))
}

/// Search the locations distributions use for server binaries.
///
/// Version-suffixed directories (`/usr/lib/postgresql/16/bin`) are expanded one
/// level and taken in descending order, so the newest installed server wins.
fn search_prefixes(name: &str) -> Option<PathBuf> {
    let prefixes = BINARY_SEARCH_PREFIXES.iter().map(PathBuf::from);
    #[cfg(windows)]
    let prefixes = std::env::var_os("ProgramFiles")
        .map(|root| PathBuf::from(root).join("PostgreSQL"))
        .into_iter()
        .chain(prefixes);
    let prefixes = installer_postgres_dir().into_iter().chain(prefixes);
    for prefix in prefixes {
        let direct = prefix.join(name);
        if is_executable(&direct) {
            return Some(direct);
        }
        let Ok(entries) = std::fs::read_dir(prefix) else {
            continue;
        };
        let mut versioned: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .collect();
        versioned.sort();
        for directory in versioned.into_iter().rev() {
            let candidate = directory.join("bin").join(name);
            if is_executable(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// Where the Borg installer puts its portable PostgreSQL, one directory per
/// version (`<dir>/18.6/bin`). Kept in step with `install` and `install.ps1`.
fn installer_postgres_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    let data = std::env::var_os("LOCALAPPDATA").map(|root| PathBuf::from(root).join("Borg"));
    #[cfg(not(windows))]
    let data = std::env::var_os("XDG_DATA_HOME")
        .filter(|root| !root.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
        .map(|root| root.join("borg"));
    data.map(|root| root.join("postgres"))
}

fn install_hint() -> &'static str {
    if cfg!(target_os = "windows") {
        "  irm https://borg.ml/install.ps1 | iex"
    } else {
        "  curl -fsSL https://borg.ml/install | sh"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn preboot_locks_recover_reused_pids_without_removing_current_locks() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("postmaster.pid");
        // This test process is alive but is not a postmaster.
        let pid = std::process::id();
        for (contents, removed) in [
            (format!("{pid}\n/data\n99\n"), true),
            (format!("{pid}\n/data\n100\n"), false),
            (format!("{pid}\n/data\n101\n"), false),
            (format!("{pid}\n/data\n0\n"), false),
            (format!("{pid}\n/data\ninvalid\n"), false),
        ] {
            std::fs::write(&path, contents).unwrap();
            remove_preboot_lock(&path, 100).unwrap();
            assert_eq!(!path.exists(), removed);
        }
    }

    // The reuse that actually happens after a crash: early-boot PIDs land on
    // root or system-user processes, whose /proc/{pid}/exe we cannot read.
    #[cfg(target_os = "linux")]
    #[test]
    fn preboot_locks_recover_pids_reused_by_another_user() {
        use std::os::unix::fs::MetadataExt;

        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("postmaster.pid");
        std::fs::write(&path, "1\n/data\n99\n").unwrap();
        let ours = std::fs::metadata(&path).unwrap().uid();
        let Ok(init) = std::fs::metadata("/proc/1") else {
            return;
        };
        if init.uid() == ours {
            return; // e.g. a container running as root; nothing foreign to test with
        }
        remove_preboot_lock(&path, 100).unwrap();
        assert!(!path.exists());
    }

    // The freeze this guards: pg_ctl was run with piped stdout/stderr, and the
    // postmaster inherits those handles on Windows, so waiting for the pipe to
    // close waited for the server to exit. Borg sat at "starting the Borg
    // session cluster" for as long as the cluster it had just started ran.
    // Starting must return with the server still up and answering.
    #[tokio::test]
    async fn starting_a_cluster_does_not_wait_for_the_server_to_exit() {
        let home = tempfile::tempdir().unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut cluster = ManagedCluster::in_home(home.path());
        cluster.port = port;
        let pg_ctl = locate_binary("pg_ctl").unwrap();
        cluster
            .initialize(&locate_binary("initdb").unwrap())
            .await
            .unwrap();
        // `spawn_postmaster` is the pg_ctl route, which is the one Windows
        // takes; the systemd route has its own tests.
        let started =
            tokio::time::timeout(Duration::from_secs(30), cluster.spawn_postmaster(&pg_ctl))
                .await
                .expect("starting must not wait for the server to exit")
                .unwrap();
        let running = cluster.is_running(&pg_ctl).await.unwrap();
        let answered = cluster.accepts_connections().await;
        Command::new(&pg_ctl)
            .args([
                "-D",
                cluster.data_dir.to_str().unwrap(),
                "-m",
                "fast",
                "stop",
            ])
            .status()
            .await
            .unwrap();
        started.expect("pg_ctl starts the cluster");
        assert!(running, "the server is still running after start returns");
        assert!(
            answered,
            "the server accepts connections when start returns"
        );
    }

    #[test]
    fn a_cluster_lives_under_the_borg_home_and_not_on_the_system_port() {
        let cluster = ManagedCluster::in_home("/tmp/borg-home");
        assert_eq!(cluster.data_dir(), Path::new("/tmp/borg-home/pgdata"));
        assert!(
            cluster.url().contains("5433"),
            "the managed cluster must not adopt a system server's 5432"
        );
        assert!(cluster.url().contains(DATABASE));
    }

    // A new client's options cannot protect legacy connections. Exercise an
    // actual server reload and idle-transaction expiry: the lock-holder is not
    // polled while both main and child journal appends wait behind it.
    #[tokio::test]
    async fn server_timeouts_protect_existing_main_and_child_connections() {
        use crate::{SessionEvent, SessionEventKind, SessionStore};
        use sqlx::{Connection, Executor, postgres::PgConnection};

        let home = tempfile::tempdir().unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut cluster = ManagedCluster::in_home(home.path());
        cluster.port = port;
        cluster
            .initialize(&locate_binary("initdb").unwrap())
            .await
            .unwrap();
        let mut server = Command::new(locate_binary("postgres").unwrap())
            .args([
                "-D",
                cluster.data_dir.to_str().unwrap(),
                "-p",
                &port.to_string(),
                "-k",
                home.path().to_str().unwrap(),
                "-h",
                "127.0.0.1",
                "-c",
                "lc_messages=C",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        // Ask the server, not its log: the same reason Borg's own startup does.
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut ready = false;
            while !ready {
                ready = Command::new(locate_binary("pg_isready").unwrap())
                    .args(["-h", "127.0.0.1", "-p", &port.to_string(), "-q"])
                    .status()
                    .await
                    .is_ok_and(|status| status.success());
                if !ready {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        })
        .await
        .expect("private test server starts");
        let mut admin =
            PgConnection::connect(&format!("postgres://{ROLE}@127.0.0.1:{port}/postgres"))
                .await
                .unwrap();
        admin
            .execute("create database borg_sessions")
            .await
            .unwrap();
        let store =
            super::super::postgres::PostgresSessionStore::connect_with_pool_size(&cluster.url(), 4)
                .await
                .unwrap();
        let main = uuid::Uuid::new_v4();
        let child = uuid::Uuid::new_v4();
        store.create_session(main).await.unwrap();
        store.create_session(child).await.unwrap();
        let mut legacy = PgConnection::connect(&cluster.url()).await.unwrap();
        let initial: String = sqlx::query_scalar("show idle_in_transaction_session_timeout")
            .fetch_one(&mut legacy)
            .await
            .unwrap();
        assert_eq!(initial, "0");
        cluster.ensure_database().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let settings: (String, String) = sqlx::query_as(
                    "select current_setting('idle_in_transaction_session_timeout'), current_setting('lock_timeout')"
                ).fetch_one(&mut legacy).await.unwrap();
                if settings == ("1min".into(), "1min".into()) { break; }
                tokio::task::yield_now().await;
            }
        }).await.expect("server policy reaches an already-open legacy connection");
        // Same server-enforced expiry, shortened so the regression takes no minute.
        legacy
            .execute("set idle_in_transaction_session_timeout='100ms'; begin")
            .await
            .unwrap();
        sqlx::query("select id from sessions where id=$1 or id=$2 for update")
            .bind(main)
            .bind(child)
            .execute(&mut legacy)
            .await
            .unwrap();
        let (main_result, child_result) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                store.append(SessionEvent::new(main, 0, SessionEventKind::SessionStarted)),
                store.append(SessionEvent::new(
                    child,
                    0,
                    SessionEventKind::SessionStarted
                )),
            )
        })
        .await
        .expect("both journals advance without polling or cancelling the lock-holder");
        assert_eq!(main_result.unwrap().session_id, main);
        assert_eq!(child_result.unwrap().session_id, child);
        let error = legacy.execute("select 1").await.unwrap_err();
        assert_eq!(
            error.as_database_error().unwrap().code().as_deref(),
            Some("25P03")
        );
        store.pool().close().await;
        admin.close().await.unwrap();
        let stopped = Command::new(locate_binary("pg_ctl").unwrap())
            .arg("-D")
            .arg(&cluster.data_dir)
            .args(["-m", "fast", "-w", "stop"])
            .output()
            .await
            .unwrap();
        assert!(stopped.status.success());
        server.wait().await.unwrap();
    }

    #[test]
    fn an_absent_cluster_is_not_reported_as_initialized() {
        let cluster = ManagedCluster::in_home("/nonexistent/borg-home");
        assert!(!cluster.is_initialized());
    }

    /// The message a user hits on a machine with no PostgreSQL is the entire
    /// value of failing loudly, so it must name both escape hatches.
    #[test]
    fn a_missing_binary_explains_how_to_install_and_how_to_opt_out() {
        let error = locate_binary("borg-postgres-binary-that-does-not-exist")
            .expect_err("a missing binary must not resolve");
        let message = format!("{error:#}");
        assert!(message.contains("BORG_SESSIONS_URL"));
        assert!(
            message.contains("Re-run the Borg installer"),
            "the error must say how to get a server, got: {message}"
        );
    }

    /// The conditions the recovery tests above do not each exercise, kept
    /// because the whole loop turns on this one predicate and it is keyed on
    /// bare SQLSTATE strings that nothing else checks.
    #[test]
    fn every_transitional_condition_is_recognised_and_nothing_else_is() {
        let reported = |code: &'static str| {
            anyhow::Error::new(sqlx::Error::Database(Box::new(Reported(code))))
        };
        let io = |kind: std::io::ErrorKind| {
            anyhow::Error::new(sqlx::Error::Io(std::io::Error::new(kind, "socket")))
        };

        // A live postmaster refusing work, and a shutdown or backend crash
        // reaching a connection that was already open.
        for code in ["57P01", "57P02", "57P03", "53100"] {
            assert!(is_between_states(&reported(code)), "{code} is transitional");
        }
        // The gap before anything restarts it, and a socket closed on a
        // client mid-handshake during startup.
        assert!(is_between_states(&io(
            std::io::ErrorKind::ConnectionRefused
        )));
        assert!(is_between_states(&io(std::io::ErrorKind::UnexpectedEof)));

        // Settled facts about a running cluster.
        for code in ["28P01", "3D000", "42P04"] {
            assert!(!is_between_states(&reported(code)), "{code} is settled");
        }
        assert!(!is_between_states(&io(
            std::io::ErrorKind::PermissionDenied
        )));
        assert!(!is_between_states(&anyhow::anyhow!(
            "pg_ctl is not installed"
        )));
    }

    /// The release-blocking behaviour itself: a cluster that is shutting down
    /// when we arrive must be waited out and the whole open re-entered, not
    /// reported as unreachable. Classifying the error correctly is not enough
    /// -- the loop has to run again, which is what restarts a cluster nobody
    /// else is going to restart.
    #[tokio::test(start_paused = true)]
    async fn a_shutdown_is_waited_out_and_the_open_is_re_entered() {
        use std::sync::atomic::{AtomicU32, Ordering};

        // Two refusals, as a shutdown completing and the restart that follows
        // not yet accepting connections, then a cluster that is up.
        let attempts = AtomicU32::new(0);
        let opened = recover_transitional(|| async {
            match attempts.fetch_add(1, Ordering::SeqCst) {
                0 => Err(shutting_down()),
                1 => Err(anyhow::Error::new(sqlx::Error::Io(std::io::Error::new(
                    std::io::ErrorKind::ConnectionRefused,
                    "socket",
                )))),
                _ => Ok("journal"),
            }
        })
        .await
        .expect("a cluster that comes back must be opened, not reported unreachable");
        assert_eq!(opened, "journal");
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            3,
            "the open must be re-entered, not merely retried at the connection"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn disk_full_launch_failure_is_retried_but_old_log_errors_are_not() {
        use std::io::Write;
        use std::sync::atomic::{AtomicU32, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("postgres.log");
        std::fs::write(
            &log,
            "old failure: No space left on device
",
        )
        .unwrap();
        let offset = std::fs::metadata(&log).unwrap().len();
        let settled = startup_error(anyhow::anyhow!("invalid configuration"), &log, Some(offset));
        assert!(!is_between_states(&settled));
        let attempts = AtomicU32::new(0);
        let opened = recover_transitional(|| async {
            if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                let mut file = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
                writeln!(
                    file,
                    "could not write postmaster.pid: No space left on device"
                )
                .unwrap();
                return Err(startup_error(
                    anyhow::anyhow!("pg_ctl failed"),
                    &log,
                    Some(offset),
                ));
            }
            Ok("journal")
        })
        .await
        .unwrap();
        assert_eq!(opened, "journal");
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    /// The other half of the contract: waiting is bounded, and what the
    /// operator is told is why the cluster never settled, not that a timer
    /// elapsed.
    #[tokio::test(start_paused = true)]
    async fn a_cluster_that_never_settles_gives_up_and_still_says_why() {
        let attempts = std::sync::atomic::AtomicU32::new(0);
        let error = recover_transitional(|| async {
            attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err::<(), _>(shutting_down())
        })
        .await
        .expect_err("a cluster that never comes back must not be waited on forever");
        let message = format!("{error:#}");
        assert!(
            message.contains("shutting down"),
            "the last real failure must survive the timeout, got: {message}"
        );
        assert!(attempts.load(std::sync::atomic::Ordering::SeqCst) > 1);
    }

    /// A settled failure must not be retried at all: waiting only delays the
    /// report, and startup is where a wrong password should be loudest.
    #[tokio::test(start_paused = true)]
    async fn a_broken_cluster_fails_on_the_first_attempt() {
        let attempts = std::sync::atomic::AtomicU32::new(0);
        let error = recover_transitional(|| async {
            attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err::<(), _>(anyhow::Error::new(sqlx::Error::Database(Box::new(
                Reported("28P01"),
            ))))
        })
        .await
        .expect_err("a rejected role is not a transition");
        assert!(format!("{error:#}").contains("28P01"));
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    fn shutting_down() -> anyhow::Error {
        anyhow::Error::new(sqlx::Error::Database(Box::new(Reported("57P03"))))
            .context("could not reach the Borg session cluster")
    }

    /// A database error carrying a chosen SQLSTATE. sqlx's own
    /// `PgDatabaseError` is only constructible from the wire protocol.
    #[derive(Debug)]
    struct Reported(&'static str);

    impl std::fmt::Display for Reported {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(
                formatter,
                "the database system is shutting down ({})",
                self.0
            )
        }
    }

    impl std::error::Error for Reported {}

    impl sqlx::error::DatabaseError for Reported {
        fn message(&self) -> &str {
            self.0
        }
        fn code(&self) -> Option<std::borrow::Cow<'_, str>> {
            Some(std::borrow::Cow::Borrowed(self.0))
        }
        fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
            self
        }
        fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
            self
        }
        fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
            self
        }
        fn kind(&self) -> sqlx::error::ErrorKind {
            sqlx::error::ErrorKind::Other
        }
    }

    #[test]
    fn the_last_error_line_survives_a_noisy_stderr() {
        let stderr =
            b"initdb: warning: enabling trust\n\ninitdb: error: directory is not empty\n\n";
        assert_eq!(
            last_error_line(stderr),
            "initdb: error: directory is not empty"
        );
    }
}
