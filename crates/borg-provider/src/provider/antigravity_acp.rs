//! Agent delegation via Google's supported ACP interface.

use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::mpsc;

use super::{ChatStreamEvent, ChatStreamRequest, LocalAgentPermission, ProviderErrorKind};

pub fn run_antigravity_chat_stream(
    request: ChatStreamRequest,
    permission: LocalAgentPermission,
    mut approvals: mpsc::Receiver<(String, bool)>,
) -> mpsc::Receiver<ChatStreamEvent> {
    let (events, receiver) = mpsc::channel(64);
    tokio::spawn(async move {
        tokio::select! {
            _ = events.closed() => {},
            result = run(request, permission, &events, &mut approvals) => {
                if let Err(error) = result {
                    let _ = events.send(ChatStreamEvent::Failed { error: format!("{error:#}"), kind: ProviderErrorKind::Unknown }).await;
                }
            }
        }
    });
    receiver
}

struct Acp {
    input: ChildStdin,
    output: Lines<BufReader<ChildStdout>>,
}

impl Acp {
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
    let session = acp
        .request(
            2,
            "session/new",
            json!({"cwd":cwd,"mcpServers":mcp_servers(&request.mcp_external_servers)}),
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
    let mut prompt = request.system_prompt;
    prompt.push_str("\n\nUse the session-scoped Borg MCP tools for workspace reads, edits, and commands. Prefer Borg's Python/Bun code-mode tool to batch related operations. Do not use Antigravity's own mutation tools in place of Borg approvals.\n\n");
    prompt.push_str(&request.prompt);
    for path in request.attachments {
        prompt.push_str(&format!("\nLocal attachment: {}", path.display()));
    }
    acp.send(json!({"jsonrpc":"2.0","id":5,"method":"session/prompt","params":{"sessionId":session_id,"prompt":[{"type":"text","text":prompt}]}})).await?;
    let mut text = String::new();
    loop {
        let message = acp.read().await?;
        match message["method"].as_str() {
            Some("session/update")
                if message.pointer("/params/sessionId").and_then(Value::as_str)
                    == Some(session_id) =>
            {
                let update = &message["params"]["update"];
                if let Some(delta) = update.pointer("/content/text").and_then(Value::as_str) {
                    let event = match update["sessionUpdate"].as_str() {
                        Some("agent_message_chunk") => {
                            text.push_str(delta);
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
            None if message["id"] == 5 => {
                let result = acp_result(message, "session/prompt")?;
                ensure!(
                    result["stopReason"] == "end_turn",
                    "Antigravity ended the turn: {}",
                    result["stopReason"]
                );
                events
                    .send(ChatStreamEvent::Done {
                        final_text: text,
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
}
