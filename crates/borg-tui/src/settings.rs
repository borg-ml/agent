//! The fullscreen settings screen: every interactive preference in one place,
//! grouped into a few sections and changed in place with the keyboard or mouse.
//!
//! Rows are rebuilt from live values on every frame, so what the screen shows
//! is what is in force. A change is sent as the same typed [`UiAction`] the
//! slash commands use; the host applies and persists it.

use super::*;
mod logins;
mod models;
mod providers;

pub(crate) use logins::{AccountView, LaneView, SignIn};
use ratatui::Frame;
use ratatui::buffer::Buffer;

const MAX_WIDTH: u16 = 140;
/// Taller windows grow the panel for the rows they hold, up to this.
const MAX_HEIGHT: u16 = 44;
/// Below this the panel cannot show a section and its description at all.
const MIN_HEIGHT: u16 = 12;
/// Everything the panel draws around its body: the blank, title and rule at
/// the top, then the description rule, its two lines, a blank and the keys.
const BODY_CHROME: u16 = 10;
const SIDEBAR_WIDTH: u16 = 18;
/// Choices with more options than this open a list instead of a segment row.
const MAX_SEGMENTS: usize = 4;
/// An optimistic choice is shown until the host confirms it, or this long.
const PENDING_TTL: Duration = Duration::from_secs(3);

const PANEL: Color = Color::Rgb(28, 28, 30);
const ROW_SELECTED: Color = Color::Rgb(36, 36, 40);
const SEGMENT: Color = Color::Rgb(48, 48, 52);
const SEGMENT_HOVER: Color = Color::Rgb(72, 72, 78);
const MUTED: Color = Color::Rgb(128, 128, 134);
const LIST_PANEL: Color = Color::Rgb(40, 40, 44);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SettingsSection {
    Agent,
    Helpers,
    Providers,
    Models,
    Transcript,
    Names,
    Appearance,
    Notifications,
    Capture,
    System,
}

impl SettingsSection {
    pub(crate) const ALL: [Self; 10] = [
        Self::Agent,
        Self::Helpers,
        Self::Providers,
        Self::Models,
        Self::Transcript,
        Self::Names,
        Self::Appearance,
        Self::Notifications,
        Self::Capture,
        Self::System,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Agent => "Agent",
            Self::Helpers => "Helper models",
            Self::Providers => "Providers",
            Self::Models => "Models",
            Self::Transcript => "Transcript",
            Self::Names => "Names & colours",
            Self::Appearance => "Appearance",
            Self::Notifications => "Notifications",
            Self::Capture => "Capture",
            Self::System => "System",
        }
    }

    fn summary(self) -> &'static str {
        match self {
            Self::Agent => "Model, reasoning and how Borg works",
            Self::Helpers => "Models that write commit messages and thread titles",
            Self::Providers => "Logins, API keys, quota and custom endpoints",
            Self::Models => "Pinned models and the fallback chain",
            Self::Transcript => "What the conversation shows",
            Self::Names => "How you and Borg appear in the conversation",
            Self::Appearance => "Language, cursor, icons and motion",
            Self::Notifications => "How Borg tells you it is done",
            Self::Capture => "Screenshot, multi-frame burst, voice note and context hooks",
            Self::System => "Your machine, clipboard and imports",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SettingId {
    ProviderAdd,
    ProviderEntry(usize),
    ProviderBack,
    ProviderId,
    ProviderName,
    ProviderEndpoint,
    ProviderKeyEnv,
    ProviderKey,
    ProviderClearAuth,
    /// A saved custom provider's named key, by position.
    ProviderLogin(usize),
    ProviderLoginName,
    ProviderLoginKey,
    ProviderLoginSave,
    ProviderHeaders,
    ProviderModelAdd,
    ProviderModelEntry(usize),
    ProviderSave,
    ProviderDelete,
    ProviderModelId,
    ProviderModelName,
    ProviderModelContext,
    ProviderModelOutput,
    ProviderModelCache,
    ProviderModelBody,
    ProviderModelVariants,
    ProviderModelSave,
    ProviderModelDelete,

    /// A built-in provider on the overview, by its position in `Lane::ALL`.
    Lane(usize),
    LaneBack,
    LaneAccount(usize, usize),
    LaneRedeemReset(usize, usize),
    LaneStrategy(usize),
    LaneName(usize),
    LaneSignIn(usize),
    LaneReSignIn(usize),
    LaneSaveKey(usize, borg_provider::subscriptions::AccountKind),
    LaneRemoveActive(usize),

    ModelPin(usize),
    FallbackEntry(usize),
    FallbackNew,
    FallbackAdd,

    Model,
    CommitModel,
    CustomCommitModel,
    CommitEffort,
    ThreadTitles,
    TitleModel,
    CustomTitleModel,
    TitleEffort,
    StreamingRefreshRate,
    HorizontalMargin,
    ComposerHeight,
    Footer,
    RecentDirectories,
    Dictation,
    Effort,
    Speed,
    Access,
    ResponseLanguage,
    ActiveMessages,
    Streaming,
    EditDiffs,
    ToolDetails,
    Thinking,
    ToolClick,
    ActionDescriptors,
    WrapActionRows,
    CompletionTimes,
    UiLanguage,
    UserLabel,
    AssistantLabel,
    UserLabelColour,
    UserMessageColour,
    AssistantLabelColour,
    AssistantMessageColour,
    Cursor,
    Icons,
    Animations,
    RefreshRate,
    Notifications,
    Sound,
    KeepAwake,
    AutoCopy,
    KeyHints,
    LanguageServers,
    Import,
    CaptureTargetWorkspace,
    CaptureScreenshotDir,
    CaptureMode,
    CaptureHoldButton,
    CaptureRegionConfirm,
    CaptureMultiframeTarget,
    CaptureMultiframeFps,
    CaptureMultiframeMaxFrames,
    CaptureDictation,
    CaptureSounds,
    CaptureNotifications,
    CaptureHud,
    CaptureScrollSwitch,
    CaptureContextFile,
    CaptureContextCommand,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SettingControl {
    Choice {
        options: Vec<String>,
        selected: Option<usize>,
        disabled: Vec<bool>,
    },
    Text(String),
    Secret(String),
    Colour(String, Color),
    Action(String),
}

#[derive(Clone, Debug)]
pub(crate) struct SettingRow {
    pub(crate) id: SettingId,
    pub(crate) section: SettingsSection,
    pub(crate) label: std::borrow::Cow<'static, str>,
    pub(crate) description: String,
    pub(crate) control: SettingControl,
    pub(crate) enabled: bool,
}

/// Everything the screen displays, read from live state each frame.
#[derive(Clone, Debug)]
pub(crate) struct SettingsValues {
    pub(crate) provider: Option<CodingProvider>,
    pub(crate) model: Option<String>,
    pub(crate) effort: Option<String>,
    pub(crate) fast: bool,
    pub(crate) ultrafast: bool,
    pub(crate) speed_support: borg_remote::SpeedSupport,
    pub(crate) permission_mode: Option<PermissionMode>,
    pub(crate) response_language: Option<ResponseLanguage>,
    pub(crate) steer_active: bool,
    pub(crate) streaming: ResponseStreaming,
    pub(crate) diff_expansion: DiffExpansionPolicy,
    pub(crate) auto_expand_tools: bool,
    pub(crate) auto_expand_thinking: bool,
    pub(crate) tool_click: ToolClickBehavior,
    pub(crate) action_descriptors: bool,
    pub(crate) wrap_action_rows: bool,
    pub(crate) show_done_at: bool,
    pub(crate) ui_language: UiLanguage,
    pub(crate) user_label: String,
    pub(crate) assistant_label: String,
    /// User label, user message, assistant label, assistant message.
    pub(crate) colours: [(String, Color); 4],
    pub(crate) cursor: ComposerCursorStyle,
    pub(crate) icons: IconStyle,
    pub(crate) running_sweeps: bool,
    pub(crate) refresh_fps: u64,
    pub(crate) notifications: CompletionAlertPolicy,
    pub(crate) sound: CompletionAlertPolicy,
    pub(crate) prevent_sleep: bool,
    pub(crate) prevent_lid_sleep: bool,
    pub(crate) auto_copy: bool,
    pub(crate) key_hints: bool,
    pub(crate) thread_titles: ThreadTitleScope,
    pub(crate) commit_model: String,
    pub(crate) title_model: String,
    pub(crate) configured_models: Vec<borg_provider::DynamicModelEntry>,
    pub(crate) custom_providers:
        std::collections::BTreeMap<String, borg_ui::providers::ConfiguredProvider>,
    /// Every built-in provider with its logins and switching policy.
    pub(crate) lanes: Vec<logins::LaneView>,
    /// Models the user pinned, in pin order.
    pub(crate) pinned_models: Vec<String>,
    /// The configured fallback chain, as route specs.
    pub(crate) fallback_chain: Vec<String>,
    /// Whether that chain is a plain list this screen may rewrite.
    pub(crate) fallback_editable: bool,
    pub(crate) streaming_refresh_fps: u64,
    pub(crate) layout: borg_ui::preferences::LayoutPreferences,
    pub(crate) capture: borg_ui::preferences::CapturePreferences,
}

const REFRESH_RATES: [u64; 7] = [30, 60, 90, 120, 144, 165, 240];
const ALERT_OPTIONS: [&str; 3] = ["Off", "When unfocused", "Always"];
const COLOUR_TARGETS: [&str; 4] = [
    "user-label",
    "user-message",
    "assistant-label",
    "assistant-message",
];

fn choice(options: &[&str], selected: Option<usize>) -> SettingControl {
    SettingControl::Choice {
        options: options.iter().map(|option| (*option).to_string()).collect(),
        selected,
        disabled: vec![false; options.len()],
    }
}

fn toggle(on: bool) -> SettingControl {
    choice(&["Off", "On"], Some(usize::from(on)))
}

fn alert_index(policy: CompletionAlertPolicy) -> usize {
    match policy {
        CompletionAlertPolicy::Off => 0,
        CompletionAlertPolicy::Unfocused => 1,
        CompletionAlertPolicy::Always => 2,
    }
}

fn alert_policy(index: usize) -> CompletionAlertPolicy {
    match index {
        0 => CompletionAlertPolicy::Off,
        2 => CompletionAlertPolicy::Always,
        _ => CompletionAlertPolicy::Unfocused,
    }
}

pub(crate) fn setting_rows(values: &SettingsValues) -> Vec<SettingRow> {
    use SettingId as Id;
    use SettingsSection as Section;
    let row = |id, section, label: &'static str, description: &str, control| SettingRow {
        id,
        section,
        label: label.into(),
        description: description.to_string(),
        control,
        enabled: true,
    };
    let model_label = match (&values.model, values.provider) {
        (Some(model), Some(provider)) => format!("{model} · {}", provider.label()),
        (Some(model), None) => model.clone(),
        (None, Some(provider)) => format!("Default · {}", provider.label()),
        (None, None) => "Default".to_string(),
    };
    let efforts = values
        .model
        .as_deref()
        .and_then(|model| borg_provider::gateway_effort_levels(model, &values.configured_models))
        .unwrap_or_else(|| effort_picker_options(values.provider, values.model.as_deref()));
    let effort = if efforts.is_empty() {
        SettingRow {
            enabled: false,
            ..row(
                Id::Effort,
                Section::Agent,
                "Reasoning effort",
                "This model has no adjustable reasoning effort.",
                choice(&["Not adjustable"], Some(0)),
            )
        }
    } else {
        let optional = values.model.as_deref().is_some_and(|model| {
            borg_provider::gateway_effort_is_optional(model, &values.configured_models)
        }) || effort_is_optional(values.provider, values.model.as_deref());
        row(
            Id::Effort,
            Section::Agent,
            "Reasoning effort",
            "How long the model thinks before it answers. Higher is slower and more thorough.",
            SettingControl::Choice {
                selected: values
                    .effort
                    .as_deref()
                    .and_then(|effort| efforts.iter().position(|option| option == effort)),
                disabled: efforts
                    .iter()
                    .map(|option| !optional && option == "none")
                    .collect(),
                options: efforts,
            },
        )
    };
    let speeds = [
        ("Standard", true),
        ("Fast", values.speed_support.fast),
        ("Ultrafast", values.speed_support.ultrafast),
    ]
    .into_iter()
    .filter_map(|(tier, offered)| offered.then_some(tier))
    .collect::<Vec<_>>();
    let speed_now = if values.ultrafast {
        "Ultrafast"
    } else if values.fast {
        "Fast"
    } else {
        "Standard"
    };
    let speed = SettingRow {
        enabled: speeds.len() > 1,
        ..row(
            Id::Speed,
            Section::Agent,
            "Speed",
            if speeds.len() > 1 {
                "Faster tiers answer sooner where the model offers them."
            } else {
                "This model offers no faster tier."
            },
            choice(&speeds, speeds.iter().position(|tier| *tier == speed_now)),
        )
    };
    let languages = ResponseLanguage::ALL.map(ResponseLanguage::name);
    let ui_languages = UiLanguage::ALL.map(|language| ui_text(values.ui_language, language.name()));
    let refresh_labels = REFRESH_RATES.map(|fps| format!("{fps} fps"));
    let nerd_icons = icon_set_preview(IconStyle::NerdFont);
    let unicode_icons = icon_set_preview(IconStyle::Unicode);
    let colour = |index: usize| {
        let (hex, colour) = &values.colours[index];
        SettingControl::Colour(hex.clone(), *colour)
    };
    let mut rows = vec![
        row(
            Id::Model,
            Section::Agent,
            "Model",
            "The model this session uses. Opens the model list.",
            SettingControl::Action(model_label),
        ),
        effort,
        speed,
        row(
            Id::Access,
            Section::Agent,
            "Access",
            "How much Borg may do before it asks you first.",
            choice(
                &["Full access", "Auto approvals", "Manual approvals"],
                values.permission_mode.map(|mode| match mode {
                    PermissionMode::FullAccess => 0,
                    PermissionMode::Auto => 1,
                    PermissionMode::Manual => 2,
                }),
            ),
        ),
        row(
            Id::ResponseLanguage,
            Section::Agent,
            "Reply language",
            "The language Borg replies and drafts in.",
            choice(
                &languages,
                values.response_language.and_then(|current| {
                    ResponseLanguage::ALL
                        .iter()
                        .position(|language| *language == current)
                }),
            ),
        ),
        row(
            Id::ActiveMessages,
            Section::Agent,
            "Messages while working",
            "A message sent while Borg works can redirect it right away, or wait until the turn ends.",
            choice(
                &["Send right away", "Wait until done"],
                Some(usize::from(!values.steer_active)),
            ),
        ),
        row(
            Id::Streaming,
            Section::Transcript,
            "Replies appear",
            "Show replies a paragraph at a time, or word by word as they arrive.",
            choice(
                &["By paragraph", "Word by word"],
                Some(usize::from(values.streaming == ResponseStreaming::Token)),
            ),
        ),
        row(
            Id::EditDiffs,
            Section::Transcript,
            "File edits",
            "How file changes appear. \"Until next action\" keeps the latest edit open until Borg moves on.",
            choice(
                &["Expanded", "Collapsed", "Until next action"],
                Some(match values.diff_expansion {
                    DiffExpansionPolicy::Expanded => 0,
                    DiffExpansionPolicy::Collapsed => 1,
                    DiffExpansionPolicy::UntilNextAction => 2,
                }),
            ),
        ),
        row(
            Id::ToolDetails,
            Section::Transcript,
            "Open tool details",
            "Expand the details of every tool call automatically, not just edits.",
            toggle(values.auto_expand_tools),
        ),
        row(
            Id::Thinking,
            Section::Transcript,
            "Show thinking",
            "Keep the model's reasoning expanded while it streams.",
            toggle(values.auto_expand_thinking),
        ),
        row(
            Id::ToolClick,
            Section::Transcript,
            "Clicking a tool",
            "Open a tool's details fullscreen, or expand them where they are.",
            choice(
                &["Fullscreen", "In place"],
                Some(usize::from(values.tool_click == ToolClickBehavior::Inline)),
            ),
        ),
        row(
            Id::ActionDescriptors,
            Section::Transcript,
            "Action summaries",
            "Show the short line Borg writes before each tool call.",
            toggle(values.action_descriptors),
        ),
        row(
            Id::WrapActionRows,
            Section::Transcript,
            "Wrap long actions",
            "Let long action rows wrap onto more lines instead of being cut off.",
            toggle(values.wrap_action_rows),
        ),
        row(
            Id::CompletionTimes,
            Section::Transcript,
            "Completion times",
            "Show when each group of actions finished.",
            toggle(values.show_done_at),
        ),
        row(
            Id::UiLanguage,
            Section::Appearance,
            "Interface language",
            "The language of menus, hints and labels.",
            choice(
                &ui_languages,
                UiLanguage::ALL
                    .iter()
                    .position(|language| *language == values.ui_language),
            ),
        ),
        row(
            Id::UserLabel,
            Section::Names,
            "Your name",
            "The name shown above your messages.",
            SettingControl::Text(values.user_label.clone()),
        ),
        row(
            Id::AssistantLabel,
            Section::Names,
            "Borg's name",
            "The name shown above Borg's replies.",
            SettingControl::Text(values.assistant_label.clone()),
        ),
        row(
            Id::UserLabelColour,
            Section::Names,
            "Your name colour",
            "Colour of your name. Type a hex colour such as #4aa3ff.",
            colour(0),
        ),
        row(
            Id::UserMessageColour,
            Section::Names,
            "Your message colour",
            "Colour of your message text. Type a hex colour such as #ffffff.",
            colour(1),
        ),
        row(
            Id::AssistantLabelColour,
            Section::Names,
            "Borg's name colour",
            "Colour of Borg's name. Type a hex colour such as #ff8e24.",
            colour(2),
        ),
        row(
            Id::AssistantMessageColour,
            Section::Names,
            "Borg's message colour",
            "Colour of Borg's reply text. Type a hex colour such as #ffffff.",
            colour(3),
        ),
        row(
            Id::Cursor,
            Section::Appearance,
            "Cursor",
            "The shape of the text cursor in the message box.",
            choice(
                &["Underline", "Bar", "Block"],
                Some(match values.cursor {
                    ComposerCursorStyle::Underline => 0,
                    ComposerCursorStyle::Bar => 1,
                    ComposerCursorStyle::Block => 2,
                }),
            ),
        ),
        row(
            Id::Icons,
            Section::Appearance,
            "Icons",
            "Pick the set that draws correctly in your terminal font. Used for the microphone, settings and search icons.",
            choice(
                &[nerd_icons.as_str(), unicode_icons.as_str()],
                Some(usize::from(values.icons == IconStyle::Unicode)),
            ),
        ),
        row(
            Id::Animations,
            Section::Appearance,
            "Animations",
            "Animate the sweep across rows that are still running.",
            toggle(values.running_sweeps),
        ),
        row(
            Id::RefreshRate,
            Section::Appearance,
            "Refresh rate",
            "How often the screen redraws. Match your display for the smoothest scrolling.",
            choice(
                &refresh_labels
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                REFRESH_RATES
                    .iter()
                    .position(|fps| *fps == values.refresh_fps),
            ),
        ),
        row(
            Id::StreamingRefreshRate,
            Section::Appearance,
            "Streaming refresh rate",
            "Independent redraw rate while replies stream.",
            choice(
                &refresh_labels
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                REFRESH_RATES
                    .iter()
                    .position(|fps| *fps == values.streaming_refresh_fps),
            ),
        ),
        row(
            Id::HorizontalMargin,
            Section::Appearance,
            "Horizontal margin",
            "Space on each side of the conversation, in columns.",
            SettingControl::Text(values.layout.horizontal_margin.to_string()),
        ),
        row(
            Id::ComposerHeight,
            Section::Appearance,
            "Message box height",
            "Maximum composer height, in rows (3–30).",
            SettingControl::Text(values.layout.composer_max_height.to_string()),
        ),
        row(
            Id::Footer,
            Section::Appearance,
            "Status footer",
            "Show the bottom status line and working directory.",
            toggle(values.layout.show_footer),
        ),
        row(
            Id::RecentDirectories,
            Section::Appearance,
            "Recent directories",
            "How many recent session directories to show in the /cd picker (0–20).",
            SettingControl::Text(values.layout.recent_directory_limit.to_string()),
        ),
        row(
            Id::Dictation,
            Section::System,
            "Dictation",
            "Choose local speech recognition, accelerator and icons without starting the microphone.",
            SettingControl::Action("Configure…".to_string()),
        ),
        row(
            Id::Notifications,
            Section::Notifications,
            "Desktop notification",
            "Show a desktop notification when Borg finishes a turn.",
            choice(&ALERT_OPTIONS, Some(alert_index(values.notifications))),
        ),
        row(
            Id::Sound,
            Section::Notifications,
            "Sound",
            "Play a sound when Borg finishes a turn.",
            choice(&ALERT_OPTIONS, Some(alert_index(values.sound))),
        ),
        row(
            Id::KeepAwake,
            Section::System,
            "Keep computer awake",
            "Stop the computer from sleeping while Borg is working.",
            choice(
                &["Off", "On", "Even with lid closed"],
                Some(match (values.prevent_sleep, values.prevent_lid_sleep) {
                    (false, _) => 0,
                    (true, false) => 1,
                    (true, true) => 2,
                }),
            ),
        ),
        row(
            Id::AutoCopy,
            Section::System,
            "Copy on select",
            "Copy text to the clipboard as soon as you select it with the mouse.",
            toggle(values.auto_copy),
        ),
        row(
            Id::KeyHints,
            Section::Appearance,
            "Shortcut numbers",
            "Show numbered Ctrl/Cmd shortcuts on the status controls.",
            toggle(values.key_hints),
        ),
        row(
            Id::LanguageServers,
            Section::System,
            "Language servers",
            "See which language servers Borg can use for code navigation and diagnostics.",
            SettingControl::Action("Show status".to_string()),
        ),
        row(
            Id::Import,
            Section::System,
            "Import",
            "Bring threads and memory over from Codex, Claude Code, Claude Desktop or other apps. Originals stay untouched.",
            SettingControl::Action("Choose a source".to_string()),
        ),
        row(
            Id::CaptureTargetWorkspace,
            Section::Capture,
            "Target workspace",
            "Live Borg workspace name or path for `borg capture` (blank = most recently active session).",
            SettingControl::Text(values.capture.target_workspace.clone().unwrap_or_default()),
        ),
        row(
            Id::CaptureMode,
            Section::Capture,
            "Capture mode",
            "Auto uses tap for still screenshot and hold for multi-frame burst; or lock to one mode.",
            choice(
                &["Auto (tap / hold)", "Still only", "Multi-frame"],
                Some(match values.capture.mode {
                    borg_ui::preferences::CaptureMode::Auto => 0,
                    borg_ui::preferences::CaptureMode::Still => 1,
                    borg_ui::preferences::CaptureMode::Multiframe => 2,
                }),
            ),
        ),
        row(
            Id::CaptureHoldButton,
            Section::Capture,
            "Hold button",
            "Mouse side button watched on Linux for tap-vs-hold detection.",
            choice(
                &["MouseForward", "MouseBack", "Off"],
                Some(match values.capture.hold_button {
                    borg_ui::preferences::CaptureHoldButton::Forward => 0,
                    borg_ui::preferences::CaptureHoldButton::Back => 1,
                    borg_ui::preferences::CaptureHoldButton::None => 2,
                }),
            ),
        ),
        row(
            Id::CaptureRegionConfirm,
            Section::Capture,
            "Region confirm",
            "Off captures as soon as you release the drag; On keeps the selector confirmation step.",
            toggle(values.capture.region_confirm),
        ),
        row(
            Id::CaptureMultiframeTarget,
            Section::Capture,
            "Multi-frame surface",
            "Focused display is fastest (~35 ms/frame); focused window crops to the active window.",
            choice(
                &["Focused display", "Focused window"],
                Some(match values.capture.multiframe_target {
                    borg_ui::preferences::CaptureMultiframeTarget::Full => 0,
                    borg_ui::preferences::CaptureMultiframeTarget::Window => 1,
                }),
            ),
        ),
        row(
            Id::CaptureMultiframeFps,
            Section::Capture,
            "Multi-frame FPS",
            "Frames captured per second while holding the button (1–10).",
            SettingControl::Text(values.capture.multiframe_fps.to_string()),
        ),
        row(
            Id::CaptureMultiframeMaxFrames,
            Section::Capture,
            "Max attached frames",
            "Maximum frames attached per multi-frame prompt (2–16); longer holds subsample evenly.",
            SettingControl::Text(values.capture.multiframe_max_frames.to_string()),
        ),
        row(
            Id::CaptureDictation,
            Section::Capture,
            "Voice dictation",
            "Start Borg's warm local GPU dictation after capturing; press the hotkey again to stop and send.",
            toggle(values.capture.dictation),
        ),
        row(
            Id::CaptureSounds,
            Section::Capture,
            "Capture sounds",
            "Play crisp audio cues when recording starts, stops, or delivers.",
            toggle(values.capture.sounds),
        ),
        row(
            Id::CaptureHud,
            Section::Capture,
            "Recording HUD",
            "Show the floating Wayland recording HUD with thumbnail, live mic meter, and target session switcher.",
            toggle(values.capture.hud),
        ),
        row(
            Id::CaptureScrollSwitch,
            Section::Capture,
            "Scroll session switch",
            "Use the mouse wheel while recording to cycle between multiple open sessions in the target workspace.",
            choice(
                &["Anywhere while recording", "Hover HUD only", "Off"],
                Some(match values.capture.scroll_switch {
                    borg_ui::preferences::CaptureScrollSwitch::Global => 0,
                    borg_ui::preferences::CaptureScrollSwitch::HudOnly => 1,
                    borg_ui::preferences::CaptureScrollSwitch::Off => 2,
                }),
            ),
        ),
        row(
            Id::CaptureNotifications,
            Section::Capture,
            "Capture notifications",
            "Show desktop notifications while recording, transcribing, and sending (also fallback without HUD).",
            toggle(values.capture.notifications),
        ),
        row(
            Id::CaptureScreenshotDir,
            Section::Capture,
            "Screenshot directory",
            "Where `borg capture` saves screenshots and multi-frame bursts (blank = default Screenshots dir).",
            SettingControl::Text(values.capture.screenshot_dir.clone().unwrap_or_default()),
        ),
        row(
            Id::CaptureContextFile,
            Section::Capture,
            "Context state file",
            "Optional live JSON/text file (e.g. game camera/coords/FPS) attached to captures; blank also checks <workspace>/.borg/capture-context.json.",
            SettingControl::Text(values.capture.context_file.clone().unwrap_or_default()),
        ),
        row(
            Id::CaptureContextCommand,
            Section::Capture,
            "Context hook command",
            "Optional shell command whose stdout is attached as structured capture context.",
            SettingControl::Text(values.capture.context_command.clone().unwrap_or_default()),
        ),
    ];
    rows.extend(helper_rows(
        HelperKind::Commit,
        &values.commit_model,
        values,
    ));
    rows.push(row(
        Id::ThreadTitles,
        Section::Helpers,
        "Thread titles",
        "Which new threads send their first message to the title model. \"Same provider\" only titles threads already running on that model's provider.",
        choice(
            &["Off", "Same provider", "All providers"],
            Some(match values.thread_titles {
                ThreadTitleScope::Off => 0,
                ThreadTitleScope::SameProvider => 1,
                ThreadTitleScope::AllProviders => 2,
            }),
        ),
    ));
    rows.extend(helper_rows(HelperKind::Title, &values.title_model, values));
    rows.extend(providers::list_rows(&values.custom_providers));
    rows
}

/// The model, route and reasoning rows every helper model shares.
fn helper_rows(kind: HelperKind, spec: &str, values: &SettingsValues) -> [SettingRow; 3] {
    use SettingId as Id;
    let model = helper_model(spec);
    let (ids, labels, purpose) = match kind {
        HelperKind::Commit => (
            [Id::CommitModel, Id::CustomCommitModel, Id::CommitEffort],
            ["Commit model", "Commit model route", "Commit reasoning"],
            "click-to-commit messages",
        ),
        HelperKind::Title => (
            [Id::TitleModel, Id::CustomTitleModel, Id::TitleEffort],
            ["Title model", "Title model route", "Title reasoning"],
            "thread titles",
        ),
    };
    let efforts = borg_provider::gateway_effort_levels(model.model_id(), &values.configured_models)
        .unwrap_or_else(|| effort_picker_options(model.provider(), Some(model.model_id())));
    let optional =
        borg_provider::gateway_effort_is_optional(model.model_id(), &values.configured_models)
            || effort_is_optional(model.provider(), Some(model.model_id()));
    let row = |id, label: &'static str, description: String, control| SettingRow {
        id,
        section: SettingsSection::Helpers,
        label: label.into(),
        description,
        control,
        enabled: true,
    };
    [
        row(
            ids[0],
            labels[0],
            format!(
                "The model that writes {purpose}, independent of chat. Search every supported model and configured provider."
            ),
            SettingControl::Action(model.model.clone()),
        ),
        row(
            ids[1],
            labels[1],
            format!(
                "Type any model-only route for {purpose}: MODEL@EFFORT or PROVIDER::MODEL@EFFORT (for example open_router::vendor/model). External agent-loop routes cannot run in the background."
            ),
            SettingControl::Text(model.label()),
        ),
        SettingRow {
            enabled: !efforts.is_empty(),
            ..row(
                ids[2],
                labels[2],
                format!(
                    "How much the model reasons for {purpose}. Does not change chat reasoning."
                ),
                SettingControl::Choice {
                    selected: efforts.iter().position(|effort| *effort == model.effort),
                    disabled: efforts
                        .iter()
                        .map(|effort| effort == "none" && !optional)
                        .collect(),
                    options: efforts,
                },
            )
        },
    ]
}

fn helper_kind(id: SettingId) -> Option<HelperKind> {
    match id {
        SettingId::CommitModel | SettingId::CustomCommitModel | SettingId::CommitEffort => {
            Some(HelperKind::Commit)
        }
        SettingId::TitleModel | SettingId::CustomTitleModel | SettingId::TitleEffort => {
            Some(HelperKind::Title)
        }
        _ => None,
    }
}

/// The action that applies option `index` of a choice row.
fn choice_action(row: &SettingRow, index: usize) -> Option<UiAction> {
    use SettingId as Id;
    let SettingControl::Choice { options, .. } = &row.control else {
        return None;
    };
    let option = options.get(index)?;
    let on = index == 1;
    Some(match row.id {
        Id::CommitEffort | Id::TitleEffort => {
            UiAction::SetHelperEffort(helper_kind(row.id)?, option.clone())
        }
        Id::ThreadTitles => UiAction::SetThreadTitles(match index {
            0 => ThreadTitleScope::Off,
            2 => ThreadTitleScope::AllProviders,
            _ => ThreadTitleScope::SameProvider,
        }),
        Id::StreamingRefreshRate => UiAction::Submit {
            target: None,
            text: format!("/refresh streaming {}", REFRESH_RATES[index]),
            attachments: Vec::new(),
        },
        Id::Footer => UiAction::SetShowFooter(on),
        Id::LaneStrategy(lane) => UiAction::SetAccountStrategy {
            lane: *borg_provider::subscriptions::Lane::ALL.get(lane)?,
            strategy: *borg_provider::subscriptions::Strategy::ALL.get(index)?,
        },
        Id::Effort => UiAction::SetEffort(option.clone()),
        Id::Speed => match option.as_str() {
            "Ultrafast" => UiAction::SetUltrafast(true),
            "Fast" => UiAction::SetFast(true),
            _ => UiAction::SetFast(false),
        },
        Id::Access => UiAction::SetPermissionMode(match index {
            0 => PermissionMode::FullAccess,
            1 => PermissionMode::Auto,
            _ => PermissionMode::Manual,
        }),
        Id::ResponseLanguage => UiAction::SetResponseLanguage(*ResponseLanguage::ALL.get(index)?),
        Id::ActiveMessages => UiAction::SetSteerActive(index == 0),
        Id::Streaming => UiAction::SetResponseStreaming(if on {
            ResponseStreaming::Token
        } else {
            ResponseStreaming::Paragraph
        }),
        Id::EditDiffs => UiAction::SetDiffExpansion(match index {
            0 => DiffExpansionPolicy::Expanded,
            1 => DiffExpansionPolicy::Collapsed,
            _ => DiffExpansionPolicy::UntilNextAction,
        }),
        Id::ToolDetails => UiAction::SetAutoExpandTools(on),
        Id::Thinking => UiAction::SetAutoExpandThinking(on),
        Id::ToolClick => UiAction::SetToolClickBehavior(if on {
            ToolClickBehavior::Inline
        } else {
            ToolClickBehavior::Fullscreen
        }),
        Id::ActionDescriptors => UiAction::SetActionDescriptors(on),
        Id::WrapActionRows => UiAction::SetWrapActionRows(on),
        Id::CompletionTimes => UiAction::SetShowActionDoneAt(on),
        Id::UiLanguage => UiAction::SetUiLanguage(*UiLanguage::ALL.get(index)?),
        Id::Cursor => UiAction::SetComposerCursorStyle(match index {
            0 => ComposerCursorStyle::Underline,
            1 => ComposerCursorStyle::Bar,
            _ => ComposerCursorStyle::Block,
        }),
        Id::Icons => UiAction::SetIconStyle(if on {
            IconStyle::Unicode
        } else {
            IconStyle::NerdFont
        }),
        Id::Animations => UiAction::SetRunningSweeps(on),
        Id::RefreshRate => UiAction::SetRefreshRate(*REFRESH_RATES.get(index)?),
        Id::Notifications => UiAction::SetCompletionNotifications(alert_policy(index)),
        Id::Sound => UiAction::SetCompletionSound(alert_policy(index)),
        Id::KeepAwake => UiAction::SetPreventSleep {
            enabled: index > 0,
            lid: index == 2,
        },
        Id::AutoCopy => UiAction::SetAutoCopySelection(on),
        Id::KeyHints => UiAction::SetKeyHints(on),
        Id::CaptureMode => {
            UiAction::UpdateCaptureSetting(crate::CaptureSettingChange::Mode(match index {
                1 => borg_ui::preferences::CaptureMode::Still,
                2 => borg_ui::preferences::CaptureMode::Multiframe,
                _ => borg_ui::preferences::CaptureMode::Auto,
            }))
        }
        Id::CaptureHoldButton => {
            UiAction::UpdateCaptureSetting(crate::CaptureSettingChange::HoldButton(match index {
                1 => borg_ui::preferences::CaptureHoldButton::Back,
                2 => borg_ui::preferences::CaptureHoldButton::None,
                _ => borg_ui::preferences::CaptureHoldButton::Forward,
            }))
        }
        Id::CaptureRegionConfirm => {
            UiAction::UpdateCaptureSetting(crate::CaptureSettingChange::RegionConfirm(on))
        }
        Id::CaptureMultiframeTarget => UiAction::UpdateCaptureSetting(
            crate::CaptureSettingChange::MultiframeTarget(if index == 1 {
                borg_ui::preferences::CaptureMultiframeTarget::Window
            } else {
                borg_ui::preferences::CaptureMultiframeTarget::Full
            }),
        ),
        Id::CaptureDictation => {
            UiAction::UpdateCaptureSetting(crate::CaptureSettingChange::Dictation(on))
        }
        Id::CaptureSounds => {
            UiAction::UpdateCaptureSetting(crate::CaptureSettingChange::Sounds(on))
        }
        Id::CaptureHud => UiAction::UpdateCaptureSetting(crate::CaptureSettingChange::Hud(on)),
        Id::CaptureScrollSwitch => {
            UiAction::UpdateCaptureSetting(crate::CaptureSettingChange::ScrollSwitch(match index {
                1 => borg_ui::preferences::CaptureScrollSwitch::HudOnly,
                2 => borg_ui::preferences::CaptureScrollSwitch::Off,
                _ => borg_ui::preferences::CaptureScrollSwitch::Global,
            }))
        }
        Id::CaptureNotifications => {
            UiAction::UpdateCaptureSetting(crate::CaptureSettingChange::Notifications(on))
        }
        _ => return None,
    })
}

/// What the host must do after the screen handled an input.
#[derive(Debug)]
pub(crate) enum SettingsEffect {
    None,
    Close,
    Apply(Box<UiAction>),
    OpenModelPicker,
    OpenHelperModelPicker(HelperKind),
    OpenDictation,
    /// Close the screen, then run a slash command whose result shows in the
    /// conversation.
    CloseAndRun(&'static str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Target {
    Close,
    Section(usize),
    Row(usize),
    Option(usize, usize),
    Previous(usize),
    Next(usize),
    Value(usize),
    ListOption(usize),
}

#[derive(Default)]
pub(crate) struct SettingsScreen {
    custom_providers: std::collections::BTreeMap<String, borg_ui::providers::ConfiguredProvider>,
    provider_editor: Option<providers::ProviderEditor>,
    login_editor: logins::AccountEditor,
    fallback_editor: models::FallbackEditor,
    pinned_models: Vec<String>,
    fallback_chain: Vec<String>,
    fallback_editable: bool,
    /// The lanes as last drawn, so a row can act on the login it names.
    lanes: Vec<logins::LaneView>,
    /// The built-in provider whose page is open, by position in `Lane::ALL`.
    open_lane: Option<usize>,
    /// A login row armed for removal by one Delete; a second removes it.
    confirm_remove: Option<SettingId>,
    confirm_redeem: Option<SettingId>,
    section: usize,
    /// Index into the visible rows.
    selected: usize,
    scroll: usize,
    query: String,
    editing: Option<(SettingId, String)>,
    error: Option<String>,
    /// An open option list: the row id and the highlighted option.
    list: Option<(SettingId, usize)>,
    pending: Vec<(SettingId, usize, Instant)>,
    hits: Vec<(Rect, Target)>,
    hovered: Option<Target>,
    /// First run: the screen stays until some login exists.
    sign_in_required: bool,
}

impl SettingsScreen {
    pub(crate) fn require_sign_in(&mut self) {
        self.sign_in_required = true;
    }

    /// No login exists yet on the first run, so closing would leave a session
    /// that cannot answer.
    pub(crate) fn blocks_close(&self) -> bool {
        self.sign_in_required && self.lanes.iter().all(|lane| lane.accounts.is_empty())
    }
    /// Open the Providers overview.
    pub(crate) fn show_providers(&mut self) {
        self.set_section(
            SettingsSection::ALL
                .iter()
                .position(|section| *section == SettingsSection::Providers)
                .unwrap(),
        );
        self.provider_editor = None;
    }

    /// Open the Providers page of one built-in provider.
    pub(crate) fn show_lane(&mut self, lane: borg_provider::subscriptions::Lane) {
        self.show_providers();
        self.open_lane = Some(logins::lane_index(lane));
    }

    /// Rows to show, with choices the host has not confirmed yet shown as
    /// chosen so a click never appears to bounce back.
    pub(crate) fn rows(&mut self, values: &SettingsValues) -> Vec<SettingRow> {
        self.custom_providers = values.custom_providers.clone();
        self.lanes = values.lanes.clone();
        let mut rows = setting_rows(values);
        self.pinned_models = values.pinned_models.clone();
        self.fallback_chain = values.fallback_chain.clone();
        self.fallback_editable = values.fallback_editable;
        rows.extend(models::list_rows(
            &self.pinned_models,
            &self.fallback_chain,
            self.fallback_editable,
            &self.fallback_editor.new_route,
        ));
        // The Providers section is the overview, or the one page open in it.
        let lane_page = self.open_lane.and_then(|position| {
            let lane = borg_provider::subscriptions::Lane::ALL.get(position)?;
            self.lanes.iter().find(|view| view.lane == *lane)
        });
        if let Some(editor) = &self.provider_editor {
            rows.retain(|row| row.section != SettingsSection::Providers);
            rows.extend(providers::editor_rows(editor, self.confirm_remove));
        } else if let Some(view) = lane_page {
            rows.retain(|row| row.section != SettingsSection::Providers);
            rows.extend(logins::detail_rows(
                view,
                &self.login_editor,
                self.confirm_remove,
                self.confirm_redeem,
            ));
        } else {
            let at = rows
                .iter()
                .position(|row| row.section == SettingsSection::Providers)
                .unwrap_or(rows.len());
            rows.splice(at..at, logins::overview_rows(&self.lanes));
        }
        self.pending.retain(|(id, index, at)| {
            if at.elapsed() > PENDING_TTL {
                return false;
            }
            let Some(SettingControl::Choice { selected, .. }) = rows
                .iter_mut()
                .find(|row| row.id == *id)
                .map(|row| &mut row.control)
            else {
                return false;
            };
            if *selected == Some(*index) {
                return false;
            }
            *selected = Some(*index);
            true
        });
        rows
    }

    fn visible(&self, rows: &[SettingRow]) -> Vec<usize> {
        let query = self.query.trim().to_lowercase();
        rows.iter()
            .enumerate()
            .filter(|(_, row)| {
                if query.is_empty() {
                    row.section == SettingsSection::ALL[self.section]
                } else {
                    row.label.to_lowercase().contains(&query)
                        || row.description.to_lowercase().contains(&query)
                        || row.section.label().to_lowercase().contains(&query)
                }
            })
            .map(|(index, _)| index)
            .collect()
    }

    fn selected_row<'a>(&self, rows: &'a [SettingRow]) -> Option<&'a SettingRow> {
        self.visible(rows)
            .get(self.selected)
            .map(|index| &rows[*index])
    }

    fn set_section(&mut self, section: usize) {
        self.section = section % SettingsSection::ALL.len();
        self.open_lane = None;
        self.confirm_remove = None;
        self.confirm_redeem = None;
        self.query.clear();
        self.selected = 0;
        self.scroll = 0;
        self.list = None;
        self.editing = None;
        self.error = None;
    }

    /// Leave a provider's page for the overview, focused on that provider.
    fn close_lane(&mut self) {
        if let Some(position) = self.open_lane.take() {
            self.selected = position;
            self.scroll = 0;
        }
        self.confirm_remove = None;
        self.confirm_redeem = None;
    }

    fn move_selection(&mut self, rows: &[SettingRow], delta: isize) {
        let count = self.visible(rows).len();
        if count == 0 {
            return;
        }
        self.selected = self.selected.saturating_add_signed(delta).min(count - 1);
        self.error = None;
        self.confirm_remove = None;
        self.confirm_redeem = None;
    }

    fn choose(&mut self, row: &SettingRow, index: usize) -> SettingsEffect {
        self.list = None;
        if !row.enabled {
            return SettingsEffect::None;
        }
        let SettingControl::Choice {
            selected, disabled, ..
        } = &row.control
        else {
            return SettingsEffect::None;
        };
        if disabled.get(index).copied().unwrap_or(true) || *selected == Some(index) {
            return SettingsEffect::None;
        }
        if matches!(row.id, SettingId::FallbackEntry(_))
            && let Some(action) = models::chain_action(
                row.id,
                &self.fallback_chain,
                &self.fallback_editor.new_route,
                Some(index),
            )
        {
            return SettingsEffect::Apply(Box::new(action));
        }
        match choice_action(row, index) {
            Some(action) => {
                self.pending.retain(|(id, ..)| *id != row.id);
                self.pending.push((row.id, index, Instant::now()));
                SettingsEffect::Apply(Box::new(action))
            }
            None => SettingsEffect::None,
        }
    }

    /// The next enabled option after the current one, wrapping or not.
    fn step(row: &SettingRow, forward: bool, wrap: bool) -> Option<usize> {
        let SettingControl::Choice {
            options,
            selected,
            disabled,
        } = &row.control
        else {
            return None;
        };
        let count = options.len();
        let mut index = selected.unwrap_or(if forward { count - 1 } else { 0 });
        for _ in 0..count {
            index = match (forward, index) {
                (true, index) if index + 1 < count => index + 1,
                (true, _) if wrap => 0,
                (false, 0) if wrap => count - 1,
                (false, index) if index > 0 => index - 1,
                _ => return None,
            };
            if !disabled[index] {
                return Some(index);
            }
        }
        None
    }

    fn activate(&mut self, row: &SettingRow) -> SettingsEffect {
        if !row.enabled {
            return SettingsEffect::None;
        }
        if matches!(row.control, SettingControl::Action(_))
            && let Some(effect) = self.provider_action(row.id)
        {
            return effect;
        }
        if row.id == SettingId::FallbackAdd
            && let Some(action) = models::chain_action(
                row.id,
                &self.fallback_chain,
                &self.fallback_editor.new_route,
                None,
            )
        {
            return SettingsEffect::Apply(Box::new(action));
        }
        if let SettingId::ModelPin(index) = row.id
            && index < self.pinned_models.len()
        {
            let mut pinned = self.pinned_models.clone();
            pinned.remove(index);
            return SettingsEffect::Apply(Box::new(UiAction::SetPinnedModels(pinned)));
        }
        match row.id {
            SettingId::Lane(position) => {
                self.open_lane = Some(position);
                self.selected = 0;
                self.scroll = 0;
                return SettingsEffect::None;
            }
            SettingId::LaneBack => {
                self.close_lane();
                return SettingsEffect::None;
            }
            _ => {}
        }
        // Pressing Enter on an armed deletion confirms it immediately.
        if self.confirm_remove == Some(row.id)
            && let Some(action) =
                logins::removal(row.id, &self.lanes).or_else(|| self.custom_removal(row.id))
        {
            self.confirm_remove = None;
            self.confirm_redeem = None;
            return SettingsEffect::Apply(Box::new(action));
        }
        // Pressing Enter on an active key-backed profile opens an inline masked
        // prompt to replace that profile's key in place.
        if logins::opens_key_replace(row.id, &self.lanes) {
            self.confirm_remove = None;
            self.editing = Some((row.id, String::new()));
            self.error = None;
            return SettingsEffect::None;
        }
        if matches!(row.control, SettingControl::Action(_))
            && let Some(action) = logins::action(row.id, &self.lanes, &self.login_editor)
        {
            if matches!(row.id, SettingId::LaneRemoveActive(..)) {
                self.confirm_remove = Some(row.id);
                return SettingsEffect::None;
            }
            if matches!(row.id, SettingId::LaneRedeemReset(..)) {
                if self.confirm_redeem == Some(row.id) {
                    self.confirm_redeem = None;
                    return SettingsEffect::Apply(Box::new(action));
                }
                self.confirm_redeem = Some(row.id);
                return SettingsEffect::None;
            }
            if let UiAction::ConnectAccount { lane, .. } | UiAction::AddKeyAccount { lane, .. } =
                action
            {
                self.login_editor.clear(lane);
            }
            return SettingsEffect::Apply(Box::new(action));
        }
        match &row.control {
            SettingControl::Secret(_) => {
                self.editing = Some((row.id, String::new()));
                self.error = None;
                SettingsEffect::None
            }
            SettingControl::Choice {
                options, selected, ..
            } => {
                if options.len() > MAX_SEGMENTS {
                    self.list = Some((row.id, selected.unwrap_or(0)));
                    SettingsEffect::None
                } else {
                    match Self::step(row, true, true) {
                        Some(index) => self.choose(row, index),
                        None => SettingsEffect::None,
                    }
                }
            }
            SettingControl::Text(value) | SettingControl::Colour(value, _) => {
                self.editing = Some((row.id, value.clone()));
                self.error = None;
                SettingsEffect::None
            }
            SettingControl::Action(_) => match row.id {
                SettingId::CommitModel | SettingId::TitleModel => {
                    SettingsEffect::OpenHelperModelPicker(helper_kind(row.id).expect("helper row"))
                }
                SettingId::Dictation => SettingsEffect::OpenDictation,
                SettingId::Model => SettingsEffect::OpenModelPicker,
                SettingId::LanguageServers => SettingsEffect::CloseAndRun("/lsp"),
                SettingId::Import => SettingsEffect::CloseAndRun("/import"),
                _ => SettingsEffect::None,
            },
        }
    }

    fn commit_edit(&mut self) -> SettingsEffect {
        let Some((id, value)) = self.editing.take() else {
            return SettingsEffect::None;
        };
        let value = value.trim();
        if models::edit(&mut self.fallback_editor, id, value).is_some() {
            self.error = None;
            return SettingsEffect::None;
        }
        if let Some(result) = logins::commit_key(&mut self.login_editor, id, value, &self.lanes) {
            match result {
                Ok(action) => {
                    self.error = None;
                    return SettingsEffect::Apply(Box::new(action));
                }
                Err(error) => {
                    self.error = Some(error.to_string());
                    self.editing = Some((id, String::new()));
                }
            }
            return SettingsEffect::None;
        }
        if let Some(result) = logins::edit(&mut self.login_editor, id, value) {
            match result {
                Ok(()) => self.error = None,
                Err(error) => {
                    self.error = Some(error.to_string());
                    self.editing = Some((id, value.to_string()));
                }
            }
            return SettingsEffect::None;
        }
        if let Some(result) = self.provider_edit(id, value) {
            match result {
                Ok(()) => self.error = None,
                Err(error) => {
                    self.error = Some(error);
                    self.editing = Some((id, value.to_string()));
                }
            }
            return SettingsEffect::None;
        }
        let command = match id {
            SettingId::CustomCommitModel | SettingId::CustomTitleModel => {
                let model = helper_model(value);
                if value.is_empty()
                    || model.model_id().is_empty()
                    || matches!(
                        model.provider(),
                        Some(CodingProvider::Grok | CodingProvider::Muse)
                    )
                    || (model.model.starts_with("opencode/")
                        && !model.model.starts_with("opencode-go/"))
                {
                    self.error =
                        Some("Use a model-only route, not an external agent loop.".to_string());
                    self.editing = Some((id, value.to_string()));
                    return SettingsEffect::None;
                }
                self.error = None;
                return SettingsEffect::Apply(Box::new(UiAction::SetHelperModel(
                    helper_kind(id).expect("helper row"),
                    model.label(),
                )));
            }
            SettingId::HorizontalMargin
            | SettingId::ComposerHeight
            | SettingId::RecentDirectories => {
                let (min, max) = match id {
                    SettingId::HorizontalMargin => (0, 40),
                    SettingId::ComposerHeight => (3, 30),
                    _ => (0, borg_ui::preferences::MAX_RECENT_DIRECTORY_LIMIT),
                };
                let Ok(number) = value.parse::<u16>() else {
                    self.error = Some(format!("Enter a number from {min} to {max}."));
                    self.editing = Some((id, value.to_string()));
                    return SettingsEffect::None;
                };
                if !(min..=max).contains(&number) {
                    self.error = Some(format!("Enter a number from {min} to {max}."));
                    self.editing = Some((id, value.to_string()));
                    return SettingsEffect::None;
                }
                self.error = None;
                let action = match id {
                    SettingId::HorizontalMargin => UiAction::SetHorizontalMargin(number),
                    SettingId::ComposerHeight => UiAction::SetComposerMaxHeight(number),
                    _ => UiAction::SetRecentDirectoryLimit(number),
                };
                return SettingsEffect::Apply(Box::new(action));
            }
            SettingId::CaptureMultiframeFps | SettingId::CaptureMultiframeMaxFrames => {
                let (min, max) = if id == SettingId::CaptureMultiframeFps {
                    (
                        borg_ui::preferences::MIN_CAPTURE_MULTIFRAME_FPS,
                        borg_ui::preferences::MAX_CAPTURE_MULTIFRAME_FPS,
                    )
                } else {
                    (
                        borg_ui::preferences::MIN_CAPTURE_MULTIFRAME_FRAMES,
                        borg_ui::preferences::MAX_CAPTURE_MULTIFRAME_FRAMES,
                    )
                };
                let Ok(number) = value.parse::<u8>() else {
                    self.error = Some(format!("Enter a number from {min} to {max}."));
                    self.editing = Some((id, value.to_string()));
                    return SettingsEffect::None;
                };
                if !(min..=max).contains(&number) {
                    self.error = Some(format!("Enter a number from {min} to {max}."));
                    self.editing = Some((id, value.to_string()));
                    return SettingsEffect::None;
                }
                self.error = None;
                let change = if id == SettingId::CaptureMultiframeFps {
                    crate::CaptureSettingChange::MultiframeFps(number)
                } else {
                    crate::CaptureSettingChange::MultiframeMaxFrames(number)
                };
                return SettingsEffect::Apply(Box::new(UiAction::UpdateCaptureSetting(change)));
            }
            SettingId::CaptureTargetWorkspace
            | SettingId::CaptureScreenshotDir
            | SettingId::CaptureContextFile
            | SettingId::CaptureContextCommand => {
                let optional = (!value.is_empty()).then(|| value.to_string());
                let change = match id {
                    SettingId::CaptureTargetWorkspace => {
                        crate::CaptureSettingChange::TargetWorkspace(optional)
                    }
                    SettingId::CaptureScreenshotDir => {
                        crate::CaptureSettingChange::ScreenshotDir(optional)
                    }
                    SettingId::CaptureContextFile => {
                        crate::CaptureSettingChange::ContextFile(optional)
                    }
                    _ => crate::CaptureSettingChange::ContextCommand(optional),
                };
                self.error = None;
                return SettingsEffect::Apply(Box::new(UiAction::UpdateCaptureSetting(change)));
            }
            SettingId::UserLabel | SettingId::AssistantLabel => {
                if value.is_empty() {
                    self.error = Some("A name can't be empty.".to_string());
                    self.editing = Some((id, String::new()));
                    return SettingsEffect::None;
                }
                let command = if id == SettingId::UserLabel {
                    "/user-label"
                } else {
                    "/assistant-label"
                };
                format!("{command} {value}")
            }
            _ => {
                let target = match id {
                    SettingId::UserLabelColour => COLOUR_TARGETS[0],
                    SettingId::UserMessageColour => COLOUR_TARGETS[1],
                    SettingId::AssistantLabelColour => COLOUR_TARGETS[2],
                    _ => COLOUR_TARGETS[3],
                };
                let hex = if value.starts_with('#') {
                    value.to_string()
                } else {
                    format!("#{value}")
                };
                if parse_hex_color(&hex).is_err() {
                    self.error = Some("Use a hex colour such as #4aa3ff.".to_string());
                    self.editing = Some((id, value.to_string()));
                    return SettingsEffect::None;
                }
                format!("/color {target} {}", hex.to_ascii_lowercase())
            }
        };
        self.error = None;
        SettingsEffect::Apply(Box::new(UiAction::Submit {
            target: None,
            text: command,
            attachments: Vec::new(),
        }))
    }

    /// Pasted text goes to the field being edited; on a secret or replaceable-key
    /// row it opens inline masked editing directly so pasted keys never land in
    /// the plaintext search box.
    pub(crate) fn paste(&mut self, text: &str, rows: &[SettingRow]) {
        let joined;
        let text = if self.editing.as_ref().is_some_and(|(id, _)| {
            matches!(
                id,
                SettingId::ProviderHeaders
                    | SettingId::ProviderModelBody
                    | SettingId::ProviderModelVariants
            )
        }) {
            joined = text.replace(['\n', '\r'], " ");
            &joined
        } else {
            text.lines().next().unwrap_or_default()
        };
        match self.editing.as_mut() {
            Some((_, buffer)) => buffer.push_str(text),
            None => {
                if let Some(row) = self.selected_row(rows)
                    && (matches!(row.control, SettingControl::Secret(_))
                        || logins::opens_key_replace(row.id, &self.lanes))
                {
                    self.confirm_remove = None;
                    self.confirm_redeem = None;
                    self.error = None;
                    self.editing = Some((row.id, text.to_string()));
                } else {
                    self.query.push_str(text);
                    self.selected = 0;
                    self.scroll = 0;
                }
            }
        }
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent, rows: &[SettingRow]) -> SettingsEffect {
        if key.kind == KeyEventKind::Release {
            return SettingsEffect::None;
        }
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER);
        if let Some((_, buffer)) = self.editing.as_mut() {
            match key.code {
                KeyCode::Esc => {
                    self.editing = None;
                    self.error = None;
                }
                KeyCode::Enter => return self.commit_edit(),
                KeyCode::Backspace => {
                    buffer.pop();
                }
                KeyCode::Char(character) if plain => buffer.push(character),
                _ => {}
            }
            return SettingsEffect::None;
        }
        if let Some((id, highlighted)) = self.list {
            let Some(row) = rows.iter().find(|row| row.id == id) else {
                self.list = None;
                return SettingsEffect::None;
            };
            let SettingControl::Choice { options, .. } = &row.control else {
                self.list = None;
                return SettingsEffect::None;
            };
            match key.code {
                KeyCode::Esc => self.list = None,
                KeyCode::Up => self.list = Some((id, highlighted.saturating_sub(1))),
                KeyCode::Down => {
                    self.list = Some((id, (highlighted + 1).min(options.len() - 1)));
                }
                KeyCode::Home => self.list = Some((id, 0)),
                KeyCode::End => self.list = Some((id, options.len() - 1)),
                KeyCode::Enter | KeyCode::Char(' ') => return self.choose(row, highlighted),
                _ => {}
            }
            return SettingsEffect::None;
        }
        match key.code {
            KeyCode::Esc if !self.query.is_empty() => {
                self.query.clear();
                self.selected = 0;
                self.scroll = 0;
            }
            KeyCode::Esc if self.provider_editor.is_some() => {
                return self
                    .provider_action(SettingId::ProviderBack)
                    .unwrap_or(SettingsEffect::None);
            }
            KeyCode::Esc if self.open_lane.is_some() => self.close_lane(),
            KeyCode::Delete => {
                if let Some(row) = self.selected_row(rows)
                    && let Some(action) =
                        logins::removal(row.id, &self.lanes).or_else(|| self.custom_removal(row.id))
                {
                    if self.confirm_remove == Some(row.id) {
                        self.confirm_remove = None;
                        self.confirm_redeem = None;
                        return SettingsEffect::Apply(Box::new(action));
                    }
                    self.confirm_remove = Some(row.id);
                }
            }
            KeyCode::Esc => return SettingsEffect::Close,
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                return SettingsEffect::Close;
            }
            KeyCode::Up => self.move_selection(rows, -1),
            KeyCode::Down => self.move_selection(rows, 1),
            KeyCode::Home => self.selected = 0,
            KeyCode::End => self.move_selection(rows, isize::MAX),
            KeyCode::Tab | KeyCode::PageDown => self.set_section(self.section + 1),
            KeyCode::BackTab | KeyCode::PageUp => {
                self.set_section(self.section + SettingsSection::ALL.len() - 1);
            }
            KeyCode::Left | KeyCode::Right => {
                if let Some(row) = self.selected_row(rows).filter(|row| row.enabled) {
                    let forward = key.code == KeyCode::Right;
                    if let Some(index) = Self::step(row, forward, false) {
                        return self.choose(row, index);
                    }
                    if forward && matches!(row.control, SettingControl::Action(_)) {
                        return self.activate(row);
                    }
                }
            }
            KeyCode::Enter => {
                if let Some(row) = self.selected_row(rows) {
                    return self.activate(row);
                }
            }
            KeyCode::Char(' ') if self.query.is_empty() => {
                if let Some(row) = self.selected_row(rows) {
                    return self.activate(row);
                }
            }
            KeyCode::Backspace => {
                if self.query.is_empty() {
                    if let Some(row) = self.selected_row(rows)
                        && let Some(action) = logins::removal(row.id, &self.lanes)
                            .or_else(|| self.custom_removal(row.id))
                    {
                        if self.confirm_remove == Some(row.id) {
                            self.confirm_remove = None;
                            self.confirm_redeem = None;
                            return SettingsEffect::Apply(Box::new(action));
                        }
                        self.confirm_remove = Some(row.id);
                    }
                } else {
                    self.query.pop();
                    self.selected = 0;
                    self.scroll = 0;
                }
            }
            KeyCode::Char(character) if plain => {
                self.query.push(character);
                self.selected = 0;
                self.scroll = 0;
                self.error = None;
            }
            _ => {}
        }
        SettingsEffect::None
    }

    /// Handle a mouse event; the flag reports whether the screen changed.
    pub(crate) fn handle_mouse(
        &mut self,
        mouse: MouseEvent,
        rows: &[SettingRow],
    ) -> (SettingsEffect, bool) {
        let pointer = Position::new(mouse.column, mouse.row);
        let target = self
            .hits
            .iter()
            .rev()
            .find_map(|(area, target)| area.contains(pointer).then_some(*target));
        let hover_changed = self.hovered != target;
        self.hovered = target;
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                self.move_selection(rows, -1);
                (SettingsEffect::None, true)
            }
            MouseEventKind::ScrollDown => {
                self.move_selection(rows, 1);
                (SettingsEffect::None, true)
            }
            MouseEventKind::Down(MouseButton::Left) => (self.click(target, rows), true),
            _ => (SettingsEffect::None, hover_changed),
        }
    }

    fn click(&mut self, target: Option<Target>, rows: &[SettingRow]) -> SettingsEffect {
        // Clicking away from the field being edited saves it, like a blur.
        if self.editing.is_some()
            && !matches!(target, Some(Target::Value(index)) if self.is_editing(rows, index))
        {
            return self.commit_edit();
        }
        let visible = self.visible(rows);
        let row_at = |index: usize| visible.get(index).map(|row| &rows[*row]);
        let list_open = self.list.take();
        match target {
            None => SettingsEffect::None,
            Some(Target::Close) => SettingsEffect::Close,
            Some(Target::Section(section)) => {
                self.set_section(section);
                SettingsEffect::None
            }
            Some(Target::ListOption(index)) => {
                let Some((id, _)) = list_open else {
                    return SettingsEffect::None;
                };
                match rows.iter().find(|row| row.id == id) {
                    Some(row) => self.choose(row, index),
                    None => SettingsEffect::None,
                }
            }
            Some(Target::Row(index)) => {
                self.selected = index;
                self.error = None;
                match row_at(index) {
                    Some(row) if matches!(row.control, SettingControl::Action(_)) => {
                        self.activate(row)
                    }
                    _ => SettingsEffect::None,
                }
            }
            Some(Target::Option(index, option)) => {
                self.selected = index;
                match row_at(index) {
                    Some(row) => self.choose(row, option),
                    None => SettingsEffect::None,
                }
            }
            Some(Target::Previous(index) | Target::Next(index)) => {
                self.selected = index;
                let forward = matches!(target, Some(Target::Next(_)));
                match row_at(index)
                    .and_then(|row| Self::step(row, forward, false).map(|i| (row, i)))
                {
                    Some((row, option)) => self.choose(row, option),
                    None => SettingsEffect::None,
                }
            }
            Some(Target::Value(index)) => {
                self.selected = index;
                if list_open.is_some_and(|(id, _)| row_at(index).is_some_and(|row| row.id == id)) {
                    return SettingsEffect::None;
                }
                if self.is_editing(rows, index) {
                    return SettingsEffect::None;
                }
                match row_at(index) {
                    Some(row) => self.activate(row),
                    None => SettingsEffect::None,
                }
            }
        }
    }

    fn is_editing(&self, rows: &[SettingRow], index: usize) -> bool {
        let visible = self.visible(rows);
        self.editing
            .as_ref()
            .is_some_and(|(id, _)| visible.get(index).is_some_and(|row| rows[*row].id == *id))
    }

    /// Draw the whole screen. Returns nothing; the caret is placed on the
    /// frame when a value is being edited.
    pub(crate) fn render(
        &mut self,
        frame: &mut Frame<'_>,
        rows: &[SettingRow],
        notice: Option<&str>,
        icon: &str,
    ) {
        self.hits.clear();
        let full = frame.area();
        frame.render_widget(Clear, full);
        let buffer = frame.buffer_mut();
        buffer.set_style(full, Style::default().bg(Color::Reset));
        let width = full.width.min(MAX_WIDTH);
        let margin = if width >= 48 { 2 } else { 0 };
        // The panel is as tall as the section it shows: the sidebar and the
        // rows set the body height, and the description sits directly under
        // them instead of being stranded at the bottom of an empty screen.
        let visible = self.visible(rows);
        let sidebar_need = if width >= 60 {
            SettingsSection::ALL.len() as u16 * 2 - 1
        } else {
            0
        };
        let rows_need = if visible.is_empty() {
            0
        } else {
            2 + (visible.len() as u16 * 2 - 1)
        };
        let height = (BODY_CHROME + sidebar_need.max(rows_need))
            .min(MAX_HEIGHT)
            .min(full.height);
        let area = Rect {
            x: full.x + (full.width - width) / 2 + margin,
            y: full.y + (full.height - height) / 2,
            width: width.saturating_sub(margin * 2),
            height,
        };
        if area.width < 20 || area.height < MIN_HEIGHT {
            buffer.set_string(
                area.x,
                area.y,
                "Settings need a larger window · Esc to close",
                Style::default().fg(MUTED),
            );
            return;
        }
        self.selected = self.selected.min(visible.len().saturating_sub(1));

        // Header: title, search, close.
        let header_y = area.y + 1;
        let title = format!("{icon} Settings");
        let mut x = area.x;
        x = put(
            buffer,
            x,
            header_y,
            area.right(),
            &title,
            bold(Color::White),
        );
        let close = " ✕ Close ";
        let close_width = close.width() as u16;
        let close_x = area.right().saturating_sub(close_width);
        let close_area = Rect::new(close_x, header_y, close_width, 1);
        let close_style = if self.hovered == Some(Target::Close) {
            Style::default().fg(Color::Black).bg(Color::White)
        } else {
            Style::default().fg(MUTED)
        };
        put(buffer, close_x, header_y, area.right(), close, close_style);
        self.hits.push((close_area, Target::Close));
        let search_right = close_x.saturating_sub(2);
        let search_width = 34.min(search_right.saturating_sub(x + 3));
        if search_width >= 12 {
            let search_x = search_right - search_width;
            let field = Rect::new(search_x, header_y, search_width, 1);
            buffer.set_style(field, Style::default().bg(PANEL));
            let (text, style) = if self.query.is_empty() {
                (
                    "⌕ Type to search".to_string(),
                    Style::default().fg(MUTED).bg(PANEL),
                )
            } else {
                (
                    format!("⌕ {}▏", self.query),
                    Style::default().fg(Color::White).bg(PANEL),
                )
            };
            put(buffer, search_x + 1, header_y, field.right(), &text, style);
        }
        let rule_y = header_y + 1;
        put(
            buffer,
            area.x,
            rule_y,
            area.right(),
            &"─".repeat(area.width as usize),
            Style::default().fg(Color::Rgb(54, 54, 58)),
        );

        // Footer and description occupy the bottom, with a blank row between the
        // description and the keys so the two do not read as one block.
        let footer_y = area.bottom().saturating_sub(1);
        let description_y = footer_y.saturating_sub(4);
        let body = Rect {
            x: area.x,
            y: rule_y + 2,
            width: area.width,
            height: description_y.saturating_sub(rule_y + 3),
        };

        // Sidebar.
        let sidebar = if area.width >= 60 { SIDEBAR_WIDTH } else { 0 };
        if sidebar > 0 {
            let spacing = if body.height as usize >= SettingsSection::ALL.len() * 2 - 1 {
                2
            } else {
                1
            };
            for (index, section) in SettingsSection::ALL.iter().enumerate() {
                let y = body.y + (index as u16) * spacing;
                if y >= body.bottom() {
                    break;
                }
                let current = self.query.is_empty() && index == self.section;
                let hovered = self.hovered == Some(Target::Section(index));
                let cell = Rect::new(body.x, y, sidebar, 1);
                let (marker, style) = if current {
                    ("▌ ", bold(BORG_ORANGE).bg(ROW_SELECTED))
                } else if hovered {
                    ("  ", Style::default().fg(Color::White).bg(PANEL))
                } else {
                    ("  ", Style::default().fg(Color::Gray))
                };
                buffer.set_style(cell, style);
                put(
                    buffer,
                    cell.x,
                    y,
                    cell.right(),
                    &format!("{marker}{}", section.label()),
                    style,
                );
                self.hits.push((cell, Target::Section(index)));
            }
        }
        let content = Rect {
            x: body.x + if sidebar > 0 { sidebar + 3 } else { 0 },
            y: body.y,
            width: body
                .width
                .saturating_sub(if sidebar > 0 { sidebar + 3 } else { 0 }),
            height: body.height,
        };

        // Content heading.
        if self.query.is_empty() {
            let section = SettingsSection::ALL[self.section];
            let page = self
                .open_lane
                .and_then(|position| borg_provider::subscriptions::Lane::ALL.get(position));
            let title = match page {
                Some(lane) => format!("{} › {}", section.label(), lane.label()),
                None => section.label().to_string(),
            };
            let x = put(
                buffer,
                content.x + 2,
                content.y,
                content.right(),
                &title,
                bold(Color::White),
            );
            if page.is_none() {
                put(
                    buffer,
                    x + 2,
                    content.y,
                    content.right(),
                    section.summary(),
                    Style::default().fg(MUTED),
                );
            }
        } else {
            let heading = match visible.len() {
                0 => format!("Nothing matches “{}”", self.query.trim()),
                1 => "1 setting".to_string(),
                count => format!("{count} settings"),
            };
            put(
                buffer,
                content.x + 2,
                content.y,
                content.right(),
                &heading,
                bold(Color::White),
            );
        }

        // Rows.
        let list = Rect {
            x: content.x,
            y: content.y + 2,
            width: content.width,
            height: content.height.saturating_sub(2),
        };
        let spacing: u16 = if list.height as usize >= (visible.len() * 2).saturating_sub(1) {
            2
        } else {
            1
        };
        let capacity = list.height.div_ceil(spacing).max(1) as usize;
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + capacity {
            self.scroll = self.selected + 1 - capacity;
        }
        self.scroll = self.scroll.min(visible.len().saturating_sub(capacity));
        let mut list_anchor = None;
        let mut caret = None;
        for (slot, (index, row)) in visible
            .iter()
            .map(|row| &rows[*row])
            .enumerate()
            .skip(self.scroll)
            .take(capacity)
            .enumerate()
        {
            let y = list.y + slot as u16 * spacing;
            let selected = index == self.selected;
            let row_area = Rect::new(list.x, y, list.width, 1);
            if selected {
                buffer.set_style(row_area, Style::default().bg(ROW_SELECTED));
            }
            self.hits.push((row_area, Target::Row(index)));
            let label_style = match (row.enabled, selected) {
                (false, _) => Style::default().fg(Color::DarkGray),
                (true, true) => bold(Color::White),
                (true, false) => Style::default().fg(Color::Gray),
            };
            let marker = if selected { "▌ " } else { "  " };
            let marker_style = Style::default().fg(BORG_ORANGE);
            let x = put(buffer, list.x, y, list.right(), marker, marker_style);
            let mut label = row.label.to_string();
            if !self.query.is_empty() {
                label = format!("{label}  ");
            }
            let after_label = put(buffer, x, y, list.right(), &label, label_style);
            if !self.query.is_empty() {
                put(
                    buffer,
                    after_label,
                    y,
                    list.right(),
                    row.section.label(),
                    Style::default().fg(Color::DarkGray),
                );
            }
            let control_right = list.right().saturating_sub(1);
            let control_left = (list.x + 2 + 26).min(control_right);
            let editing = self
                .editing
                .as_ref()
                .filter(|(id, _)| *id == row.id)
                .map(|(_, buffer)| buffer.clone());
            if let Some(position) = self.render_control(
                buffer,
                row,
                index,
                y,
                control_left,
                control_right,
                editing.as_deref(),
            ) {
                caret = Some(position);
            }
            if self.list.is_some_and(|(id, _)| id == row.id) {
                list_anchor = Some((row, y));
            }
        }
        let more = visible.len() > self.scroll + capacity;

        // Description of the focused row.
        put(
            buffer,
            content.x,
            description_y,
            content.right(),
            &"─".repeat(content.width as usize),
            Style::default().fg(Color::Rgb(44, 44, 48)),
        );
        // The overflow marker rides on the rule rather than inside the list,
        // where it would land on the last row's own control.
        if more {
            put(
                buffer,
                content.right().saturating_sub(8),
                description_y,
                content.right(),
                "↓ more",
                Style::default().fg(Color::DarkGray),
            );
        }
        let (description, description_style) = if let Some(error) = &self.error {
            (error.clone(), Style::default().fg(Color::LightRed))
        } else if self.editing.is_some() {
            (
                "Type, then Enter to save · Esc to cancel".to_string(),
                Style::default().fg(Color::Gray),
            )
        } else {
            (
                self.selected_row(rows)
                    .map(|row| row.description.clone())
                    .unwrap_or_default(),
                Style::default().fg(Color::Gray),
            )
        };
        // The description gets every row between its rule and the keys. A line
        // that does not fit is elided rather than cut mid-word, and the blank
        // row above the keys is kept only when the text leaves room for it.
        let mut lines: Vec<String> =
            wrap_display(&description, content.width.saturating_sub(2) as usize)
                .into_iter()
                .collect();
        let band = footer_y.saturating_sub(description_y + 1);
        let room = if lines.len() as u16 > band.saturating_sub(1) {
            band
        } else {
            band.saturating_sub(1)
        } as usize;
        let truncated = lines.len() > room;
        for (line, text) in lines.drain(..).take(room).enumerate() {
            let text = if truncated && line + 1 == room {
                let keep = content.width.saturating_sub(3) as usize;
                let mut short: String = text.chars().take(keep).collect();
                short.push('…');
                short
            } else {
                text
            };
            put(
                buffer,
                content.x + 2,
                description_y + 1 + line as u16,
                content.right(),
                &text,
                description_style,
            );
        }

        // Footer: keys on the left, the latest confirmation or error on the right.
        let selected_removable = self.selected_row(rows).is_some_and(|row| {
            !matches!(row.id, SettingId::LaneRemoveActive(_))
                && (logins::removal(row.id, &self.lanes).is_some()
                    || self.custom_removal(row.id).is_some())
        });
        let keys: &[&str] = if self.editing.is_some() {
            &["Enter save", "Esc cancel"]
        } else if self.list.is_some() {
            &["↑↓ choose", "Enter select", "Esc close list"]
        } else if !self.query.is_empty() {
            &["↑↓ move", "←→ change", "Enter select", "Esc clear search"]
        } else if self.blocks_close() {
            &[
                "↑↓ move",
                "Enter select",
                "Tab next section",
                "Esc back · Ctrl+C quit",
            ]
        } else if selected_removable {
            &[
                "↑↓ move",
                "Enter select",
                "Del remove",
                "Tab next section",
                "Esc close",
            ]
        } else {
            &[
                "↑↓ move",
                "←→ change",
                "Enter select",
                "Tab next section",
                "type to search",
                "Esc close",
            ]
        };
        let notice_is_error = notice.is_some_and(notice_looks_like_error);
        let notice = notice.filter(|notice| !notice.is_empty()).map(|notice| {
            if notice_is_error {
                format!("✗ {notice}")
            } else {
                format!("✓ {notice}")
            }
        });
        let notice_width = notice.as_ref().map_or(0, |notice| notice.width() + 3);
        // Drop hints from the middle until the hints and the latest
        // confirmation both fit; Esc to close always stays.
        let mut shown = keys.to_vec();
        while shown.len() > 1 && shown.join(" · ").width() + notice_width > area.width as usize {
            shown.remove(shown.len() - 2);
        }
        let keys_end = put(
            buffer,
            area.x,
            footer_y,
            area.right(),
            &shown.join(" · "),
            Style::default().fg(Color::DarkGray),
        );
        if let Some(notice) = notice {
            let room = area.right().saturating_sub(keys_end + 3) as usize;
            if room > 8 {
                let text = truncate_display(&notice, room);
                let x = area.right().saturating_sub(text.width() as u16);
                let color = if notice_is_error {
                    Color::LightRed
                } else {
                    Color::LightGreen
                };
                put(
                    buffer,
                    x,
                    footer_y,
                    area.right(),
                    &text,
                    Style::default().fg(color),
                );
            }
        }

        if let Some((row, y)) = list_anchor {
            self.render_list(buffer, row, y, list, area.bottom().saturating_sub(1));
        }
        if let Some(caret) = caret {
            frame.set_cursor_position(caret);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_control(
        &mut self,
        buffer: &mut Buffer,
        row: &SettingRow,
        index: usize,
        y: u16,
        left: u16,
        right: u16,
        editing: Option<&str>,
    ) -> Option<Position> {
        let enabled = row.enabled;
        match &row.control {
            SettingControl::Choice {
                options,
                selected,
                disabled,
            } => {
                let segments_width: usize = options
                    .iter()
                    .map(|option| option.width() + 2)
                    .sum::<usize>()
                    + options.len().saturating_sub(1);
                let room = right.saturating_sub(left) as usize;
                if options.len() <= MAX_SEGMENTS && segments_width <= room {
                    let mut x = right.saturating_sub(segments_width as u16);
                    for (option_index, option) in options.iter().enumerate() {
                        let text = format!(" {option} ");
                        let width = text.width() as u16;
                        let target = Target::Option(index, option_index);
                        let style = segment_style(
                            enabled && !disabled[option_index],
                            *selected == Some(option_index),
                            self.hovered == Some(target),
                        );
                        put(buffer, x, y, right, &text, style);
                        self.hits.push((Rect::new(x, y, width, 1), target));
                        x += width + 1;
                    }
                } else {
                    let value = selected
                        .and_then(|selected| options.get(selected))
                        .map_or("Choose", String::as_str);
                    let value = format!(" {value} ▾ ");
                    let width = value.width() as u16;
                    let start = right.saturating_sub(width + 4);
                    let previous = Target::Previous(index);
                    let next = Target::Next(index);
                    let arrow = |hovered: bool| {
                        if !enabled {
                            Style::default().fg(Color::DarkGray)
                        } else if hovered {
                            bold(Color::White)
                        } else {
                            Style::default().fg(MUTED)
                        }
                    };
                    put(
                        buffer,
                        start,
                        y,
                        right,
                        "‹ ",
                        arrow(self.hovered == Some(previous)),
                    );
                    self.hits.push((Rect::new(start, y, 2, 1), previous));
                    let value_target = Target::Value(index);
                    let style = segment_style(
                        enabled,
                        selected.is_some(),
                        self.hovered == Some(value_target),
                    );
                    put(buffer, start + 2, y, right, &value, style);
                    self.hits
                        .push((Rect::new(start + 2, y, width, 1), value_target));
                    put(
                        buffer,
                        start + 2 + width,
                        y,
                        right + 1,
                        " ›",
                        arrow(self.hovered == Some(next)),
                    );
                    self.hits
                        .push((Rect::new(start + 2 + width, y, 2, 1), next));
                }
                None
            }
            SettingControl::Text(value)
            | SettingControl::Colour(value, _)
            | SettingControl::Secret(value) => {
                let secret = matches!(row.control, SettingControl::Secret(_));
                let masked_value = if value.is_empty() {
                    if matches!(row.id, SettingId::LaneSaveKey(..)) {
                        "Paste key"
                    } else {
                        "Not set"
                    }
                } else {
                    "••••••••"
                };
                let masked_editing = editing.map(|value| "•".repeat(value.chars().count()));
                let value = if secret || value.is_empty() {
                    masked_value
                } else {
                    value.as_str()
                };
                let editing = if secret {
                    masked_editing.as_deref()
                } else {
                    editing
                };
                // While a colour is typed, the swatch previews it once valid.
                let swatch = match &row.control {
                    SettingControl::Colour(_, colour) => Some(
                        editing
                            .map(|typed| {
                                if typed.starts_with('#') {
                                    typed.to_string()
                                } else {
                                    format!("#{typed}")
                                }
                            })
                            .and_then(|typed| parse_hex_color(&typed).ok())
                            .map_or(*colour, |(red, green, blue)| Color::Rgb(red, green, blue)),
                    ),
                    _ => None,
                };
                let target = Target::Value(index);
                let (text, style) = match editing {
                    Some(buffer) => (
                        format!(" {buffer} "),
                        Style::default().fg(Color::White).bg(SEGMENT_HOVER),
                    ),
                    None => (
                        format!(" {value} ✎ "),
                        segment_style(enabled, false, self.hovered == Some(target)),
                    ),
                };
                let field_width = (text.width() as u16).max(16);
                let swatch_width = if swatch.is_some() { 3 } else { 0 };
                let start = right.saturating_sub(field_width + swatch_width).max(left);
                if let Some(colour) = swatch {
                    put(buffer, start, y, right, "██", Style::default().fg(colour));
                }
                let field_x = start + swatch_width;
                let field = Rect::new(field_x, y, right.saturating_sub(field_x), 1);
                buffer.set_style(field, style);
                put(buffer, field_x, y, right, &text, style);
                self.hits.push((field, target));
                editing.map(|buffer| {
                    Position::new((field_x + 1 + buffer.width() as u16).min(right), y)
                })
            }
            SettingControl::Action(value) => {
                if let Some(typed) = editing {
                    let masked = "•".repeat(typed.chars().count());
                    let display = if masked.is_empty() {
                        " Paste new key… ".to_string()
                    } else {
                        format!(" {masked} ")
                    };
                    let width = display
                        .width()
                        .max(18)
                        .min(right.saturating_sub(left) as usize)
                        as u16;
                    let start = right.saturating_sub(width).max(left);
                    let field = Rect::new(start, y, right.saturating_sub(start), 1);
                    let style = if masked.is_empty() {
                        Style::default().fg(Color::Gray).bg(SEGMENT_HOVER)
                    } else {
                        Style::default().fg(Color::White).bg(SEGMENT_HOVER)
                    };
                    buffer.set_style(field, style);
                    put(buffer, start, y, right, &display, style);
                    return Some(Position::new(
                        (start + 1 + masked.width() as u16).min(right),
                        y,
                    ));
                }
                let target = Target::Row(index);
                let hovered = self.hovered == Some(target);
                let text = format!("{value}  ›");
                let start = right.saturating_sub(text.width() as u16).max(left);
                let style = if self.confirm_remove == Some(row.id) {
                    bold(Color::LightRed)
                } else if hovered {
                    bold(BORG_ORANGE)
                } else {
                    Style::default().fg(Color::Gray)
                };
                put(buffer, start, y, right, &text, style);
                None
            }
        }
    }

    fn render_list(
        &mut self,
        buffer: &mut Buffer,
        row: &SettingRow,
        y: u16,
        list: Rect,
        bottom: u16,
    ) {
        let SettingControl::Choice {
            options,
            selected,
            disabled,
        } = &row.control
        else {
            return;
        };
        let Some((_, highlighted)) = self.list else {
            return;
        };
        let width = options
            .iter()
            .map(|option| option.width() as u16 + 6)
            .max()
            .unwrap_or(10)
            .max(18)
            .min(list.width);
        let x = list.right().saturating_sub(width + 1);
        let below = bottom.saturating_sub(y + 1);
        let above = y.saturating_sub(list.y);
        let height = (options.len() as u16 + 2).min(below.max(above));
        if height < 3 {
            return;
        }
        let top = if below >= height { y + 1 } else { y - height };
        let frame = Rect::new(x, top, width, height);
        Clear.render(frame, buffer);
        buffer.set_style(frame, Style::default().bg(LIST_PANEL));
        let inner = frame.inner(ratatui::layout::Margin::new(1, 1));
        let capacity = inner.height as usize;
        let first = highlighted.saturating_sub(capacity.saturating_sub(1));
        for (slot, option_index) in (first..options.len()).take(capacity).enumerate() {
            let line_y = inner.y + slot as u16;
            let cell = Rect::new(inner.x, line_y, inner.width, 1);
            let target = Target::ListOption(option_index);
            let current = *selected == Some(option_index);
            let style = if disabled[option_index] {
                Style::default().fg(Color::DarkGray).bg(LIST_PANEL)
            } else if option_index == highlighted || self.hovered == Some(target) {
                Style::default().fg(Color::Black).bg(BORG_ORANGE)
            } else {
                Style::default().fg(Color::Gray).bg(LIST_PANEL)
            };
            buffer.set_style(cell, style);
            let mark = if current { "✓ " } else { "  " };
            put(
                buffer,
                cell.x + 1,
                line_y,
                cell.right(),
                &format!("{mark}{}", options[option_index]),
                style,
            );
            self.hits.push((cell, target));
        }
    }
}

use ratatui::widgets::Widget;

fn bold(colour: Color) -> Style {
    Style::default().fg(colour).add_modifier(Modifier::BOLD)
}

fn segment_style(enabled: bool, selected: bool, hovered: bool) -> Style {
    match (enabled, selected, hovered) {
        (false, true, _) => Style::default().fg(Color::Gray).bg(SEGMENT),
        (false, false, _) => Style::default().fg(Color::DarkGray).bg(PANEL),
        (true, true, _) => Style::default()
            .fg(Color::Black)
            .bg(BORG_ORANGE)
            .add_modifier(Modifier::BOLD),
        (true, false, true) => Style::default().fg(Color::White).bg(SEGMENT_HOVER),
        (true, false, false) => Style::default().fg(Color::Gray).bg(SEGMENT),
    }
}

/// Write `text` at (x, y), clipped before `right`; returns the column after it.
fn put(buffer: &mut Buffer, x: u16, y: u16, right: u16, text: &str, style: Style) -> u16 {
    if x >= right || !buffer.area.contains(Position::new(x, y)) {
        return x;
    }
    let right = right.min(buffer.area.right());
    buffer
        .set_stringn(x, y, text, (right - x) as usize, style)
        .0
}

fn notice_looks_like_error(notice: &str) -> bool {
    let trimmed = notice.trim();
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("could not ")
        || lower.starts_with("failed ")
        || lower.starts_with("cannot ")
        || lower.starts_with("error")
        || lower.starts_with("invalid ")
        || lower.starts_with("paste ")
        || lower.starts_with("no ")
}

fn truncate_display(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_string();
    }
    let mut out = String::new();
    for grapheme in text.graphemes(true) {
        if out.width() + grapheme.width() + 1 > width {
            break;
        }
        out.push_str(grapheme);
    }
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values() -> SettingsValues {
        SettingsValues {
            provider: Some(CodingProvider::Codex),
            model: Some("gpt-6.1-sol".into()),
            effort: Some("high".into()),
            fast: false,
            ultrafast: false,
            speed_support: borg_remote::SpeedSupport {
                fast: true,
                ultrafast: false,
            },
            permission_mode: Some(PermissionMode::FullAccess),
            response_language: Some(ResponseLanguage::English),
            steer_active: true,
            streaming: ResponseStreaming::Paragraph,
            diff_expansion: DiffExpansionPolicy::UntilNextAction,
            auto_expand_tools: false,
            auto_expand_thinking: true,
            tool_click: ToolClickBehavior::Fullscreen,
            action_descriptors: true,
            wrap_action_rows: false,
            show_done_at: true,
            ui_language: UiLanguage::English,
            user_label: "user".into(),
            assistant_label: "borg".into(),
            colours: [
                ("#4aa3ff".into(), Color::Rgb(74, 163, 255)),
                ("#ffffff".into(), Color::White),
                ("#ff8e24".into(), Color::Rgb(255, 142, 36)),
                ("#ffffff".into(), Color::White),
            ],
            cursor: ComposerCursorStyle::Bar,
            icons: IconStyle::Unicode,
            running_sweeps: true,
            refresh_fps: 120,
            notifications: CompletionAlertPolicy::Unfocused,
            sound: CompletionAlertPolicy::Off,
            prevent_sleep: true,
            prevent_lid_sleep: false,
            auto_copy: true,
            key_hints: true,
            thread_titles: ThreadTitleScope::SameProvider,
            commit_model: borg_remote::DEFAULT_HELPER_MODEL.to_string(),
            title_model: borg_remote::DEFAULT_HELPER_MODEL.to_string(),
            configured_models: Vec::new(),
            custom_providers: Default::default(),
            lanes: Vec::new(),
            pinned_models: Vec::new(),
            fallback_chain: Vec::new(),
            fallback_editable: true,
            streaming_refresh_fps: 120,
            layout: Default::default(),
            capture: Default::default(),
        }
    }

    // Opening a provider from elsewhere (a sign-in, the /login picker) lands
    // on that provider's own page, and Esc returns to the overview on it.
    #[test]
    fn opening_a_provider_shows_its_page_and_esc_returns_to_it() {
        use borg_provider::subscriptions::{Lane, Strategy};
        let mut values = values();
        values.lanes = Lane::ALL
            .iter()
            .map(|lane| LaneView {
                lane: *lane,
                strategy: Strategy::Manual,
                accounts: Vec::new(),
                sign_in: None,
            })
            .collect();
        let opencode = Lane::ALL
            .iter()
            .position(|lane| *lane == Lane::OpenCode)
            .unwrap();
        let mut screen = SettingsScreen::default();
        screen.show_lane(Lane::OpenCode);
        let rows = screen.rows(&values);
        let page: Vec<_> = screen
            .visible(&rows)
            .iter()
            .map(|index| rows[*index].id)
            .collect();
        assert_eq!(page[0], SettingId::LaneBack);
        assert!(page.contains(&SettingId::LaneName(opencode)));
        assert!(!page.iter().any(|id| matches!(id, SettingId::Lane(_))));
        screen.handle_key(KeyEvent::from(KeyCode::Esc), &rows);
        let rows = screen.rows(&values);
        assert_eq!(
            screen.selected_row(&rows).unwrap().id,
            SettingId::Lane(opencode)
        );
    }

    /// The panel is sized to the section it shows, so the description follows
    /// the rows it explains instead of being stranded at the bottom of an
    /// empty screen, and the keys keep a row of air above them.
    #[test]
    fn settings_fit_their_section_and_keep_the_help_readable() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        fn screen(width: u16, height: u16) -> Vec<String> {
            let mut rows = setting_rows(&values());
            rows.extend(models::list_rows(&[], &[], true, ""));
            let mut screen = SettingsScreen::default();
            screen.set_section(
                SettingsSection::ALL
                    .iter()
                    .position(|section| *section == SettingsSection::Models)
                    .unwrap(),
            );
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|frame| screen.render(frame, &rows, None, "*"))
                .unwrap();
            let buffer = terminal.backend().buffer();
            (0..buffer.area.height)
                .map(|y| {
                    let mut line = String::new();
                    for x in 0..buffer.area.width {
                        line.push_str(buffer[(x, y)].symbol());
                    }
                    line.trim_end().to_string()
                })
                .collect()
        }

        // A tall window no longer leaves the hint floating far below the rows.
        let wide = screen(200, 56);
        let hint = wide
            .iter()
            .position(|line| line.contains("No models pinned yet"))
            .expect("the focused row's description is drawn");
        let last_row = wide
            .iter()
            .position(|line| line.contains("System"))
            .expect("the section list is drawn");
        assert!(
            hint - last_row <= 3,
            "the description follows the rows it belongs to: {wide:#?}"
        );
        let keys = wide.iter().rposition(|line| !line.is_empty()).unwrap();
        assert!(wide[keys].contains("Esc close"));
        assert!(
            wide[keys - 1].is_empty(),
            "the keys keep a row of air: {wide:#?}"
        );

        // A narrow window fits the whole hint instead of cutting it mid-word.
        let narrow = screen(80, 22);
        assert!(
            narrow.iter().any(|line| line.contains("machine.")),
            "the hint is elided, never clipped: {narrow:#?}"
        );
        let keys = narrow.iter().rposition(|line| !line.is_empty()).unwrap();
        assert!(narrow[keys].contains("Esc close"));

        // The overflow marker never lands on a row's own control.
        let short = screen(60, 14);
        assert!(
            short
                .iter()
                .all(|line| !(line.contains("Empty") && line.contains("more"))),
            "the marker belongs on the rule: {short:#?}"
        );

        // Below the floor the screen says so rather than drawing a broken panel.
        assert!(
            screen(30, 9)
                .iter()
                .any(|line| line.contains("larger window"))
        );
    }

    #[test]
    fn recent_directory_limit_defaults_to_five_and_validates_edits() {
        let values = values();
        let rows = setting_rows(&values);
        let row = rows
            .iter()
            .find(|row| row.id == SettingId::RecentDirectories)
            .expect("recent directories setting");
        assert!(matches!(&row.control, SettingControl::Text(value) if value == "5"));

        let mut screen = SettingsScreen::default();
        screen.set_section(
            SettingsSection::ALL
                .iter()
                .position(|section| *section == SettingsSection::Appearance)
                .unwrap(),
        );
        let rows = screen.rows(&values);
        screen.selected = screen
            .visible(&rows)
            .iter()
            .position(|index| rows[*index].id == SettingId::RecentDirectories)
            .unwrap();
        assert!(matches!(
            screen.handle_key(KeyEvent::from(KeyCode::Enter), &rows),
            SettingsEffect::None
        ));
        screen.handle_key(KeyEvent::from(KeyCode::Backspace), &rows);
        for character in ['1', '2'] {
            screen.handle_key(
                KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
                &rows,
            );
        }
        assert!(matches!(
            screen.handle_key(KeyEvent::from(KeyCode::Enter), &rows),
            SettingsEffect::Apply(action) if matches!(action.as_ref(), UiAction::SetRecentDirectoryLimit(12))
        ));

        screen.handle_key(KeyEvent::from(KeyCode::Enter), &rows);
        screen.handle_key(KeyEvent::from(KeyCode::Backspace), &rows);
        screen.handle_key(KeyEvent::from(KeyCode::Backspace), &rows);
        for character in ['2', '1'] {
            screen.handle_key(
                KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
                &rows,
            );
        }
        assert!(matches!(
            screen.handle_key(KeyEvent::from(KeyCode::Enter), &rows),
            SettingsEffect::None
        ));
        assert!(
            screen
                .error
                .as_deref()
                .is_some_and(|error| error.contains("0 to 20"))
        );
        assert!(screen.editing.is_some());
    }

    /// Pasting while an API key row is selected must open masked inline
    /// editing instead of leaking the secret into the plaintext search bar.
    #[test]
    fn pasting_on_api_key_row_never_leaks_into_search() {
        use borg_provider::subscriptions::{AccountKind, Lane, Strategy};

        let mut values = values();
        values.lanes = vec![LaneView {
            lane: Lane::OpenRouter,
            strategy: Strategy::Drain,
            accounts: vec![logins::AccountView {
                kind: AccountKind::ApiKey,
                name: "Profile 1".to_string(),
                active: true,
                usage: None,
                detail: None,
            }],
            sign_in: None,
        }];
        let mut screen = SettingsScreen::default();
        screen.show_lane(Lane::OpenRouter);
        let rows = screen.rows(&values);
        let save_idx = screen
            .visible(&rows)
            .iter()
            .position(|index| matches!(rows[*index].id, SettingId::LaneSaveKey(..)))
            .expect("Add API key row");
        screen.selected = save_idx;

        screen.paste("sk-or-secret-123", &rows);
        assert!(screen.query.is_empty());
        assert!(matches!(
            screen.handle_key(KeyEvent::from(KeyCode::Enter), &rows),
            SettingsEffect::Apply(action)
                if matches!(
                    action.as_ref(),
                    UiAction::AddKeyAccount { lane: Lane::OpenRouter, key, .. }
                        if key == "sk-or-secret-123"
                )
        ));
    }

    /// A choice the screen draws but cannot apply is a dead control: the
    /// click does nothing and the setting silently stays as it was.
    #[test]
    fn every_offered_choice_applies() {
        for row in setting_rows(&values()) {
            if let SettingControl::Choice { options, .. } = &row.control
                && row.enabled
            {
                for index in 0..options.len() {
                    assert!(
                        choice_action(&row, index).is_some(),
                        "{} option {index} has no action",
                        row.label
                    );
                }
            }
        }
    }
}
