use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail, ensure};
use borg_dictation::{
    DictationAccelerator, DictationModelId, LocalDictationBackend, LocalDictationConfig,
    LocalDictationRecorder, ensure_backend, parakeet_is_installed,
};
use borg_remote::session_store::factory::{SessionStoreConfig, open as open_session_store};
use borg_remote::{
    HostCommand, PromptDelivery, SessionStatus, SessionSummary, default_host_config_path,
    send_local_session_command, session_control_socket_path, session_control_status,
};
use borg_ui::preferences::{
    ActiveMessageBehavior, CaptureHoldButton, CaptureMode, CaptureMultiframeTarget,
    CapturePreferences, CaptureScrollSwitch, EditorPreferences, MAX_CAPTURE_HOLD_MS,
    MAX_CAPTURE_MULTIFRAME_FPS, MAX_CAPTURE_MULTIFRAME_FRAMES, MIN_CAPTURE_HOLD_MS,
    MIN_CAPTURE_MULTIFRAME_FPS, MIN_CAPTURE_MULTIFRAME_FRAMES,
};

use crate::capture_hud::{
    CaptureHudHandle, HudPhase, HudSessionItem, HudState, HudStatusKind, HudThumbnail,
};
use chrono::{DateTime, Local, Utc};
use clap::{Args, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, watch};
use uuid::Uuid;

const OWNER_FILE_SUFFIX: &str = ".control.owner.json";
const MAX_CONTEXT_FILE_BYTES: usize = 32 * 1024;
const MAX_CONTEXT_CMD_BYTES: usize = 16 * 1024;
const CONTEXT_CMD_TIMEOUT: Duration = Duration::from_secs(2);
const CONTROL_CONNECT_TIMEOUT: Duration = Duration::from_millis(200);
const WINDOW_INFO_TIMEOUT: Duration = Duration::from_millis(250);
const WORKSPACE_DEFAULT_CONTEXT_FILE: &str = ".borg/capture-context.json";

#[derive(Debug, Args)]
pub(crate) struct CaptureArgs {
    #[command(subcommand)]
    pub(crate) command: Option<CaptureCommand>,

    /// Override capture mode (auto = tap for still, hold for multi-frame).
    #[arg(long, global = true, value_enum)]
    pub(crate) mode: Option<CaptureModeArg>,

    /// Target live Borg workspace name, directory path, or session id prefix.
    #[arg(long, global = true, value_name = "WORKSPACE")]
    pub(crate) target: Option<String>,

    /// Target an explicit live Borg session UUID.
    #[arg(long, global = true, value_name = "UUID")]
    pub(crate) session: Option<Uuid>,

    /// Linux mouse side button monitored for tap-vs-hold detection.
    #[arg(long, global = true, value_enum)]
    pub(crate) hold_button: Option<CaptureHoldButtonArg>,

    /// Hold threshold in milliseconds before switching from still to multi-frame.
    #[arg(long, value_name = "MS")]
    pub(crate) hold_threshold_ms: Option<u16>,

    /// Require confirmation before finishing an interactive region screenshot.
    #[arg(long, conflicts_with = "no_region_confirm")]
    pub(crate) region_confirm: bool,

    /// Capture region screenshots immediately on mouse release.
    #[arg(long, conflicts_with = "region_confirm")]
    pub(crate) no_region_confirm: bool,

    /// Multi-frame capture surface (`full` = focused display, `window` = focused window).
    #[arg(long, value_enum)]
    pub(crate) multiframe_target: Option<CaptureMultiframeTargetArg>,

    /// Multi-frame capture rate in frames per second (1–10).
    #[arg(long, value_name = "FPS")]
    pub(crate) fps: Option<u8>,

    /// Maximum number of frames attached to a multi-frame prompt (2–16).
    #[arg(long, value_name = "COUNT")]
    pub(crate) max_frames: Option<u8>,

    /// Skip voice dictation and deliver the capture immediately.
    #[arg(long)]
    pub(crate) no_dictation: bool,

    /// Disable the floating Wayland recording HUD for this capture.
    #[arg(long)]
    pub(crate) no_hud: bool,

    /// Delivery mode when the target session is busy (`steer` or `queue`).
    #[arg(long, value_enum)]
    pub(crate) delivery: Option<CaptureDeliveryArg>,

    /// Path to a live JSON/text state file attached as structured capture context.
    #[arg(long, global = true, value_name = "PATH")]
    pub(crate) context_file: Option<PathBuf>,

    /// Shell command whose stdout is attached as structured capture context.
    #[arg(long, global = true, value_name = "CMD")]
    pub(crate) context_command: Option<String>,

    /// Directory where screenshots and multi-frame bursts are saved.
    #[arg(long, global = true, value_name = "DIR")]
    pub(crate) dir: Option<PathBuf>,

    /// Explicit note text to send with the capture (skips voice dictation).
    #[arg(long, value_name = "TEXT")]
    pub(crate) note: Option<String>,

    /// Run capture and dictation without delivering to a live session.
    #[arg(long)]
    pub(crate) dry_run: bool,

    /// Emit machine-readable JSON output.
    #[arg(long, global = true)]
    pub(crate) json: bool,
}

#[derive(Debug, Subcommand)]
pub(crate) enum CaptureCommand {
    /// Stop an active multi-frame burst or voice recording and continue to send.
    Stop,
    /// Cancel an active capture or voice recording without sending.
    Cancel,
    /// Report active capture state and resolved target session.
    Status,
    /// Check screenshot tools, hold-button access, warm GPU dictation, and live target session.
    Doctor,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum CaptureModeArg {
    Auto,
    Still,
    Multiframe,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum CaptureHoldButtonArg {
    Forward,
    Back,
    None,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum CaptureMultiframeTargetArg {
    Full,
    Window,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum CaptureDeliveryArg {
    Steer,
    Queue,
}

#[derive(Debug, Clone)]
struct EffectiveConfig {
    target_workspace: Option<String>,
    target_session: Option<Uuid>,
    screenshot_dir: PathBuf,
    screenshot_command: Option<String>,
    mode: CaptureMode,
    hold_button: CaptureHoldButton,
    hold_threshold_ms: u16,
    region_confirm: bool,
    multiframe_target: CaptureMultiframeTarget,
    multiframe_fps: u8,
    multiframe_max_frames: u8,
    multiframe_max_duration_secs: u8,
    dictation: bool,
    delivery: PromptDelivery,
    sounds: bool,
    notifications: bool,
    hud: bool,
    scroll_switch: CaptureScrollSwitch,
    context_command: Option<String>,
    context_file: Option<PathBuf>,
    context_max_age_secs: u16,
    dictation_model: Option<String>,
    dictation_accelerator: Option<String>,
    note: Option<String>,
    dry_run: bool,
    json: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CapturePhase {
    Starting,
    CapturingStill,
    CapturingMultiframe,
    Recording,
    Transcribing,
    Delivering,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ControlRequest {
    action: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ControlResponse {
    ok: bool,
    phase: CapturePhase,
    action: String,
}

#[derive(Debug, Clone)]
struct CapturedFrame {
    path: PathBuf,
    elapsed_ms: u64,
    context_snapshot: Option<String>,
}

#[derive(Debug, Clone)]
struct WindowInfo {
    app_id: Option<String>,
    title: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct ResolvedTarget {
    session_id: Uuid,
    workspace_name: Option<String>,
    cwd: Option<PathBuf>,
    title: Option<String>,
    status: Option<SessionStatus>,
    pending_approval: bool,
    latest_prompt: Option<String>,
    latest_response: Option<String>,
    attached_viewers: Option<usize>,
    last_focus_at: Option<DateTime<Utc>>,
    activity_at: Option<DateTime<Utc>>,
    socket_path: PathBuf,
}

impl ResolvedTarget {
    fn label(&self) -> String {
        if let Some(name) = self.workspace_name.as_deref().filter(|s| !s.is_empty()) {
            return name.to_string();
        }
        if let Some(name) = self
            .cwd
            .as_deref()
            .and_then(Path::file_name)
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
        {
            return name.to_string();
        }
        let id = self.session_id.to_string();
        id[..8].to_string()
    }

    fn display_title(&self) -> String {
        if let Some(title) = self
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return title.to_string();
        }
        if let Some(prompt) = self
            .latest_prompt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return prompt.to_string();
        }
        let id = self.session_id.to_string();
        format!("session {}", &id[..8])
    }

    fn hud_status(&self) -> (&'static str, HudStatusKind) {
        if self.pending_approval {
            return ("approval", HudStatusKind::Attention);
        }
        if self.attached_viewers == Some(0) {
            return match self.status {
                Some(SessionStatus::Running | SessionStatus::Starting) => {
                    ("running", HudStatusKind::Running)
                }
                _ => ("detached", HudStatusKind::Detached),
            };
        }
        match self.status {
            Some(SessionStatus::Running | SessionStatus::Starting) => {
                ("running", HudStatusKind::Running)
            }
            Some(SessionStatus::WaitingForApproval) => ("approval", HudStatusKind::Attention),
            Some(SessionStatus::Failed) => ("failed", HudStatusKind::Attention),
            Some(SessionStatus::Ready | SessionStatus::Completed) | None => {
                ("idle", HudStatusKind::Idle)
            }
            Some(SessionStatus::Stopped) => ("stopped", HudStatusKind::Detached),
        }
    }

    fn to_hud_item(&self, was_last_focused: bool) -> HudSessionItem {
        let (status_label, status_kind) = self.hud_status();
        HudSessionItem {
            workspace_label: self.label(),
            title: self.display_title(),
            status_label,
            status_kind,
            latest_prompt: self.latest_prompt.clone(),
            latest_response: self.latest_response.clone(),
            was_last_focused,
        }
    }
}

pub(crate) async fn run(args: CaptureArgs) -> Result<()> {
    let prefs = EditorPreferences::load().unwrap_or_default();
    let cfg = EffectiveConfig::from_prefs_and_args(&prefs, &args)?;

    match args.command {
        Some(CaptureCommand::Stop) => return run_control_command("stop", cfg.json).await,
        Some(CaptureCommand::Cancel) => return run_control_command("cancel", cfg.json).await,
        Some(CaptureCommand::Status) => return run_status(&cfg).await,
        Some(CaptureCommand::Doctor) => return run_doctor(&cfg).await,
        None => {}
    }

    // If an active capture instance is already running, toggle it (e.g. second
    // click on MouseForward stops dictation and sends immediately).
    if let Some(response) = try_send_control("toggle").await {
        if cfg.json {
            println!("{}", serde_json::to_string_pretty(&response)?);
        }
        return Ok(());
    }

    let result = run_capture_flow(&cfg).await;
    if let Err(ref error) = result {
        play_cue(cfg.sounds, AudioCue::Error);
        notify(
            cfg.notifications,
            "Borg capture failed",
            &error.to_string(),
            true,
        );
    }
    result
}

impl EffectiveConfig {
    fn from_prefs_and_args(prefs: &EditorPreferences, args: &CaptureArgs) -> Result<Self> {
        let capture: &CapturePreferences = &prefs.capture;
        let target_session = match args.session {
            Some(id) => Some(id),
            None => match capture.target_session.as_deref().map(str::trim) {
                Some(raw) if !raw.is_empty() => Some(Uuid::parse_str(raw).with_context(|| {
                    format!("invalid capture.target_session UUID `{raw}` in editor.toml")
                })?),
                _ => None,
            },
        };
        let target_workspace = args
            .target
            .clone()
            .or_else(|| capture.target_workspace.clone())
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());

        let screenshot_dir = args
            .dir
            .clone()
            .or_else(|| capture.screenshot_dir.as_deref().map(expand_tilde))
            .unwrap_or_else(default_screenshot_dir);

        let mode = args
            .mode
            .map(|mode| match mode {
                CaptureModeArg::Auto => CaptureMode::Auto,
                CaptureModeArg::Still => CaptureMode::Still,
                CaptureModeArg::Multiframe => CaptureMode::Multiframe,
            })
            .unwrap_or(capture.mode);

        let hold_button = args
            .hold_button
            .map(|button| match button {
                CaptureHoldButtonArg::Forward => CaptureHoldButton::Forward,
                CaptureHoldButtonArg::Back => CaptureHoldButton::Back,
                CaptureHoldButtonArg::None => CaptureHoldButton::None,
            })
            .unwrap_or(capture.hold_button);

        let hold_threshold_ms = args.hold_threshold_ms.unwrap_or(capture.hold_threshold_ms);
        ensure!(
            (MIN_CAPTURE_HOLD_MS..=MAX_CAPTURE_HOLD_MS).contains(&hold_threshold_ms),
            "hold threshold must be between {MIN_CAPTURE_HOLD_MS} and {MAX_CAPTURE_HOLD_MS} ms"
        );

        let region_confirm = if args.region_confirm {
            true
        } else if args.no_region_confirm {
            false
        } else {
            capture.region_confirm
        };

        let multiframe_target = args
            .multiframe_target
            .map(|target| match target {
                CaptureMultiframeTargetArg::Full => CaptureMultiframeTarget::Full,
                CaptureMultiframeTargetArg::Window => CaptureMultiframeTarget::Window,
            })
            .unwrap_or(capture.multiframe_target);

        let multiframe_fps = args.fps.unwrap_or(capture.multiframe_fps);
        ensure!(
            (MIN_CAPTURE_MULTIFRAME_FPS..=MAX_CAPTURE_MULTIFRAME_FPS).contains(&multiframe_fps),
            "multi-frame FPS must be between {MIN_CAPTURE_MULTIFRAME_FPS} and {MAX_CAPTURE_MULTIFRAME_FPS}"
        );

        let multiframe_max_frames = args.max_frames.unwrap_or(capture.multiframe_max_frames);
        ensure!(
            (MIN_CAPTURE_MULTIFRAME_FRAMES..=MAX_CAPTURE_MULTIFRAME_FRAMES)
                .contains(&multiframe_max_frames),
            "max frames must be between {MIN_CAPTURE_MULTIFRAME_FRAMES} and {MAX_CAPTURE_MULTIFRAME_FRAMES}"
        );

        let delivery = match args.delivery {
            Some(CaptureDeliveryArg::Steer) => PromptDelivery::Steer,
            Some(CaptureDeliveryArg::Queue) => PromptDelivery::Queue,
            None => match capture
                .delivery
                .unwrap_or(prefs.interaction.active_messages)
            {
                ActiveMessageBehavior::Steer => PromptDelivery::Steer,
                ActiveMessageBehavior::Queue => PromptDelivery::Queue,
            },
        };

        let context_file = args
            .context_file
            .clone()
            .or_else(|| capture.context_file.as_deref().map(expand_tilde));
        let context_command = args
            .context_command
            .clone()
            .or_else(|| capture.context_command.clone())
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());

        Ok(Self {
            target_workspace,
            target_session,
            screenshot_dir,
            screenshot_command: capture.screenshot_command.clone(),
            mode,
            hold_button,
            hold_threshold_ms,
            region_confirm,
            multiframe_target,
            multiframe_fps,
            multiframe_max_frames,
            multiframe_max_duration_secs: capture.multiframe_max_duration_secs,
            dictation: !args.no_dictation && args.note.is_none() && capture.dictation,
            delivery,
            sounds: capture.sounds,
            notifications: capture.notifications,
            hud: !args.no_hud && capture.hud,
            scroll_switch: capture.scroll_switch,
            context_command,
            context_file,
            context_max_age_secs: capture.context_max_age_secs,
            dictation_model: prefs.presentation.dictation_model.clone(),
            dictation_accelerator: prefs.presentation.dictation_accelerator.clone(),
            note: args.note.clone(),
            dry_run: args.dry_run,
            json: args.json,
        })
    }

    fn dictation_config(&self) -> LocalDictationConfig {
        let mut config = LocalDictationConfig::from_env();
        if let Some(model) = self
            .dictation_model
            .as_deref()
            .and_then(DictationModelId::from_id)
        {
            config = config.with_model_choice(model);
        }
        if let Some(accel) = self
            .dictation_accelerator
            .as_deref()
            .and_then(DictationAccelerator::from_id)
        {
            config = config.with_accelerator(accel);
        }
        config
    }
}

async fn run_control_command(action: &str, json: bool) -> Result<()> {
    match try_send_control(action).await {
        Some(response) => {
            if json {
                println!("{}", serde_json::to_string_pretty(&response)?);
            } else {
                println!("{} (phase: {:?})", response.action, response.phase);
            }
            Ok(())
        }
        None => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({ "ok": false, "active": false, "action": action })
                );
            } else {
                println!("No active `borg capture` session.");
            }
            Ok(())
        }
    }
}

async fn run_status(cfg: &EffectiveConfig) -> Result<()> {
    let active = try_send_control("status").await;
    let target = resolve_target_session(cfg).await.ok();
    if cfg.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "active": active,
                "target": target,
                "screenshot_dir": cfg.screenshot_dir,
                "mode": cfg.mode,
                "hold_button": cfg.hold_button,
                "dictation": cfg.dictation,
            }))?
        );
    } else {
        match active {
            Some(resp) => println!("Active capture: {:?} ({})", resp.phase, resp.action),
            None => println!("Active capture: idle"),
        }
        match target {
            Some(target) => println!(
                "Target session: {} ({}, cwd={})",
                target.session_id,
                target.label(),
                target
                    .cwd
                    .as_deref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "unknown".to_string())
            ),
            None => println!("Target session: none live"),
        }
    }
    Ok(())
}

async fn run_doctor(cfg: &EffectiveConfig) -> Result<()> {
    let backend = detect_screenshot_backend(cfg.screenshot_command.as_deref());
    let hold_detector = HoldDetector::open(cfg.hold_button);
    let dictation_cfg = cfg.dictation_config();
    let parakeet_installed = parakeet_is_installed(&dictation_cfg);
    let targets = resolve_target_candidates(cfg).await;
    let target = targets
        .as_ref()
        .map(|list| list[0].clone())
        .map_err(|e| anyhow!("{e}"));
    let window = query_focused_window().await;
    let context_path = resolve_context_file_path(
        cfg.context_file.as_deref(),
        target.as_ref().ok().and_then(|t| t.cwd.as_deref()),
    );
    let context_fresh = context_path
        .as_deref()
        .and_then(|path| read_context_file(path, cfg.context_max_age_secs))
        .is_some();

    if cfg.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "screenshot_backend": backend.as_ref().map(|b| b.label()),
                "screenshot_dir": cfg.screenshot_dir,
                "mode": cfg.mode,
                "hold_button": cfg.hold_button,
                "hold_evdev_devices": hold_detector.device_count(),
                "dictation_enabled": cfg.dictation,
                "dictation_parakeet_installed": parakeet_installed,
                "target_session": target.as_ref().ok(),
                "target_error": target.as_ref().err().map(ToString::to_string),
                "focused_window": window.as_ref().map(|w| serde_json::json!({
                    "app_id": w.app_id,
                    "title": w.title,
                })),
                "context_file": context_path,
                "context_file_fresh": context_fresh,
                "context_command": cfg.context_command,
            }))?
        );
    } else {
        println!(
            "Screenshot backend : {}",
            backend
                .as_ref()
                .map(ScreenshotBackend::label)
                .unwrap_or("NONE FOUND (install dms or grim+slurp)")
        );
        println!("Screenshot dir     : {}", cfg.screenshot_dir.display());
        println!(
            "Hold detection     : {:?} ({} readable evdev device(s))",
            cfg.hold_button,
            hold_detector.device_count()
        );
        println!(
            "Dictation          : {} (parakeet installed: {})",
            if cfg.dictation { "enabled" } else { "disabled" },
            parakeet_installed
        );
        match targets {
            Ok(ref list) => {
                for (idx, cand) in list.iter().enumerate() {
                    let prefix = if idx == 0 {
                        "Target session     :"
                    } else {
                        "  Alt session      :"
                    };
                    let focus_tag = if cand.last_focus_at.is_some() {
                        ", human-focused"
                    } else {
                        ""
                    };
                    println!(
                        "{prefix} {} ({} · \"{}\", {}, viewers={:?}{focus_tag})",
                        cand.session_id,
                        cand.label(),
                        cand.display_title(),
                        cand.hud_status().0,
                        cand.attached_viewers,
                    );
                }
            }
            Err(ref error) => println!("Target session     : NOT READY ({error})"),
        }
        if let Some(path) = context_path {
            println!(
                "Context state file : {} ({})",
                path.display(),
                if context_fresh {
                    "fresh"
                } else {
                    "missing or stale"
                }
            );
        } else {
            println!(
                "Context state file : none (optional; drop .borg/capture-context.json in your workspace)"
            );
        }
        if let Some(cmd) = cfg.context_command.as_deref() {
            println!("Context command    : {cmd}");
        }
    }
    Ok(())
}

async fn run_capture_flow(cfg: &EffectiveConfig) -> Result<()> {
    let runtime_dir = capture_runtime_dir()?;
    fs::create_dir_all(&runtime_dir)
        .with_context(|| format!("failed to create {}", runtime_dir.display()))?;
    fs::create_dir_all(&cfg.screenshot_dir).with_context(|| {
        format!(
            "failed to create screenshot directory {}",
            cfg.screenshot_dir.display()
        )
    })?;

    // Acquire exclusive instance lock; if another invocation just grabbed it in
    // the last millisecond, delegate via toggle IPC instead of racing.
    let lock_path = runtime_dir.join("capture.lock");
    let _lock = match acquire_instance_lock(&lock_path)? {
        Some(file) => file,
        None => {
            tokio::time::sleep(Duration::from_millis(30)).await;
            if let Some(response) = try_send_control("toggle").await {
                if cfg.json {
                    println!("{}", serde_json::to_string_pretty(&response)?);
                }
                return Ok(());
            }
            bail!("another `borg capture` is already starting");
        }
    };

    let (control_guard, phase, mut signals) = start_control_server(&runtime_dir)?;

    // Start warming/probing the shared GPU dictation server in parallel right
    // away so transcription has zero cold-start delay once capture completes.
    let dictation_warmup = cfg.dictation.then(|| {
        let dictation_cfg = cfg.dictation_config();
        tokio::spawn(async move { ensure_backend(dictation_cfg).await })
    });

    // Resolve matching live target sessions early (non-blocking if not dry-run,
    // also gives us the target workspace cwd for `.borg/capture-context.json`).
    let early_targets = tokio::spawn({
        let cfg_clone = cfg.clone();
        async move { resolve_target_candidates(&cfg_clone).await }
    });
    let early_window = tokio::spawn(query_focused_window());

    // Decide still vs multi-frame (tap vs hold when mode == Auto).
    let hold_detector = HoldDetector::open(cfg.hold_button);
    let chosen_mode = match cfg.mode {
        CaptureMode::Still => CaptureMode::Still,
        CaptureMode::Multiframe => CaptureMode::Multiframe,
        CaptureMode::Auto => {
            if hold_detector.is_available() {
                hold_detector
                    .classify_tap_or_hold(Duration::from_millis(u64::from(cfg.hold_threshold_ms)))
                    .await
            } else {
                CaptureMode::Still
            }
        }
    };

    let mut early_targets = Some(early_targets);
    let mut targets_res: Option<Result<Vec<ResolvedTarget>>> = None;
    let mut context_file_path = cfg.context_file.clone();

    let mut multiframe_result: Option<(Vec<CapturedFrame>, usize, u64)> = None;
    if chosen_mode == CaptureMode::Multiframe {
        set_phase(&phase, CapturePhase::CapturingMultiframe);

        // If early target lookup already finished during the hold threshold,
        // discover `<workspace>/.borg/capture-context.json` for per-frame sampling.
        if early_targets.as_ref().is_some_and(|h| h.is_finished())
            && let Some(handle) = early_targets.take()
            && let Ok(res) = handle.await
        {
            let cwd = res
                .as_ref()
                .ok()
                .and_then(|list| list.first())
                .and_then(|t| t.cwd.as_deref());
            context_file_path = resolve_context_file_path(cfg.context_file.as_deref(), cwd);
            targets_res = Some(res);
        }

        match capture_multiframe(
            cfg,
            &hold_detector,
            context_file_path.as_deref(),
            &mut signals,
        )
        .await?
        {
            MultiframeOutcome::Captured {
                frames: all_frames,
                span_ms,
            } => {
                let total = all_frames.len();
                let selected =
                    select_evenly_spaced(all_frames, usize::from(cfg.multiframe_max_frames));
                multiframe_result = Some((selected, total, span_ms));
            }
            MultiframeOutcome::FallbackToStill => {
                // Borderline slow tap released during frame 1: fall through to
                // normal interactive region capture below.
            }
            MultiframeOutcome::Cancelled => {
                drop(control_guard);
                return Ok(());
            }
        }
    }

    let (frames, total_captured, span_ms, is_multiframe) = match multiframe_result {
        Some((selected, total, span_ms)) => (selected, total, span_ms, true),
        None => {
            // Launch the region selector immediately with zero wait on session lookup.
            set_phase(&phase, CapturePhase::CapturingStill);
            match capture_still(cfg, &mut signals).await? {
                Some(path) => {
                    if let Some(handle) = early_targets.take() {
                        targets_res = Some(
                            handle
                                .await
                                .context("target session resolution task panicked")?,
                        );
                    }
                    let target_cwd = targets_res
                        .as_ref()
                        .and_then(|r| r.as_ref().ok())
                        .and_then(|list| list.first())
                        .and_then(|t| t.cwd.as_deref());
                    context_file_path =
                        resolve_context_file_path(cfg.context_file.as_deref(), target_cwd);
                    let snap = context_file_path
                        .as_deref()
                        .and_then(|p| read_context_file(p, cfg.context_max_age_secs));
                    (
                        vec![CapturedFrame {
                            path,
                            elapsed_ms: 0,
                            context_snapshot: snap,
                        }],
                        1usize,
                        0u64,
                        false,
                    )
                }
                None => {
                    drop(control_guard);
                    return Ok(());
                }
            }
        }
    };

    let targets_res = match targets_res {
        Some(res) => res,
        None => early_targets
            .take()
            .expect("early_targets handle")
            .await
            .context("target session resolution task panicked")?,
    };
    if context_file_path.is_none() {
        let target_cwd = targets_res
            .as_ref()
            .ok()
            .and_then(|list| list.first())
            .and_then(|t| t.cwd.as_deref());
        context_file_path = resolve_context_file_path(cfg.context_file.as_deref(), target_cwd);
    }

    ensure!(!frames.is_empty(), "capture produced no image files");
    let window_info = early_window.await.ok().flatten();

    let mut hud: Option<CaptureHudHandle> = None;
    let mut selected_target_idx: usize = 0;

    // Dictation phase (or explicit --note / --no-dictation).
    let transcript = if let Some(explicit) = cfg.note.clone() {
        explicit.trim().to_string()
    } else if let Some(warmup) = dictation_warmup {
        set_phase(&phase, CapturePhase::Starting);
        let thumb_task = cfg.hud.then(|| {
            let thumb_path = frames[0].path.clone();
            tokio::task::spawn_blocking(move || HudThumbnail::from_path(&thumb_path))
        });
        let backend: LocalDictationBackend = warmup
            .await
            .context("dictation setup task panicked")?
            .context("failed to prepare local GPU dictation backend")?;
        let thumbnail = match thumb_task {
            Some(handle) => handle.await.ok().flatten(),
            None => None,
        };

        let button_hint = match cfg.hold_button {
            CaptureHoldButton::Forward => "Click MouseForward to stop & send",
            CaptureHoldButton::Back => "Click MouseBack to stop & send",
            CaptureHoldButton::None => "Press hotkey again to stop & send",
        };
        let capture_summary = if is_multiframe {
            format!(
                "{} frame{} · {:.1}s",
                frames.len(),
                if frames.len() == 1 { "" } else { "s" },
                span_ms as f64 / 1000.0
            )
        } else {
            "Screenshot captured".to_string()
        };
        let frame_badge = is_multiframe.then(|| format!("{}f", frames.len()));
        let context_badge = frames
            .iter()
            .any(|f| f.context_snapshot.is_some())
            .then(|| "+ state".to_string());

        let hud_sessions: Vec<HudSessionItem> = targets_res
            .as_ref()
            .map(|list| {
                list.iter()
                    .enumerate()
                    .map(|(i, cand)| cand.to_hud_item(i == 0 && cand.last_focus_at.is_some()))
                    .collect()
            })
            .unwrap_or_default();

        let recorder = LocalDictationRecorder::start(&backend.config())?;

        if cfg.hud {
            let scroll_enabled = cfg.scroll_switch != CaptureScrollSwitch::Off;
            let scroll_hint = match cfg.scroll_switch {
                CaptureScrollSwitch::Global => "Scroll to switch".to_string(),
                CaptureScrollSwitch::HudOnly => "Hover & scroll".to_string(),
                CaptureScrollSwitch::Off => "Click to switch".to_string(),
            };
            let sounds_enabled = cfg.sounds;
            let on_switch: Option<Arc<dyn Fn() + Send + Sync>> = if sounds_enabled {
                Some(Arc::new(move || play_cue(true, AudioCue::ScrollTick)))
            } else {
                None
            };
            let initial_hud = HudState {
                phase: HudPhase::Recording,
                started_at: Instant::now(),
                capture_summary,
                frame_badge,
                context_badge,
                thumbnail,
                sessions: hud_sessions,
                selected_index: 0,
                scroll_switch_enabled: scroll_enabled,
                scroll_hint,
                action_hint: format!("{button_hint} · Right-click to cancel"),
                transcript_preview: None,
                error_message: None,
                audio_path: Some(recorder.audio_path().to_path_buf()),
            };
            hud = CaptureHudHandle::start(initial_hud, signals.cancel_tx.clone(), on_switch);
        }

        if hud.is_none() {
            if cfg.hud {
                eprintln!(
                    "borg capture: Wayland recording HUD unavailable; falling back to desktop notifications"
                );
            }
            let target_hint = targets_res
                .as_ref()
                .ok()
                .and_then(|list| list.first())
                .map(|t| format!(" → {} · \"{}\"", t.label(), t.display_title()))
                .unwrap_or_default();
            let rec_body = if is_multiframe {
                format!(
                    "Listening ({} frame{}){target_hint} — {button_hint}",
                    frames.len(),
                    if frames.len() == 1 { "" } else { "s" }
                )
            } else {
                format!("Listening{target_hint} — {button_hint}")
            };
            notify(cfg.notifications, "Borg Dictation", &rec_body, false);
        }

        // Only arm `CapturePhase::Recording` after the HUD / notification is live
        // so an early toggle press cannot prematurely stop dictation unseen.
        while signals.stop_dictation.try_recv().is_ok() {}
        play_cue(cfg.sounds, AudioCue::RecordStart);
        set_phase(&phase, CapturePhase::Recording);

        let candidate_count = targets_res.as_ref().map_or(0, Vec::len);
        let global_wheel = if cfg.scroll_switch == CaptureScrollSwitch::Global
            && candidate_count > 1
            && hud.is_some()
        {
            WheelWatcher::open_and_drain()
        } else {
            None
        };

        let stopped =
            wait_for_dictation_stop_with_wheel(&mut signals, hud.as_ref(), global_wheel).await;
        if let Some(ref handle) = hud {
            selected_target_idx = handle.selected_index();
        }
        if !stopped {
            recorder.abort().await;
            if let Some(handle) = hud.take() {
                handle.close();
            } else {
                notify(
                    cfg.notifications,
                    "Borg Capture",
                    "Capture cancelled",
                    false,
                );
            }
            drop(control_guard);
            return Ok(());
        }

        set_phase(&phase, CapturePhase::Transcribing);
        play_cue(cfg.sounds, AudioCue::RecordStop);
        if let Some(ref handle) = hud {
            handle.update(|state| {
                state.phase = HudPhase::Transcribing;
                state.started_at = Instant::now();
                state.action_hint = "Transcribing speech on local GPU…".to_string();
                state.audio_path = None;
            });
        } else {
            notify(cfg.notifications, "Borg Dictation", "Transcribing…", false);
        }

        match recorder.finish_and_transcribe(backend.config()).await {
            Ok(text) => text.trim().to_string(),
            Err(error) if error.to_string().contains("empty") => String::new(),
            Err(error) => {
                if let Some(ref handle) = hud {
                    let msg = error.to_string();
                    handle.update(|state| {
                        state.phase = HudPhase::Error;
                        state.error_message = Some(msg);
                    });
                    tokio::time::sleep(Duration::from_millis(1600)).await;
                }
                return Err(error);
            }
        }
    } else {
        String::new()
    };

    set_phase(&phase, CapturePhase::Delivering);
    if let Some(ref handle) = hud {
        handle.update(|state| {
            state.phase = HudPhase::Sending;
            state.action_hint = "Delivering capture to session…".to_string();
        });
    }

    // Resolve target session (honoring any wheel/click selection made in the HUD,
    // and re-trying once if no session was live at t=0).
    let target = match targets_res {
        Ok(list) => list
            .get(selected_target_idx)
            .or_else(|| list.first())
            .cloned(),
        Err(first_err) => {
            if cfg.dry_run {
                None
            } else {
                match resolve_target_candidates(cfg).await {
                    Ok(list) => list.into_iter().next(),
                    Err(_) => {
                        if !transcript.is_empty() {
                            copy_to_clipboard(&transcript).await;
                        }
                        return Err(first_err
                            .context(format!("saved capture in {}", frames[0].path.display())));
                    }
                }
            }
        }
    };

    // Run optional generic context hook command.
    let hook_output = if let Some(command) = cfg.context_command.as_deref() {
        run_context_command(
            command,
            is_multiframe,
            &cfg.screenshot_dir,
            &frames,
            target.as_ref(),
            window_info.as_ref(),
        )
        .await
    } else {
        None
    };

    let prompt_text = build_capture_prompt(
        &transcript,
        is_multiframe,
        total_captured,
        span_ms,
        &frames,
        window_info.as_ref(),
        context_file_path.as_deref(),
        hook_output.as_deref(),
    );

    let attachments: Vec<PathBuf> = frames
        .iter()
        .map(|frame| {
            frame
                .path
                .canonicalize()
                .unwrap_or_else(|_| frame.path.clone())
        })
        .collect();

    if cfg.dry_run {
        if cfg.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "dry_run": true,
                    "mode": if is_multiframe { "multiframe" } else { "still" },
                    "target": target,
                    "attachments": attachments,
                    "transcript": transcript,
                    "prompt": prompt_text,
                }))?
            );
        } else {
            println!("=== DRY RUN ===");
            println!("Attachments ({}):", attachments.len());
            for path in &attachments {
                println!("  {}", path.display());
            }
            println!("\nPrompt:\n{prompt_text}");
        }
        drop(control_guard);
        return Ok(());
    }

    let target = target.context("no live target Borg session resolved")?;
    let message_id = Uuid::new_v4();
    if let Err(error) = send_local_session_command(
        &target.socket_path,
        target.session_id,
        HostCommand::Prompt {
            session_id: target.session_id,
            message_id,
            text: prompt_text.clone(),
            attachments: attachments.clone(),
            output_schema: None,
            delivery: cfg.delivery,
        },
    )
    .await
    {
        if !transcript.is_empty() {
            copy_to_clipboard(&transcript).await;
        }
        return Err(error).with_context(|| {
            format!(
                "failed delivering capture to {} (saved at {})",
                target.label(),
                attachments[0].display()
            )
        });
    }

    play_cue(cfg.sounds, AudioCue::Delivered);
    if cfg.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "status": "delivered",
                "message_id": message_id,
                "session_id": target.session_id,
                "workspace": target.label(),
                "title": target.display_title(),
                "mode": if is_multiframe { "multiframe" } else { "still" },
                "attachments": attachments,
                "transcript": transcript,
            }))?
        );
    }

    // Release control socket & exclusive lock before lingering the Sent HUD so
    // an immediate next MouseForward press starts a fresh capture with zero delay.
    drop(control_guard);
    drop(_lock);

    if let Some(handle) = hud.take() {
        let preview = (!transcript.is_empty()).then(|| transcript.clone());
        let sent_item = target.to_hud_item(false);
        handle.update(|state| {
            state.phase = HudPhase::Sent;
            state.action_hint = format!("Delivered to {}", sent_item.workspace_label);
            state.transcript_preview = preview;
            if state.sessions.is_empty() {
                state.sessions.push(sent_item);
                state.selected_index = 0;
            }
        });
        tokio::time::sleep(Duration::from_millis(1350)).await;
        handle.close();
    } else {
        let target_label = format!("{} · {}", target.label(), target.display_title());
        let summary = format_delivery_notification(&target_label, attachments.len(), &transcript);
        notify(cfg.notifications, "Sent to Borg", &summary, false);
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Single-instance control IPC
// ---------------------------------------------------------------------------

struct ControlSignals {
    stop_multiframe: watch::Receiver<bool>,
    stop_dictation: mpsc::Receiver<()>,
    cancel: watch::Receiver<bool>,
    cancel_tx: watch::Sender<bool>,
}

struct ControlServerGuard {
    socket_path: PathBuf,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for ControlServerGuard {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        let _ = fs::remove_file(&self.socket_path);
    }
}

fn capture_runtime_dir() -> Result<PathBuf> {
    let base = dirs::runtime_dir()
        .or_else(dirs::cache_dir)
        .unwrap_or_else(std::env::temp_dir);
    Ok(base.join("borg").join("capture"))
}

fn control_socket_path() -> Result<PathBuf> {
    Ok(capture_runtime_dir()?.join("control.sock"))
}

fn acquire_instance_lock(path: &Path) -> Result<Option<File>> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| format!("failed to open {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(error)) => {
            Err(error).with_context(|| format!("failed to lock {}", path.display()))
        }
    }
}

fn set_phase(phase: &Arc<Mutex<CapturePhase>>, next: CapturePhase) {
    if let Ok(mut guard) = phase.lock() {
        *guard = next;
    }
}

#[cfg(unix)]
async fn try_send_control(action: &str) -> Option<ControlResponse> {
    let sock = control_socket_path().ok()?;
    try_send_control_at(&sock, action).await
}

#[cfg(unix)]
async fn try_send_control_at(sock: &Path, action: &str) -> Option<ControlResponse> {
    let request = serde_json::to_string(&ControlRequest {
        action: action.to_string(),
    })
    .ok()?;
    let sock = sock.to_path_buf();
    let fut = async move {
        let mut stream = tokio::net::UnixStream::connect(&sock).await.ok()?;
        stream.write_all(request.as_bytes()).await.ok()?;
        stream.write_all(b"\n").await.ok()?;
        stream.flush().await.ok()?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).await.ok()?;
        serde_json::from_str::<ControlResponse>(line.trim()).ok()
    };
    tokio::time::timeout(CONTROL_CONNECT_TIMEOUT, fut)
        .await
        .ok()
        .flatten()
}

#[cfg(not(unix))]
async fn try_send_control(_action: &str) -> Option<ControlResponse> {
    None
}

#[cfg(unix)]
fn start_control_server(
    runtime_dir: &Path,
) -> Result<(ControlServerGuard, Arc<Mutex<CapturePhase>>, ControlSignals)> {
    let socket_path = runtime_dir.join("control.sock");
    let _ = fs::remove_file(&socket_path);
    let listener = tokio::net::UnixListener::bind(&socket_path)
        .with_context(|| format!("failed to bind {}", socket_path.display()))?;
    let phase = Arc::new(Mutex::new(CapturePhase::Starting));
    let (stop_mf_tx, stop_mf_rx) = watch::channel(false);
    let (stop_dict_tx, stop_dict_rx) = mpsc::channel::<()>(4);
    let (cancel_tx, cancel_rx) = watch::channel(false);

    let phase_task = Arc::clone(&phase);
    let cancel_tx_for_signals = cancel_tx.clone();
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let phase_conn = Arc::clone(&phase_task);
            let stop_mf = stop_mf_tx.clone();
            let stop_dict = stop_dict_tx.clone();
            let cancel = cancel_tx.clone();
            tokio::spawn(async move {
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = BufReader::new(read_half);
                let mut line = String::new();
                if reader.read_line(&mut line).await.is_err() {
                    return;
                }
                let Ok(req) = serde_json::from_str::<ControlRequest>(line.trim()) else {
                    return;
                };
                let current = *phase_conn
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let action_taken = match req.action.as_str() {
                    "status" => "status".to_string(),
                    "cancel" => {
                        let _ = cancel.send(true);
                        "cancelling".to_string()
                    }
                    "stop" | "toggle" => match current {
                        CapturePhase::Recording => {
                            let _ = stop_dict.try_send(());
                            "stopping_dictation".to_string()
                        }
                        CapturePhase::CapturingMultiframe => {
                            let _ = stop_mf.send(true);
                            "stopping_multiframe".to_string()
                        }
                        CapturePhase::CapturingStill if req.action == "toggle" => {
                            let _ = cancel.send(true);
                            "cancelling_still".to_string()
                        }
                        _ => "busy".to_string(),
                    },
                    _ => "ignored".to_string(),
                };
                let resp = ControlResponse {
                    ok: true,
                    phase: current,
                    action: action_taken,
                };
                if let Ok(mut encoded) = serde_json::to_string(&resp) {
                    encoded.push('\n');
                    let _ = write_half.write_all(encoded.as_bytes()).await;
                    let _ = write_half.flush().await;
                }
            });
        }
    });

    Ok((
        ControlServerGuard {
            socket_path,
            task: Some(task),
        },
        phase,
        ControlSignals {
            stop_multiframe: stop_mf_rx,
            stop_dictation: stop_dict_rx,
            cancel: cancel_rx,
            cancel_tx: cancel_tx_for_signals,
        },
    ))
}

#[cfg(not(unix))]
fn start_control_server(
    runtime_dir: &Path,
) -> Result<(ControlServerGuard, Arc<Mutex<CapturePhase>>, ControlSignals)> {
    let phase = Arc::new(Mutex::new(CapturePhase::Starting));
    let (_stop_mf_tx, stop_mf_rx) = watch::channel(false);
    let (_stop_dict_tx, stop_dict_rx) = mpsc::channel::<()>(4);
    let (cancel_tx, cancel_rx) = watch::channel(false);
    Ok((
        ControlServerGuard {
            socket_path: runtime_dir.join("control.sock"),
            task: None,
        },
        phase,
        ControlSignals {
            stop_multiframe: stop_mf_rx,
            stop_dictation: stop_dict_rx,
            cancel: cancel_rx,
            cancel_tx,
        },
    ))
}

async fn wait_for_dictation_stop_with_wheel(
    signals: &mut ControlSignals,
    hud: Option<&CaptureHudHandle>,
    mut wheel: Option<WheelWatcher>,
) -> bool {
    let mut tick = tokio::time::interval(Duration::from_millis(16));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = signals.stop_dictation.recv() => return true,
            _ = wait_watch_true(&mut signals.cancel) => return false,
            _ = tokio::signal::ctrl_c() => return false,
            _ = tick.tick(), if wheel.is_some() => {
                if let (Some(watcher), Some(handle)) = (wheel.as_mut(), hud) {
                    let delta = watcher.poll_delta();
                    if delta != 0 && !handle.pointer_over_hud() {
                        handle.step_selection(delta);
                    }
                }
            }
        }
    }
}

/// Non-blocking Linux evdev mouse-wheel watcher for cycling target sessions
/// globally while recording (skipped automatically when the pointer is over the
/// Wayland HUD so scroll events never double-step).
struct WheelWatcher {
    #[cfg(target_os = "linux")]
    devices: Vec<File>,
}

impl WheelWatcher {
    fn open_and_drain() -> Option<Self> {
        #[cfg(target_os = "linux")]
        {
            const REL_WHEEL: usize = 8;
            let mut devices = Vec::new();
            if let Ok(entries) = fs::read_dir("/sys/class/input") {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    let Some(name_str) = name.to_str() else {
                        continue;
                    };
                    if !name_str.starts_with("event") {
                        continue;
                    }
                    let rel_caps_path = entry.path().join("device/capabilities/rel");
                    let Ok(mask) = fs::read_to_string(&rel_caps_path) else {
                        continue;
                    };
                    if !sysfs_bitmask_has_bit(&mask, REL_WHEEL) {
                        continue;
                    }
                    let dev_path = Path::new("/dev/input").join(name_str);
                    if let Ok(file) = open_evdev_nonblock(&dev_path) {
                        devices.push(file);
                    }
                }
            }
            if devices.is_empty() {
                return None;
            }
            let mut watcher = Self { devices };
            // Drain any scroll events queued before recording started.
            let _ = watcher.poll_delta();
            Some(watcher)
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }

    fn poll_delta(&mut self) -> isize {
        #[cfg(target_os = "linux")]
        {
            use std::io::Read as _;
            const EV_REL: u16 = 0x02;
            const REL_WHEEL: u16 = 0x08;
            const EVENT_SIZE: usize = std::mem::size_of::<libc::input_event>();

            let mut total = 0isize;
            let mut buf = [0u8; EVENT_SIZE * 16];
            for file in &mut self.devices {
                loop {
                    match file.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            for chunk in buf[..n].as_chunks::<EVENT_SIZE>().0 {
                                // SAFETY: `chunk` has exact size `size_of::<libc::input_event>()`.
                                let ev: libc::input_event = unsafe {
                                    std::ptr::read_unaligned(
                                        chunk.as_ptr().cast::<libc::input_event>(),
                                    )
                                };
                                if ev.type_ == EV_REL && ev.code == REL_WHEEL && ev.value != 0 {
                                    // Wheel up (`value > 0`) selects previous session (-1);
                                    // wheel down (`value < 0`) selects next session (+1).
                                    total += if ev.value > 0 { -1 } else { 1 };
                                }
                            }
                            if n < buf.len() {
                                break;
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(_) => break,
                    }
                }
            }
            total
        }
        #[cfg(not(target_os = "linux"))]
        {
            0
        }
    }
}

async fn wait_watch_true(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
}

// ---------------------------------------------------------------------------
// Linux evdev tap-vs-hold mouse button detector
// ---------------------------------------------------------------------------

struct HoldDetector {
    #[cfg(target_os = "linux")]
    devices: Vec<File>,
    #[cfg(target_os = "linux")]
    button_code: Option<usize>,
}

impl HoldDetector {
    #[cfg(target_os = "linux")]
    fn open(button: CaptureHoldButton) -> Self {
        let code = match button {
            CaptureHoldButton::Forward => Some(0x114usize), // BTN_EXTRA
            CaptureHoldButton::Back => Some(0x113usize),    // BTN_SIDE
            CaptureHoldButton::None => None,
        };
        let Some(button_code) = code else {
            return Self {
                devices: Vec::new(),
                button_code: None,
            };
        };
        let mut devices = Vec::new();
        if let Ok(entries) = fs::read_dir("/sys/class/input") {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                if !name.starts_with("event") {
                    continue;
                }
                let cap_path = entry.path().join("device/capabilities/key");
                let Ok(caps) = fs::read_to_string(&cap_path) else {
                    continue;
                };
                if !sysfs_bitmask_has_bit(&caps, button_code) {
                    continue;
                }
                let dev_path = Path::new("/dev/input").join(name);
                if let Ok(file) = open_evdev_nonblock(&dev_path) {
                    devices.push(file);
                }
            }
        }
        Self {
            devices,
            button_code: Some(button_code),
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn open(_button: CaptureHoldButton) -> Self {
        Self {}
    }

    fn device_count(&self) -> usize {
        #[cfg(target_os = "linux")]
        {
            self.devices.len()
        }
        #[cfg(not(target_os = "linux"))]
        {
            0
        }
    }

    fn is_available(&self) -> bool {
        self.device_count() > 0
    }

    fn is_pressed(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            const KEY_MAX: usize = 0x2ff;
            const BUF_LEN: usize = (KEY_MAX + 8) / 8;
            // Linux EVIOCGKEY(BUF_LEN) = _IOC(_IOC_READ, 'E', 0x18, BUF_LEN)
            const EVIOCGKEY: libc::Ioctl =
                ((2u32 << 30) | ((BUF_LEN as u32) << 16) | ((b'E' as u32) << 8) | 0x18)
                    as libc::Ioctl;

            let Some(code) = self.button_code else {
                return false;
            };
            let byte_idx = code / 8;
            let bit_mask = 1u8 << (code % 8);
            for file in &self.devices {
                let mut buf = [0u8; BUF_LEN];
                // SAFETY: `EVIOCGKEY` writes at most `BUF_LEN` bytes into `buf`
                // for a valid evdev file descriptor.
                let rc = unsafe { libc::ioctl(file.as_raw_fd(), EVIOCGKEY, buf.as_mut_ptr()) };
                if rc >= 0 && (buf[byte_idx] & bit_mask) != 0 {
                    return true;
                }
            }
            false
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    async fn classify_tap_or_hold(&self, threshold: Duration) -> CaptureMode {
        if !self.is_pressed() {
            return CaptureMode::Still;
        }
        let started = Instant::now();
        while started.elapsed() < threshold {
            tokio::time::sleep(Duration::from_millis(10)).await;
            if !self.is_pressed() {
                return CaptureMode::Still;
            }
        }
        CaptureMode::Multiframe
    }
}

#[cfg(target_os = "linux")]
fn open_evdev_nonblock(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
}

/// Parse a Linux sysfs hex capability bitmask (space-separated MSB-first machine
/// words) and test whether `bit` is set.
fn sysfs_bitmask_has_bit(mask: &str, bit: usize) -> bool {
    let word_bits = usize::BITS as usize;
    let words: Vec<u128> = mask
        .split_whitespace()
        .filter_map(|token| u128::from_str_radix(token, 16).ok())
        .collect();
    if words.is_empty() {
        return false;
    }
    let word_from_lsb = bit / word_bits;
    if word_from_lsb >= words.len() {
        return false;
    }
    let idx = words.len() - 1 - word_from_lsb;
    let bit_in_word = bit % word_bits;
    ((words[idx] >> bit_in_word) & 1) != 0
}

// ---------------------------------------------------------------------------
// Screenshot & multi-frame capture backends
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum ScreenshotBackend {
    Custom(String),
    #[cfg(target_os = "linux")]
    Dms,
    #[cfg(target_os = "linux")]
    GrimSlurp,
    #[cfg(target_os = "linux")]
    Grim,
    #[cfg(target_os = "macos")]
    MacScreencapture,
}

impl ScreenshotBackend {
    fn label(&self) -> &'static str {
        match self {
            Self::Custom(_) => "custom command",
            #[cfg(target_os = "linux")]
            Self::Dms => "dms screenshot",
            #[cfg(target_os = "linux")]
            Self::GrimSlurp => "grim + slurp",
            #[cfg(target_os = "linux")]
            Self::Grim => "grim",
            #[cfg(target_os = "macos")]
            Self::MacScreencapture => "screencapture",
        }
    }
}

fn detect_screenshot_backend(custom: Option<&str>) -> Option<ScreenshotBackend> {
    if let Some(cmd) = custom.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(ScreenshotBackend::Custom(cmd.to_string()));
    }
    #[cfg(target_os = "macos")]
    {
        if command_exists("screencapture") {
            return Some(ScreenshotBackend::MacScreencapture);
        }
    }
    #[cfg(target_os = "linux")]
    {
        if command_exists("dms") {
            return Some(ScreenshotBackend::Dms);
        }
        if command_exists("grim") && command_exists("slurp") {
            return Some(ScreenshotBackend::GrimSlurp);
        }
        if command_exists("grim") {
            return Some(ScreenshotBackend::Grim);
        }
    }
    None
}

async fn capture_still(
    cfg: &EffectiveConfig,
    signals: &mut ControlSignals,
) -> Result<Option<PathBuf>> {
    let backend = detect_screenshot_backend(cfg.screenshot_command.as_deref())
        .context("no screenshot tool found; install `dms` or `grim`+`slurp`, or set capture.screenshot_command")?;
    let stamp = Local::now().format("%Y%m%d-%H%M%S");
    let default_output = cfg.screenshot_dir.join(format!("borg-capture-{stamp}.png"));

    match backend {
        ScreenshotBackend::Custom(template) => {
            let expanded = template
                .replace("{dir}", &cfg.screenshot_dir.to_string_lossy())
                .replace("{output}", &default_output.to_string_lossy());
            let mut cmd = shell_command(&expanded);
            let output = run_cancellable_command(&mut cmd, signals).await?;
            let Some(output) = output else {
                return Ok(None);
            };
            if !output.status.success() {
                return Ok(None);
            }
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if let Some(parsed) = parse_dms_json_output(&stdout) {
                return Ok(parsed);
            }
            if !stdout.is_empty() && Path::new(&stdout).is_file() {
                return Ok(Some(PathBuf::from(stdout)));
            }
            if default_output.is_file() {
                return Ok(Some(default_output));
            }
            bail!("custom screenshot command did not produce an output file");
        }
        #[cfg(target_os = "linux")]
        ScreenshotBackend::Dms => {
            let mut cmd = Command::new("dms");
            cmd.args(["screenshot", "region", "--no-notify", "--json", "--dir"]);
            cmd.arg(&cfg.screenshot_dir);
            if !cfg.region_confirm {
                cmd.arg("--no-confirm");
            }
            let output = run_cancellable_command(&mut cmd, signals).await?;
            let Some(output) = output else {
                return Ok(None);
            };
            let stdout = String::from_utf8_lossy(&output.stdout);
            if let Some(parsed) = parse_dms_json_output(&stdout) {
                return Ok(parsed);
            }
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
                if stderr.is_empty() || stderr.to_ascii_lowercase().contains("cancel") {
                    return Ok(None);
                }
                bail!("dms screenshot failed: {stderr}");
            }
            Ok(None)
        }
        #[cfg(target_os = "linux")]
        ScreenshotBackend::GrimSlurp => {
            let mut slurp = Command::new("slurp");
            let geom_out = run_cancellable_command(&mut slurp, signals).await?;
            let Some(geom_out) = geom_out else {
                return Ok(None);
            };
            if !geom_out.status.success() {
                return Ok(None);
            }
            let geom = String::from_utf8_lossy(&geom_out.stdout).trim().to_string();
            if geom.is_empty() {
                return Ok(None);
            }
            let status = Command::new("grim")
                .args(["-g", &geom])
                .arg(&default_output)
                .status()
                .await
                .context("failed to run grim")?;
            ensure!(status.success(), "grim failed with {status}");
            Ok(Some(default_output))
        }
        #[cfg(target_os = "linux")]
        ScreenshotBackend::Grim => {
            let status = Command::new("grim")
                .arg(&default_output)
                .status()
                .await
                .context("failed to run grim")?;
            ensure!(status.success(), "grim failed with {status}");
            Ok(Some(default_output))
        }
        #[cfg(target_os = "macos")]
        ScreenshotBackend::MacScreencapture => {
            let mut cmd = Command::new("screencapture");
            cmd.args(["-i"]).arg(&default_output);
            let output = run_cancellable_command(&mut cmd, signals).await?;
            let Some(output) = output else {
                return Ok(None);
            };
            if !output.status.success() || !default_output.is_file() {
                return Ok(None);
            }
            Ok(Some(default_output))
        }
    }
}

async fn run_cancellable_command(
    cmd: &mut Command,
    signals: &mut ControlSignals,
) -> Result<Option<std::process::Output>> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let child = cmd.spawn().context("failed to spawn screenshot tool")?;
    let output_fut = child.wait_with_output();
    tokio::pin!(output_fut);
    tokio::select! {
        res = &mut output_fut => Ok(Some(res.context("failed waiting for screenshot tool")?)),
        _ = wait_watch_true(&mut signals.cancel) => Ok(None),
        _ = tokio::signal::ctrl_c() => Ok(None),
    }
}

enum MultiframeOutcome {
    Captured {
        frames: Vec<CapturedFrame>,
        span_ms: u64,
    },
    /// In `Auto` mode, the button was already released before a second frame
    /// could start (borderline slow tap rather than an intentional burst).
    FallbackToStill,
    Cancelled,
}

fn should_fallback_multiframe_to_still(
    mode: CaptureMode,
    use_evdev_release: bool,
    frame_count: usize,
    stopped_via_ipc: bool,
    still_pressed: bool,
) -> bool {
    mode == CaptureMode::Auto
        && use_evdev_release
        && frame_count <= 1
        && !stopped_via_ipc
        && !still_pressed
}

async fn capture_multiframe(
    cfg: &EffectiveConfig,
    hold_detector: &HoldDetector,
    context_file: Option<&Path>,
    signals: &mut ControlSignals,
) -> Result<MultiframeOutcome> {
    let backend = detect_screenshot_backend(None)
        .context("no screenshot tool found for multi-frame capture; install `dms` or `grim`")?;
    let stamp = Local::now().format("%Y%m%d-%H%M%S");
    let burst_dir = cfg.screenshot_dir.join(format!("burst-{stamp}"));
    fs::create_dir_all(&burst_dir)
        .with_context(|| format!("failed to create burst dir {}", burst_dir.display()))?;

    let interval = Duration::from_millis((1000 / u64::from(cfg.multiframe_fps)).max(80));
    let max_duration = Duration::from_secs(u64::from(cfg.multiframe_max_duration_secs));
    let use_evdev_release = cfg.mode == CaptureMode::Auto && hold_detector.is_available();
    let mut announced = false;
    let announce_burst = |announced: &mut bool| {
        if *announced {
            return;
        }
        *announced = true;
        play_cue(cfg.sounds, AudioCue::BurstStart);
        let hint = if use_evdev_release {
            "Capturing frames — release button to dictate"
        } else {
            "Capturing frames — press hotkey again to dictate"
        };
        notify(cfg.notifications, "Borg Capture", hint, false);
    };
    if !use_evdev_release {
        announce_burst(&mut announced);
    }

    let started = Instant::now();
    let mut frames = Vec::new();
    let mut index = 0usize;

    loop {
        if *signals.cancel.borrow() {
            let _ = fs::remove_dir_all(&burst_dir);
            return Ok(MultiframeOutcome::Cancelled);
        }
        index += 1;
        if index == 2 {
            announce_burst(&mut announced);
        }
        let frame_start = Instant::now();
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let filename = format!("frame-{index:03}.jpg");
        let path =
            capture_single_burst_frame(&backend, cfg.multiframe_target, &burst_dir, &filename)
                .await?;
        let context_snapshot =
            context_file.and_then(|p| read_context_file(p, cfg.context_max_age_secs));
        frames.push(CapturedFrame {
            path,
            elapsed_ms,
            context_snapshot,
        });

        if started.elapsed() >= max_duration {
            break;
        }
        if *signals.stop_multiframe.borrow() {
            break;
        }
        if use_evdev_release && !hold_detector.is_pressed() {
            break;
        }

        // Wait until next frame cadence while polling release/stop every 15ms so
        // releasing MouseForward ends the burst almost instantaneously.
        let next_due = frame_start + interval;
        loop {
            if *signals.cancel.borrow() {
                let _ = fs::remove_dir_all(&burst_dir);
                return Ok(MultiframeOutcome::Cancelled);
            }
            if *signals.stop_multiframe.borrow() {
                break;
            }
            if use_evdev_release && !hold_detector.is_pressed() {
                break;
            }
            let now = Instant::now();
            if now >= next_due || started.elapsed() >= max_duration {
                break;
            }
            let step = (next_due - now).min(Duration::from_millis(15));
            tokio::select! {
                _ = tokio::time::sleep(step) => {}
                _ = wait_watch_true(&mut signals.stop_multiframe) => break,
                _ = wait_watch_true(&mut signals.cancel) => {
                    let _ = fs::remove_dir_all(&burst_dir);
                    return Ok(MultiframeOutcome::Cancelled);
                }
            }
        }
        if *signals.stop_multiframe.borrow()
            || started.elapsed() >= max_duration
            || (use_evdev_release && !hold_detector.is_pressed())
        {
            break;
        }
    }

    if should_fallback_multiframe_to_still(
        cfg.mode,
        use_evdev_release,
        frames.len(),
        *signals.stop_multiframe.borrow(),
        hold_detector.is_pressed(),
    ) {
        let _ = fs::remove_dir_all(&burst_dir);
        return Ok(MultiframeOutcome::FallbackToStill);
    }

    let span_ms = started.elapsed().as_millis() as u64;
    Ok(MultiframeOutcome::Captured { frames, span_ms })
}

async fn capture_single_burst_frame(
    backend: &ScreenshotBackend,
    target: CaptureMultiframeTarget,
    burst_dir: &Path,
    filename: &str,
) -> Result<PathBuf> {
    let dest = burst_dir.join(filename);
    match backend {
        #[cfg(target_os = "linux")]
        ScreenshotBackend::Dms => {
            let sub = match target {
                CaptureMultiframeTarget::Full => "full",
                CaptureMultiframeTarget::Window => "window",
            };
            let output = Command::new("dms")
                .args([
                    "screenshot",
                    sub,
                    "--no-clipboard",
                    "--no-notify",
                    "-f",
                    "jpg",
                    "-q",
                    "88",
                    "--json",
                    "--dir",
                ])
                .arg(burst_dir)
                .args(["--filename", filename])
                .stdin(Stdio::null())
                .output()
                .await
                .context("failed to run dms screenshot")?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            if let Some(Some(path)) = parse_dms_json_output(&stdout) {
                return Ok(path);
            }
            if dest.is_file() {
                return Ok(dest);
            }
            bail!(
                "dms multi-frame capture failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        #[cfg(target_os = "linux")]
        ScreenshotBackend::GrimSlurp | ScreenshotBackend::Grim | ScreenshotBackend::Custom(_) => {
            let status = Command::new("grim")
                .args(["-t", "jpeg", "-q", "88"])
                .arg(&dest)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await
                .context("failed to run grim for multi-frame capture")?;
            ensure!(status.success(), "grim frame capture failed with {status}");
            Ok(dest)
        }
        #[cfg(target_os = "macos")]
        ScreenshotBackend::MacScreencapture => {
            let status = Command::new("screencapture")
                .args(["-x", "-t", "jpg"])
                .arg(&dest)
                .status()
                .await
                .context("failed to run screencapture")?;
            ensure!(status.success(), "screencapture failed with {status}");
            Ok(dest)
        }
        #[cfg(not(target_os = "linux"))]
        ScreenshotBackend::Custom(_) => {
            bail!("multi-frame capture is not supported with custom commands on this platform");
        }
    }
}

/// Parse `dms screenshot --json` output:
/// - `Some(Some(path))` on `status == "success"`
/// - `Some(None)` on `status == "cancelled"`
/// - `None` if stdout was not recognizable DMS JSON
fn parse_dms_json_output(stdout: &str) -> Option<Option<PathBuf>> {
    let trimmed = stdout.trim();
    let json_line = trimmed
        .lines()
        .rev()
        .find(|line| line.trim_start().starts_with('{'))?;
    let value: serde_json::Value = serde_json::from_str(json_line).ok()?;
    match value.get("status").and_then(serde_json::Value::as_str) {
        Some("success") => value
            .get("path")
            .and_then(serde_json::Value::as_str)
            .map(|p| Some(PathBuf::from(p))),
        Some("cancelled") => Some(None),
        _ => None,
    }
}

/// Subsample `frames` evenly down to at most `max_frames`, always preserving the
/// first and last frame when `max_frames >= 2`.
fn select_evenly_spaced<T>(mut frames: Vec<T>, max_frames: usize) -> Vec<T> {
    let n = frames.len();
    if n <= max_frames || max_frames == 0 {
        return frames;
    }
    if max_frames == 1 {
        return frames.into_iter().take(1).collect();
    }
    let mut keep = vec![false; n];
    for k in 0..max_frames {
        let idx = (k * (n - 1) + (max_frames - 1) / 2) / (max_frames - 1);
        keep[idx] = true;
    }
    let mut kept = Vec::with_capacity(max_frames);
    for (idx, item) in frames.drain(..).enumerate() {
        if keep[idx] {
            kept.push(item);
        }
    }
    kept
}

// ---------------------------------------------------------------------------
// Generic capture context (focused window, live state file, custom command)
// ---------------------------------------------------------------------------

fn resolve_context_file_path(
    configured: Option<&Path>,
    target_cwd: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(path) = configured {
        return Some(path.to_path_buf());
    }
    let cwd = target_cwd?;
    let candidate = cwd.join(WORKSPACE_DEFAULT_CONTEXT_FILE);
    candidate.is_file().then_some(candidate)
}

fn read_context_file(path: &Path, max_age_secs: u16) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 {
        return None;
    }
    if max_age_secs > 0 {
        let modified = meta.modified().ok()?;
        let age = SystemTime::now().duration_since(modified).ok()?;
        if age > Duration::from_secs(u64::from(max_age_secs)) {
            return None;
        }
    }
    let raw = fs::read(path).ok()?;
    let slice = if raw.len() > MAX_CONTEXT_FILE_BYTES {
        &raw[..MAX_CONTEXT_FILE_BYTES]
    } else {
        &raw[..]
    };
    let text = String::from_utf8_lossy(slice).trim().to_string();
    if text.is_empty() {
        return None;
    }
    // Compact valid JSON to a single clean line for multi-frame friendliness.
    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&text)
        && let Ok(compact) = serde_json::to_string(&parsed)
    {
        return Some(compact);
    }
    Some(text)
}

async fn query_focused_window() -> Option<WindowInfo> {
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("NIRI_SOCKET").is_none() || !command_exists("niri") {
            return None;
        }
        let fut = Command::new("niri")
            .args(["msg", "-j", "focused-window"])
            .stdin(Stdio::null())
            .output();
        let output = tokio::time::timeout(WINDOW_INFO_TIMEOUT, fut)
            .await
            .ok()?
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
        let app_id = value
            .get("app_id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let title = value
            .get("title")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if app_id.is_none() && title.is_none() {
            return None;
        }
        Some(WindowInfo { app_id, title })
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

async fn run_context_command(
    command: &str,
    is_multiframe: bool,
    screenshot_dir: &Path,
    frames: &[CapturedFrame],
    target: Option<&ResolvedTarget>,
    window: Option<&WindowInfo>,
) -> Option<String> {
    let mut cmd = shell_command(command);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .env(
            "BORG_CAPTURE_MODE",
            if is_multiframe { "multiframe" } else { "still" },
        )
        .env("BORG_CAPTURE_DIR", screenshot_dir)
        .env(
            "BORG_CAPTURE_FILES",
            frames
                .iter()
                .map(|f| f.path.to_string_lossy())
                .collect::<Vec<_>>()
                .join("\n"),
        );
    if let Some(target) = target {
        cmd.env("BORG_CAPTURE_TARGET_SESSION", target.session_id.to_string());
        cmd.env("BORG_CAPTURE_TARGET_WORKSPACE", target.label());
        if let Some(cwd) = target.cwd.as_deref() {
            cmd.env("BORG_CAPTURE_TARGET_CWD", cwd);
        }
    }
    if let Some(win) = window {
        if let Some(app_id) = win.app_id.as_deref() {
            cmd.env("BORG_CAPTURE_WINDOW_APP_ID", app_id);
        }
        if let Some(title) = win.title.as_deref() {
            cmd.env("BORG_CAPTURE_WINDOW_TITLE", title);
        }
    }
    let output = tokio::time::timeout(CONTEXT_CMD_TIMEOUT, cmd.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let slice = if output.stdout.len() > MAX_CONTEXT_CMD_BYTES {
        &output.stdout[..MAX_CONTEXT_CMD_BYTES]
    } else {
        &output.stdout[..]
    };
    let text = String::from_utf8_lossy(slice).trim().to_string();
    (!text.is_empty()).then_some(text)
}

#[allow(clippy::too_many_arguments)]
fn build_capture_prompt(
    transcript: &str,
    is_multiframe: bool,
    total_captured: usize,
    span_ms: u64,
    frames: &[CapturedFrame],
    window: Option<&WindowInfo>,
    context_file: Option<&Path>,
    hook_output: Option<&str>,
) -> String {
    let mut out = String::new();
    let trimmed = transcript.trim();
    if !trimmed.is_empty() {
        out.push_str(trimmed);
    } else if is_multiframe {
        out.push_str(&format!(
            "Captured a {}-frame sequence ({:.2}s) for review.",
            frames.len(),
            span_ms as f64 / 1000.0
        ));
    } else {
        out.push_str("Captured screenshot for review.");
    }

    let any_frame_ctx = frames.iter().any(|f| f.context_snapshot.is_some());
    let has_extra_context = is_multiframe || any_frame_ctx || hook_output.is_some();
    if !has_extra_context {
        return out;
    }

    out.push_str("\n\n[Capture context]");
    if is_multiframe {
        let count_note = if total_captured > frames.len() {
            format!(
                "{} of {} captured frames evenly sampled",
                frames.len(),
                total_captured
            )
        } else {
            format!("{} frame(s)", frames.len())
        };
        out.push_str(&format!(
            "\n- Sequence: {count_note} over {:.2}s (attached in chronological order)",
            span_ms as f64 / 1000.0
        ));
    }
    if let Some(win) = window {
        match (&win.app_id, &win.title) {
            (Some(app), Some(title)) => out.push_str(&format!("\n- Window: {app} — {title}")),
            (Some(app), None) => out.push_str(&format!("\n- Window: {app}")),
            (None, Some(title)) => out.push_str(&format!("\n- Window: {title}")),
            (None, None) => {}
        }
    }
    if let Some(path) = context_file
        && any_frame_ctx
    {
        out.push_str(&format!("\n- State file: {}", path.display()));
    }

    if is_multiframe {
        // Check if context snapshots changed across frames; if identical, print once.
        let distinct_snapshots: Vec<&str> = {
            let mut v = Vec::new();
            for snap in frames.iter().filter_map(|f| f.context_snapshot.as_deref()) {
                if !v.contains(&snap) {
                    v.push(snap);
                }
            }
            v
        };
        if distinct_snapshots.len() == 1 {
            out.push_str(&format!("\n- State: {}", distinct_snapshots[0]));
        }
        out.push_str("\n- Frames:");
        let mut last_printed: Option<&str> = None;
        for (i, frame) in frames.iter().enumerate() {
            let name = frame
                .path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("frame");
            out.push_str(&format!(
                "\n  {}. +{:.2}s ({name})",
                i + 1,
                frame.elapsed_ms as f64 / 1000.0
            ));
            if distinct_snapshots.len() > 1
                && let Some(snap) = frame.context_snapshot.as_deref()
                && last_printed != Some(snap)
            {
                out.push_str(&format!(" — {snap}"));
                last_printed = Some(snap);
            }
        }
    } else if let Some(snap) = frames.first().and_then(|f| f.context_snapshot.as_deref()) {
        out.push_str(&format!("\n- State: {snap}"));
    }

    if let Some(hook) = hook_output.map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str("\n- Hook context:\n");
        out.push_str(hook);
    }

    out
}

// ---------------------------------------------------------------------------
// Live local Borg session resolution
// ---------------------------------------------------------------------------

fn sessions_dir() -> PathBuf {
    default_host_config_path()
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("sessions")
}

fn discover_owner_sessions(sessions_dir: &Path) -> Result<Vec<Uuid>> {
    let entries = match fs::read_dir(sessions_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("failed to read {}", sessions_dir.display()));
        }
    };
    let mut ids = entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_str()?;
            let raw = name.strip_suffix(OWNER_FILE_SUFFIX)?;
            Uuid::parse_str(raw).ok()
        })
        .collect::<Vec<_>>();
    ids.sort_unstable();
    ids.dedup();
    Ok(ids)
}

#[derive(Debug, Clone)]
struct LiveSessionCandidate {
    session_id: Uuid,
    parent_session_id: Option<Uuid>,
    workspace_name: Option<String>,
    cwd: Option<PathBuf>,
    title: Option<String>,
    status: Option<SessionStatus>,
    pending_approval: bool,
    latest_prompt: Option<String>,
    latest_response: Option<String>,
    attached_viewers: Option<usize>,
    last_focus_at: Option<DateTime<Utc>>,
    activity_at: Option<DateTime<Utc>>,
    socket_path: PathBuf,
}

impl From<LiveSessionCandidate> for ResolvedTarget {
    fn from(c: LiveSessionCandidate) -> Self {
        Self {
            session_id: c.session_id,
            workspace_name: c.workspace_name,
            cwd: c.cwd,
            title: c.title,
            status: c.status,
            pending_approval: c.pending_approval,
            latest_prompt: c.latest_prompt,
            latest_response: c.latest_response,
            attached_viewers: c.attached_viewers,
            last_focus_at: c.last_focus_at,
            activity_at: c.activity_at,
            socket_path: c.socket_path,
        }
    }
}

fn clean_preview_snippet(raw: Option<&str>) -> Option<String> {
    let raw = raw?;
    // Strip our own capture context block so repeated captures show the spoken note cleanly.
    let head = raw
        .split(
            "

[Capture context]",
        )
        .next()
        .unwrap_or(raw);
    let compact = head.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = compact.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn candidate_from_summary(
    session_id: Uuid,
    socket_path: PathBuf,
    attached_viewers: Option<usize>,
    last_focus_at: Option<DateTime<Utc>>,
    workspace_name: Option<String>,
    summary: Option<&SessionSummary>,
) -> LiveSessionCandidate {
    let state = summary.map(|s| &s.state);
    let cwd = state
        .and_then(|s| s.configuration.as_ref())
        .map(|c| c.cwd.clone());
    let parent_session_id = summary.and_then(|s| s.parent_session_id);
    let activity_at = state.and_then(|s| s.activity_at.or(s.started_at));
    let title = state.and_then(|s| {
        s.title
            .as_deref()
            .or(s.imported_title.as_deref())
            .or(s.first_prompt.as_deref())
            .and_then(|t| clean_preview_snippet(Some(t)))
    });
    let status = state.and_then(|s| s.status);
    let pending_approval = state.is_some_and(|s| {
        s.pending_approval_id.is_some() || s.pending_provider_interaction_id.is_some()
    });
    let latest_prompt = state.and_then(|s| {
        clean_preview_snippet(s.latest_prompt.as_deref().or(s.first_prompt.as_deref()))
    });
    let latest_response = state.and_then(|s| clean_preview_snippet(s.latest_response.as_deref()));

    LiveSessionCandidate {
        session_id,
        parent_session_id,
        workspace_name,
        cwd,
        title,
        status,
        pending_approval,
        latest_prompt,
        latest_response,
        attached_viewers,
        last_focus_at,
        activity_at,
        socket_path,
    }
}

async fn resolve_target_session(cfg: &EffectiveConfig) -> Result<ResolvedTarget> {
    resolve_target_candidates(cfg)
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("no live Borg sessions found"))
}

async fn resolve_target_candidates(cfg: &EffectiveConfig) -> Result<Vec<ResolvedTarget>> {
    let dir = sessions_dir();

    // Explicit session UUID takes precedence.
    if let Some(session_id) = cfg.target_session {
        let socket_path = session_control_socket_path(&dir, session_id);
        let status = session_control_status(&socket_path)
            .await
            .with_context(|| format!("configured target session {session_id} is not live"))?;
        let (workspace_name, summary) = lookup_single_session_metadata(session_id).await;
        let candidate = candidate_from_summary(
            session_id,
            socket_path,
            status.attached_viewers,
            status.last_focus_at,
            workspace_name,
            summary.as_ref(),
        );
        return Ok(vec![candidate.into()]);
    }

    let owner_ids = discover_owner_sessions(&dir)?;
    if owner_ids.is_empty() {
        bail!("no live Borg sessions found — start Borg in your workspace first");
    }

    // Probe all local control sockets concurrently so dead sockets are dropped
    // without blocking.
    struct LiveSessionProbe {
        session_id: Uuid,
        socket_path: PathBuf,
        attached_viewers: Option<usize>,
        last_focus_at: Option<DateTime<Utc>>,
    }

    let probes = futures_util::future::join_all(owner_ids.into_iter().map(|id| {
        let socket_path = session_control_socket_path(&dir, id);
        async move {
            let status = session_control_status(&socket_path).await?;
            Some(LiveSessionProbe {
                session_id: id,
                socket_path,
                attached_viewers: status.attached_viewers,
                last_focus_at: status.last_focus_at,
            })
        }
    }))
    .await;
    let live: Vec<LiveSessionProbe> = probes.into_iter().flatten().collect();
    if live.is_empty() {
        bail!("no live Borg sessions are accepting commands — start Borg in your workspace first");
    }

    let opened = open_session_store(&SessionStoreConfig::from_env()).await?;
    let store = opened.session();
    let summaries = store.list_sessions(256).await.unwrap_or_default();
    let summary_map: HashMap<Uuid, SessionSummary> = summaries
        .into_iter()
        .map(|summary| (summary.session_id, summary))
        .collect();
    let workspace_store = store.workspace_store().await.ok().flatten();

    let mut candidates = Vec::with_capacity(live.len());
    for probe in live {
        let summary = summary_map.get(&probe.session_id);
        let workspace_name = if let Some(ws_store) = workspace_store.as_ref()
            && let Ok(Some(binding)) = store.workspace_binding(probe.session_id).await
        {
            ws_store
                .workspace_name(binding.workspace_id)
                .await
                .ok()
                .flatten()
        } else {
            None
        };
        candidates.push(candidate_from_summary(
            probe.session_id,
            probe.socket_path,
            probe.attached_viewers,
            probe.last_focus_at,
            workspace_name,
            summary,
        ));
    }

    let ranked = rank_target_candidates(candidates, cfg.target_workspace.as_deref())?;
    Ok(ranked.into_iter().map(ResolvedTarget::from).collect())
}

async fn lookup_single_session_metadata(
    session_id: Uuid,
) -> (Option<String>, Option<SessionSummary>) {
    let Ok(opened) = open_session_store(&SessionStoreConfig::from_env()).await else {
        return (None, None);
    };
    let store = opened.session();
    let summary = store
        .list_sessions(256)
        .await
        .ok()
        .and_then(|list| list.into_iter().find(|s| s.session_id == session_id));
    let workspace_name = if let Ok(Some(ws_store)) = store.workspace_store().await
        && let Ok(Some(binding)) = store.workspace_binding(session_id).await
    {
        ws_store
            .workspace_name(binding.workspace_id)
            .await
            .ok()
            .flatten()
    } else {
        None
    };
    (workspace_name, summary)
}

fn rank_target_candidates(
    candidates: Vec<LiveSessionCandidate>,
    target: Option<&str>,
) -> Result<Vec<LiveSessionCandidate>> {
    let mut pool: Vec<LiveSessionCandidate> = match target.map(str::trim).filter(|s| !s.is_empty())
    {
        Some(needle) => {
            let needle_lower = needle.to_ascii_lowercase();
            let needle_path = expand_tilde(needle);
            let needle_canon = needle_path.canonicalize().ok();
            let matched: Vec<_> = candidates
                .into_iter()
                .filter(|c| {
                    candidate_matches(c, &needle_lower, &needle_path, needle_canon.as_deref())
                })
                .collect();
            if matched.is_empty() {
                bail!(
                    "no live Borg session matched `{needle}` — start Borg in that workspace or check `borg capture doctor`"
                );
            }
            matched
        }
        None => candidates,
    };

    // Prefer top-level interactive sessions over subagent child sessions.
    if pool.iter().any(|c| c.parent_session_id.is_none()) {
        pool.retain(|c| c.parent_session_id.is_none());
    }

    // Rank attached UI viewers first, then most recent *human* focus/input
    // (immune to background agent output), falling back to activity_at for
    // legacy owners that have not reported human focus yet.
    pool.sort_by(|a, b| {
        let a_attached = a.attached_viewers.unwrap_or(0) > 0;
        let b_attached = b.attached_viewers.unwrap_or(0) > 0;
        b_attached
            .cmp(&a_attached)
            .then_with(|| b.last_focus_at.cmp(&a.last_focus_at))
            .then_with(|| b.activity_at.cmp(&a.activity_at))
            .then_with(|| a.session_id.cmp(&b.session_id))
    });

    if pool.is_empty() {
        bail!("no live Borg sessions found");
    }
    Ok(pool)
}

fn candidate_matches(
    c: &LiveSessionCandidate,
    needle_lower: &str,
    needle_path: &Path,
    needle_canon: Option<&Path>,
) -> bool {
    if c.session_id
        .to_string()
        .to_ascii_lowercase()
        .starts_with(needle_lower)
    {
        return true;
    }
    if let Some(ws) = c.workspace_name.as_deref()
        && ws.eq_ignore_ascii_case(needle_lower)
    {
        return true;
    }
    if let Some(cwd) = c.cwd.as_deref() {
        if cwd == needle_path {
            return true;
        }
        if let Some(canon) = needle_canon
            && cwd.canonicalize().ok().as_deref() == Some(canon)
        {
            return true;
        }
        if let Some(base) = cwd.file_name().and_then(|s| s.to_str())
            && base.eq_ignore_ascii_case(needle_lower)
        {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Desktop audio cues, notifications, clipboard & helpers
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum AudioCue {
    BurstStart,
    RecordStart,
    RecordStop,
    ScrollTick,
    Delivered,
    Error,
}

fn play_cue(enabled: bool, cue: AudioCue) {
    if !enabled {
        return;
    }
    #[cfg(target_os = "linux")]
    {
        let sound_file = match cue {
            AudioCue::BurstStart => "/usr/share/sounds/freedesktop/stereo/camera-shutter.oga",
            AudioCue::RecordStart => "/usr/share/sounds/freedesktop/stereo/message-new-instant.oga",
            AudioCue::RecordStop => "/usr/share/sounds/freedesktop/stereo/audio-volume-change.oga",
            AudioCue::ScrollTick => "/usr/share/sounds/freedesktop/stereo/audio-volume-change.oga",
            AudioCue::Delivered => "/usr/share/sounds/freedesktop/stereo/complete.oga",
            AudioCue::Error => "/usr/share/sounds/freedesktop/stereo/dialog-error.oga",
        };
        let (pa_vol, pw_vol) = match cue {
            AudioCue::ScrollTick => ("--volume=15000", "--volume=0.22"),
            _ => ("--volume=24576", "--volume=0.38"),
        };
        if Path::new(sound_file).is_file() {
            if command_exists("paplay") {
                let _ = std::process::Command::new("paplay")
                    .args([pa_vol, sound_file])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
                return;
            }
            if command_exists("pw-play") {
                let _ = std::process::Command::new("pw-play")
                    .args([pw_vol, sound_file])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        let sound_file = match cue {
            AudioCue::BurstStart => "/System/Library/Sounds/Tink.aiff",
            AudioCue::RecordStart => "/System/Library/Sounds/Pop.aiff",
            AudioCue::RecordStop => "/System/Library/Sounds/Tink.aiff",
            AudioCue::ScrollTick => "/System/Library/Sounds/Tink.aiff",
            AudioCue::Delivered => "/System/Library/Sounds/Glass.aiff",
            AudioCue::Error => "/System/Library/Sounds/Basso.aiff",
        };
        let _ = std::process::Command::new("/usr/bin/afplay")
            .args(["-v", "0.3", sound_file])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = cue;
    }
}

fn notify(enabled: bool, summary: &str, body: &str, critical: bool) {
    if !enabled {
        return;
    }
    #[cfg(target_os = "linux")]
    {
        if !command_exists("notify-send") {
            return;
        }
        let mut cmd = std::process::Command::new("notify-send");
        cmd.args([
            "-a",
            "Borg Capture",
            "-h",
            "string:x-canonical-private-synchronous:borg-capture",
            "-t",
            if critical { "5000" } else { "2500" },
        ]);
        if critical {
            cmd.args(["-u", "critical"]);
        }
        cmd.arg(summary).arg(body);
        let _ = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (summary, body, critical);
    }
}

async fn copy_to_clipboard(text: &str) {
    #[cfg(target_os = "linux")]
    {
        if !command_exists("wl-copy") {
            return;
        }
        if let Ok(mut child) = Command::new("wl-copy")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes()).await;
            }
            let _ = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = text;
    }
}

fn format_delivery_notification(workspace: &str, frames: usize, transcript: &str) -> String {
    let frame_tag = if frames == 1 {
        "1 frame".to_string()
    } else {
        format!("{frames} frames")
    };
    let trimmed = transcript.trim();
    if trimmed.is_empty() {
        return format!("{workspace} ({frame_tag})");
    }
    let snippet: String = trimmed.chars().take(90).collect();
    let ellipsis = if trimmed.chars().count() > 90 {
        "…"
    } else {
        ""
    };
    format!("{workspace} ({frame_tag}): \"{snippet}{ellipsis}\"")
}

fn default_screenshot_dir() -> PathBuf {
    dirs::picture_dir()
        .map(|p| p.join("Screenshots"))
        .or_else(|| dirs::home_dir().map(|h| h.join("Pictures").join("Screenshots")))
        .unwrap_or_else(std::env::temp_dir)
}

fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

fn command_exists(name: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| dir.join(name).is_file())
}

fn shell_command(script: &str) -> Command {
    #[cfg(unix)]
    {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script]);
        cmd
    }
    #[cfg(windows)]
    {
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", script]);
        cmd
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_multiframe_single_frame_evdev_release_falls_back_to_still() {
        // Releasing a borderline slow tap before frame 2 falls back to interactive still capture.
        assert!(should_fallback_multiframe_to_still(
            CaptureMode::Auto,
            true,
            1,
            false,
            false
        ));
        // Real multi-frame bursts (>=2 frames) stay multiframe.
        assert!(!should_fallback_multiframe_to_still(
            CaptureMode::Auto,
            true,
            2,
            false,
            false
        ));
        // Explicit `--mode multiframe` or IPC-stopped bursts never silently switch to still.
        assert!(!should_fallback_multiframe_to_still(
            CaptureMode::Multiframe,
            false,
            1,
            false,
            false
        ));
        assert!(!should_fallback_multiframe_to_still(
            CaptureMode::Auto,
            true,
            1,
            true,
            false
        ));
        // Button still held (e.g. max_duration cutoff) stays multiframe.
        assert!(!should_fallback_multiframe_to_still(
            CaptureMode::Auto,
            true,
            1,
            false,
            true
        ));
    }

    #[test]
    fn sysfs_bitmask_detects_mouse_side_and_extra_buttons() {
        // Real Linux 64-bit capability mask advertising BTN_SIDE (0x113) and BTN_EXTRA (0x114).
        // Bit 275 = word 4, bit 19; bit 276 = word 4, bit 20.
        let mask = format!("{:x} 0 0 0 0", (1u64 << 19) | (1u64 << 20));
        assert!(sysfs_bitmask_has_bit(&mask, 0x113));
        assert!(sysfs_bitmask_has_bit(&mask, 0x114));
        assert!(!sysfs_bitmask_has_bit(&mask, 0x115));
    }

    #[test]
    fn evenly_spaced_subsampling_keeps_endpoints_and_order() {
        let frames: Vec<usize> = (0..15).collect();
        let sampled = select_evenly_spaced(frames, 6);
        assert_eq!(sampled.len(), 6);
        assert_eq!(sampled.first(), Some(&0));
        assert_eq!(sampled.last(), Some(&14));
        assert!(sampled.windows(2).all(|w| w[0] < w[1]));

        assert_eq!(select_evenly_spaced(vec![1, 2, 3], 8), vec![1, 2, 3]);
    }

    #[test]
    fn dms_json_parser_handles_success_and_cancel() {
        let ok = r#"{"status":"success","path":"/mnt/chonk/Screenshots/shot.png","width":1920}"#;
        assert_eq!(
            parse_dms_json_output(ok),
            Some(Some(PathBuf::from("/mnt/chonk/Screenshots/shot.png")))
        );
        assert_eq!(
            parse_dms_json_output(r#"{"status":"cancelled"}"#),
            Some(None)
        );
        assert_eq!(parse_dms_json_output("plain text"), None);
    }

    fn mock_candidate(
        workspace: &str,
        parent: Option<Uuid>,
        viewers: Option<usize>,
        last_focus_at: Option<DateTime<Utc>>,
        activity_at: Option<DateTime<Utc>>,
    ) -> LiveSessionCandidate {
        LiveSessionCandidate {
            session_id: Uuid::new_v4(),
            parent_session_id: parent,
            workspace_name: Some(workspace.to_string()),
            cwd: Some(PathBuf::from(format!("/home/shulgin/{workspace}"))),
            title: Some(format!("{workspace} session")),
            status: Some(SessionStatus::Ready),
            pending_approval: false,
            latest_prompt: None,
            latest_response: None,
            attached_viewers: viewers,
            last_focus_at,
            activity_at,
            socket_path: PathBuf::from("/tmp/test.sock"),
        }
    }

    #[test]
    fn target_ranking_prefers_human_focused_session_over_busy_background_stream() {
        let now = Utc::now();
        let child = mock_candidate(
            "abundance",
            Some(Uuid::new_v4()),
            Some(1),
            Some(now),
            Some(now),
        );
        let detached = mock_candidate("abundance", None, Some(0), Some(now), Some(now));
        let busy_background = mock_candidate(
            "abundance",
            None,
            Some(1),
            Some(now - chrono::Duration::minutes(5)),
            Some(now), // actively streaming output right now
        );
        let human_focused = mock_candidate(
            "abundance",
            None,
            Some(1),
            Some(now - chrono::Duration::seconds(10)), // user just clicked/focused here
            Some(now - chrono::Duration::minutes(2)),
        );
        let other_workspace = mock_candidate("agent", None, Some(1), Some(now), Some(now));

        let expected_first = human_focused.session_id;
        let expected_second = busy_background.session_id;
        let ranked = rank_target_candidates(
            vec![
                child,
                detached,
                busy_background,
                human_focused,
                other_workspace,
            ],
            Some("abundance"),
        )
        .expect("ranked abundance sessions");

        assert_eq!(ranked.len(), 3);
        assert_eq!(ranked[0].session_id, expected_first);
        assert_eq!(ranked[1].session_id, expected_second);
    }

    #[test]
    fn multiframe_prompt_emits_per_frame_state_only_when_it_changes() {
        let frames = vec![
            CapturedFrame {
                path: PathBuf::from("/tmp/frame-001.jpg"),
                elapsed_ms: 0,
                context_snapshot: Some(r#"{"pos":[1,2,3],"fps":120}"#.to_string()),
            },
            CapturedFrame {
                path: PathBuf::from("/tmp/frame-002.jpg"),
                elapsed_ms: 250,
                context_snapshot: Some(r#"{"pos":[2,2,3],"fps":42}"#.to_string()),
            },
        ];
        let prompt = build_capture_prompt(
            "shadow flickers on strafe",
            true,
            4,
            500,
            &frames,
            Some(&WindowInfo {
                app_id: Some("ab-engine".to_string()),
                title: Some("Abundance".to_string()),
            }),
            Some(Path::new(
                "/home/shulgin/abundance/.borg/capture-context.json",
            )),
            None,
        );
        assert!(prompt.starts_with("shadow flickers on strafe\n\n[Capture context]"));
        assert!(prompt.contains("2 of 4 captured frames evenly sampled over 0.50s"));
        assert!(prompt.contains("1. +0.00s (frame-001.jpg) — {\"pos\":[1,2,3],\"fps\":120}"));
        assert!(prompt.contains("2. +0.25s (frame-002.jpg) — {\"pos\":[2,2,3],\"fps\":42}"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn control_socket_routes_toggle_by_phase_without_cancelling_in_flight_send() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (_guard, phase, mut signals) = start_control_server(dir.path()).expect("server");
        let sock = dir.path().join("control.sock");

        set_phase(&phase, CapturePhase::CapturingMultiframe);
        let resp = try_send_control_at(&sock, "toggle")
            .await
            .expect("toggle mf");
        assert_eq!(resp.action, "stopping_multiframe");
        assert!(*signals.stop_multiframe.borrow());

        set_phase(&phase, CapturePhase::Recording);
        let resp = try_send_control_at(&sock, "toggle")
            .await
            .expect("toggle rec");
        assert_eq!(resp.action, "stopping_dictation");
        assert!(signals.stop_dictation.try_recv().is_ok());

        set_phase(&phase, CapturePhase::Transcribing);
        let resp = try_send_control_at(&sock, "toggle")
            .await
            .expect("toggle busy");
        assert_eq!(resp.action, "busy");
        assert!(!*signals.cancel.borrow());

        set_phase(&phase, CapturePhase::CapturingStill);
        let resp = try_send_control_at(&sock, "toggle")
            .await
            .expect("toggle still");
        assert_eq!(resp.action, "cancelling_still");
        assert!(*signals.cancel.borrow());
    }
}
