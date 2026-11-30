use crate::composer::{self, Composer, PastedImage, PrivateSubmitted, Submitted};
use borg_dictation::{DictationUpdate, DictationWorker};
use borg_ui::{
    ApprovalDecision, CodingProvider, FrontendCommand, ModelOption, PromptDelivery,
    ResponseLanguage, SessionView,
    local::{LocalSessionOption, LocalSessionUpdate, LocalSessionWorker},
    localization::{UiLanguage, text as ui_text},
    palette,
    preferences::EditorPreferences,
    timeline::{TimelineEntry, TimelineKind, subagent_lifecycle_detail, tool_lifecycle_label},
};
use gpui::{
    App, Application, Bounds, Context, Entity, Focusable, FontStyle, FontWeight, HighlightStyle,
    KeyBinding, ListAlignment, ListState, PathPromptOptions, SharedString, StyledText, Window,
    WindowBounds, WindowOptions, div, list, prelude::*, px, rgb, size,
};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use uuid::Uuid;

gpui::actions!(borg_gui, [Interrupt, Escape, ToggleHelp]);

/// Bundled, so every machine renders the same text and Nerd Font icons.
const UI_FONT: &str = "JetBrainsMono Nerd Font Mono";
const UI_FONT_FILES: [&[u8]; 4] = [
    include_bytes!("../assets/fonts/JetBrainsMonoNerdFontMono-Regular.ttf"),
    include_bytes!("../assets/fonts/JetBrainsMonoNerdFontMono-Bold.ttf"),
    include_bytes!("../assets/fonts/JetBrainsMonoNerdFontMono-Italic.ttf"),
    include_bytes!("../assets/fonts/JetBrainsMonoNerdFontMono-BoldItalic.ttf"),
];

fn shared_prefix_len<T>(old: &[Arc<T>], new: &[Arc<T>]) -> usize {
    old.iter()
        .zip(new)
        .take_while(|(old, new)| Arc::ptr_eq(old, new))
        .count()
}

fn rich_text_element(rich: &borg_ui::markdown::RichText) -> StyledText {
    let highlights = rich.spans.iter().map(|span| {
        let mut style = HighlightStyle::default();
        if span.style.strong || span.style.heading {
            style = style.highlight(FontWeight::BOLD.into());
        }
        if span.style.emphasis {
            style = style.highlight(FontStyle::Italic.into());
        }
        if span.style.code {
            style.color = Some(rgb(palette::BLUE).into());
            style.background_color = Some(rgb(palette::SURFACE_RAISED).into());
        } else if span.style.link {
            style.color = Some(rgb(palette::BLUE).into());
        } else if span.style.heading {
            style.color = Some(rgb(palette::ORANGE).into());
        }
        (span.range.clone(), style)
    });
    StyledText::new(rich.text.clone()).with_highlights(highlights)
}

fn provider_request_revision(view: &SessionView, id: &str) -> Option<Uuid> {
    view.history
        .iter()
        .rev()
        .find_map(|event| match &event.kind {
            borg_ui::SessionEventKind::ProviderInteractionRequested { interaction_id, .. }
                if interaction_id == id =>
            {
                Some(event.id)
            }
            _ => None,
        })
}

struct BorgGui {
    worker: Option<LocalSessionWorker>,
    view: Option<SessionView>,
    composer: Entity<Composer>,
    error: Option<String>,
    delivery: PromptDelivery,
    root_session_id: Option<Uuid>,
    timeline: Arc<Vec<Arc<TimelineEntry>>>,
    transcript_state: ListState,
    attachments: Vec<PathBuf>,
    suspended_private_attachments: Option<Vec<PathBuf>>,
    sessions: Vec<LocalSessionOption>,
    sessions_open: bool,
    models_open: bool,
    speed_open: bool,
    model_options: Vec<ModelOption>,
    dictation: Option<DictationWorker>,
    dictation_status: SharedString,
    help_open: bool,
    info_panel: Option<(SharedString, SharedString)>,
    expanded_entries: HashSet<String>,
    temporary_attachments: HashSet<PathBuf>,
    ui_language: UiLanguage,
}

impl BorgGui {
    fn new(
        worker: Option<LocalSessionWorker>,
        composer: Entity<Composer>,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.subscribe(&composer, |this, _, event: &PrivateSubmitted, cx| {
            let active =
                event
                    .request
                    .as_ref()
                    .and_then(|(source_session_id, id, expected_request)| {
                        let view = this.view.as_ref()?;
                        if view.session_id != *source_session_id
                            || view.state.pending_provider_interaction_id.as_deref()
                                != Some(id.as_str())
                            || expected_request.is_some_and(|revision| {
                                provider_request_revision(view, id) != Some(revision)
                            })
                        {
                            return None;
                        }
                        Some((
                            *source_session_id,
                            id.clone(),
                            *expected_request,
                            view.state.pending_provider_interaction_kind.clone()?,
                            view.state.pending_provider_interaction_payload.clone()?,
                        ))
                    });
            if let Some((source_session_id, interaction_id, expected_request, kind, payload)) =
                active
                && borg_ui::provider_interaction_contains_secret(&payload)
            {
                match borg_ui::provider_interaction_response(&kind, &payload, &event.text) {
                    Ok(response) => this.send(FrontendCommand::RespondToProviderInteraction {
                        source_session_id,
                        interaction_id,
                        expected_request,
                        response: borg_ui::SensitiveInteractionResponse::new(response),
                    }),
                    Err(_) => {
                        this.error = Some(
                            "Private input was not sent; re-enter it for the active request".into(),
                        )
                    }
                }
            } else {
                this.error =
                    Some("Private input request expired or changed; value was not sent".into());
            }
            cx.notify();
        })
        .detach();
        cx.subscribe(&composer, |this, _, event: &Submitted, cx| {
            if let Some((source_session_id, expected_request, interaction_id, kind, payload)) =
                this.view.as_ref().and_then(|view| {
                    Some((
                        view.session_id,
                        provider_request_revision(
                            view,
                            view.state.pending_provider_interaction_id.as_deref()?,
                        ),
                        view.state.pending_provider_interaction_id.clone()?,
                        view.state.pending_provider_interaction_kind.clone()?,
                        view.state.pending_provider_interaction_payload.clone()?,
                    ))
                })
            {
                if borg_ui::provider_interaction_contains_secret(&payload) {
                    this.composer
                        .update(cx, |composer, cx| composer.append_recalled(&event.0, cx));
                    this.error = Some(
                        "Private request arrived; ordinary input was retained as a draft".into(),
                    );
                    cx.notify();
                    return;
                }
                if !this.attachments.is_empty() {
                    this.error = Some("Provider input responses cannot include attachments".into());
                } else {
                    match borg_ui::provider_interaction_response(&kind, &payload, &event.0) {
                        Ok(response) => this.send(FrontendCommand::RespondToProviderInteraction {
                            source_session_id,
                            interaction_id,
                            expected_request,
                            response: borg_ui::SensitiveInteractionResponse::new(response),
                        }),
                        Err(error) => this.error = Some(error.to_string()),
                    }
                }
                cx.notify();
                return;
            }
            if let Some(value) = event.0.trim().strip_prefix("/ui-language ") {
                match UiLanguage::parse(value) {
                    Some(language) => {
                        let mut preferences = EditorPreferences::load().unwrap_or_default();
                        let previous = preferences.clone();
                        preferences.presentation.ui_language = language;
                        match preferences.save_changes(&previous) {
                            Ok(()) => {
                                this.ui_language = language;
                                this.info_panel = Some((
                                    ui_text(language, "Interface language").into(),
                                    language.name().into(),
                                ));
                            }
                            Err(error) => this.error = Some(error.to_string()),
                        }
                    }
                    None => {
                        this.error = Some(
                            "Unknown interface language. Use auto, en, zh-Hans, es, or ru.".into(),
                        )
                    }
                }
                cx.notify();
                return;
            }
            match event.0.trim() {
                "/copy" => {
                    if let Some(entry) = this
                        .timeline
                        .iter()
                        .rev()
                        .find(|entry| entry.kind == TimelineKind::Assistant)
                    {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(entry.body.clone()));
                    } else {
                        this.error = Some("There is no assistant response to copy".into());
                    }
                    cx.notify();
                    return;
                }
                "/dictate" => {
                    match this.dictation.as_ref() {
                        Some(dictation) => {
                            if let Err(error) = dictation.toggle() {
                                this.error = Some(error.to_string());
                            }
                        }
                        None => this.error = Some("Dictation is unavailable".into()),
                    }
                    cx.notify();
                    return;
                }
                "/resume" => {
                    this.sessions_open = true;
                    cx.notify();
                    return;
                }
                "/fast" => {
                    this.speed_open = true;
                    cx.notify();
                    return;
                }
                "/model" => {
                    this.open_model_picker();
                    cx.notify();
                    return;
                }
                "/login" => {
                    if let Some(provider) = this
                        .view
                        .as_ref()
                        .and_then(|view| view.state.configuration.as_ref())
                        .map(|configuration| configuration.provider)
                    {
                        this.info_panel = Some((
                            format!("{} LOGIN", provider.label().to_uppercase()).into(),
                            "Starting native browser/device login…".into(),
                        ));
                        this.send(FrontendCommand::LoginProvider(provider));
                    } else {
                        this.error = Some("This session does not have a provider yet".into());
                    }
                    cx.notify();
                    return;
                }
                "/help" => {
                    this.help_open = true;
                    cx.notify();
                    return;
                }
                "/settings" => {
                    this.open_settings_info();
                    cx.notify();
                    return;
                }
                "/lsp" => {
                    this.send(FrontendCommand::Inspect(
                        borg_ui::FrontendInspection::LanguageServers,
                    ));
                    cx.notify();
                    return;
                }
                "/extensions" => {
                    this.send(FrontendCommand::Inspect(
                        borg_ui::FrontendInspection::Extensions,
                    ));
                    cx.notify();
                    return;
                }
                "/customize" => {
                    this.send(FrontendCommand::Inspect(
                        borg_ui::FrontendInspection::Customization,
                    ));
                    cx.notify();
                    return;
                }
                "/usage" | "/status" => {
                    this.open_usage_info();
                    cx.notify();
                    return;
                }
                "/goal" | "/goal view" => {
                    this.open_goal_info();
                    cx.notify();
                    return;
                }
                "/todo" | "/todos" | "/todo view" | "/todos view" => {
                    this.open_todo_info();
                    cx.notify();
                    return;
                }
                _ => {}
            }
            let provider = this
                .view
                .as_ref()
                .and_then(|view| view.state.configuration.as_ref())
                .map(|configuration| configuration.provider)
                .unwrap_or(CodingProvider::Codex);
            let todos = this
                .view
                .as_ref()
                .map(|view| view.state.todos.as_slice())
                .unwrap_or_default();
            match borg_ui::parse_submission(&event.0, provider, this.delivery, todos) {
                Ok(FrontendCommand::SubmitPrompt { text, delivery, .. }) => {
                    let attachments = std::mem::take(&mut this.attachments);
                    this.send(FrontendCommand::SubmitPrompt {
                        text,
                        attachments,
                        delivery,
                    });
                }
                Ok(FrontendCommand::SubmitDirectorPrompt { text, delivery, .. }) => {
                    let attachments = std::mem::take(&mut this.attachments);
                    this.send(FrontendCommand::SubmitDirectorPrompt {
                        text,
                        attachments,
                        delivery,
                    });
                }
                Ok(FrontendCommand::ControlPeer {
                    target,
                    intent,
                    delivery,
                    ..
                }) => {
                    let attachments = std::mem::take(&mut this.attachments);
                    this.send(FrontendCommand::ControlPeer {
                        target,
                        intent,
                        attachments,
                        delivery,
                    });
                }
                Ok(command) => this.send(command),
                Err(error) => this.error = Some(error.to_string()),
            }
            cx.notify();
        })
        .detach();
        cx.subscribe(&composer, |_this, _, event: &PastedImage, cx| {
            let extension = match event.0.format {
                gpui::ImageFormat::Png => "png",
                gpui::ImageFormat::Jpeg => "jpg",
                gpui::ImageFormat::Webp => "webp",
                gpui::ImageFormat::Gif => "gif",
                gpui::ImageFormat::Svg => "svg",
                gpui::ImageFormat::Bmp => "bmp",
                gpui::ImageFormat::Tiff => "tiff",
            };
            let directory = std::env::temp_dir().join("borg-gui-attachments");
            let path = directory.join(format!("{}.{}", Uuid::new_v4(), extension));
            let bytes = event.0.bytes.clone();
            let write = cx.background_executor().spawn(async move {
                std::fs::create_dir_all(&directory)
                    .and_then(|_| std::fs::write(&path, bytes))
                    .map(|_| path)
            });
            cx.spawn(async move |this, cx| {
                let result = write.await;
                let _ = this.update(cx, |this, cx| {
                    match result {
                        Ok(path) => {
                            this.temporary_attachments.insert(path.clone());
                            this.attachments.push(path);
                        }
                        Err(error) => {
                            this.error = Some(format!("Could not save pasted image: {error}"))
                        }
                    }
                    cx.notify();
                });
            })
            .detach();
        })
        .detach();
        let updates = worker.as_ref().map(LocalSessionWorker::updates);
        let dictation = DictationWorker::start().ok();
        let dictation_updates = dictation.as_ref().map(DictationWorker::updates);
        let mut this = Self {
            worker,
            view: None,
            composer,
            error: None,
            delivery: PromptDelivery::Steer,
            root_session_id: None,
            timeline: Arc::new(Vec::new()),
            transcript_state: ListState::new(0, ListAlignment::Bottom, px(320.)),
            attachments: Vec::new(),
            suspended_private_attachments: None,
            sessions: Vec::new(),
            sessions_open: false,
            models_open: false,
            speed_open: false,
            model_options: Vec::new(),
            dictation,
            dictation_status: "dictate".into(),
            help_open: false,
            info_panel: None,
            expanded_entries: HashSet::new(),
            temporary_attachments: HashSet::new(),
            ui_language: EditorPreferences::load()
                .unwrap_or_default()
                .presentation
                .ui_language,
        };
        if let Some(updates) = updates {
            this.schedule_updates(updates, cx);
        }
        if let Some(updates) = dictation_updates {
            this.schedule_dictation(updates, cx);
        }
        this
    }

    fn schedule_updates(
        &mut self,
        updates: async_channel::Receiver<LocalSessionUpdate>,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            while let Ok(update) = updates.recv().await {
                if this
                    .update(cx, |this, cx| {
                        match update {
                            LocalSessionUpdate::Presentation(presentation) => {
                                let presentation = *presentation;
                                this.composer.update(cx, |composer, _| {
                                    composer.set_history(&presentation.composer_history)
                                });
                                let view = presentation.view;
                                this.root_session_id = Some(presentation.root_session_id);
                                if this
                                    .view
                                    .as_ref()
                                    .is_none_or(|current| current.session_id != view.session_id)
                                {
                                    this.transcript_state.reset(presentation.timeline.len());
                                    this.expanded_entries.clear();
                                } else {
                                    let common_prefix =
                                        shared_prefix_len(&this.timeline, &presentation.timeline);
                                    this.transcript_state.splice(
                                        common_prefix..this.timeline.len(),
                                        presentation.timeline.len() - common_prefix,
                                    );
                                }
                                this.timeline = presentation.timeline;
                                let secret = view
                                    .state
                                    .pending_provider_interaction_payload
                                    .as_ref()
                                    .is_some_and(borg_ui::provider_interaction_contains_secret);
                                if secret && this.suspended_private_attachments.is_none() {
                                    this.suspended_private_attachments =
                                        Some(std::mem::take(&mut this.attachments));
                                } else if !secret
                                    && let Some(attachments) =
                                        this.suspended_private_attachments.take()
                                {
                                    this.attachments.extend(attachments);
                                }
                                this.composer.update(cx, |composer, cx| {
                                    composer.set_secret(
                                        secret,
                                        view.state.pending_provider_interaction_id.as_ref().map(
                                            |id| {
                                                (
                                                    view.session_id,
                                                    id.clone(),
                                                    provider_request_revision(&view, id),
                                                )
                                            },
                                        ),
                                        cx,
                                    );
                                    composer.set_ultrathink(view.state.configuration.as_ref().map(
                                        |configuration| {
                                            (configuration.provider, configuration.model.clone())
                                        },
                                    ));
                                });
                                this.view = Some(view);
                            }
                            LocalSessionUpdate::Sessions(sessions) => this.sessions = sessions,
                            LocalSessionUpdate::RestoreComposer { text, attachments } => {
                                this.composer
                                    .update(cx, |composer, cx| composer.append_recalled(&text, cx));
                                this.attachments.extend(attachments);
                            }
                            LocalSessionUpdate::Info { title, body } => {
                                this.info_panel = Some((title.into(), body.into()));
                            }
                            LocalSessionUpdate::Error(error) => this.error = Some(error),
                        }
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    fn schedule_dictation(
        &mut self,
        updates: async_channel::Receiver<DictationUpdate>,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            while let Ok(update) = updates.recv().await {
                if this
                    .update(cx, |this, cx| {
                        match update {
                            DictationUpdate::Preparing => {
                                this.dictation_status = "preparing…".into()
                            }
                            DictationUpdate::Recording => {
                                this.dictation_status = "recording".into()
                            }
                            DictationUpdate::Transcribing => {
                                this.dictation_status = "transcribing…".into()
                            }
                            DictationUpdate::Transcript(text) => {
                                this.dictation_status = "dictate".into();
                                this.composer
                                    .update(cx, |composer, cx| composer.append_text(&text, cx));
                            }
                            DictationUpdate::Error(error) => {
                                this.dictation_status = "dictate".into();
                                this.error = Some(error);
                            }
                        }
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    fn send(&mut self, command: FrontendCommand) {
        let command = match command {
            FrontendCommand::ApplyTodo(action)
                if self
                    .view
                    .as_ref()
                    .is_some_and(|view| Some(view.session_id) != self.root_session_id) =>
            {
                FrontendCommand::ApplyAgentTodo {
                    target_session_id: self.view.as_ref().expect("selected view").session_id,
                    action,
                }
            }
            command => command,
        };
        if let Some(worker) = &self.worker
            && let Err(error) = worker.send(command)
        {
            self.error = Some(error.to_string());
        }
    }
    fn interrupt(&mut self, _: &gpui::ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.send(FrontendCommand::Interrupt);
        cx.notify();
    }
    fn interrupt_action(&mut self, _: &Interrupt, _: &mut Window, cx: &mut Context<Self>) {
        self.send(FrontendCommand::Interrupt);
        cx.notify();
    }
    fn escape_action(&mut self, _: &Escape, _: &mut Window, cx: &mut Context<Self>) {
        if self.info_panel.is_some() {
            self.info_panel = None;
        } else if self.help_open {
            self.help_open = false;
        } else if self.sessions_open {
            self.sessions_open = false;
        } else if self.speed_open {
            self.speed_open = false;
        } else if self.models_open {
            self.models_open = false;
        } else {
            self.send(FrontendCommand::Interrupt);
        }
        cx.notify();
    }
    fn toggle_help_action(&mut self, _: &ToggleHelp, _: &mut Window, cx: &mut Context<Self>) {
        self.info_panel = None;
        self.help_open = !self.help_open;
        cx.notify();
    }
    fn toggle_help(&mut self, _: &gpui::ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.info_panel = None;
        self.help_open = !self.help_open;
        cx.notify();
    }

    fn close_info(&mut self, _: &gpui::ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.info_panel = None;
        cx.notify();
    }

    fn open_usage_info(&mut self) {
        let Some(view) = &self.view else {
            self.error = Some("No local session is open".into());
            return;
        };
        let usage = &view.state.usage;
        let context = match (usage.context_tokens, usage.context_window_tokens) {
            (Some(used), Some(window)) => format!("{used} / {window} tokens"),
            _ => "not reported".into(),
        };
        let cost = usage
            .cost_usd
            .map(|value| format!("${value:.4}"))
            .unwrap_or_else(|| "not reported".into());
        self.info_panel = Some((
            "SESSION USAGE".into(),
            format!(
                "Calls              {}\nInput tokens       {}\nCached input       {}\nCache creation     {}\nOutput tokens      {}\nTotal tokens       {}\nProvider time      {:.1}s\nContext            {}\nCost               {}\nCost basis         {}",
                usage.calls,
                usage.input_tokens,
                usage.cached_input_tokens,
                usage.cache_creation_input_tokens,
                usage.output_tokens,
                usage.total_tokens,
                usage.provider_duration_ms as f64 / 1_000.0,
                context,
                cost,
                usage.cost_basis,
            )
            .into(),
        ));
    }

    fn show_usage(&mut self, _: &gpui::ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.open_usage_info();
        cx.notify();
    }

    fn show_goal(&mut self, _: &gpui::ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.open_goal_info();
        cx.notify();
    }

    fn open_settings_info(&mut self) {
        let Some(view) = &self.view else {
            self.error = Some("No local session is open".into());
            return;
        };
        let configuration = view.state.configuration.as_ref();
        let mut body = match configuration {
            Some(configuration) => format!(
                "Model              {}\nProvider           {}\nEffort             {}\nSpeed tier         {}\nPermission         {}\nResponse language  {}\nWorking directory  {}",
                configuration.model.as_deref().unwrap_or("provider default"),
                configuration.provider.label(),
                configuration
                    .effort
                    .as_deref()
                    .unwrap_or("provider default"),
                if configuration.ultrafast {
                    "ultrafast"
                } else if configuration.fast {
                    "fast"
                } else {
                    "standard"
                },
                format!("{:?}", configuration.permission_mode).to_lowercase(),
                configuration.response_language.code(),
                configuration.cwd.display(),
            ),
            None => "This session is not configured yet.".into(),
        };
        if !view.state.provider_capabilities.is_empty() {
            body.push_str("\n\nPROVIDERS\n");
            for capability in &view.state.provider_capabilities {
                let state = if capability.can_spawn {
                    "ready"
                } else if capability.authenticated {
                    "authenticated, unavailable"
                } else if capability.installed {
                    "login required"
                } else {
                    "not installed"
                };
                body.push_str(&format!("{:<18} {state}\n", capability.provider.label()));
            }
        }
        self.info_panel = Some(("SESSION SETTINGS".into(), body.into()));
    }

    fn open_goal_info(&mut self) {
        let body = self
            .view
            .as_ref()
            .and_then(|view| view.state.goal.as_ref())
            .map(|goal| format!("Status   {:?}\nObjective\n{}", goal.status, goal.objective))
            .unwrap_or_else(|| {
                "No durable goal is active. Use /goal OBJECTIVE to create one.".into()
            });
        self.info_panel = Some(("DURABLE GOAL".into(), body.into()));
    }

    fn open_todo_info(&mut self) {
        let items = self
            .view
            .as_ref()
            .map(|view| view.state.todos.as_slice())
            .unwrap_or_default();
        let body = if items.is_empty() {
            "No durable todo items. Use /todo add TEXT to add one.".into()
        } else {
            items
                .iter()
                .enumerate()
                .map(|(index, item)| format!("{}. [{:?}] {}", index + 1, item.status, item.content))
                .collect::<Vec<_>>()
                .join("\n")
        };
        self.info_panel = Some(("DURABLE TODO".into(), body.into()));
    }
    fn approve_once(&mut self, _: &gpui::ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.send(FrontendCommand::Approve(ApprovalDecision::AllowOnce));
        cx.notify();
    }
    fn deny(&mut self, _: &gpui::ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.send(FrontendCommand::Approve(ApprovalDecision::Deny));
        cx.notify();
    }
    fn approve_session(&mut self, _: &gpui::ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.send(FrontendCommand::Approve(ApprovalDecision::AllowSession));
        cx.notify();
    }
    fn cancel_provider_input(
        &mut self,
        _: &gpui::ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some((source_session_id, expected_request, interaction_id, kind)) =
            self.view.as_ref().and_then(|view| {
                Some((
                    view.session_id,
                    provider_request_revision(
                        view,
                        view.state.pending_provider_interaction_id.as_deref()?,
                    ),
                    view.state.pending_provider_interaction_id.clone()?,
                    view.state.pending_provider_interaction_kind.clone()?,
                ))
            })
        {
            self.send(FrontendCommand::RespondToProviderInteraction {
                source_session_id,
                interaction_id,
                expected_request,
                response: borg_ui::SensitiveInteractionResponse::new(
                    borg_ui::cancelled_provider_interaction_response(&kind),
                ),
            });
            cx.notify();
        }
    }

    fn toggle_delivery(&mut self, _: &gpui::ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.delivery = match self.delivery {
            PromptDelivery::Steer => PromptDelivery::Queue,
            PromptDelivery::Queue => PromptDelivery::Steer,
        };
        cx.notify();
    }
    fn edit_model(&mut self, _: &gpui::ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let _ = window;
        self.open_model_picker();
        cx.notify();
    }
    fn login_current_provider(
        &mut self,
        _: &gpui::ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(provider) = self
            .view
            .as_ref()
            .and_then(|view| view.state.configuration.as_ref())
            .map(|configuration| configuration.provider)
        else {
            self.error = Some("This session does not have a provider yet".into());
            cx.notify();
            return;
        };
        self.info_panel = Some((
            format!("{} LOGIN", provider.label().to_uppercase()).into(),
            "Starting native browser/device login…".into(),
        ));
        self.send(FrontendCommand::LoginProvider(provider));
        cx.notify();
    }
    fn open_model_picker(&mut self) {
        let Some(configuration) = self
            .view
            .as_ref()
            .and_then(|view| view.state.configuration.as_ref())
        else {
            self.error = Some("This session is not configured yet".into());
            return;
        };
        self.model_options =
            borg_ui::model_options(configuration.provider, configuration.model.as_deref());
        self.models_open = true;
    }
    fn cycle_effort(&mut self, _: &gpui::ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        const LEVELS: &[&str] = &["low", "medium", "high", "xhigh", "max", "ultra"];
        let current = self
            .view
            .as_ref()
            .and_then(|view| view.state.configuration.as_ref())
            .and_then(|configuration| configuration.effort.as_deref());
        let next = LEVELS
            .iter()
            .position(|level| Some(*level) == current)
            .map_or(LEVELS[0], |index| LEVELS[(index + 1) % LEVELS.len()]);
        self.send(FrontendCommand::SetEffort(next.into()));
        cx.notify();
    }
    fn cycle_permission(&mut self, _: &gpui::ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        let current = self
            .view
            .as_ref()
            .and_then(|view| view.state.configuration.as_ref())
            .map(|configuration| configuration.permission_mode)
            .unwrap_or(borg_ui::PermissionMode::FullAccess);
        let next = match current {
            borg_ui::PermissionMode::FullAccess => borg_ui::PermissionMode::Auto,
            borg_ui::PermissionMode::Auto => borg_ui::PermissionMode::Manual,
            borg_ui::PermissionMode::Manual => borg_ui::PermissionMode::FullAccess,
        };
        self.send(FrontendCommand::SetPermission(next));
        cx.notify();
    }
    fn open_speed_picker(&mut self, _: &gpui::ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.speed_open = true;
        cx.notify();
    }
    fn cycle_language(&mut self, _: &gpui::ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        let current = self
            .view
            .as_ref()
            .and_then(|view| view.state.configuration.as_ref())
            .map(|configuration| configuration.response_language)
            .unwrap_or_default();
        let index = ResponseLanguage::ALL
            .iter()
            .position(|language| *language == current)
            .unwrap_or(0);
        self.send(FrontendCommand::SetLanguage(
            ResponseLanguage::ALL[(index + 1) % ResponseLanguage::ALL.len()],
        ));
        cx.notify();
    }
    fn load_older(&mut self, _: &gpui::ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.send(FrontendCommand::LoadOlderHistory);
        cx.notify();
    }
    fn focus_root(&mut self, _: &gpui::ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.send(FrontendCommand::FocusAgent(None));
        cx.notify();
    }
    fn choose_attachments(&mut self, _: &gpui::ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach to prompt".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await {
                let _ = this.update(cx, |this, cx| {
                    this.attachments.extend(paths);
                    cx.notify();
                });
            }
        })
        .detach();
    }
    fn toggle_sessions(&mut self, _: &gpui::ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.sessions_open = !self.sessions_open;
        cx.notify();
    }
    fn new_session(&mut self, _: &gpui::ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.send(FrontendCommand::NewSession);
        self.sessions_open = false;
        cx.notify();
    }
    fn toggle_dictation(&mut self, _: &gpui::ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        match self.dictation.as_ref() {
            Some(dictation) => {
                if let Err(error) = dictation.toggle() {
                    self.error = Some(error.to_string());
                }
            }
            None => self.error = Some("Dictation is unavailable on this platform".into()),
        }
        cx.notify();
    }

    fn dismiss_error(&mut self, _: &gpui::ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.error = None;
        cx.notify();
    }

    fn status_segment(
        label: impl Into<SharedString>,
        value: impl Into<SharedString>,
        color: u32,
    ) -> impl IntoElement {
        div()
            .flex()
            .gap_1()
            .child(label.into())
            .child(div().text_color(rgb(color)).child(value.into()))
    }

    fn render_entry(
        entry: TimelineEntry,
        expanded: bool,
        view: Entity<BorgGui>,
    ) -> impl IntoElement {
        let color = match entry.kind {
            TimelineKind::User => palette::BLUE,
            TimelineKind::Assistant => palette::ORANGE,
            TimelineKind::Reasoning | TimelineKind::Tool => palette::TEXT_MUTED,
            TimelineKind::Subagent => palette::PINK,
            TimelineKind::Approval => palette::PEACH,
            TimelineKind::Error => palette::RED,
            TimelineKind::Status => palette::GREEN,
        };
        let compact = matches!(
            entry.kind,
            TimelineKind::Reasoning | TimelineKind::Tool | TimelineKind::Status
        );
        let time = entry.created_at.format("%H:%M").to_string();
        let indicator = if entry.kind == TimelineKind::Tool && !entry.body.is_empty() {
            if expanded { "▾" } else { "▸" }
        } else if entry.running {
            "◆"
        } else if entry.failed {
            "×"
        } else {
            ""
        };
        let copy_body = entry.body.clone();
        let rich_body = entry.rich_body.clone();
        let title = if entry.kind == TimelineKind::Tool {
            tool_lifecycle_label(&entry.title, !entry.running).into_owned()
        } else {
            entry.title.clone()
        };
        let body_truncated = entry.body.len() > 12_000;
        let body = if entry.kind == TimelineKind::Tool && !expanded {
            String::new()
        } else if entry.body.len() > 12_000 {
            let boundary = entry.body.floor_char_boundary(12_000);
            format!(
                "{}\n… output truncated · right-click to copy full text",
                &entry.body[..boundary]
            )
        } else {
            entry.body
        };
        let rich_body = (!body.is_empty() && !body_truncated)
            .then_some(rich_body)
            .flatten();
        let has_rich_body = rich_body.is_some();
        let header = div()
            .flex()
            .items_center()
            .min_w_0()
            .overflow_hidden()
            .gap_2()
            .text_sm()
            .child(
                div()
                    .text_color(rgb(color))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title),
            )
            .when_some(entry.detail, |row, detail| {
                row.child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .text_ellipsis()
                        .text_color(rgb(palette::TEXT_MUTED))
                        .child(detail),
                )
            })
            .child(div().text_color(rgb(palette::TEXT_MUTED)).child(time))
            .child(div().text_color(rgb(color)).child(indicator))
            .when(entry.target_session_id.is_some(), |row| {
                row.child(
                    div()
                        .text_xs()
                        .text_color(rgb(palette::PINK))
                        .child("open worker ↗"),
                )
            });
        let entry_id = entry.id.clone();
        let target_session_id = entry.target_session_id;
        let worker_view = view.clone();
        let nested_margin = px((entry.depth.min(3) * 16) as f32);
        div()
            .id(SharedString::from(entry.id))
            .when(entry.depth > 0, |card| card.ml(nested_margin))
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .overflow_hidden()
            .gap_1()
            .border_l_2()
            .border_color(rgb(color))
            .bg(rgb(if compact {
                palette::CANVAS
            } else {
                palette::SURFACE_RAISED
            }))
            .px_3()
            .py_2()
            .on_mouse_up(gpui::MouseButton::Right, move |_, _, cx| {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(copy_body.clone()));
            })
            .child(header)
            .when(entry.kind == TimelineKind::Tool, |card| {
                card.cursor_pointer().on_click(move |_, _, cx| {
                    view.update(cx, |this, cx| {
                        if !this.expanded_entries.remove(&entry_id) {
                            this.expanded_entries.insert(entry_id.clone());
                        }
                        cx.notify();
                    });
                })
            })
            .when_some(target_session_id, |card, session_id| {
                card.cursor_pointer()
                    .hover(|card| card.border_color(rgb(palette::PINK)))
                    .on_click(move |_, _, cx| {
                        worker_view.update(cx, |this, cx| {
                            this.send(FrontendCommand::FocusAgent(Some(session_id)));
                            cx.notify();
                        });
                    })
            })
            .when_some(rich_body, |card, rich| {
                card.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_color(rgb(if compact {
                            palette::TEXT_MUTED
                        } else {
                            palette::TEXT
                        }))
                        .whitespace_normal()
                        .child(rich_text_element(&rich)),
                )
            })
            .when(!body.is_empty() && !has_rich_body, |card| {
                card.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_color(rgb(if compact {
                            palette::TEXT_MUTED
                        } else {
                            palette::TEXT
                        }))
                        .whitespace_normal()
                        .child(body),
                )
            })
    }
}

impl Drop for BorgGui {
    fn drop(&mut self) {
        if !self.temporary_attachments.is_empty() {
            let paths = std::mem::take(&mut self.temporary_attachments);
            let _ = std::thread::Builder::new()
                .name("borg-gui-cleanup".into())
                .spawn(move || {
                    for path in paths {
                        let _ = std::fs::remove_file(path);
                    }
                });
        }
    }
}

impl Render for BorgGui {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ui_language = self.ui_language;
        let cwd: SharedString = self
            .view
            .as_ref()
            .map(|v| v.cwd.display().to_string())
            .unwrap_or_else(|| ui_text(ui_language, "No local Borg session").into())
            .into();
        let timeline = Arc::clone(&self.timeline);
        let transcript_state = self.transcript_state.clone();
        let expanded_entries = self.expanded_entries.clone();
        let view_entity = cx.entity();
        let agents = self
            .view
            .as_ref()
            .map(|v| v.agents.clone())
            .unwrap_or_default();
        let todos = self
            .view
            .as_ref()
            .map(|view| view.state.todos.clone())
            .unwrap_or_default();
        let focused_child = self.view.as_ref().is_some_and(|view| {
            self.root_session_id
                .is_some_and(|root| root != view.session_id)
        });
        let configuration = self
            .view
            .as_ref()
            .and_then(|v| v.state.configuration.as_ref());
        let model: SharedString = configuration
            .and_then(|c| c.model.clone())
            .unwrap_or_else(|| ui_text(ui_language, "unconfigured").into())
            .into();
        let effort: SharedString = configuration
            .and_then(|c| c.effort.clone())
            .unwrap_or_else(|| ui_text(ui_language, "default").into())
            .into();
        let access: SharedString = configuration
            .map(|c| match c.permission_mode {
                borg_ui::PermissionMode::FullAccess => "full access",
                borg_ui::PermissionMode::Auto => "auto",
                borg_ui::PermissionMode::Manual => "manual",
            })
            .unwrap_or("unknown")
            .into();
        let fast = configuration.is_some_and(|c| c.fast);
        let ultrafast = configuration.is_some_and(|c| c.ultrafast);
        let speed_support = configuration.map(|c| c.speed_support).unwrap_or_default();
        let billing: Option<SharedString> = self
            .view
            .as_ref()
            .and_then(|view| {
                let configuration = view.state.configuration.as_ref()?;
                view.state
                    .provider_capabilities
                    .iter()
                    .find(|capability| capability.provider == configuration.provider)?
                    .billing_label()
            })
            .map(SharedString::from);
        let language = configuration
            .map(|configuration| configuration.response_language.code())
            .unwrap_or("auto");
        let context: SharedString = self
            .view
            .as_ref()
            .and_then(|v| {
                Some(format!(
                    "{}% context left",
                    100_u64.saturating_sub(
                        v.state.usage.context_tokens? * 100
                            / v.state.usage.context_window_tokens?.max(1)
                    )
                ))
            })
            .unwrap_or_else(|| "context —".into())
            .into();
        let status: SharedString = self
            .view
            .as_ref()
            .and_then(|v| v.state.status)
            .map(|status| format!("{status:?}").to_lowercase())
            .unwrap_or_else(|| "offline".into())
            .into();
        let goal = self
            .view
            .as_ref()
            .and_then(|v| v.goal.as_ref())
            .map(|g| g.objective.clone());
        let approval = self
            .view
            .as_ref()
            .is_some_and(|v| v.state.pending_approval_id.is_some());
        let provider_interaction = self.view.as_ref().and_then(|view| {
            let kind = view.state.pending_provider_interaction_kind.clone()?;
            let payload = view.state.pending_provider_interaction_payload.as_ref()?;
            let prompt = payload
                .get("questions")
                .and_then(serde_json::Value::as_array)
                .and_then(|questions| questions.first())
                .and_then(|question| question.get("prompt").or_else(|| question.get("header")))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("The provider needs input to continue")
                .to_string();
            let prompt = if let Some(notice) = payload
                .get("borg_private_input_notice")
                .and_then(serde_json::Value::as_str)
            {
                format!("{notice} {prompt}")
            } else {
                prompt
            };
            Some((kind, prompt))
        });
        let delivery = match self.delivery {
            PromptDelivery::Steer => "steer",
            PromptDelivery::Queue => "queue",
        };
        let login_required = self
            .view
            .as_ref()
            .and_then(|view| view.state.configuration.as_ref())
            .and_then(|configuration| {
                self.view
                    .as_ref()?
                    .state
                    .provider_capabilities
                    .iter()
                    .find(|capability| capability.provider == configuration.provider)
            })
            .is_some_and(|capability| capability.installed && !capability.authenticated);
        let attachment_labels = self
            .attachments
            .iter()
            .enumerate()
            .map(|(index, path)| {
                let label = path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string());
                (index, label)
            })
            .collect::<Vec<_>>();
        let session_options = self.sessions.clone();
        let dictation_status = self.dictation_status.clone();
        let command_help = [
            ("/ask PROFILE TEXT", "consult a second model", "/ask "),
            ("/director TEXT", "message the director", "/director "),
            ("/claude TEXT", "consult the Claude peer", "/claude "),
            ("/gpt TEXT", "consult the GPT peer", "/gpt "),
            (
                "/peer claude|gpt",
                "control a durable peer directly",
                "/peer ",
            ),
            ("/queue TEXT", "send after the active turn", "/queue "),
            ("/steer TEXT", "redirect the active turn", "/steer "),
            (
                "/goal OBJECTIVE",
                "set or control the durable goal",
                "/goal ",
            ),
            ("/todo add TEXT", "update the durable plan", "/todo add "),
            ("/model MODEL", "switch model", "/model "),
            ("/login", "reconnect the current provider", "/login"),
            ("/effort LEVEL", "change reasoning effort", "/effort "),
            ("/permission MODE", "full, auto, or manual", "/permission "),
            ("/language NAME", "change response language", "/language "),
            (
                "/ui-language NAME",
                "change interface language",
                "/ui-language ",
            ),
            ("/fast", "select a speed tier the model offers", "/fast"),
            (
                "/ultrafast on|off",
                "ultrafast tier, where the model offers it",
                "/ultrafast ",
            ),
            ("/settings", "inspect live session settings", "/settings"),
            ("/usage", "inspect tokens, time, and cost", "/usage"),
            ("/lsp", "inspect language server support", "/lsp"),
            ("/extensions", "inspect live Blu extensions", "/extensions"),
            (
                "/customize",
                "inspect effective customization",
                "/customize",
            ),
            ("/compact", "compact conversation context", "/compact"),
            ("/clear", "clear conversation context", "/clear"),
            ("/recall", "return queued input to the composer", "/recall"),
            ("/flush", "discard pending queued input", "/flush"),
            ("/copy", "copy the latest response", "/copy"),
            ("/dictate", "start or stop dictation", "/dictate"),
            ("/ext:ID:COMMAND", "run an extension command", "/ext:"),
            ("/resume", "open recent sessions", "/resume"),
            ("/interrupt", "interrupt the active turn", "/interrupt"),
            ("/quit", "stop this session", "/quit"),
        ];
        let palette_composer = self.composer.clone();
        div()
            .on_action(cx.listener(Self::interrupt_action))
            .on_action(cx.listener(Self::escape_action))
            .on_action(cx.listener(Self::toggle_help_action))
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(palette::CANVAS))
            .text_color(rgb(palette::TEXT))
            .font_family(UI_FONT)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .h(px(42.))
                    .px_4()
                    .border_b_1()
                    .border_color(rgb(palette::BORDER))
                    .bg(rgb(palette::SURFACE))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().text_color(rgb(palette::ORANGE)).child("▰"))
                            .child(div().font_weight(FontWeight::SEMIBOLD).child("BORG"))
                            .child(
                                div()
                                    .id("session-switcher")
                                    .cursor_pointer()
                                    .on_click(cx.listener(Self::toggle_sessions))
                                    .text_color(rgb(palette::TEXT_MUTED))
                                    .child(format!("{}  ▾", ui_text(ui_language, "native session"))),
                            ),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(palette::TEXT_MUTED))
                            .child(cwd),
                    ),
            )
            .when_some(goal, |root, goal| {
                root.child(
                    div()
                        .px_4()
                        .py_2()
                        .border_b_1()
                        .border_color(rgb(palette::BORDER))
                        .bg(rgb(palette::SURFACE_RAISED))
                        .text_sm()
                        .child(
                            div()
                                .flex()
                                .gap_2()
                                .id("goal-summary")
                                .cursor_pointer()
                                .on_click(cx.listener(Self::show_goal))
                                .child(div().text_color(rgb(palette::GREEN)).child(ui_text(ui_language, "GOAL")))
                                .child(div().min_w_0().overflow_hidden().text_ellipsis().child(goal)),
                        ),
                )
            })
            .when(self.sessions_open, |root| {
                root.child(
                    div()
                        .id("session-menu")
                        .absolute()
                        .top(px(46.))
                        .left(px(12.))
                        .w(px(460.))
                        .max_h(px(520.))
                        .overflow_y_scroll()
                        .border_1()
                        .border_color(rgb(palette::BORDER))
                        .bg(rgb(palette::SURFACE))
                        .p_2()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .px_2()
                                .py_1()
                                .text_xs()
                                .text_color(rgb(palette::TEXT_MUTED))
                                .child(ui_text(ui_language, "RECENT SESSIONS")),
                        )
                        .child(div().id("new-session").px_3().py_2().mb_1().cursor_pointer().text_color(rgb(palette::ORANGE)).hover(|style| style.bg(rgb(palette::SURFACE_RAISED))).on_click(cx.listener(Self::new_session)).child(format!("+ {}", ui_text(ui_language, "New session"))))
                        .children(session_options.into_iter().map(|session| {
                            let session_id = session.session_id;
                            let title = session.title.chars().take(72).collect::<String>();
                            let detail =
                                format!("{}  ·  {:?}", session.cwd.display(), session.status)
                                    .to_lowercase();
                            div()
                                .id(SharedString::from(format!("session-{session_id}")))
                                .px_3()
                                .py_2()
                                .cursor_pointer()
                                .hover(|style| style.bg(rgb(palette::SURFACE_RAISED)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.send(FrontendCommand::OpenSession(session_id));
                                    this.sessions_open = false;
                                    cx.notify();
                                }))
                                .child(div().text_sm().child(title))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(palette::TEXT_MUTED))
                                        .child(detail),
                                )
                        })),
                )
            })
            .when(self.speed_open, |root| {
                root.child(
                    div().absolute().inset_0().bg(gpui::rgba(0x00000088))
                        .flex().items_center().justify_center()
                        .child(
                            div().id("speed-picker").w(px(560.)).bg(rgb(palette::SURFACE))
                                .border_1().border_color(rgb(palette::BORDER)).p_3()
                                .flex().flex_col().gap_2()
                                .child("Speed tier · esc to close")
                                .child(div().text_xs().text_color(rgb(palette::TEXT_MUTED))
                                    .child("Faster tiers appear only when confirmed for the selected model on this account. No provider or billing fallback."))
                                .children([("Standard", FrontendCommand::SetFast(false), !fast && !ultrafast, true),
                                    ("Fast", FrontendCommand::SetFast(true), fast && !ultrafast, speed_support.fast),
                                    ("Ultrafast", FrontendCommand::SetUltrafast(true), ultrafast, speed_support.ultrafast)]
                                    .into_iter().filter(|(_, _, _, offered)| *offered)
                                    .map(|(label, command, selected, _)| (label, command, selected))
                                    .enumerate().map(|(index, (label, command, selected))| {
                                        div().id(SharedString::from(format!("speed-{index}")))
                                            .px_3().py_2().cursor_pointer()
                                            .bg(rgb(if selected { palette::SURFACE_RAISED } else { palette::SURFACE }))
                                            .hover(|style| style.bg(rgb(palette::SURFACE_RAISED)))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.send(command.clone());
                                                this.speed_open = false;
                                                cx.notify();
                                            }))
                                            .child(if selected { format!("● {label}") } else { label.to_string() })
                                    }))
                        )
                )
            })
            .when(self.models_open, |root| {
                let current = self
                    .view
                    .as_ref()
                    .and_then(|view| view.state.configuration.as_ref())
                    .and_then(|configuration| configuration.model.clone());
                let options = self.model_options.clone();
                root.child(
                    div()
                        .absolute()
                        .inset_0()
                        .bg(gpui::rgba(0x00000088))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .id("model-picker")
                                .w(px(680.))
                                .max_h(px(620.))
                                .overflow_y_scroll()
                                .border_1()
                                .border_color(rgb(palette::BORDER))
                                .bg(rgb(palette::SURFACE))
                                .p_3()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .px_2()
                                        .py_2()
                                        .child(
                                            div()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(rgb(palette::ORANGE))
                                                .child(ui_text(ui_language, "CHOOSE MODEL")),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(palette::TEXT_MUTED))
                                                .child("esc to close"),
                                        ),
                                )
                                .children(options.into_iter().enumerate().map(|(index, option)| {
                                    let selected = current.as_deref() == Some(option.id.as_str());
                                    let provider = option.provider;
                                    let model = option.id.clone();
                                    div()
                                        .id(SharedString::from(format!("model-{index}")))
                                        .px_3()
                                        .py_2()
                                        .cursor_pointer()
                                        .bg(rgb(if selected {
                                            palette::SURFACE_RAISED
                                        } else {
                                            palette::SURFACE
                                        }))
                                        .hover(|style| style.bg(rgb(palette::SURFACE_RAISED)))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.send(FrontendCommand::SetModel {
                                                provider,
                                                model: model.clone(),
                                            });
                                            this.models_open = false;
                                            cx.notify();
                                        }))
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .justify_between()
                                                .child(div().text_sm().child(option.label))
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(rgb(if selected {
                                                            palette::GREEN
                                                        } else {
                                                            palette::TEXT_MUTED
                                                        }))
                                                        .child(if selected {
                                                            "current".to_string()
                                                        } else {
                                                            option.provider.label().to_string()
                                                        }),
                                                ),
                                        )
                                        .when_some(option.detail, |row, detail| {
                                            row.child(
                                                div()
                                                    .text_xs()
                                                    .text_color(rgb(palette::TEXT_MUTED))
                                                    .child(detail),
                                            )
                                        })
                                })),
                        ),
                )
            })
            .child(
                div()
                    .flex_1()
                    .overflow_hidden()
                    .flex()
                    .child(
                        div()
                            .size_full()
                            .flex()
                            .flex_col()
                            .px_5()
                            .py_4()
                            .child(
                                div()
                                    .id("older")
                                    .mx_auto()
                                    .px_3()
                                    .py_1()
                                    .mb_2()
                                    .text_xs()
                                    .text_color(rgb(palette::TEXT_MUTED))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(rgb(palette::SURFACE_RAISED)))
                                    .on_click(cx.listener(Self::load_older))
                                    .child(ui_text(ui_language, "load earlier history")),
                            )
                            .child(
                                list(transcript_state, move |index, _, _| {
                                    let entry = timeline[index].as_ref().clone();
                                    let expanded = expanded_entries.contains(&entry.id);
                                    Self::render_entry(entry, expanded, view_entity.clone())
                                        .into_any_element()
                                })
                                .flex_1()
                                .w_full()
                                .min_w_0()
                                .gap_3(),
                            ),
                    )
                    .when(
                        !agents.is_empty() || !todos.is_empty() || focused_child,
                        |body| {
                            body.child(
                                div()
                                    .w(px(238.))
                                    .flex_none()
                                    .border_l_1()
                                    .border_color(rgb(palette::BORDER))
                                    .bg(rgb(palette::SURFACE))
                                    .p_3()
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .text_xs()
                                            .text_color(rgb(palette::TEXT_MUTED))
                                            .child(ui_text(ui_language, "TEAM"))
                                            .when(focused_child, |header| {
                                                header.child(
                                                    div()
                                                        .id("focus-root")
                                                        .cursor_pointer()
                                                        .text_color(rgb(palette::BLUE))
                                                        .on_click(cx.listener(Self::focus_root))
                                                        .child(ui_text(ui_language, "back to root")),
                                                )
                                            }),
                                    )
                                    .children(agents.into_iter().map(|agent| {
                                        let session_id = agent.session_id;
                                        let status_color = match agent.lifecycle() {
                                            borg_ui::SubagentLifecycle::WaitingOnWatchers => palette::BLUE,
                                            borg_ui::SubagentLifecycle::Failed => palette::RED,
                                            _ => palette::TEXT_MUTED,
                                        };
                                        let status = subagent_lifecycle_detail(&agent);
                                        div()
                                            .id(SharedString::from(format!("agent-{session_id}")))
                                            .border_1()
                                            .border_color(rgb(palette::BORDER))
                                            .bg(rgb(palette::CANVAS))
                                            .px_3()
                                            .py_2()
                                            .cursor_pointer()
                                            .hover(|s| s.border_color(rgb(palette::PINK)))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.send(FrontendCommand::FocusAgent(Some(
                                                    session_id,
                                                )));
                                                cx.notify();
                                            }))
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .text_color(rgb(palette::PINK))
                                                    .child(agent.task_name),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(rgb(status_color))
                                                    .child(status),
                                            )
                                    }))
                                    .when(!todos.is_empty(), |sidebar| {
                                        sidebar
                                            .child(
                                                div()
                                                    .mt_3()
                                                    .pt_3()
                                                    .border_t_1()
                                                    .border_color(rgb(palette::BORDER))
                                                    .text_xs()
                                                    .text_color(rgb(palette::TEXT_MUTED))
                                                    .child(ui_text(ui_language, "PLAN")),
                                            )
                                            .children(todos.into_iter().map(|item| {
                                                let item_id = item.id;
                                                let plan_session_id = self.view.as_ref().map(|view| view.session_id);
                                                let next_status = match item.status {
                                                    borg_ui::PlanItemStatus::Pending => borg_ui::PlanItemStatus::InProgress,
                                                    borg_ui::PlanItemStatus::InProgress => borg_ui::PlanItemStatus::Completed,
                                                    borg_ui::PlanItemStatus::Blocked => borg_ui::PlanItemStatus::Pending,
                                                    borg_ui::PlanItemStatus::AwaitingReview => borg_ui::PlanItemStatus::Completed,
                                                    borg_ui::PlanItemStatus::Completed => borg_ui::PlanItemStatus::Pending,
                                                };
                                                let (marker, color) = match item.status {
                                                    borg_ui::PlanItemStatus::Blocked => ("⊘ blocked", palette::PEACH),
                                                    borg_ui::PlanItemStatus::AwaitingReview => ("◇ awaiting review", palette::TEXT_MUTED),
                                                    borg_ui::PlanItemStatus::Pending => {
                                                        ("○", palette::TEXT_MUTED)
                                                    }
                                                    borg_ui::PlanItemStatus::InProgress => {
                                                        ("◆", palette::PEACH)
                                                    }
                                                    borg_ui::PlanItemStatus::Completed => {
                                                        ("✓", palette::GREEN)
                                                    }
                                                };
                                                div()
                                                    .id(SharedString::from(format!("todo-{item_id}")))
                                                    .flex()
                                                    .gap_2()
                                                    .text_xs()
                                                    .cursor_pointer()
                                                    .hover(|style| style.bg(rgb(palette::SURFACE_RAISED)))
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        let action = borg_ui::TodoAction::SetStatus { id: item_id, status: next_status };
                                                        if let Some(target_session_id) = plan_session_id {
                                                            this.send(FrontendCommand::ApplyAgentTodo { target_session_id, action });
                                                        }
                                                        cx.notify();
                                                    }))
                                                    .child(
                                                        div().text_color(rgb(color)).child(marker),
                                                    )
                                                    .child(
                                                        div()
                                                            .min_w_0()
                                                            .flex_1()
                                                            .whitespace_normal()
                                                            .text_color(rgb(palette::TEXT))
                                                            .child(item.content),
                                                    )
                                            }))
                                    }),
                            )
                        },
                    ),
            )
            .when_some(self.error.clone(), |root, error| {
                root.child(
                    div()
                        .mx_4()
                        .mb_2()
                        .px_3()
                        .py_2()
                        .border_1()
                        .border_color(rgb(palette::RED))
                        .text_color(rgb(palette::RED))
                        .text_sm()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(div().flex_1().child(error))
                        .child(
                            div()
                                .id("dismiss-error")
                                .cursor_pointer()
                                .text_color(rgb(palette::TEXT_MUTED))
                                .on_click(cx.listener(Self::dismiss_error))
                                .child("dismiss"),
                        ),
                )
            })
            .child(
                div()
                    .border_t_1()
                    .border_color(rgb(palette::BORDER))
                    .bg(rgb(palette::SURFACE))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .h(px(34.))
                            .px_4()
                            .text_sm()
                            .child(
                                div()
                                    .flex()
                                    .gap_3()
                                    .child(Self::status_segment("◆", status, palette::PEACH))
                                    .child("·")
                                    .child(div().id("model-setting").cursor_pointer().hover(|style| style.bg(rgb(palette::SURFACE_RAISED))).on_click(cx.listener(Self::edit_model)).child(Self::status_segment("model", model, palette::TEXT_MUTED)))
                                    .child("·")
                                    .child(div().id("effort-setting").cursor_pointer().hover(|style| style.bg(rgb(palette::SURFACE_RAISED))).on_click(cx.listener(Self::cycle_effort)).child(Self::status_segment("effort", effort, palette::TEXT_MUTED)))
                                    .child("·")
                                    .child(div().id("fast-setting").cursor_pointer().text_color(rgb(if fast || ultrafast { palette::PEACH } else { palette::TEXT_MUTED })).hover(|style| style.bg(rgb(palette::SURFACE_RAISED))).on_click(cx.listener(Self::open_speed_picker)).child(if ultrafast { "ultrafast" } else if fast { "fast" } else { "standard" }))
                                    .child("·")
                                    .child(div().id("access-setting").cursor_pointer().hover(|style| style.bg(rgb(palette::SURFACE_RAISED))).on_click(cx.listener(Self::cycle_permission)).child(Self::status_segment("access", access, palette::PEACH)))
                                    .child("·")
                                    .child(div().id("language-setting").cursor_pointer().text_color(rgb(palette::TEXT_MUTED)).hover(|style| style.bg(rgb(palette::SURFACE_RAISED))).on_click(cx.listener(Self::cycle_language)).child(language))
                                    .child("·")
                                    .child(div().id("usage-setting").cursor_pointer().hover(|style| style.bg(rgb(palette::SURFACE_RAISED))).on_click(cx.listener(Self::show_usage)).text_color(rgb(palette::TEXT_MUTED)).child(context)),
                            )
                            .child(
                                div()
                                    .flex()
                                    .gap_2()
                                    .when(login_required, |actions| {
                                        actions.child(
                                            div()
                                                .id("provider-login")
                                                .px_2()
                                                .rounded_sm()
                                                .text_color(rgb(palette::ORANGE))
                                                .hover(|style| {
                                                    style.bg(rgb(palette::SURFACE_RAISED))
                                                })
                                                .cursor_pointer()
                                                .on_click(cx.listener(Self::login_current_provider))
                                                .child("login"),
                                        )
                                    })
                                    .child(
                                        div()
                                            .id("delivery")
                                            .px_2()
                                            .rounded_sm()
                                            .text_color(rgb(palette::BLUE))
                                            .hover(|s| s.bg(rgb(palette::SURFACE_RAISED)))
                                            .cursor_pointer()
                                            .on_click(cx.listener(Self::toggle_delivery))
                                            .child(delivery),
                                    )
                                    .child(
                                        div()
                                            .id("interrupt")
                                            .px_2()
                                            .rounded_sm()
                                            .hover(|s| s.bg(rgb(palette::SURFACE_RAISED)))
                                            .cursor_pointer()
                                            .on_click(cx.listener(Self::interrupt))
                                            .child("stop"),
                                    ),
                            ),
                    )
                    .when(approval, |footer| {
                        footer.child(
                            div()
                                .mx_4()
                                .mb_2()
                                .flex()
                                .items_center()
                                .justify_between()
                                .border_1()
                                .border_color(rgb(palette::PEACH))
                                .bg(rgb(palette::SURFACE_RAISED))
                                .px_3()
                                .py_2()
                                .child(
                                    div()
                                        .text_color(rgb(palette::PEACH))
                                        .child(ui_text(ui_language, "Approval required")),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .gap_2()
                                        .child(
                                            div()
                                                .id("deny")
                                                .px_3()
                                                .py_1()
                                                .cursor_pointer()
                                                .on_click(cx.listener(Self::deny))
                                                .child(ui_text(ui_language, "Deny")),
                                        )
                                        .child(
                                            div()
                                                .id("approve")
                                                .px_3()
                                                .py_1()
                                                .bg(rgb(palette::ORANGE))
                                                .text_color(rgb(palette::CANVAS))
                                                .cursor_pointer()
                                                .on_click(cx.listener(Self::approve_once))
                                                .child(ui_text(ui_language, "Approve once")),
                                        )
                                        .child(
                                            div()
                                                .id("approve-session")
                                                .px_3()
                                                .py_1()
                                                .border_1()
                                                .border_color(rgb(palette::ORANGE))
                                                .text_color(rgb(palette::ORANGE))
                                                .cursor_pointer()
                                                .on_click(cx.listener(Self::approve_session))
                                                .child(ui_text(ui_language, "Allow session")),
                                        ),
                                ),
                        )
                    })
                    .when_some(provider_interaction, |footer, (kind, prompt)| {
                        footer.child(
                            div()
                                .mx_4()
                                .mb_2()
                                .flex()
                                .items_center()
                                .justify_between()
                                .border_1()
                                .border_color(rgb(palette::BLUE))
                                .bg(rgb(palette::SURFACE_RAISED))
                                .px_3()
                                .py_2()
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_color(rgb(palette::BLUE))
                                                .child(ui_text(ui_language, "Provider input")),
                                        )
                                        .child(div().text_sm().child(prompt))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(palette::TEXT_MUTED))
                                                .child(kind),
                                        ),
                                )
                                .child(
                                    div()
                                        .id("cancel-provider-input")
                                        .px_3()
                                        .py_1()
                                        .cursor_pointer()
                                        .on_click(cx.listener(Self::cancel_provider_input))
                                        .child(ui_text(ui_language, "Cancel")),
                                ),
                        )
                    })
                    .child(div().mx_4().when(!attachment_labels.is_empty(), |row| {
                        row.flex()
                            .gap_2()
                            .pb_2()
                            .children(attachment_labels.into_iter().map(|(index, label)| {
                                div()
                                    .id(SharedString::from(format!("attachment-{index}")))
                                    .px_2()
                                    .py_1()
                                    .rounded_sm()
                                    .bg(rgb(palette::SURFACE_RAISED))
                                    .text_xs()
                                    .text_color(rgb(palette::BLUE))
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(label)
                                    .child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "remove-attachment-{index}"
                                            )))
                                            .cursor_pointer()
                                            .text_color(rgb(palette::TEXT_MUTED))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if index < this.attachments.len() {
                                                    this.attachments.remove(index);
                                                    cx.notify();
                                                }
                                            }))
                                            .child("×"),
                                    )
                            }))
                    }))
                    .child(
                        div()
                            .mx_4()
                            .mb_2()
                            .min_h(px(48.))
                            .rounded_sm()
                            .border_1()
                            .border_color(rgb(palette::BORDER))
                            .bg(rgb(palette::CANVAS))
                            .px_3()
                            .py_3()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .id("attach")
                                    .px_2()
                                    .text_color(rgb(palette::BLUE))
                                    .cursor_pointer()
                                    .on_click(cx.listener(Self::choose_attachments))
                                    .child("+"),
                            )
                            .child(
                                div()
                                    .id("dictation")
                                    .px_2()
                                    .text_xs()
                                    .text_color(rgb(if self.dictation_status == "recording" {
                                        palette::RED
                                    } else {
                                        palette::TEXT_MUTED
                                    }))
                                    .cursor_pointer()
                                    .on_click(cx.listener(Self::toggle_dictation))
                                    .child(dictation_status),
                            )
                            .child(div().flex_1().child(self.composer.clone())),
                    )
                    .child(
                        div()
                            .flex()
                            .justify_between()
                            .px_4()
                            .pb_3()
                            .text_xs()
                            .text_color(rgb(palette::TEXT_MUTED))
                        .child(div().id("command-help").cursor_pointer().on_click(cx.listener(Self::toggle_help)).child("send  enter  ·  newline  shift-enter  ·  history  ↑/↓  ·  commands  ctrl-shift-p"))
                            .child(
                                div()
                                    .flex()
                                    .gap_3()
                                    // Billing lives on the bottom row, away from the
                                    // effort level, so "max sub" never reads as "max" effort.
                                    .when_some(billing, |row, billing| {
                                        row.child(Self::status_segment("billing", billing, palette::PEACH))
                                    })
                                    .child(
                                        self.view
                                            .as_ref()
                                            .map(|v| v.session_id.to_string())
                                            .unwrap_or_default(),
                                    ),
                            ),
                    ),
            )
            .when(self.help_open, |root| {
                root.child(
                    div().absolute().inset_0().bg(gpui::rgba(0x00000088)).flex().items_center().justify_center()
                        .child(div().id("help-panel").w(px(620.)).max_h(px(620.)).overflow_y_scroll().border_1().border_color(rgb(palette::BORDER)).bg(rgb(palette::SURFACE)).p_5().flex().flex_col().gap_2()
                            .child(div().flex().items_center().justify_between().mb_2().child(div().font_weight(FontWeight::SEMIBOLD).text_color(rgb(palette::ORANGE)).child(ui_text(ui_language, "COMMANDS"))).child(div().id("close-help").cursor_pointer().text_color(rgb(palette::TEXT_MUTED)).on_click(cx.listener(Self::toggle_help)).child(ui_text(ui_language, "esc / close"))))
                            .children(command_help.into_iter().enumerate().map(|(index, (command, detail, insertion))| {
                                let composer = palette_composer.clone();
                                div().id(SharedString::from(format!("command-{index}"))).flex().gap_4().px_2().py_1().text_sm().cursor_pointer().hover(|style| style.bg(rgb(palette::SURFACE_RAISED))).on_click(cx.listener(move |this, _, window, cx| {
                                    composer.update(cx, |composer, cx| composer.set_text(insertion, cx));
                                    this.help_open = false;
                                    window.focus(&composer.focus_handle(cx));
                                    cx.notify();
                                })).child(div().w(px(190.)).text_color(rgb(palette::BLUE)).child(command)).child(div().text_color(rgb(palette::TEXT_MUTED)).child(detail))
                            }))
                    )
                )
            })
            .when_some(self.info_panel.clone(), |root, (title, body)| {
                let copy_body = body.clone();
                root.child(
                    div()
                        .absolute()
                        .inset_0()
                        .bg(gpui::rgba(0x00000088))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .id("info-panel")
                                .on_mouse_up(gpui::MouseButton::Right, move |_, _, cx| {
                                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                        copy_body.to_string(),
                                    ));
                                })
                                .w(px(680.))
                                .max_h(px(620.))
                                .overflow_y_scroll()
                                .border_1()
                                .border_color(rgb(palette::BORDER))
                                .bg(rgb(palette::SURFACE))
                                .p_5()
                                .flex()
                                .flex_col()
                                .gap_4()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .child(
                                            div()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(rgb(palette::ORANGE))
                                                .child(title),
                                        )
                                        .child(
                                            div()
                                                .id("close-info")
                                                .cursor_pointer()
                                                .text_color(rgb(palette::TEXT_MUTED))
                                                .on_click(cx.listener(Self::close_info))
                                                .child("esc / close"),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_sm()
                                        .whitespace_normal()
                                        .text_color(rgb(palette::TEXT))
                                        .child(body),
                                ),
                        ),
                )
            })
    }
}

fn requested_session() -> Option<Uuid> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--session" {
            return args.next().and_then(|value| value.parse().ok());
        }
    }
    None
}

pub fn run() {
    let worker = LocalSessionWorker::start(requested_session()).unwrap_or_else(|error| {
        eprintln!("borg-gui: {error:#}");
        None
    });
    Application::new().run(move |cx: &mut App| {
        if let Err(error) = cx
            .text_system()
            .add_fonts(UI_FONT_FILES.map(std::borrow::Cow::Borrowed).to_vec())
        {
            eprintln!("borg-gui: bundled font unavailable, using system fonts: {error:#}");
        }
        cx.bind_keys([
            KeyBinding::new("backspace", composer::Backspace, Some("Composer")),
            KeyBinding::new("delete", composer::Delete, Some("Composer")),
            KeyBinding::new("left", composer::Left, Some("Composer")),
            KeyBinding::new("right", composer::Right, Some("Composer")),
            KeyBinding::new("shift-left", composer::SelectLeft, Some("Composer")),
            KeyBinding::new("shift-right", composer::SelectRight, Some("Composer")),
            KeyBinding::new("ctrl-a", composer::SelectAll, Some("Composer")),
            KeyBinding::new("ctrl-v", composer::Paste, Some("Composer")),
            KeyBinding::new("ctrl-c", composer::Copy, Some("Composer")),
            KeyBinding::new("ctrl-x", composer::Cut, Some("Composer")),
            KeyBinding::new("home", composer::Home, Some("Composer")),
            KeyBinding::new("end", composer::End, Some("Composer")),
            KeyBinding::new("up", composer::HistoryPrevious, Some("Composer")),
            KeyBinding::new("down", composer::HistoryNext, Some("Composer")),
            KeyBinding::new("shift-enter", composer::Newline, Some("Composer")),
            KeyBinding::new("alt-enter", composer::Newline, Some("Composer")),
            KeyBinding::new("enter", composer::Submit, Some("Composer")),
            KeyBinding::new("escape", Escape, Some("Composer")),
            KeyBinding::new("ctrl-shift-p", ToggleHelp, Some("Composer")),
            KeyBinding::new("cmd-shift-p", ToggleHelp, Some("Composer")),
            KeyBinding::new("cmd-a", composer::SelectAll, Some("Composer")),
            KeyBinding::new("cmd-v", composer::Paste, Some("Composer")),
            KeyBinding::new("cmd-c", composer::Copy, Some("Composer")),
            KeyBinding::new("cmd-x", composer::Cut, Some("Composer")),
        ]);
        let bounds = Bounds::centered(None, size(px(1120.), px(760.)), cx);
        let window = cx
            .open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_min_size: Some(size(px(720.), px(520.))),
                    titlebar: Some(gpui::TitlebarOptions {
                        title: Some("Borg".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                |_, cx| {
                    let composer = cx.new(Composer::new);
                    cx.new(|cx| BorgGui::new(worker, composer, cx))
                },
            )
            .expect("failed to open Borg window");
        window
            .update(cx, |view, window, cx| {
                window.focus(&view.composer.focus_handle(cx));
            })
            .ok();
        cx.activate(true);
    });
}

#[cfg(test)]
mod tests {
    use super::shared_prefix_len;
    use std::sync::Arc;

    #[test]
    fn timeline_refresh_starts_at_an_updated_entry_before_an_unchanged_suffix() {
        let first = Arc::new("first");
        let running_tool = Arc::new("running");
        let trailing = Arc::new("trailing");
        let old = vec![first.clone(), running_tool, trailing.clone()];
        let new = vec![first, Arc::new("completed with stdout"), trailing];

        assert_eq!(shared_prefix_len(&old, &new), 1);
    }
}
