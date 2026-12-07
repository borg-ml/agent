//! Agent delegation via Google's supported ACP interface.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, Lines};
use tokio::sync::{mpsc, oneshot};

use super::{
    ChatStreamEvent, ChatStreamRequest, LocalAgentPermission, ProviderErrorKind, SteerAdmission,
};

pub struct AntigravitySteer {
    pub text: String,
    pub attachments: Vec<PathBuf>,
    pub admission: SteerAdmission,
    /// When `true` (e.g. a human mid-turn steer), cancel the active ACP prompt immediately.
    /// When `false` (e.g. subagent or background team messages), let the active prompt finish
    /// cleanly instead of interrupting it mid-stream, then send the steer as the next prompt.
    pub preempt: bool,
    pub ack: oneshot::Sender<Result<(), String>>,
}

pub fn run_antigravity_chat_stream(
    request: ChatStreamRequest,
    permission: LocalAgentPermission,
    mut approvals: mpsc::Receiver<(String, bool)>,
    mut steers: mpsc::Receiver<AntigravitySteer>,
) -> mpsc::Receiver<ChatStreamEvent> {
    let (events, receiver) = mpsc::channel(64);
    tokio::spawn(async move {
        tokio::select! {
            _ = events.closed() => {},
            result = run(request, permission, &events, &mut approvals, &mut steers) => {
                if let Err(error) = result {
                    let _ = events.send(ChatStreamEvent::Failed { error: format!("{error:#}"), kind: ProviderErrorKind::Unknown }).await;
                }
            }
        }
    });
    receiver
}

struct Acp<W, R> {
    input: W,
    output: Lines<BufReader<R>>,
}

impl<W: AsyncWrite + Unpin, R: AsyncRead + Unpin> Acp<W, R> {
    async fn send(&mut self, value: Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(&value)?;
        bytes.push(b'\n');
        self.input
            .write_all(&bytes)
            .await
            .context("write to Antigravity ACP")
    }

    async fn read(&mut self) -> Result<Value> {
        let line = self
            .output
            .next_line()
            .await?
            .context("Antigravity ACP closed the connection")?;
        serde_json::from_str(&line).context("invalid Antigravity ACP message")
    }

    async fn respond(&mut self, id: &Value, result: Value) -> Result<()> {
        self.send(json!({"jsonrpc":"2.0", "id":id, "result":result}))
            .await
    }

    async fn unsupported(&mut self, id: &Value) -> Result<()> {
        self.send(json!({"jsonrpc":"2.0", "id":id, "error":{"code":-32601,"message":"Unsupported client method"}})).await
    }

    async fn request(&mut self, id: u64, method: &str, params: Value) -> Result<Value> {
        self.send(json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params}))
            .await?;
        tokio::time::timeout(Duration::from_secs(25), async {
            loop {
                let message = self.read().await?;
                if message["method"].is_string() {
                    if let Some(id) = message.get("id") {
                        if message["method"] == "session/request_permission" {
                            self.respond(id, json!({"outcome":{"outcome":"cancelled"}}))
                                .await?;
                        } else {
                            self.unsupported(id).await?;
                        }
                    }
                } else if message["id"] == id {
                    return acp_result(message, method);
                }
            }
        })
        .await
        .with_context(|| format!("Antigravity ACP {method} timed out"))?
    }
}

fn acp_result(message: Value, method: &str) -> Result<Value> {
    if let Some(error) = message.get("error") {
        bail!(
            "Antigravity ACP {method}: {}",
            error["message"].as_str().unwrap_or("request failed")
        );
    }
    message
        .get("result")
        .cloned()
        .context("Antigravity ACP response is missing its result")
}

fn acp_command(permission: LocalAgentPermission) -> tokio::process::Command {
    let mut command = crate::antigravity::command();
    command.args(["acp", "--sandbox"]);
    if matches!(permission, LocalAgentPermission::FullAccess) {
        command.arg("--dangerously-skip-permissions");
    }
    command
}

async fn run(
    request: ChatStreamRequest,
    permission: LocalAgentPermission,
    events: &mpsc::Sender<ChatStreamEvent>,
    approvals: &mut mpsc::Receiver<(String, bool)>,
    steers: &mut mpsc::Receiver<AntigravitySteer>,
) -> Result<()> {
    ensure!(
        !request.fast && request.output_schema.is_none(),
        "Antigravity ACP does not support Borg fast mode or structured output"
    );
    ensure!(
        request.provider_auth.is_none(),
        "Antigravity only uses its own login on the executing host"
    );
    let cwd = request
        .working_directory
        .as_ref()
        .context("Antigravity needs a workspace")?;
    let mut child = acp_command(permission)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("start the official Antigravity CLI (agy); sign in with agy acp --login")?;
    let mut acp = Acp {
        input: child
            .stdin
            .take()
            .context("Antigravity ACP stdin unavailable")?,
        output: BufReader::new(
            child
                .stdout
                .take()
                .context("Antigravity ACP stdout unavailable")?,
        )
        .lines(),
    };
    let init = acp.request(1, "initialize", json!({"protocolVersion":1,"clientCapabilities":{},"clientInfo":{"name":"borg","version":env!("CARGO_PKG_VERSION")}})).await?;
    ensure!(
        init["protocolVersion"] == 1,
        "Antigravity did not negotiate ACP version 1"
    );
    let supports_images = init
        .pointer("/agentCapabilities/promptCapabilities/image")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let supports_system_prompt_append = init
        .pointer("/agentCapabilities/_meta/antigravity/systemPrompt/append")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mcp = mcp_servers(&request.mcp_external_servers);
    let mut system_prompt = request.system_prompt;
    if !mcp.is_empty() {
        if !system_prompt.is_empty() {
            system_prompt.push_str("\n\n");
        }
        system_prompt.push_str("Use Borg's `runtime_exec` MCP tool (Python/Bun code mode on `borg_agent`, where every Borg capability lives on `borg`) for workspace reads, edits, commands, goals, plans, watchers, subagents, images, and external MCP tools. Do not use Antigravity's own mutation tools in place of Borg approvals.");
    }
    let session = acp
        .request(
            2,
            "session/new",
            session_new_params(
                cwd,
                mcp,
                (supports_system_prompt_append && !system_prompt.is_empty())
                    .then_some(system_prompt.as_str()),
            ),
        )
        .await
        .context("open Antigravity ACP session; if signed out, run agy acp --login")?;
    let session_id = session["sessionId"]
        .as_str()
        .context("Antigravity ACP omitted its session ID")?;
    if !matches!(permission, LocalAgentPermission::FullAccess)
        && session
            .pointer("/modes/currentModeId")
            .and_then(Value::as_str)
            != Some("default")
    {
        // Do not inherit Antigravity's auto/accept-edits mode in a Borg session
        // that expects to receive the runtime's permission requests.
        acp.request(
            3,
            "session/set_mode",
            json!({"sessionId":session_id,"modeId":"default"}),
        )
        .await?;
    }
    if let Some(model) = request.model.as_deref() {
        let model_id = match request.effort.as_deref() {
            Some(effort) if !model.ends_with(&format!("-{effort}")) => format!("{model}-{effort}"),
            _ => model.to_string(),
        };
        let models = session
            .pointer("/models/availableModels")
            .and_then(Value::as_array)
            .context("Antigravity did not publish selectable ACP models")?;
        ensure!(
            models.iter().any(|entry| entry["modelId"] == model_id),
            "Antigravity does not offer {model_id} on this login; choose a model and effort shown by agy models"
        );
        acp.request(
            4,
            "session/set_model",
            json!({"sessionId":session_id,"modelId":model_id}),
        )
        .await?;
    }
    let prompt = if supports_system_prompt_append || system_prompt.is_empty() {
        request.prompt
    } else {
        format!("{system_prompt}\n\n{}", request.prompt)
    };
    let prompt_id = 5;
    acp.send(prompt_request(
        prompt_id,
        session_id,
        prompt,
        request.attachments,
        supports_images,
    ))
    .await?;
    stream_prompt(
        &mut acp,
        session_id,
        prompt_id,
        supports_images,
        events,
        approvals,
        steers,
    )
    .await
}

const MAX_CANCELED_REPLY_BYTES: usize = 24 * 1024;

async fn stream_prompt(
    acp: &mut Acp<impl AsyncWrite + Unpin, impl AsyncRead + Unpin>,
    session_id: &str,
    mut prompt_id: u64,
    supports_images: bool,
    events: &mpsc::Sender<ChatStreamEvent>,
    approvals: &mut mpsc::Receiver<(String, bool)>,
    steers: &mut mpsc::Receiver<AntigravitySteer>,
) -> Result<()> {
    let mut text = String::new();
    let mut aggregate = String::new();
    // Visible assistant text streamed in the current uncommitted planner step.
    // Antigravity retains a planner step once it transitions into a tool call or
    // completes normally (`end_turn`), but omits `CANCELED` planner steps from
    // subsequent `session/prompt` history on the same ACP session.
    let mut step_text = String::new();
    let mut step_segment_break = false;
    let mut queued_steers: VecDeque<AntigravitySteer> = VecDeque::new();
    let mut cancel_deadline: Option<tokio::time::Instant> = None;
    let mut steers_open = true;
    loop {
        let message = tokio::select! {
            message = acp.read() => message?,
            steer = steers.recv(), if steers_open => match steer {
                Some(steer) => {
                    if steer.admission.is_recalled() {
                        let _ = steer.ack.send(Err("steer was recalled".into()));
                        continue;
                    }
                    if steer.preempt && cancel_deadline.is_none() {
                        acp.send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session_id}})).await?;
                        cancel_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(10));
                    }
                    queued_steers.push_back(steer);
                    continue;
                }
                None => {
                    steers_open = false;
                    continue;
                }
            },
            () = async { tokio::time::sleep_until(cancel_deadline.expect("guarded")).await }, if cancel_deadline.is_some() => {
                bail!("Antigravity did not finish cancelling its prompt; the steer was not delivered");
            }
        };
        match message["method"].as_str() {
            Some("session/update")
                if message.pointer("/params/sessionId").and_then(Value::as_str)
                    == Some(session_id) =>
            {
                let update = &message["params"]["update"];
                match update["sessionUpdate"].as_str() {
                    Some("tool_call" | "tool_call_update") => {
                        close_text_segment(events, &mut text).await?;
                        step_text.clear();
                        step_segment_break = false;
                    }
                    Some("agent_thought_chunk") => {
                        close_text_segment(events, &mut text).await?;
                        if !step_text.is_empty() {
                            step_segment_break = true;
                        }
                    }
                    _ => {}
                }
                if let Some(delta) = update
                    .pointer("/content/text")
                    .and_then(Value::as_str)
                    .filter(|delta| !delta.is_empty())
                {
                    let event = match update["sessionUpdate"].as_str() {
                        Some("agent_message_chunk") => {
                            if step_segment_break {
                                if !step_text.ends_with('\n') {
                                    step_text.push_str("\n\n");
                                }
                                step_segment_break = false;
                            }
                            text.push_str(delta);
                            aggregate.push_str(delta);
                            step_text.push_str(delta);
                            ChatStreamEvent::Delta(delta.to_string())
                        }
                        Some("agent_thought_chunk") => {
                            ChatStreamEvent::ReasoningDelta(delta.to_string())
                        }
                        _ => continue,
                    };
                    events.send(event).await?;
                }
            }
            Some("session/request_permission") => {
                let id = message
                    .get("id")
                    .context("ACP permission request without ID")?;
                let params = &message["params"];
                let options = params["options"]
                    .as_array()
                    .context("ACP permission request without options")?;
                let allow = permission_option(options, true);
                let approval_id = uuid::Uuid::new_v4().to_string();
                let mut approved = false;
                if allow.is_some() {
                    let title = params
                        .pointer("/toolCall/title")
                        .and_then(Value::as_str)
                        .unwrap_or("Antigravity tool request");
                    let detail = params
                        .pointer("/toolCall/rawInput")
                        .map(Value::to_string)
                        .unwrap_or_default();
                    events
                        .send(ChatStreamEvent::ApprovalRequested {
                            approval_id: approval_id.clone(),
                            title: title.to_string(),
                            detail,
                            command: None,
                        })
                        .await?;
                    while let Some((id, accepted)) = approvals.recv().await {
                        if id == approval_id {
                            approved = accepted;
                            break;
                        }
                    }
                }
                let option = permission_option(options, approved);
                let outcome = match option {
                    Some(id) => json!({"outcome":"selected","optionId":id}),
                    None => json!({"outcome":"cancelled"}),
                };
                acp.respond(id, json!({"outcome":outcome})).await?;
            }
            Some(_) => {
                if let Some(id) = message.get("id") {
                    acp.unsupported(id).await?;
                }
            }
            None if message["id"] == prompt_id => {
                let result = acp_result(message, "session/prompt")?;
                let canceled_reply = std::mem::take(&mut step_text);
                step_segment_break = false;
                let was_cancelling = cancel_deadline.take().is_some();
                let mut accepted_texts = Vec::new();
                let mut accepted_attachments = Vec::new();
                let mut accepted_acks = Vec::new();
                while let Some(steer) = queued_steers.pop_front() {
                    if steer.admission.accept() {
                        accepted_texts.push(steer.text);
                        accepted_attachments.extend(steer.attachments);
                        accepted_acks.push(steer.ack);
                    } else {
                        let _ = steer.ack.send(Err("steer was recalled".into()));
                    }
                }
                if !accepted_acks.is_empty() {
                    // The old prompt has stopped: ACP does not allow overlapping prompts.
                    close_text_segment(events, &mut text).await?;
                    prompt_id += 1;
                    let combined = accepted_texts.join("\n\n");
                    let prompt = if result["stopReason"] != "end_turn" {
                        steer_prompt_with_canceled_reply(combined, &canceled_reply)
                    } else {
                        combined
                    };
                    acp.send(prompt_request(
                        prompt_id,
                        session_id,
                        prompt,
                        accepted_attachments,
                        supports_images,
                    ))
                    .await?;
                    for ack in accepted_acks {
                        let _ = ack.send(Ok(()));
                    }
                    continue;
                } else if !was_cancelling {
                    ensure!(
                        result["stopReason"] == "end_turn",
                        "Antigravity ended the turn: {}",
                        result["stopReason"]
                    );
                }
                events
                    .send(ChatStreamEvent::Done {
                        final_text: aggregate,
                        usage: None,
                        session_id: None,
                        provider_turn_id: None,
                    })
                    .await?;
                return Ok(());
            }
            None => {}
        }
    }
}

fn session_new_params(
    cwd: &std::path::Path,
    mcp_servers: Vec<Value>,
    system_prompt_append: Option<&str>,
) -> Value {
    let mut params = json!({"cwd": cwd, "mcpServers": mcp_servers});
    if let Some(append) = system_prompt_append.filter(|text| !text.is_empty()) {
        params["_meta"] = json!({
            "antigravity": {
                "systemPrompt": {
                    "append": append,
                }
            }
        });
    }
    params
}

fn image_media_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

fn acp_image_block(path: &std::path::Path) -> Option<Value> {
    use base64::Engine as _;

    let bytes = std::fs::read(path).ok()?;
    let media_type = image_media_type(&bytes)?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    let (media_type, data) = crate::image_tiles::fit(media_type, &encoded, u32::MAX);
    Some(json!({"type": "image", "data": data, "mimeType": media_type}))
}

fn prompt_request(
    id: u64,
    session_id: &str,
    mut prompt: String,
    attachments: Vec<PathBuf>,
    supports_images: bool,
) -> Value {
    let mut images = Vec::new();
    for path in attachments {
        if supports_images && let Some(block) = acp_image_block(&path) {
            images.push(block);
        } else {
            prompt.push_str(&format!("\nLocal attachment: {}", path.display()));
        }
    }
    let mut blocks = Vec::with_capacity(1 + images.len());
    blocks.push(json!({"type": "text", "text": prompt}));
    blocks.extend(images);
    json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":{"sessionId":session_id,"prompt":blocks}})
}

fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn steer_prompt_with_canceled_reply(steer_text: String, canceled_reply: &str) -> String {
    let canceled = canceled_reply.trim();
    if canceled.is_empty() {
        return steer_text;
    }
    let excerpt = truncate_utf8(canceled, MAX_CANCELED_REPLY_BYTES);
    let truncated_note = if excerpt.len() < canceled.len() {
        "\n[... truncated ...]"
    } else {
        ""
    };
    format!(
        "Before the user's message below interrupted your previous turn, the assistant reply below was already shown to the user (Antigravity omits canceled planner steps from its session history, so it is included here for continuity; do not repeat or re-answer it, and note any unemitted tool calls from that step were canceled):\n\
         <already-shown-assistant-reply>\n\
         {excerpt}{truncated_note}\n\
         </already-shown-assistant-reply>\n\n\
         {steer_text}"
    )
}

async fn close_text_segment(
    events: &mpsc::Sender<ChatStreamEvent>,
    text: &mut String,
) -> Result<()> {
    let text = std::mem::take(text);
    if !text.trim().is_empty() {
        events.send(ChatStreamEvent::Narration { text }).await?;
    }
    Ok(())
}

fn permission_option(options: &[Value], approved: bool) -> Option<&str> {
    let kind = if approved {
        "allow_once"
    } else {
        "reject_once"
    };
    options
        .iter()
        .find(|option| option["kind"] == kind)?
        .get("optionId")?
        .as_str()
}

fn mcp_servers(servers: &[crate::mcp::ExternalMcpServer]) -> Vec<Value> {
    servers.iter().find(|server| server.name == "borg_agent").into_iter()
        .map(|server| json!({"name":server.name,"command":server.command,"args":server.args,
            "env":server.env.iter().map(|(name,value)| json!({"name":name,"value":value})).collect::<Vec<_>>() })).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::ExternalMcpServer;

    // Check the bidirectional wire contract: a new prompt must not overlap the
    // cancelled one, and completed prose must not be appended to the next bubble.
    #[tokio::test]
    async fn acp_steer_waits_for_stop_and_preserves_message_boundaries() {
        let (client, server) = tokio::io::duplex(4096);
        let peer = |io| {
            let (read, write) = tokio::io::split(io);
            Acp {
                input: write,
                output: BufReader::new(read).lines(),
            }
        };
        let mut acp = peer(client);
        let mut server = peer(server);
        let (events, mut received) = mpsc::channel(16);
        let (_approval_tx, mut approvals) = mpsc::channel(1);
        let (steer_tx, mut steers) = mpsc::channel(1);
        let run = stream_prompt(
            &mut acp,
            "same-session",
            5,
            true,
            &events,
            &mut approvals,
            &mut steers,
        );
        let drive = async {
            for (kind, text) in [
                ("agent_message_chunk", "Before tool. "),
                ("tool_call", ""),
                ("agent_message_chunk", "After tool. "),
            ] {
                server.send(json!({"jsonrpc":"2.0","method":"session/update","params":{
                    "sessionId":"same-session", "update":{"sessionUpdate":kind,"content":{"text":text}}
                }})).await.unwrap();
            }
            assert!(
                matches!(received.recv().await, Some(ChatStreamEvent::Delta(s)) if s == "Before tool. ")
            );
            assert!(
                matches!(received.recv().await, Some(ChatStreamEvent::Narration { text }) if text == "Before tool. ")
            );
            assert!(
                matches!(received.recv().await, Some(ChatStreamEvent::Delta(s)) if s == "After tool. ")
            );
            let (ack, mut receipt) = oneshot::channel();
            let admission = SteerAdmission::pending();
            steer_tx
                .send(AntigravitySteer {
                    text: "Change direction".into(),
                    attachments: vec![],
                    admission: admission.clone(),
                    preempt: true,
                    ack,
                })
                .await
                .unwrap();
            let cancel = server.read().await.unwrap();
            assert_eq!(
                cancel,
                json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"same-session"}})
            );
            assert!(receipt.try_recv().is_err());
            assert!(!admission.is_accepted());
            server
                .respond(&json!(5), json!({"stopReason":"cancelled"}))
                .await
                .unwrap();
            let prompt = server.read().await.unwrap();
            assert_eq!(
                prompt,
                prompt_request(
                    6,
                    "same-session",
                    steer_prompt_with_canceled_reply("Change direction".into(), "After tool. "),
                    vec![],
                    true,
                )
            );
            let sent_text = prompt["params"]["prompt"][0]["text"].as_str().unwrap();
            assert!(sent_text.contains("After tool."));
            assert!(!sent_text.contains("Before tool."));
            assert!(receipt.await.unwrap().is_ok());
            assert!(admission.is_accepted());
            assert!(
                matches!(received.recv().await, Some(ChatStreamEvent::Narration { text }) if text == "After tool. ")
            );
            server.send(json!({"jsonrpc":"2.0","method":"session/update","params":{
                "sessionId":"same-session", "update":{"sessionUpdate":"agent_message_chunk","content":{"text":"Steered."}}
            }})).await.unwrap();
            server
                .respond(&json!(6), json!({"stopReason":"end_turn"}))
                .await
                .unwrap();
            assert!(
                matches!(received.recv().await, Some(ChatStreamEvent::Delta(s)) if s == "Steered.")
            );
            assert!(
                matches!(received.recv().await, Some(ChatStreamEvent::Done { final_text, .. }) if final_text == "Before tool. After tool. Steered.")
            );
        };
        let (result, ()) =
            tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(run, drive) })
                .await
                .unwrap();
        result.unwrap();
    }

    #[test]
    fn acp_exposes_only_the_scoped_borg_server() {
        let servers = [
            ExternalMcpServer {
                name: "unrelated".into(),
                ..Default::default()
            },
            ExternalMcpServer {
                name: "borg_agent".into(),
                command: "/bin/borg".into(),
                args: vec!["__agent-mcp".into()],
                env: [("BORG_AGENT_TOOL_SOCKET".into(), "/tmp/scoped.sock".into())].into(),
                ..Default::default()
            },
        ];
        assert_eq!(
            mcp_servers(&servers),
            vec![json!({
                "name":"borg_agent", "command":"/bin/borg", "args":["__agent-mcp"],
                "env":[{"name":"BORG_AGENT_TOOL_SOCKET","value":"/tmp/scoped.sock"}]
            })]
        );
    }

    #[test]
    fn acp_only_skips_prompts_in_full_access_and_always_keeps_the_sandbox() {
        for permission in [
            LocalAgentPermission::FullAccess,
            LocalAgentPermission::Auto,
            LocalAgentPermission::Manual,
        ] {
            let command = acp_command(permission);
            let args: Vec<_> = command.as_std().get_args().collect();
            let mut expected = vec!["acp", "--sandbox"];
            if matches!(permission, LocalAgentPermission::FullAccess) {
                expected.push("--dangerously-skip-permissions");
            }
            assert_eq!(args, expected);
        }
    }

    #[test]
    fn acp_approval_never_selects_a_permanent_grant() {
        let permanent = json!({"kind":"allow_always","optionId":"permanent"});
        let options = [
            permanent.clone(),
            json!({"kind":"allow_once","optionId":"yes"}),
            json!({"kind":"reject_once","optionId":"no"}),
        ];
        assert_eq!(permission_option(&options, true), Some("yes"));
        assert_eq!(permission_option(&options, false), Some("no"));
        assert_eq!(permission_option(&[permanent], true), None);
    }

    #[test]
    fn acp_prompt_attaches_images_directly_when_supported() {
        let dir = tempfile::tempdir().unwrap();
        let png_path = dir.path().join("shot.png");
        let mut png_bytes = Vec::new();
        image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(4, 4, image::Rgb([255, 0, 0])))
            .write_to(
                &mut std::io::Cursor::new(&mut png_bytes),
                image::ImageFormat::Png,
            )
            .unwrap();
        std::fs::write(&png_path, &png_bytes).unwrap();
        let txt_path = dir.path().join("notes.txt");
        std::fs::write(&txt_path, b"not an image").unwrap();

        let with_images = prompt_request(
            5,
            "s1",
            "[Image 1] look".into(),
            vec![png_path.clone(), txt_path.clone()],
            true,
        );
        let blocks = with_images["params"]["prompt"].as_array().unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["type"], "text");
        let text = blocks[0]["text"].as_str().unwrap();
        assert!(!text.contains("shot.png"));
        assert!(text.contains(&format!("Local attachment: {}", txt_path.display())));
        assert_eq!(blocks[1]["type"], "image");
        assert_eq!(blocks[1]["mimeType"], "image/png");
        assert!(!blocks[1]["data"].as_str().unwrap().is_empty());

        let without_images = prompt_request(
            5,
            "s1",
            "[Image 1] look".into(),
            vec![png_path.clone()],
            false,
        );
        let fallback_blocks = without_images["params"]["prompt"].as_array().unwrap();
        assert_eq!(fallback_blocks.len(), 1);
        assert!(
            fallback_blocks[0]["text"]
                .as_str()
                .unwrap()
                .contains(&format!("Local attachment: {}", png_path.display()))
        );
    }

    #[test]
    fn acp_session_new_uses_system_prompt_append_when_supported() {
        let cwd = std::path::Path::new("/tmp/workspace");
        let with_meta = session_new_params(cwd, vec![], Some("Borg instructions"));
        assert_eq!(
            with_meta.pointer("/_meta/antigravity/systemPrompt/append"),
            Some(&json!("Borg instructions"))
        );
        let without_meta = session_new_params(cwd, vec![], None);
        assert!(without_meta.get("_meta").is_none());
    }

    #[tokio::test]
    async fn acp_steer_omits_canceled_reply_wrapper_when_turn_finished_normally() {
        let (client, server) = tokio::io::duplex(4096);
        let peer = |stream| {
            let (read, write) = tokio::io::split(stream);
            Acp {
                input: write,
                output: BufReader::new(read).lines(),
            }
        };
        let mut acp = peer(client);
        let mut server = peer(server);
        let (events, mut received) = mpsc::channel(16);
        let (_approval_tx, mut approvals) = mpsc::channel(1);
        let (steer_tx, mut steers) = mpsc::channel(1);
        let run = stream_prompt(
            &mut acp,
            "same-session",
            5,
            true,
            &events,
            &mut approvals,
            &mut steers,
        );
        let drive = async {
            server
                .send(json!({"jsonrpc":"2.0","method":"session/update","params":{
                    "sessionId":"same-session", "update":{"sessionUpdate":"agent_message_chunk","content":{"text":"Finished reply."}}
                }}))
                .await
                .unwrap();
            assert!(
                matches!(received.recv().await, Some(ChatStreamEvent::Delta(s)) if s == "Finished reply.")
            );
            let (ack, receipt) = oneshot::channel();
            steer_tx
                .send(AntigravitySteer {
                    text: "aligned".into(),
                    attachments: vec![],
                    admission: SteerAdmission::pending(),
                    preempt: true,
                    ack,
                })
                .await
                .unwrap();
            let _cancel = server.read().await.unwrap();
            // Turn finished cleanly before cancel took effect: Antigravity keeps the step.
            server
                .respond(&json!(5), json!({"stopReason":"end_turn"}))
                .await
                .unwrap();
            let prompt = server.read().await.unwrap();
            assert_eq!(
                prompt,
                prompt_request(6, "same-session", "aligned".into(), vec![], true)
            );
            assert!(receipt.await.unwrap().is_ok());
            server
                .respond(&json!(6), json!({"stopReason":"end_turn"}))
                .await
                .unwrap();
        };
        let (result, ()) =
            tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(run, drive) })
                .await
                .unwrap();
        result.unwrap();
    }

    #[tokio::test]
    async fn acp_non_preemptive_steer_waits_for_end_turn_without_cancelling() {
        let (client, server) = tokio::io::duplex(4096);
        let peer = |stream| {
            let (read, write) = tokio::io::split(stream);
            Acp {
                input: write,
                output: BufReader::new(read).lines(),
            }
        };
        let mut acp = peer(client);
        let mut server = peer(server);
        let (events, mut received) = mpsc::channel(16);
        let (_approval_tx, mut approvals) = mpsc::channel(1);
        let (steer_tx, mut steers) = mpsc::channel(4);
        let run = stream_prompt(
            &mut acp,
            "same-session",
            5,
            true,
            &events,
            &mut approvals,
            &mut steers,
        );
        let drive = async {
            server
                .send(json!({"jsonrpc":"2.0","method":"session/update","params":{
                    "sessionId":"same-session", "update":{"sessionUpdate":"agent_message_chunk","content":{"text":"All"}}
                }}))
                .await
                .unwrap();
            assert!(matches!(received.recv().await, Some(ChatStreamEvent::Delta(s)) if s == "All"));
            let (ack, mut receipt) = oneshot::channel();
            let admission = SteerAdmission::pending();
            steer_tx
                .send(AntigravitySteer {
                    text: "Subagent finished its review.".into(),
                    attachments: vec![],
                    admission: admission.clone(),
                    preempt: false,
                    ack,
                })
                .await
                .unwrap();
            // Non-preemptive agent message must NOT send session/cancel; active generation continues.
            assert!(
                tokio::time::timeout(Duration::from_millis(80), server.read())
                    .await
                    .is_err(),
                "non-preemptive steer must not cancel an active ACP prompt"
            );
            assert!(receipt.try_recv().is_err());
            assert!(!admission.is_accepted());
            server
                .send(json!({"jsonrpc":"2.0","method":"session/update","params":{
                    "sessionId":"same-session", "update":{"sessionUpdate":"agent_message_chunk","content":{"text":" four workers are live."}}
                }}))
                .await
                .unwrap();
            assert!(
                matches!(received.recv().await, Some(ChatStreamEvent::Delta(s)) if s == " four workers are live.")
            );
            server
                .respond(&json!(5), json!({"stopReason":"end_turn"}))
                .await
                .unwrap();
            let prompt = server.read().await.unwrap();
            assert_eq!(
                prompt,
                prompt_request(6, "same-session", "Subagent finished its review.".into(), vec![], true)
            );
            assert!(receipt.await.unwrap().is_ok());
            assert!(admission.is_accepted());
            assert!(
                matches!(received.recv().await, Some(ChatStreamEvent::Narration { text }) if text == "All four workers are live.")
            );
            server
                .send(json!({"jsonrpc":"2.0","method":"session/update","params":{
                    "sessionId":"same-session", "update":{"sessionUpdate":"agent_message_chunk","content":{"text":"Noted."}}
                }}))
                .await
                .unwrap();
            server
                .respond(&json!(6), json!({"stopReason":"end_turn"}))
                .await
                .unwrap();
            assert!(matches!(received.recv().await, Some(ChatStreamEvent::Delta(s)) if s == "Noted."));
            assert!(
                matches!(received.recv().await, Some(ChatStreamEvent::Done { final_text, .. }) if final_text == "All four workers are live.Noted.")
            );
        };
        let (result, ()) =
            tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(run, drive) })
                .await
                .unwrap();
        result.unwrap();
    }

    #[test]
    fn acp_canceled_reply_truncates_on_utf8_boundary() {
        let huge = "é".repeat(MAX_CANCELED_REPLY_BYTES);
        let wrapped = steer_prompt_with_canceled_reply("aligned".into(), &huge);
        assert!(wrapped.contains("[... truncated ...]"));
        assert!(wrapped.ends_with("\n\naligned"));
        assert_eq!(
            steer_prompt_with_canceled_reply("aligned".into(), "   "),
            "aligned"
        );
    }
}
