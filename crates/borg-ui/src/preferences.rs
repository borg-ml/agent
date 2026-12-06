pub use borg_view::policy::{DiffExpansionPolicy, ResponseStreaming};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::localization::UiLanguage;

const DEFAULT_REFRESH_RATE_FPS: u16 = 60;
/// Streaming text is the one frame rate a low setting is visible in as lag,
/// so it carries its own preference instead of borrowing the idle rate.
const DEFAULT_STREAMING_REFRESH_RATE_FPS: u16 = 120;
pub const DEFAULT_RECENT_DIRECTORY_LIMIT: u16 = 5;
pub const MAX_RECENT_DIRECTORY_LIMIT: u16 = 20;
const MIN_REFRESH_RATE_FPS: u16 = 15;
const MAX_REFRESH_RATE_FPS: u16 = 240;
const MAX_TRANSCRIPT_LABEL_CHARS: usize = 32;
const HEX_COLOR_LENGTH: usize = 7;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[derive(Default)]
pub struct EditorPreferences {
    pub transcript: TranscriptPreferences,
    pub interaction: InteractionPreferences,
    pub presentation: PresentationPreferences,
    pub layout: LayoutPreferences,
    pub models: ModelPreferences,
    pub capture: CapturePreferences,
}

pub const MIN_CAPTURE_HOLD_MS: u16 = 100;
pub const MAX_CAPTURE_HOLD_MS: u16 = 2000;
pub const MIN_CAPTURE_MULTIFRAME_FPS: u8 = 1;
pub const MAX_CAPTURE_MULTIFRAME_FPS: u8 = 10;
pub const MIN_CAPTURE_MULTIFRAME_FRAMES: u8 = 2;
pub const MAX_CAPTURE_MULTIFRAME_FRAMES: u8 = 16;
pub const MIN_CAPTURE_MULTIFRAME_DURATION_SECS: u8 = 1;
pub const MAX_CAPTURE_MULTIFRAME_DURATION_SECS: u8 = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CaptureMode {
    #[default]
    Auto,
    Still,
    Multiframe,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CaptureHoldButton {
    #[default]
    Forward,
    Back,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CaptureMultiframeTarget {
    #[default]
    Full,
    Window,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CaptureScrollSwitch {
    /// Scroll wheel anywhere while recording cycles between open matching sessions
    /// (Wayland HUD hover takes priority so it never double-steps).
    #[default]
    Global,
    /// Only scrolling while hovering over the recording HUD switches target sessions.
    HudOnly,
    /// Disable mouse-wheel target switching during recording.
    Off,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CapturePreferences {
    /// Target workspace name or path (e.g. "abundance"); `None` uses the most
    /// recently active live local Borg session.
    pub target_workspace: Option<String>,
    /// Pin delivery to an explicit session UUID (overrides `target_workspace`).
    pub target_session: Option<String>,
    /// Directory where captured screenshots and bursts are saved.
    pub screenshot_dir: Option<String>,
    /// Optional custom still-screenshot command template (`{dir}` / `{output}`).
    pub screenshot_command: Option<String>,
    /// Default capture mode (`auto`, `still`, `multiframe`).
    pub mode: CaptureMode,
    /// Mouse side button monitored for tap-vs-hold detection on Linux (`forward`, `back`, `none`).
    pub hold_button: CaptureHoldButton,
    /// Hold duration in milliseconds before switching from still screenshot to multi-frame capture.
    pub hold_threshold_ms: u16,
    /// Whether interactive region screenshots require an explicit confirm step (`false` = capture on mouse release).
    pub region_confirm: bool,
    /// Multi-frame capture surface (`full` = focused display, `window` = focused window).
    pub multiframe_target: CaptureMultiframeTarget,
    /// Capture cadence in frames per second while holding for multi-frame capture (1–10).
    pub multiframe_fps: u8,
    /// Maximum frames attached to one prompt (2–16); longer bursts are evenly subsampled.
    pub multiframe_max_frames: u8,
    /// Safety cap on multi-frame capture duration in seconds (1–30).
    pub multiframe_max_duration_secs: u8,
    /// Start Borg's local GPU dictation right after capturing.
    pub dictation: bool,
    /// Prompt delivery mode (`steer` or `queue`); `None` follows `interaction.active_messages`.
    pub delivery: Option<ActiveMessageBehavior>,
    /// Play subtle audio cues when capture starts, stops, or sends.
    pub sounds: bool,
    /// Show desktop notifications for capture status (also used as fallback when HUD is unavailable).
    pub notifications: bool,
    /// Show the floating native Wayland recording HUD with live preview and session switcher.
    pub hud: bool,
    /// Mouse-wheel target switching behavior while recording with multiple open sessions.
    pub scroll_switch: CaptureScrollSwitch,
    /// Optional shell command whose stdout is attached as structured capture context.
    pub context_command: Option<String>,
    /// Optional live JSON/text state file attached as capture context (also sampled per frame in multi-frame mode).
    pub context_file: Option<String>,
    /// Maximum age in seconds for `context_file` before it is ignored as stale (0 disables age filtering).
    pub context_max_age_secs: u16,
}

impl Default for CapturePreferences {
    fn default() -> Self {
        Self {
            target_workspace: None,
            target_session: None,
            screenshot_dir: None,
            screenshot_command: None,
            mode: CaptureMode::Auto,
            hold_button: CaptureHoldButton::Forward,
            hold_threshold_ms: 260,
            region_confirm: true,
            multiframe_target: CaptureMultiframeTarget::Full,
            multiframe_fps: 4,
            multiframe_max_frames: 8,
            multiframe_max_duration_secs: 10,
            dictation: true,
            delivery: None,
            sounds: true,
            notifications: true,
            hud: true,
            scroll_switch: CaptureScrollSwitch::Global,
            context_command: None,
            context_file: None,
            context_max_age_secs: 15,
        }
    }
}

/// Model choices a user marked as theirs. Pins are per machine rather than per
/// session: the picker shows them first in every session on this host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[derive(Default)]
pub struct ModelPreferences {
    /// Picker values (`model` or `provider/model`) in the order they were
    /// pinned.
    pub pinned: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LayoutPreferences {
    pub horizontal_margin: u16,
    pub composer_max_height: u16,
    pub show_footer: bool,
    pub recent_directory_limit: u16,
}

impl Default for LayoutPreferences {
    fn default() -> Self {
        Self {
            horizontal_margin: 0,
            composer_max_height: 8,
            show_footer: true,
            recent_directory_limit: DEFAULT_RECENT_DIRECTORY_LIMIT,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TranscriptPreferences {
    pub user_label: String,
    pub assistant_label: String,
    pub user_label_color: String,
    pub user_message_color: String,
    pub assistant_label_color: String,
    pub assistant_message_color: String,
}

impl Default for TranscriptPreferences {
    fn default() -> Self {
        Self {
            user_label: "user".to_string(),
            assistant_label: "borg".to_string(),
            user_label_color: "#4aa3ff".to_string(),
            user_message_color: "#c6e4ff".to_string(),
            assistant_label_color: "#ff8e24".to_string(),
            assistant_message_color: "#ffffff".to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActiveMessageBehavior {
    Steer,
    Queue,
}

/// Where the one-time admin authorization for lid-closed wakefulness stands.
/// macOS needs root to veto lid-close sleep, so Borg asks once (Touch ID or
/// password) and remembers a refusal instead of nagging on every launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LidSleepSetup {
    /// Never asked; prompt the first time the setting would take effect.
    Ask,
    /// The user approved and the helper rule was installed.
    Authorized,
    /// The user refused; fall back to idle-sleep prevention silently.
    Declined,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletionAlertPolicy {
    Off,
    Unfocused,
    Always,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IconStyle {
    NerdFont,
    #[serde(alias = "emoji")]
    Unicode,
}

/// How a reply appears while it streams: a finished block at a time, or every
/// token as it arrives.

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComposerCursorStyle {
    #[default]
    Underline,
    Bar,
    Block,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolClickBehavior {
    Fullscreen,
    Inline,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct InteractionPreferences {
    pub active_messages: ActiveMessageBehavior,
    pub prevent_sleep: bool,
    /// Also keep the machine awake when the lid is closed while Borg works.
    /// Only meaningful with `prevent_sleep`; on macOS it needs the one-time
    /// authorization tracked by `lid_sleep_setup`.
    pub prevent_lid_sleep: bool,
    pub lid_sleep_setup: LidSleepSetup,
    pub completion_notifications: CompletionAlertPolicy,
    pub completion_sound: CompletionAlertPolicy,
    /// Copy mouse-selected text to the clipboard when the drag ends.
    pub auto_copy_selection: bool,
    pub key_hints: bool,
    /// Set once the user has completed the enable-dictation flow (which also
    /// grants microphone access). Until then, the dictation key opens that
    /// flow instead of recording.
    pub dictation_enabled: bool,
    /// The model the last interactive session ran on; new sessions start there.
    pub last_model: Option<borg_remote::ModelRoute>,
    /// Independent model and reasoning effort for footer commit messages.
    pub commit_message_model: Option<String>,
    /// Which new threads get a model-written title.
    pub thread_titles: borg_remote::ThreadTitleScope,
    /// Independent model and reasoning effort for thread titles.
    pub title_model: Option<String>,
}

/// A background helper with its own model and reasoning effort.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelperKind {
    Commit,
    Title,
}

impl HelperKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Commit => "Commit message model",
            Self::Title => "Thread title model",
        }
    }
}

impl InteractionPreferences {
    /// The saved `MODEL@EFFORT` route for `kind`.
    pub fn helper_model_mut(&mut self, kind: HelperKind) -> &mut Option<String> {
        match kind {
            HelperKind::Commit => &mut self.commit_message_model,
            HelperKind::Title => &mut self.title_model,
        }
    }
}

impl Default for InteractionPreferences {
    fn default() -> Self {
        Self {
            active_messages: ActiveMessageBehavior::Steer,
            prevent_sleep: true,
            prevent_lid_sleep: true,
            lid_sleep_setup: LidSleepSetup::Ask,
            completion_notifications: CompletionAlertPolicy::Unfocused,
            completion_sound: CompletionAlertPolicy::Unfocused,
            auto_copy_selection: true,
            key_hints: true,
            dictation_enabled: false,
            last_model: None,
            commit_message_model: None,
            thread_titles: borg_remote::ThreadTitleScope::SameProvider,
            title_model: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PresentationPreferences {
    pub ui_language: UiLanguage,
    pub refresh_rate_fps: u16,
    /// Frame rate used while tokens stream in, independent of
    /// [`Self::refresh_rate_fps`].
    pub streaming_refresh_rate_fps: u16,
    pub diff_expansion: Option<DiffExpansionPolicy>,
    /// Legacy compatibility for editor.toml files written before diff_expansion.
    pub auto_expand_edits: bool,
    pub auto_expand_tools: bool,
    pub auto_expand_thinking: bool,
    pub tool_click_behavior: ToolClickBehavior,
    pub response_streaming: ResponseStreaming,
    pub action_descriptors: bool,
    pub running_sweeps: bool,
    pub composer_cursor_style: ComposerCursorStyle,
    /// Let tool and action rows wrap onto more lines; off keeps each row on one line.
    pub wrap_action_rows: bool,
    pub show_action_done_at: bool,
    #[serde(alias = "dictation_icon")]
    pub icons: Option<IconStyle>,
    /// Selected managed dictation model id (e.g. "parakeet-v2"); `None` uses
    /// the built-in default.
    pub dictation_model: Option<String>,
    /// Selected dictation inference accelerator id (e.g. "auto", "nvidia",
    /// "vulkan"); `None` uses the per-platform default.
    pub dictation_accelerator: Option<String>,
}

impl Default for PresentationPreferences {
    fn default() -> Self {
        Self {
            ui_language: UiLanguage::Auto,
            refresh_rate_fps: DEFAULT_REFRESH_RATE_FPS,
            streaming_refresh_rate_fps: DEFAULT_STREAMING_REFRESH_RATE_FPS,
            diff_expansion: None,
            auto_expand_edits: true,
            auto_expand_tools: false,
            auto_expand_thinking: false,
            tool_click_behavior: ToolClickBehavior::Fullscreen,
            response_streaming: ResponseStreaming::Token,
            action_descriptors: true,
            running_sweeps: true,
            composer_cursor_style: ComposerCursorStyle::Underline,
            wrap_action_rows: false,
            show_action_done_at: false,
            icons: None,
            dictation_model: None,
            dictation_accelerator: None,
        }
    }
}

impl PresentationPreferences {
    pub fn effective_diff_expansion(&self) -> DiffExpansionPolicy {
        self.diff_expansion.unwrap_or(if self.auto_expand_edits {
            DiffExpansionPolicy::Expanded
        } else {
            DiffExpansionPolicy::Collapsed
        })
    }
}

impl EditorPreferences {
    pub fn load() -> Result<Self> {
        Self::load_from(&default_path()?)
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let source = fs::read_to_string(path)
            .with_context(|| format!("failed to read editor preferences {}", path.display()))?;
        // A newer Borg may already have written keys this build does not
        // know. Refusing to start over them would strand the user on every
        // downgrade or side-by-side install, so they are reported and kept.
        let (preferences, unknown_keys) = from_toml_str_lenient::<Self>(&source)
            .with_context(|| format!("invalid editor preferences {}", path.display()))?;
        if unknown_keys_changed(path, &unknown_keys) {
            tracing::warn!(
                path = %path.display(),
                keys = %unknown_keys.join(", "),
                "editor preferences contain keys this Borg build does not understand; they are kept but have no effect"
            );
        }
        preferences
            .validate()
            .with_context(|| format!("invalid editor preferences {}", path.display()))?;
        Ok(preferences)
    }

    pub fn save(&self) -> Result<()> {
        self.save_to(&default_path()?)
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        self.validate()
            .context("refusing to save invalid editor preferences")?;
        let parent = path
            .parent()
            .context("editor preferences path has no parent directory")?;
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
        let toml::Value::Table(mut document) =
            toml::Value::try_from(self).context("failed to encode editor preferences")?
        else {
            anyhow::bail!("editor preferences did not encode as a TOML table");
        };
        // Keys written by a newer Borg survive a save from this build, so a
        // downgrade or a side-by-side install never erases settings the user
        // has already made.
        if let Ok(existing_source) = fs::read_to_string(path)
            && let Ok((_, unknown_keys)) = from_toml_str_lenient::<Self>(&existing_source)
            && let Ok(existing) = existing_source.parse::<toml::Table>()
        {
            for key_path in unknown_keys {
                copy_toml_path(&existing, &mut document, &key_path);
            }
        }
        let source =
            toml::to_string_pretty(&document).context("failed to encode editor preferences")?;
        let mut temporary = tempfile::NamedTempFile::new_in(parent)
            .with_context(|| format!("failed to create temporary file in {}", parent.display()))?;
        temporary
            .write_all(source.as_bytes())
            .context("failed to write editor preferences")?;
        temporary
            .as_file()
            .sync_all()
            .context("failed to sync editor preferences")?;
        temporary
            .persist(path)
            .map_err(|error| error.error)
            .with_context(|| format!("failed to replace editor preferences {}", path.display()))?;
        Ok(())
    }

    /// Save only fields changed by this frontend, preserving other open sessions.
    pub fn save_changes(&self, previous: &Self) -> Result<()> {
        self.save_changes_to(previous, &default_path()?)
    }

    pub fn save_changes_to(&self, previous: &Self, path: &Path) -> Result<()> {
        let parent = path.parent().context("preferences path has no parent")?;
        fs::create_dir_all(parent)?;
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path.with_extension("lock"))?;
        lock.lock().context("lock editor preferences")?;
        let before = toml::Value::try_from(previous)?;
        let after = toml::Value::try_from(self)?;
        let mut current = toml::Value::try_from(Self::load_from(path)?)?;
        merge_preference_changes(&mut current, &before, &after);
        let mut merged: Self = current.try_into()?;
        // A model route is one choice. Merged field by field, another
        // session's provider could be kept beside this session's model.
        if self.interaction.last_model != previous.interaction.last_model {
            merged.interaction.last_model = self.interaction.last_model.clone();
        }
        merged.save_to(path)
    }

    pub fn validate(&self) -> Result<()> {
        validate_label("user", &self.transcript.user_label)?;
        validate_label("assistant", &self.transcript.assistant_label)?;
        for (name, color) in [
            ("user label", &self.transcript.user_label_color),
            ("user message", &self.transcript.user_message_color),
            ("assistant label", &self.transcript.assistant_label_color),
            (
                "assistant message",
                &self.transcript.assistant_message_color,
            ),
        ] {
            parse_hex_color(color)
                .with_context(|| format!("{name} colour must use #RRGGBB notation"))?;
        }
        anyhow::ensure!(
            (MIN_REFRESH_RATE_FPS..=MAX_REFRESH_RATE_FPS)
                .contains(&self.presentation.refresh_rate_fps),
            "refresh rate must be between {MIN_REFRESH_RATE_FPS} and {MAX_REFRESH_RATE_FPS} FPS"
        );
        anyhow::ensure!(
            (MIN_REFRESH_RATE_FPS..=MAX_REFRESH_RATE_FPS)
                .contains(&self.presentation.streaming_refresh_rate_fps),
            "streaming refresh rate must be between {MIN_REFRESH_RATE_FPS} and {MAX_REFRESH_RATE_FPS} FPS"
        );
        anyhow::ensure!(
            self.models.pinned.len() <= 64,
            "at most 64 models can be pinned"
        );
        for model in &self.models.pinned {
            anyhow::ensure!(
                !model.trim().is_empty() && model.trim() == model,
                "a pinned model id cannot be empty or padded"
            );
        }
        anyhow::ensure!(
            (MIN_CAPTURE_HOLD_MS..=MAX_CAPTURE_HOLD_MS).contains(&self.capture.hold_threshold_ms),
            "capture hold threshold must be between {MIN_CAPTURE_HOLD_MS} and {MAX_CAPTURE_HOLD_MS} ms"
        );
        anyhow::ensure!(
            (MIN_CAPTURE_MULTIFRAME_FPS..=MAX_CAPTURE_MULTIFRAME_FPS)
                .contains(&self.capture.multiframe_fps),
            "capture multiframe FPS must be between {MIN_CAPTURE_MULTIFRAME_FPS} and {MAX_CAPTURE_MULTIFRAME_FPS}"
        );
        anyhow::ensure!(
            (MIN_CAPTURE_MULTIFRAME_FRAMES..=MAX_CAPTURE_MULTIFRAME_FRAMES)
                .contains(&self.capture.multiframe_max_frames),
            "capture multiframe max frames must be between {MIN_CAPTURE_MULTIFRAME_FRAMES} and {MAX_CAPTURE_MULTIFRAME_FRAMES}"
        );
        anyhow::ensure!(
            (MIN_CAPTURE_MULTIFRAME_DURATION_SECS..=MAX_CAPTURE_MULTIFRAME_DURATION_SECS)
                .contains(&self.capture.multiframe_max_duration_secs),
            "capture multiframe duration must be between {MIN_CAPTURE_MULTIFRAME_DURATION_SECS} and {MAX_CAPTURE_MULTIFRAME_DURATION_SECS} seconds"
        );
        anyhow::ensure!(
            self.layout.horizontal_margin <= 40,
            "horizontal margin must be at most 40 cells"
        );
        anyhow::ensure!(
            (3..=30).contains(&self.layout.composer_max_height),
            "composer maximum height must be between 3 and 30 rows"
        );
        anyhow::ensure!(
            self.layout.recent_directory_limit <= MAX_RECENT_DIRECTORY_LIMIT,
            "recent directory limit must be at most {MAX_RECENT_DIRECTORY_LIMIT}"
        );
        Ok(())
    }
}

fn merge_preference_changes(current: &mut toml::Value, before: &toml::Value, after: &toml::Value) {
    if before == after {
        return;
    }
    if let (Some(current), Some(before), Some(after)) =
        (current.as_table_mut(), before.as_table(), after.as_table())
    {
        for (key, value) in after {
            match (before.get(key), current.get_mut(key)) {
                (Some(old), Some(stored)) => merge_preference_changes(stored, old, value),
                (old, _) if old != Some(value) => {
                    current.insert(key.clone(), value.clone());
                }
                _ => {}
            }
        }
        for key in before.keys().filter(|key| !after.contains_key(*key)) {
            current.remove(key);
        }
    } else {
        *current = after.clone();
    }
}

/// Deserialize `T` and report the dotted paths of every key `T` ignored.
///
/// Config structs accept unknown keys so that a file written by a newer Borg
/// still loads in an older one; callers decide whether the unknown paths are
/// a warning (user files) or an error (extension manifests).
pub fn deserialize_lenient<'de, T, D>(
    deserializer: D,
) -> std::result::Result<(T, Vec<String>), D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    let mut unknown_keys = Vec::new();
    let value = serde_ignored::deserialize(deserializer, |path| {
        unknown_keys.push(path.to_string());
    })?;
    Ok((value, unknown_keys))
}

/// Parse a TOML document leniently; see [`deserialize_lenient`].
/// Whether `keys` differ from the unknown keys last reported for `path`.
///
/// Configuration is reloaded on every file-change poll, so warning on each
/// load wrote the same line several times a second for as long as Borg ran.
pub fn unknown_keys_changed(path: &Path, keys: &[String]) -> bool {
    static REPORTED: std::sync::Mutex<Vec<(PathBuf, Vec<String>)>> =
        std::sync::Mutex::new(Vec::new());
    let mut reported = REPORTED.lock().unwrap_or_else(|poison| poison.into_inner());
    match reported.iter_mut().find(|(seen, _)| seen == path) {
        Some((_, previous)) if previous.as_slice() == keys => false,
        Some((_, previous)) => {
            *previous = keys.to_vec();
            !keys.is_empty()
        }
        None => {
            reported.push((path.to_path_buf(), keys.to_vec()));
            !keys.is_empty()
        }
    }
}

pub fn from_toml_str_lenient<T: DeserializeOwned>(
    source: &str,
) -> std::result::Result<(T, Vec<String>), toml::de::Error> {
    deserialize_lenient(toml::Deserializer::parse(source)?)
}

/// Copy the value at a dotted `key_path` from `source` into `target`,
/// creating intermediate tables. Paths that address array elements are
/// skipped; preferences never nest tables inside arrays.
fn copy_toml_path(source: &toml::Table, target: &mut toml::Table, key_path: &str) {
    if key_path.contains('[') {
        return;
    }
    let mut segments = key_path.split('.').peekable();
    let mut source_table = source;
    let mut target_table = target;
    while let Some(segment) = segments.next() {
        let Some(value) = source_table.get(segment) else {
            return;
        };
        if segments.peek().is_none() {
            target_table.insert(segment.to_string(), value.clone());
            return;
        }
        let Some(next_source) = value.as_table() else {
            return;
        };
        source_table = next_source;
        let entry = target_table
            .entry(segment.to_string())
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        if !entry.is_table() {
            *entry = toml::Value::Table(toml::Table::new());
        }
        let Some(next_target) = entry.as_table_mut() else {
            return;
        };
        target_table = next_target;
    }
}

pub fn parse_hex_color(value: &str) -> Result<(u8, u8, u8)> {
    anyhow::ensure!(
        value.len() == HEX_COLOR_LENGTH && value.starts_with('#'),
        "expected #RRGGBB"
    );
    let red = u8::from_str_radix(&value[1..3], 16).context("invalid red channel")?;
    let green = u8::from_str_radix(&value[3..5], 16).context("invalid green channel")?;
    let blue = u8::from_str_radix(&value[5..7], 16).context("invalid blue channel")?;
    Ok((red, green, blue))
}

pub fn default_path() -> Result<PathBuf> {
    let root = config_root(
        std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
        std::env::var_os("HOME").map(PathBuf::from),
        platform_config_dir(),
    )
    .context("unable to determine a config directory for editor preferences")?;
    Ok(root.join("borg").join("editor.toml"))
}

#[cfg(any(unix, windows))]
fn platform_config_dir() -> Option<PathBuf> {
    dirs::config_dir()
}

#[cfg(not(any(unix, windows)))]
fn platform_config_dir() -> Option<PathBuf> {
    None
}

fn config_root(
    xdg_config_home: Option<PathBuf>,
    home: Option<PathBuf>,
    platform_config_dir: Option<PathBuf>,
) -> Option<PathBuf> {
    xdg_config_home
        .or_else(|| home.map(|home| home.join(".config")))
        .or(platform_config_dir)
}

fn validate_label(kind: &str, value: &str) -> Result<()> {
    anyhow::ensure!(!value.is_empty(), "{kind} transcript label cannot be empty");
    anyhow::ensure!(
        value.trim() == value,
        "{kind} transcript label cannot start or end with whitespace"
    );
    anyhow::ensure!(
        value.chars().count() <= MAX_TRANSCRIPT_LABEL_CHARS,
        "{kind} transcript label cannot exceed {MAX_TRANSCRIPT_LABEL_CHARS} characters"
    );
    anyhow::ensure!(
        !value.chars().any(char::is_control),
        "{kind} transcript label cannot contain control characters"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Pins outlive the session that set them and survive an older build
    // writing the same file, so a pin is not lost by opening another window.
    #[test]
    fn pinned_models_round_trip_and_older_writers_keep_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("editor.toml");
        let mut preferences = EditorPreferences::default();
        preferences.models.pinned = vec!["claude-opus-5-5@max".to_string()];
        preferences.save_to(&path).unwrap();
        assert_eq!(
            EditorPreferences::load_from(&path).unwrap().models.pinned,
            ["claude-opus-5-5@max"]
        );

        // A build that predates the section writes the rest of the file.
        let older = "\n[presentation]\nui_language = \"english\"\n";
        std::fs::write(&path, older).unwrap();
        let loaded = EditorPreferences::load_from(&path).unwrap();
        assert!(loaded.models.pinned.is_empty());

        let mut rejected = EditorPreferences::default();
        rejected.models.pinned = vec!["   ".to_string()];
        assert!(rejected.save_to(&dir.path().join("bad.toml")).is_err());
    }

    #[test]
    fn new_editor_streams_partial_replies_by_default() {
        assert_eq!(ResponseStreaming::default(), ResponseStreaming::Token);
        assert_eq!(
            EditorPreferences::default().presentation.response_streaming,
            ResponseStreaming::Token
        );
        let empty: EditorPreferences = toml::from_str("").unwrap();
        assert_eq!(
            empty.presentation.response_streaming,
            ResponseStreaming::Token
        );
    }

    #[test]
    fn stale_sessions_preserve_dictation_and_newer_build_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("editor.toml");
        let original = EditorPreferences::default();
        original.save_to(&path).unwrap();
        let mut dictation = original.clone();
        dictation.interaction.dictation_enabled = true;
        dictation.presentation.dictation_model = Some("parakeet-v3".into());
        dictation.presentation.dictation_accelerator = Some("nvidia".into());
        dictation.save_changes_to(&original, &path).unwrap();
        let mut source = fs::read_to_string(&path).unwrap();
        source.push_str(
            "
[future]
keep = true
",
        );
        fs::write(&path, source).unwrap();
        let mut stale = original.clone();
        stale.layout.horizontal_margin = 4;
        stale.save_changes_to(&original, &path).unwrap();
        let saved = EditorPreferences::load_from(&path).unwrap();
        assert!(saved.interaction.dictation_enabled);
        assert_eq!(
            saved.presentation.dictation_model.as_deref(),
            Some("parakeet-v3")
        );
        assert_eq!(
            saved.presentation.dictation_accelerator.as_deref(),
            Some("nvidia")
        );
        assert_eq!(saved.layout.horizontal_margin, 4);
        assert!(fs::read_to_string(&path).unwrap().contains("keep = true"));
        stale.save_changes_to(&stale, &path).unwrap();
        assert_eq!(EditorPreferences::load_from(&path).unwrap(), saved);
    }

    #[test]
    fn concurrent_model_saves_never_mix_route_fields() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("editor.toml");
        let route = |provider, model: &str, effort: Option<&str>| {
            Some(borg_remote::ModelRoute {
                provider,
                model: Some(model.to_string()),
                effort: effort.map(str::to_string),
                allow_api_billing: false,
            })
        };
        let mut original = EditorPreferences::default();
        original.interaction.last_model = route(
            borg_remote::CodingProvider::OpenCode,
            "opencode-go/deepseek-v4.1",
            None,
        );
        original.save_to(&path).unwrap();
        let mut claude = original.clone();
        claude.interaction.last_model = route(
            borg_remote::CodingProvider::Claude,
            "claude-opus-5-5",
            Some("high"),
        );
        claude.save_changes_to(&original, &path).unwrap();
        // Another session switches models within OpenCode, so its provider
        // field is unchanged.
        let mut opencode = original.clone();
        opencode.interaction.last_model = route(
            borg_remote::CodingProvider::OpenCode,
            "opencode-go/hungerg-free",
            Some("medium"),
        );
        opencode.save_changes_to(&original, &path).unwrap();

        assert_eq!(
            EditorPreferences::load_from(&path)
                .unwrap()
                .interaction
                .last_model,
            opencode.interaction.last_model
        );
    }

    #[test]
    fn round_trip_preserves_label_casing_and_all_preferences() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("borg/editor.toml");
        let preferences = EditorPreferences {
            transcript: TranscriptPreferences {
                user_label: "shulgin".to_string(),
                assistant_label: "cLaNkEr".to_string(),
                user_label_color: "#ff70b7".to_string(),
                user_message_color: "#ffc0df".to_string(),
                assistant_label_color: "#89ddff".to_string(),
                assistant_message_color: "#e6edf3".to_string(),
            },
            interaction: InteractionPreferences {
                active_messages: ActiveMessageBehavior::Queue,
                prevent_sleep: false,
                prevent_lid_sleep: false,
                lid_sleep_setup: LidSleepSetup::Declined,
                completion_notifications: CompletionAlertPolicy::Always,
                completion_sound: CompletionAlertPolicy::Off,
                auto_copy_selection: false,
                key_hints: false,
                dictation_enabled: true,
                commit_message_model: Some("gpt-6-luna@low".to_string()),
                thread_titles: borg_remote::ThreadTitleScope::AllProviders,
                title_model: Some("claude-haiku-5-5@low".to_string()),
                last_model: Some(borg_remote::ModelRoute {
                    provider: borg_remote::CodingProvider::Codex,
                    model: Some("gpt-6-sol".to_string()),
                    effort: Some("high".to_string()),
                    allow_api_billing: false,
                }),
            },
            presentation: PresentationPreferences {
                ui_language: UiLanguage::SimplifiedChinese,
                refresh_rate_fps: 144,
                streaming_refresh_rate_fps: 144,
                diff_expansion: Some(DiffExpansionPolicy::UntilNextAction),
                auto_expand_edits: false,
                auto_expand_tools: true,
                auto_expand_thinking: false,
                tool_click_behavior: ToolClickBehavior::Inline,
                response_streaming: ResponseStreaming::Token,
                action_descriptors: false,
                running_sweeps: false,
                composer_cursor_style: ComposerCursorStyle::Bar,
                wrap_action_rows: true,
                show_action_done_at: true,
                icons: Some(IconStyle::NerdFont),
                dictation_model: Some("lightweight".to_string()),
                dictation_accelerator: Some("auto".to_string()),
            },
            layout: LayoutPreferences {
                horizontal_margin: 5,
                composer_max_height: 14,
                show_footer: false,
                recent_directory_limit: 9,
            },
            models: ModelPreferences {
                pinned: vec!["claude-opus-5-5@max".to_string()],
            },
            capture: CapturePreferences {
                target_workspace: Some("abundance".to_string()),
                screenshot_dir: Some("/tmp/screens".to_string()),
                multiframe_fps: 5,
                multiframe_max_frames: 6,
                context_file: Some("/tmp/state.json".to_string()),
                ..CapturePreferences::default()
            },
        };

        preferences.save_to(&path).unwrap();

        assert_eq!(EditorPreferences::load_from(&path).unwrap(), preferences);
        let source = fs::read_to_string(path).unwrap();
        assert!(source.contains("assistant_label = \"cLaNkEr\""));
        assert!(source.contains("assistant_message_color = \"#e6edf3\""));
        assert!(source.contains("icons = \"nerd_font\""));
        assert!(source.contains("recent_directory_limit = 9"));
    }

    #[test]
    fn missing_file_uses_current_editor_defaults() {
        let temp = tempfile::tempdir().unwrap();
        let preferences = EditorPreferences::load_from(&temp.path().join("missing.toml")).unwrap();

        assert_eq!(preferences, EditorPreferences::default());
        assert_eq!(
            preferences.presentation.tool_click_behavior,
            ToolClickBehavior::Fullscreen
        );
    }

    #[test]
    fn config_root_falls_back_to_the_platform_config_directory() {
        let platform_config_dir = PathBuf::from("native-config");

        assert_eq!(
            config_root(None, None, Some(platform_config_dir.clone())),
            Some(platform_config_dir)
        );
        assert_eq!(
            config_root(
                Some(PathBuf::from("xdg-config")),
                Some(PathBuf::from("home")),
                Some(PathBuf::from("native-config")),
            ),
            Some(PathBuf::from("xdg-config"))
        );
        assert_eq!(
            config_root(
                None,
                Some(PathBuf::from("home")),
                Some(PathBuf::from("native-config")),
            ),
            Some(PathBuf::from("home").join(".config"))
        );
    }

    #[test]
    fn checked_in_example_matches_the_typed_editor_preferences() {
        let preferences: EditorPreferences =
            toml::from_str(include_str!("../../../configs/editor.example.toml")).unwrap();
        preferences.validate().unwrap();
        assert!(preferences.interaction.auto_copy_selection);
        assert_eq!(
            preferences.interaction.thread_titles,
            borg_remote::ThreadTitleScope::SameProvider
        );
        assert_eq!(
            preferences.interaction.active_messages,
            ActiveMessageBehavior::Steer
        );
    }

    #[test]
    fn validation_protects_terminal_rendering_and_refresh_bounds() {
        let mut preferences = EditorPreferences::default();
        preferences.transcript.user_label = " user".to_string();
        assert!(preferences.validate().is_err());

        preferences.transcript.user_label = "user\nlabel".to_string();
        assert!(preferences.validate().is_err());

        preferences.transcript.user_label = "user".to_string();
        preferences.presentation.refresh_rate_fps = 241;
        assert!(preferences.validate().is_err());

        preferences.presentation.refresh_rate_fps = 165;
        preferences.transcript.user_message_color = "pink".to_string();
        assert!(preferences.validate().is_err());

        preferences.transcript.user_message_color = "#ffffff".to_string();
        preferences.layout.recent_directory_limit = MAX_RECENT_DIRECTORY_LIMIT + 1;
        assert!(preferences.validate().is_err());
    }

    #[test]
    fn partial_files_gain_defaults_without_losing_explicit_values() {
        let preferences: EditorPreferences = toml::from_str(
            r#"
                [transcript]
                user_label = "ShUlGiN"
            "#,
        )
        .unwrap();

        assert_eq!(preferences.transcript.user_label, "ShUlGiN");
        assert_eq!(preferences.transcript.assistant_label, "borg");
        assert_eq!(preferences.transcript.user_message_color, "#c6e4ff");
        assert!(preferences.interaction.prevent_sleep);
        assert!(preferences.interaction.prevent_lid_sleep);
        assert_eq!(preferences.interaction.lid_sleep_setup, LidSleepSetup::Ask);
        assert_eq!(preferences.presentation.refresh_rate_fps, 60);
        assert_eq!(preferences.layout.horizontal_margin, 0);
        assert_eq!(
            preferences.layout.recent_directory_limit,
            DEFAULT_RECENT_DIRECTORY_LIMIT
        );
    }

    #[test]
    fn unknown_keys_are_reported_and_survive_a_save() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("editor.toml");
        fs::write(
            &path,
            "[interaction]\nprevent_sleep = false\nfuture_flag = \"authorized\"\n\n[future_section]\nenabled = true\n",
        )
        .unwrap();
        let (loaded, mut unknown) =
            from_toml_str_lenient::<EditorPreferences>(&fs::read_to_string(&path).unwrap())
                .unwrap();
        assert!(!loaded.interaction.prevent_sleep);
        unknown.sort();
        assert_eq!(unknown, vec!["future_section", "interaction.future_flag"]);

        let mut loaded = EditorPreferences::load_from(&path).unwrap();
        loaded.interaction.prevent_sleep = true;
        loaded.save_to(&path).unwrap();
        let saved = fs::read_to_string(&path)
            .unwrap()
            .parse::<toml::Table>()
            .unwrap();
        assert_eq!(saved["interaction"]["prevent_sleep"].as_bool(), Some(true));
        assert_eq!(
            saved["interaction"]["future_flag"].as_str(),
            Some("authorized")
        );
        assert_eq!(saved["future_section"]["enabled"].as_bool(), Some(true));
        let reloaded = EditorPreferences::load_from(&path).unwrap();
        assert!(reloaded.interaction.prevent_sleep);
    }

    #[test]
    fn diff_expansion_supports_new_policy_and_legacy_boolean() {
        let configured: EditorPreferences =
            toml::from_str("[presentation]\ndiff_expansion = \"until_next_action\"\n").unwrap();
        assert_eq!(
            configured.presentation.effective_diff_expansion(),
            DiffExpansionPolicy::UntilNextAction
        );

        let legacy: EditorPreferences =
            toml::from_str("[presentation]\nauto_expand_edits = false\n").unwrap();
        assert_eq!(
            legacy.presentation.effective_diff_expansion(),
            DiffExpansionPolicy::Collapsed
        );
    }
}
