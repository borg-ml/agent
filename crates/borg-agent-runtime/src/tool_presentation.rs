use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use ts_rs::TS;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum ToolPresentationCategory {
    Read,
    Edit,
    Execute,
    Search,
    Web,
    Agent,
    Plan,
    Goal,
    Image,
    Approval,
    Generic,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ToolPresentationBody {
    pub language: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ToolPresentation {
    pub label: String,
    pub detail: String,
    pub category: ToolPresentationCategory,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<ToolPresentationBody>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<ToolPresentationBody>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    /// A few words for the row: matches found, exit status, tests, changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    /// Where a command ran, shown once for a group of rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub body_rows: Vec<String>,
    #[serde(default)]
    pub backgrounded: bool,
    #[serde(default)]
    pub hidden: bool,
}

pub fn project_tool_presentation(
    name: &str,
    input: &Value,
    output: Option<&str>,
    is_error: bool,
) -> ToolPresentation {
    let (mut label, mut detail) = tool_call_summary(name, input);
    if tool_leaf_name(name) == "exec"
        && command_from_input(input).is_none()
        && let Some(output) = output
        && let Ok(value) = serde_json::from_str::<Value>(&readable_result_text(output))
        && let Some(command) = command_from_input(&value)
    {
        detail = compact_text(&unwrapped_shell_command(command), 160);
    }
    if is_error
        && is_mcp_resource_probe(name)
        && let Some(output) = output
    {
        detail = mcp_resource_error_detail(output);
    }
    if matches!(tool_leaf_name(name).as_str(), "read" | "read_file")
        && let Some(output) = output
        && let Some(output_detail) = read_output_detail(input, output)
    {
        detail = output_detail;
    }
    let input_body = if is_error && is_edit_tool(name, "Edit") && edit_replacement(input).is_some()
    {
        // The edit did not land, so the request it sent is the honest body:
        // rendering the intended change as a diff would claim it happened.
        Some(ToolPresentationBody {
            language: "json".to_string(),
            text: serde_json::to_string_pretty(input).unwrap_or_else(|_| input.to_string()),
        })
    } else {
        tool_code_view(name, input)
            .or_else(|| {
                (tool_leaf_name(name) == "exec").then_some(())?;
                let value = serde_json::from_str::<Value>(&readable_result_text(output?)).ok()?;
                command_from_input(&value)?;
                tool_code_view(name, &value)
            })
            .map(|(language, text)| ToolPresentationBody { language, text })
    };
    let input_has_diff = input_body
        .as_ref()
        .is_some_and(|body| is_diff_language(&body.language));
    let edit_result = (!input_has_diff)
        .then(|| output.and_then(|output| edit_result_presentation(name, output)))
        .flatten();
    if let Some(edit) = &edit_result {
        // A command keeps its own name. The change is what it did, not what it
        // is, so the row still says which command ran.
        if !is_command_tool(name) {
            label.clone_from(&edit.label);
            detail.clone_from(&edit.detail);
        }
    }
    ToolPresentation {
        category: tool_category(name, &label, input),
        input: input_body,
        output: edit_result.map(|edit| edit.body).or_else(|| {
            output.and_then(|output| {
                tool_output_code_view(name, output)
                    .map(|(language, text)| ToolPresentationBody { language, text })
            })
        }),
        result: output.and_then(|output| summarize_tool_result(name, input, output, is_error)),
        outcome: output
            .filter(|_| is_command_tool(name) && !is_error)
            .and_then(|output| command_outcome(input, output)),
        cwd: command_cwd(input, output),
        body_rows: tool_detail_rows(name, input),
        backgrounded: output.is_some_and(|output| !is_error && tool_output_is_backgrounded(output)),
        hidden: is_internal_tool(name),
        label,
        detail,
    }
}

/// Codex exposes MCP resource discovery as built-in model tools. Borg's MCP
/// bridge is intentionally a tool server, so these probes are informational
/// and have no useful expandable request/response body in the transcript.
pub fn is_mcp_resource_probe(name: &str) -> bool {
    matches!(
        tool_leaf_name(name).as_str(),
        "list_mcp_resources" | "list_mcp_resource_templates"
    )
}

struct EditResultPresentation {
    label: String,
    detail: String,
    body: ToolPresentationBody,
}

fn edit_result_presentation(name: &str, output: &str) -> Option<EditResultPresentation> {
    let value = serde_json::from_str::<Value>(output).ok()?;
    edit_value_presentation(name, &value)
}

fn edit_value_presentation(name: &str, value: &Value) -> Option<EditResultPresentation> {
    let is_edit_tool = matches!(
        tool_leaf_name(name).as_str(),
        "edit" | "edit_file" | "apply_patch" | "write" | "write_file"
    );
    let entries = if is_edit_tool {
        value
            .as_array()
            .cloned()
            .or_else(|| value.get("changes").and_then(Value::as_array).cloned())?
    } else {
        value.get("changes").and_then(Value::as_array).cloned()?
    };
    let rendered = entries
        .iter()
        .filter_map(render_edit_result_entry)
        .collect::<Vec<_>>();
    if rendered.is_empty() {
        return None;
    }
    let paths = rendered.iter().fold(Vec::new(), |mut paths, entry| {
        let path = entry.path.as_str();
        if !paths.contains(&path) {
            paths.push(path);
        }
        paths
    });
    let all_add = rendered.iter().all(|entry| entry.kind == "add");
    let all_delete = rendered.iter().all(|entry| entry.kind == "delete");
    let label = match (rendered.len(), all_add, all_delete) {
        (1, true, _) => "Create file",
        (1, _, true) => "Delete file",
        (_, true, _) => "Create files",
        (_, _, true) => "Delete files",
        _ => "Edit",
    };
    let detail = summarize_edit_paths(&paths).unwrap_or_else(|| "files".to_string());
    let multi_file = paths.len() > 1;
    let language = if paths.len() == 1 {
        Path::new(paths[0])
            .extension()
            .and_then(|extension| extension.to_str())
            .map(|extension| format!("diff:{extension}"))
            .unwrap_or_else(|| "diff".to_string())
    } else {
        "diff".to_string()
    };
    Some(EditResultPresentation {
        label: label.to_string(),
        detail,
        body: ToolPresentationBody {
            language,
            text: rendered
                .into_iter()
                .map(|entry| {
                    if multi_file {
                        // Preserve each file boundary in a multi-file edit so
                        // the terminal renderer can select the right syntax
                        // grammar for every hunk. These control lines are not
                        // shown as diff content.
                        format!("*** Update File: {}\n{}", entry.path, entry.diff)
                    } else {
                        entry.diff
                    }
                })
                .collect::<Vec<_>>()
                .join("\n"),
        },
    })
}

struct RenderedEditResult {
    path: String,
    kind: String,
    diff: String,
}

fn render_edit_result_entry(entry: &Value) -> Option<RenderedEditResult> {
    let path = entry.get("path")?.as_str()?.to_string();
    let kind = entry
        .pointer("/kind/type")
        .and_then(Value::as_str)
        .unwrap_or("update")
        .to_ascii_lowercase();
    let source = entry
        .get("diff")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let diff = match kind.as_str() {
        "add" => file_body_as_diff(&path, source, true),
        "delete" => file_body_as_diff(&path, source, false),
        _ if looks_like_patch(source) => patch_source(source).unwrap_or(source).to_string(),
        _ => source.to_string(),
    };
    (!diff.trim().is_empty()).then_some(RenderedEditResult { path, kind, diff })
}

fn file_body_as_diff(path: &str, source: &str, added: bool) -> String {
    let line_count = source.lines().count();
    let (old_path, new_path, range, prefix) = if added {
        (
            "/dev/null".to_string(),
            path.to_string(),
            format!("-0,0 +1,{line_count}"),
            '+',
        )
    } else {
        (
            path.to_string(),
            "/dev/null".to_string(),
            format!("-1,{line_count} +0,0"),
            '-',
        )
    };
    let body = source
        .split_inclusive('\n')
        .map(|line| format!("{prefix}{}", line.trim_end_matches('\n')))
        .collect::<Vec<_>>()
        .join("\n");
    format!("--- {old_path}\n+++ {new_path}\n@@ {range} @@\n{body}")
}

pub fn tool_code_view(name: &str, input: &Value) -> Option<(String, String)> {
    if matches!(
        tool_leaf_name(name).as_str(),
        "update_plan"
            | "update_todo"
            | "update_todos"
            | "get_plan"
            | "get_todo"
            | "get_todos"
            | "get_goal"
            | "create_goal"
            | "update_goal"
    ) {
        return None;
    }
    if is_mcp_resource_probe(name) {
        return None;
    }
    if is_edit_tool(name, "Edit")
        && let Some(edit) = edit_value_presentation(name, input)
    {
        return Some((edit.body.language, edit.body.text));
    }
    if name.to_ascii_lowercase().contains("edit")
        && let Some((path, source)) = claude_edit_diff(input)
    {
        let language = Path::new(&path)
            .extension()
            .and_then(|extension| extension.to_str())
            .map(|extension| format!("diff:{extension}"))
            .unwrap_or_else(|| "diff".to_string());
        return Some((language, source));
    }
    if matches!(tool_leaf_name(name).as_str(), "write" | "write_file")
        && input.get("overwrite").and_then(Value::as_bool) != Some(true)
        && let (Some(path), Some(content)) = (
            input.get("path").and_then(Value::as_str),
            input.get("content").and_then(Value::as_str),
        )
        && !content.is_empty()
    {
        let language = Path::new(path)
            .extension()
            .and_then(|extension| extension.to_str())
            .map(|extension| format!("diff:{extension}"))
            .unwrap_or_else(|| "diff".to_string());
        return Some((language, file_body_as_diff(path, content, true)));
    }
    if let Some(source) = edit_source(input) {
        let is_edit = name.to_ascii_lowercase().contains("edit")
            || name.to_ascii_lowercase().contains("patch")
            || looks_like_patch(source);
        if is_edit && let Some(source) = patch_source(source) {
            let language = edit_path(input)
                .or_else(|| patch_path(source))
                .and_then(|path| {
                    Path::new(&path)
                        .extension()
                        .and_then(|extension| extension.to_str())
                        .map(|extension| format!("diff:{extension}"))
                })
                .unwrap_or_else(|| "diff".to_string());
            return Some((language, source.to_string()));
        }
    }
    if let Some(command) = command_from_input(input)
        && !command.trim().is_empty()
    {
        return Some(("command".to_string(), unwrapped_shell_command(command)));
    }
    if tool_leaf_name(name) == "runtime_exec"
        && let Some(code) = string_field(input, "code")
    {
        let language = match runtime_label(input) {
            "Python" => "python",
            "TypeScript" => "typescript",
            _ => "javascript",
        };
        return Some((language.to_string(), code.to_string()));
    }
    if tool_leaf_name(name) == "exec" && input.get("session_id").is_some() {
        return None;
    }
    (!input.is_null()).then(|| {
        (
            "json".to_string(),
            serde_json::to_string_pretty(input).unwrap_or_else(|_| input.to_string()),
        )
    })
}

pub fn tool_has_rich_ui(display_name: &str, language: Option<&str>) -> bool {
    language.is_some_and(|language| {
        is_diff_language(language) || matches!(language, "lsp" | "reasoning")
    }) || matches!(
        display_name.to_ascii_lowercase().as_str(),
        "update plan" | "read plan"
    )
}

/// Whether an action is expected to complete quickly enough that animating its
/// pending state would add noise. Unknown actions stay conservative and use
/// the long-running presentation until they finish.
pub fn tool_action_is_instant(display_name: &str, language: Option<&str>) -> bool {
    if language == Some("reasoning") {
        return false;
    }
    let label = display_name.trim().to_ascii_lowercase();
    label == "read"
        || label.starts_with("read ")
        || label.starts_with("inspect ")
        || label.starts_with("list ")
        || label.starts_with("check ")
        || label.starts_with("get ")
        || matches!(
            label.as_str(),
            "create goal"
                | "update goal"
                | "language servers"
                | "workspace diagnostics"
                | "view image"
        )
}

/// Canonical control operation, independent of its display label or transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubagentTool {
    Spawn,
    Scout,
    List,
    Inspect,
    Configure,
    GetGoal,
    ControlGoal,
    Interrupt,
    Stop,
    Wait,
    SendMessage,
    Followup,
}

impl SubagentTool {
    const ALL: [Self; 12] = [
        Self::Spawn,
        Self::Scout,
        Self::List,
        Self::Inspect,
        Self::Configure,
        Self::GetGoal,
        Self::ControlGoal,
        Self::Interrupt,
        Self::Stop,
        Self::Wait,
        Self::SendMessage,
        Self::Followup,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Spawn => "Delegate task",
            Self::Scout => "Scout task",
            Self::List => "List agents",
            Self::Inspect => "Inspect agent",
            Self::Configure => "Configure agent",
            Self::GetGoal => "Read agent goal",
            Self::ControlGoal => "Control agent goal",
            Self::Interrupt => "Interrupt agent",
            Self::Stop => "Stop agent",
            Self::Wait => "Wait for agents",
            Self::SendMessage => "Send message to agent",
            Self::Followup => "Follow up with agent",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        Some(match tool_leaf_name(name).as_str() {
            "spawn_agent" => Self::Spawn,
            "scout" => Self::Scout,
            "list_agents" => Self::List,
            "inspect_agent" => Self::Inspect,
            "configure_agent" => Self::Configure,
            "get_agent_goal" => Self::GetGoal,
            "control_agent_goal" => Self::ControlGoal,
            "interrupt_agent" => Self::Interrupt,
            "stop_agent" => Self::Stop,
            "wait_agent" => Self::Wait,
            "send_message" => Self::SendMessage,
            "followup_task" => Self::Followup,
            _ => return None,
        })
    }
}

/// Resolve the actual operation inside a capability call, including a call
/// without arguments. A capability search or nested wrapper is not an agent.
pub fn subagent_tool(name: &str, input: &Value) -> Option<SubagentTool> {
    let name = if tool_leaf_name(name) == "capability" {
        if string_field(input, "search").is_some() {
            return None;
        }
        string_field(input, "name")?
    } else {
        name
    };
    SubagentTool::from_name(name)
}

/// Compatibility for consumers holding a display label rather than raw call
/// metadata. New call classification should use `subagent_tool` instead.
pub fn is_subagent_tool(name: &str) -> bool {
    SubagentTool::from_name(name).is_some()
        || SubagentTool::ALL
            .into_iter()
            .any(|tool| tool.label().eq_ignore_ascii_case(name))
        || matches!(
            name.to_ascii_lowercase().as_str(),
            "spawn agent" | "follow up" | "message agent"
        )
}

/// Whether a tool edits files, decided from the raw tool name and its display
/// label alone. Unlike a diff body this is known the moment the call starts,
/// which is what lets the transcript describe an edit before its patch has
/// arrived.
pub fn is_edit_tool(name: &str, display_name: &str) -> bool {
    tool_category(name, display_name, &Value::Null) == ToolPresentationCategory::Edit
}

pub fn edit_is_awaiting_diff(name: &str, input: &Value) -> bool {
    let presentation = project_tool_presentation(name, input, None, false);
    presentation.category == ToolPresentationCategory::Edit
        && presentation
            .input
            .is_none_or(|body| !is_diff_language(&body.language))
}

pub fn is_diff_language(language: &str) -> bool {
    language == "diff" || language.starts_with("diff:")
}

/// The edit a command or process follow-up actually made, as recorded in its
/// result envelope. The command itself keeps its own output and action row.
pub fn command_edit_presentation(name: &str, output: &str) -> Option<ToolPresentation> {
    if !is_command_tool(name) && !matches!(tool_leaf_name(name).as_str(), "write_stdin" | "wait") {
        return None;
    }
    let changes = introduced_changes(output)?;
    let body = edit_result_presentation("edit", output)
        .map(|edit| edit.body)
        .or_else(|| {
            serde_json::from_str::<Value>(output)
                .ok()?
                .get("changes_deferred")?
                .as_bool()
                .filter(|deferred| *deferred)?;
            Some(ToolPresentationBody {
                language: "text".to_string(),
                text: "Diff available; open this action to load it".to_string(),
            })
        })?;
    let detail = serde_json::from_str::<Value>(output)
        .ok()
        .filter(|value| value.get("changes_deferred").and_then(Value::as_bool) == Some(true))
        .and_then(|value| {
            let count = value.get("changes_count")?.as_u64()? as usize;
            let first = display_edit_path(&changes.first()?.path);
            let files = if count > 1 {
                format!("{first} + {} more", count - 1)
            } else {
                first
            };
            let added = value.get("changes_added")?.as_u64()?;
            let removed = value.get("changes_removed")?.as_u64()?;
            Some(match (added, removed) {
                (added, 0) => format!("{files} +{added}"),
                (0, removed) => format!("{files} -{removed}"),
                (added, removed) => format!("{files} +{added} -{removed}"),
            })
        })
        .unwrap_or_else(|| introduced_change_summary(&changes));
    Some(ToolPresentation {
        label: "Edit".to_string(),
        detail,
        category: ToolPresentationCategory::Edit,
        input: Some(body),
        output: None,
        result: None,
        outcome: None,
        cwd: None,
        body_rows: Vec::new(),
        backgrounded: false,
        hidden: false,
    })
}

pub fn canonical_action_descriptor(name: &str, input: &Value) -> String {
    if let Some(action) = input.get("action").and_then(Value::as_str) {
        let action = action.trim();
        if !action.is_empty() {
            return compact_text(&action.to_ascii_lowercase(), 64);
        }
    }
    let (label, detail) = tool_call_summary(name, input);
    let mut label = label.trim_end_matches('…').to_ascii_lowercase();
    if label == "run" {
        label = "command".to_string();
    }
    let input_is_empty =
        input.is_null() || input.as_object().is_some_and(serde_json::Map::is_empty);
    let descriptor = if input_is_empty || detail.trim().is_empty() {
        label
    } else {
        format!("{label} {detail}")
    };
    compact_text(&descriptor, 64)
}

pub fn tool_call_summary(name: &str, input: &Value) -> (String, String) {
    let tool = tool_leaf_name(name);
    if tool == "capability"
        && let Some(search) = string_field(input, "search")
    {
        return ("Search tools".to_string(), compact_text(search, 160));
    }
    if let Some((target, arguments)) = capability_inner_call(name, input) {
        return tool_call_summary(target, arguments);
    }

    if tool == "action_preparing" {
        let label = string_field(input, "label").unwrap_or_default().trim();
        if label.is_empty() {
            return ("Generate".to_string(), String::new());
        }
        return (
            format!("Generate {}", compact_text(label, 64)),
            String::new(),
        );
    }

    if tool == "runtime_exec" {
        if let Some(command) = python_shell_wrapper(input) {
            return tool_call_summary("exec", &serde_json::json!({ "cmd": command }));
        }
        let detail = string_field(input, "action")
            .map(str::trim)
            .filter(|action| !action.is_empty())
            .or_else(|| {
                string_field(input, "code")
                    .and_then(|code| code.lines().map(str::trim).find(|line| !line.is_empty()))
            })
            .unwrap_or_default();
        return (
            format!("Run {}", runtime_label(input)),
            compact_text(detail, 160),
        );
    }

    if tool == "harness" {
        let op = string_field(input, "op").unwrap_or("overview");
        let label = match op {
            "create" | "update" | "delete" => "Update harness",
            "refine" => "Refine harness",
            "rollback" => "Roll back harness",
            _ => "Read harness",
        };
        let detail = ["title", "trigger", "id", "kind"]
            .iter()
            .find_map(|field| string_field(input, field))
            .unwrap_or(op);
        return (label.to_string(), compact_text(detail, 160));
    }

    // A follow-up on a command that is still running names what it did to that
    // command; the command itself comes from the result once it lands.
    if tool == "exec" && command_from_input(input).is_none() && input.get("session_id").is_some() {
        let label = if input.get("terminate").and_then(Value::as_bool) == Some(true) {
            "Stop"
        } else if input
            .get("chars")
            .and_then(Value::as_str)
            .is_some_and(|chars| !chars.is_empty())
        {
            "Send input to"
        } else {
            return ("Read output".to_string(), "command".to_string());
        };
        return (label.to_string(), "command".to_string());
    }

    if is_mcp_resource_probe(name) {
        let label = if name.starts_with("mcp__") {
            format_mcp_tool_name(name)
        } else if tool == "list_mcp_resources" {
            "List MCP resources".to_string()
        } else {
            "List MCP resource templates".to_string()
        };
        return (label, String::new());
    }

    if matches!(tool.as_str(), "toolsearch" | "tool_search") {
        return (
            "Search tools".to_string(),
            high_signal_detail(input).unwrap_or_default(),
        );
    }

    if let Some(git) = git_call(name, input) {
        return (git.label, git.detail);
    }

    if matches!(
        tool.as_str(),
        "update_plan" | "update_todo" | "update_todos"
    ) {
        let count = input
            .get("plan")
            .or_else(|| input.get("items"))
            .and_then(Value::as_array)
            .map(Vec::len);
        let detail = count
            .map(|count| format!("{count} {}", if count == 1 { "to-do" } else { "to-dos" }))
            .unwrap_or_else(|| "session plan".to_string());
        return ("Update plan".to_string(), detail);
    }

    if matches!(tool.as_str(), "get_plan" | "get_todo" | "get_todos") {
        return ("Read plan".to_string(), "current steps".to_string());
    }

    if tool == "get_goal" {
        return ("Read goal".to_string(), String::new());
    }

    if tool == "consult_model" {
        let profile = string_field(input, "profile").unwrap_or("model");
        return (
            "Consult model".to_string(),
            format!("{} · second opinion", compact_text(profile, 80)),
        );
    }

    if tool == "consult_peer" {
        let profile = string_field(input, "profile").unwrap_or("opposite provider");
        return (
            "Consult peer".to_string(),
            format!("{} · persistent peer", compact_text(profile, 80)),
        );
    }

    if tool == "create_goal" {
        let objective = string_field(input, "objective").unwrap_or("new goal");
        let budget = input
            .get("token_budget")
            .and_then(Value::as_u64)
            .map(|budget| format!(" · {budget} tokens"))
            .unwrap_or_default();
        return (
            "Create goal".to_string(),
            format!("{}{budget}", compact_text(objective, 120)),
        );
    }

    if tool == "update_goal" {
        return (
            "Update goal".to_string(),
            string_field(input, "status")
                .unwrap_or("status")
                .to_string(),
        );
    }

    if let Some(agent_tool) = subagent_tool(name, input) {
        let detail = if tool == "capability" {
            concise_tool_input(input)
        } else {
            match agent_tool {
                SubagentTool::Spawn | SubagentTool::Scout => {
                    let task = string_field(input, "task_name").unwrap_or("child");
                    let model = string_field(input, "model")
                        .map(|model| format!(" · {model}"))
                        .unwrap_or_default();
                    format!("{task}{model}")
                }
                SubagentTool::List => string_field(input, "path_prefix")
                    .unwrap_or("all children")
                    .to_string(),
                SubagentTool::SendMessage | SubagentTool::Followup => {
                    let target = string_field(input, "target").unwrap_or("agent");
                    let message = string_field(input, "message")
                        .map(|message| format!(" · {}", compact_text(message, 100)))
                        .unwrap_or_default();
                    format!("{target}{message}")
                }
                SubagentTool::Wait => input
                    .get("timeout_ms")
                    .and_then(Value::as_u64)
                    .map(|milliseconds| {
                        let duration = if milliseconds >= 60_000 && milliseconds % 60_000 == 0 {
                            format!("{}m", milliseconds / 60_000)
                        } else {
                            format_duration(milliseconds)
                        };
                        format!("up to {duration}")
                    })
                    .unwrap_or_else(|| "updates".to_string()),
                SubagentTool::Inspect => string_field(input, "session_id")
                    .unwrap_or("child")
                    .to_string(),
                SubagentTool::Configure
                | SubagentTool::GetGoal
                | SubagentTool::ControlGoal
                | SubagentTool::Interrupt
                | SubagentTool::Stop => {
                    string_field(input, "target").unwrap_or("child").to_string()
                }
            }
        };
        return (agent_tool.label().to_string(), detail);
    }

    if matches!(tool.as_str(), "subagentactivity" | "subagent_activity") {
        let kind = string_field(input, "kind").unwrap_or("updated");
        let label = match kind.to_ascii_lowercase().as_str() {
            "started" | "running" => "Agent started",
            "completed" => "Agent completed",
            "interrupted" => "Agent interrupted",
            "failed" | "errored" => "Agent failed",
            "stopped" | "shutdown" => "Agent stopped",
            _ => "Agent activity",
        };
        let path = string_field(input, "agentPath")
            .or_else(|| string_field(input, "agent_path"))
            .or_else(|| string_field(input, "target"))
            .unwrap_or("agent");
        let task = path
            .rsplit('/')
            .find(|segment| !segment.is_empty())
            .unwrap_or(path);
        return (label.to_string(), compact_text(task, 120));
    }

    if tool == "lsp_status" {
        return ("Language servers".to_string(), "status".to_string());
    }

    if tool == "lsp_workspace_diagnostics" {
        return ("Workspace diagnostics".to_string(), source_location(input));
    }

    if tool == "lsp_workspace_symbols" {
        let query = string_field(input, "query").unwrap_or("");
        return (
            "Search symbols".to_string(),
            format!("“{}”", compact_text(query, 120)),
        );
    }

    if let Some(action) = match tool.as_str() {
        "lsp_diagnostics" => Some("Check diagnostics"),
        "lsp_hover" => Some("Inspect symbol"),
        "lsp_definition" => Some("Find definition"),
        "lsp_references" => Some("Find references"),
        "lsp_document_symbols" => Some("List symbols"),
        _ => None,
    } {
        return (action.to_string(), source_location(input));
    }

    if let Some((label, detail)) = product_tool_summary(name, input) {
        return (label, detail);
    }

    if tool.contains("fetch")
        && let Some(url) = string_field(input, "url").filter(|url| !url.trim().is_empty())
    {
        return ("Fetch web page".to_string(), compact_text(url, 120));
    }

    if name.to_ascii_lowercase().contains("web") {
        let detail = web_search_query(input)
            .map(|query| format!("“{}”", compact_text(&query, 120)))
            .unwrap_or_else(|| "searching…".to_string());
        return ("Search web".to_string(), detail);
    }

    if let Some(command) = command_from_input(input) {
        // A leading `cd DIR` is where the command ran, shown once per group.
        let command = without_leading_cd(command);
        if let Some(query) = search_chain_query(command) {
            return (
                "Search".to_string(),
                format!("“{}”", compact_text(&query, 120)),
            );
        }
        let unwrapped = unwrapped_shell_command(command);
        if let Some((runtime, line)) = inline_script(&unwrapped) {
            return (format!("Run {runtime}"), compact_text(line, 160));
        }
        if let Some(path) = heredoc_write_target(&unwrapped) {
            return ("Write".to_string(), path.to_string());
        }
        if command_is_read_only(command) {
            return (
                "Read".to_string(),
                read_target(&unwrapped).unwrap_or_else(|| compact_text(&unwrapped, 160)),
            );
        }
        return ("Run".to_string(), compact_text(&unwrapped, 160));
    }

    if tool.contains("read")
        && let Some(path) = input_path(input)
    {
        return ("Read".to_string(), path.to_string());
    }

    if tool.contains("edit") || tool.contains("patch") || tool.contains("write_file") {
        let detail = edit_detail(input).unwrap_or_else(|| "files".to_string());
        return ("Edit".to_string(), detail);
    }

    if name.starts_with("mcp__") {
        let server = name.split("__").nth(1).unwrap_or_default();
        if matches!(
            server,
            "airtable" | "borg" | "borg_agent" | "codex" | "lawborg" | "notion" | "slack"
        ) {
            return (
                format_mcp_tool_name(name),
                high_signal_detail(input).unwrap_or_default(),
            );
        }
    }

    // A `capability` call is a container, not an action: titled by the tool it
    // names, every one of them read "Capability" and the row said nothing about
    // what was actually happening. The target is right there in the input.
    if tool_leaf_name(name) == "capability"
        && let Some(target) = input
            .get("name")
            .and_then(Value::as_str)
            .filter(|target| !target.is_empty())
    {
        let label = if tool_leaf_name(target) == "capability" {
            "Capability".to_string()
        } else {
            tool_call_summary(target, &serde_json::json!({})).0
        };
        return (label, concise_tool_input(input));
    }

    (humanize_tool_name(name), concise_tool_input(input))
}

/// The call a `capability` wrapper makes. A wrapper of itself is not unwrapped,
/// so untrusted nesting cannot recurse.
fn capability_inner_call<'a>(name: &str, input: &'a Value) -> Option<(&'a str, &'a Value)> {
    (tool_leaf_name(name) == "capability" && string_field(input, "search").is_none())
        .then_some(())?;
    let target = string_field(input, "name").filter(|target| !target.is_empty())?;
    let arguments = input
        .get("arguments")
        .filter(|arguments| !arguments.is_null())?;
    (tool_leaf_name(target) != "capability").then_some((target, arguments))
}

pub fn web_search_query(input: &Value) -> Option<String> {
    if let Some(query) = input
        .get("query")
        .and_then(Value::as_str)
        .filter(|query| !query.trim().is_empty())
    {
        return Some(query.to_string());
    }
    let queries = input
        .get("search_query")?
        .as_array()?
        .iter()
        .filter_map(|query| query.get("q").and_then(Value::as_str))
        .filter(|query| !query.trim().is_empty())
        .collect::<Vec<_>>();
    (!queries.is_empty()).then(|| queries.join(" · "))
}

pub fn compact_text(value: &str, limit: usize) -> String {
    let value = value.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut characters = value.chars();
    let compact: String = characters.by_ref().take(limit).collect();
    if characters.next().is_some() {
        format!("{compact}…")
    } else {
        compact
    }
}

pub fn is_runtime_exec_tool(name: &str) -> bool {
    tool_leaf_name(name) == "runtime_exec"
}

pub fn tool_output_code_view(name: &str, output: &str) -> Option<(String, String)> {
    let trimmed = output.trim_end();
    if trimmed.is_empty() || trimmed == "null" {
        return None;
    }
    if is_mcp_resource_probe(name) {
        return None;
    }
    if matches!(
        tool_leaf_name(name).as_str(),
        "edit" | "apply_patch" | "write" | "write_file"
    ) {
        return None;
    }
    let normalized = name.to_ascii_lowercase();
    if normalized.contains("lsp") || normalized.contains("diagnostic") {
        return Some(("lsp".to_string(), trimmed.to_string()));
    }
    if is_command_tool(name)
        && let Some(changes) = introduced_changes(trimmed)
    {
        // A command that changed files shows the change it introduced. The
        // command's own output stays in the result summary and in the record;
        // this is the body the reader came to the action for.
        let patches = changes
            .iter()
            .filter(|change| !change.diff.trim().is_empty())
            .collect::<Vec<_>>();
        if !patches.is_empty() {
            let language = if patches.len() == 1 {
                Path::new(&patches[0].path)
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .map(|extension| format!("diff:{extension}"))
                    .unwrap_or_else(|| "diff".to_string())
            } else {
                "diff".to_string()
            };
            let multi_file = patches.len() > 1;
            let text = patches
                .iter()
                .map(|change| {
                    if multi_file {
                        format!("*** Update File: {}\n{}", change.path, change.diff)
                    } else {
                        change.diff.clone()
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            return Some((language, text));
        }
    }
    let readable = readable_result_text(trimmed);
    if let Ok(value) = serde_json::from_str::<Value>(&readable) {
        if is_runtime_exec_tool(name) && value.get("stdout").is_some() {
            let mut parts = Vec::new();
            if let Some(stdout) = value["stdout"]
                .as_str()
                .map(str::trim_end)
                .filter(|s| !s.is_empty())
            {
                parts.push(stdout.to_string());
            }
            if let Some(stderr) = value["stderr"]
                .as_str()
                .map(str::trim_end)
                .filter(|s| !s.is_empty())
            {
                parts.push(format!("stderr:\n{stderr}"));
            }
            if let Some(result) = value.get("value").filter(|result| !result.is_null()) {
                let result = serde_json::to_string_pretty(result).unwrap_or_default();
                parts.push(format!("Result:\n{result}"));
            }
            if let Some(note) = value["note"].as_str() {
                parts.push(note.to_string());
            }
            return (!parts.is_empty()).then(|| ("text".to_string(), parts.join("\n\n")));
        }
        if value.get("stdout").is_some()
            && (tool_leaf_name(name) == "exec"
                || value.get("exit_code").is_some()
                || value.get("running").is_some())
        {
            let mut text = tool_process_output_text(&readable);
            let status = if value.get("timed_out").and_then(Value::as_bool) == Some(true) {
                Some("Timed out".to_string())
            } else if value.get("running").and_then(Value::as_bool) == Some(true) {
                Some("Still running".to_string())
            } else {
                value
                    .get("exit_code")
                    .and_then(Value::as_i64)
                    .map(|code| format!("Exit code: {code}"))
            };
            if let Some(status) = status {
                if !text.is_empty() {
                    text.push_str("\n\n");
                }
                text.push_str(&status);
            }
            for stream in ["stdout", "stderr"] {
                if let Some(bytes) = value
                    .get(format!("{stream}_omitted_bytes"))
                    .and_then(Value::as_u64)
                    .filter(|bytes| *bytes > 0)
                {
                    text.push_str(&format!("\n[{bytes} {stream} bytes omitted]"));
                }
            }
            return Some(("text".to_string(), text));
        }
        return Some((
            "json".to_string(),
            serde_json::to_string_pretty(&value).unwrap_or(readable),
        ));
    }
    Some(("text".to_string(), readable))
}

pub fn tool_output_is_backgrounded(output: &str) -> bool {
    tool_output_background_handle(output).is_some()
}

pub fn tool_can_start_background_process(name: &str) -> bool {
    matches!(
        tool_leaf_name(name).as_str(),
        "bash" | "command_execution" | "exec" | "exec_command"
    )
}

fn process_handle_value(value: &Value) -> Option<String> {
    ["watch_id", "session_id", "cell_id"]
        .into_iter()
        .find_map(|key| value.get(key))
        .and_then(|value| match value {
            Value::String(value) => Some(value.clone()),
            Value::Number(value) => Some(value.to_string()),
            _ => None,
        })
}

fn process_result_is_running(value: &Value) -> bool {
    if value.get("running").and_then(Value::as_bool) == Some(false)
        || value.get("exit_code").is_some_and(|code| !code.is_null())
        || value.get("timed_out").and_then(Value::as_bool) == Some(true)
    {
        return false;
    }
    !matches!(
        value.get("status").and_then(Value::as_str),
        Some("completed" | "exited" | "failed" | "terminated" | "timed_out")
    )
}

pub fn tool_output_background_handle(output: &str) -> Option<String> {
    if let Ok(value) = serde_json::from_str::<Value>(output)
        && let Some(process) = value
            .get("structuredContent")
            .filter(|process| process.is_object())
            .or_else(|| value.is_object().then_some(&value))
        && (process.get("running").and_then(Value::as_bool) == Some(true)
            || process.get("background").and_then(Value::as_bool) == Some(true))
        && process_result_is_running(process)
        && let Some(handle) = process_handle_value(process)
    {
        return Some(handle);
    }
    let output = output.trim();
    [
        "Process running with session ID ",
        "Script running with cell ID ",
    ]
    .into_iter()
    .find_map(|marker| {
        output.strip_prefix(marker).map(|suffix| {
            suffix
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .trim_matches(|character: char| !character.is_alphanumeric() && character != '-')
                .to_string()
        })
    })
    .filter(|handle| !handle.is_empty())
}

pub fn tool_process_followup_handle(name: &str, input: Option<&Value>) -> Option<String> {
    let input = input?;
    let tool = tool_leaf_name(name);
    (matches!(tool.as_str(), "wait" | "write_stdin")
        || (tool == "exec" && command_from_input(input).is_none()))
    .then(|| process_handle_value(input))
    .flatten()
}

pub fn tool_process_output_text(output: &str) -> String {
    if let Ok(value) = serde_json::from_str::<Value>(output) {
        let process = value.get("structuredContent").unwrap_or(&value);
        if let Some(stdout) = process.get("output").and_then(Value::as_str) {
            return stdout.to_string();
        }
        if let Some(stdout) = process.get("stdout").and_then(Value::as_str) {
            let stderr = process
                .get("stderr")
                .and_then(Value::as_str)
                .unwrap_or_default();
            return [stdout, stderr]
                .into_iter()
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
        }
        if let Some(content) = value.get("content").and_then(Value::as_array) {
            let text = content
                .iter()
                .filter_map(|item| item.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n");
            if !text.is_empty() && text != output {
                return tool_process_output_text(&text);
            }
        }
    }
    output.to_string()
}

fn product_tool_summary(name: &str, input: &Value) -> Option<(String, String)> {
    let leaf = tool_leaf_name(name);
    let label = match leaf.as_str() {
        "read" | "read_file" => "Read",
        "write" | "write_file" => "Edit",
        "edit" | "apply_patch" => "Edit",
        "grep" | "glob" => "Search",
        "todo_list" | "todowrite" => "Update plan",
        "image_generation" | "imagegeneration" => "Generate image",
        "view_image" | "imageview" => "View image",
        "remote_approval" => "Approval required",
        "search_documents" => "Search source documents",
        "list_documents" => "List source documents",
        "read_document" => "Read source document",
        "check_coverage" => "Check source coverage",
        "get_document_categories" => "Read source categories",
        "gmail_list_accounts" => "Check Gmail accounts",
        "gmail_list_labels" => "Check Gmail labels",
        "gmail_search_messages" => "Search Gmail",
        "gmail_read_message" => "Read Gmail message",
        "gmail_read_attachment" => "Read Gmail attachment",
        "google_drive_list_accounts" => "Check Google Drive accounts",
        "google_drive_search_files" => "Search Google Drive",
        "google_drive_read_file" => "Read Google Drive file",
        "outlook_list_accounts" => "Check Outlook accounts",
        "outlook_list_folders" => "Check Outlook folders",
        "outlook_search_messages" => "Search Outlook",
        "outlook_read_message" => "Read Outlook message",
        "outlook_read_attachment" => "Read Outlook attachment",
        _ => return None,
    };
    let detail = if matches!(leaf.as_str(), "read" | "read_file") {
        read_tool_detail(input).unwrap_or_default()
    } else if matches!(
        leaf.as_str(),
        "edit" | "apply_patch" | "write" | "write_file"
    ) {
        edit_detail(input).unwrap_or_else(|| "files".to_string())
    } else {
        high_signal_detail(input).unwrap_or_default()
    };
    Some((label.to_string(), compact_text(&detail, 200)))
}

fn tool_category(name: &str, label: &str, input: &Value) -> ToolPresentationCategory {
    let leaf = tool_leaf_name(name);
    if subagent_tool(name, input).is_some()
        || matches!(
            leaf.as_str(),
            "task"
                | "agent"
                | "subagentactivity"
                | "subagent_activity"
                | "collab_tool_call"
                | "collabagenttoolcall"
                | "consult_model"
                | "consult_peer"
        )
    {
        ToolPresentationCategory::Agent
    } else if matches!(
        leaf.as_str(),
        "update_plan"
            | "update_todo"
            | "update_todos"
            | "get_plan"
            | "get_todo"
            | "get_todos"
            | "todo_list"
            | "todowrite"
    ) {
        ToolPresentationCategory::Plan
    } else if matches!(leaf.as_str(), "get_goal" | "create_goal" | "update_goal") {
        ToolPresentationCategory::Goal
    } else if is_mcp_resource_probe(name) {
        ToolPresentationCategory::Read
    } else if leaf == "remote_approval" {
        ToolPresentationCategory::Approval
    } else if matches!(
        leaf.as_str(),
        "image_generation" | "imagegeneration" | "view_image" | "imageview"
    ) {
        ToolPresentationCategory::Image
    } else if name.to_ascii_lowercase().contains("web") {
        ToolPresentationCategory::Web
    } else if git_action_from_tool_name(name).is_some()
        || matches!(tool_leaf_name(name).as_str(), "git") && is_git_label(label)
        || matches!(
            leaf.as_str(),
            "bash" | "command_execution" | "exec_command" | "exec"
        )
    {
        if let Some(command) = command_from_input(input)
            && command_is_read_only(command)
        {
            if search_chain_query(command).is_some() {
                ToolPresentationCategory::Search
            } else {
                ToolPresentationCategory::Read
            }
        } else {
            ToolPresentationCategory::Execute
        }
    } else if leaf.contains("edit") || leaf.contains("patch") || leaf.contains("write") {
        ToolPresentationCategory::Edit
    } else if leaf.contains("read") || leaf.contains("fetch") || leaf.contains("get_document") {
        ToolPresentationCategory::Read
    } else if leaf.contains("search") || matches!(leaf.as_str(), "grep" | "glob") {
        ToolPresentationCategory::Search
    } else {
        ToolPresentationCategory::Generic
    }
}

fn is_git_label(label: &str) -> bool {
    matches!(
        label,
        "Add worktree"
            | "List worktrees"
            | "Remove worktree"
            | "Prune worktrees"
            | "Lock worktree"
            | "Unlock worktree"
            | "Git status"
            | "Git diff"
            | "Git log"
            | "Git branch"
            | "Switch branch"
            | "Check out revision"
            | "Commit changes"
            | "Fetch changes"
            | "Pull changes"
            | "Push changes"
            | "Merge branch"
            | "Rebase branch"
            | "View commit"
            | "Git tags"
            | "Git remotes"
            | "Repository info"
    )
}

fn tool_detail_rows(name: &str, input: &Value) -> Vec<String> {
    let leaf = tool_leaf_name(name);
    if let Some((target, arguments)) = capability_inner_call(name, input) {
        return tool_detail_rows(target, arguments);
    }
    if matches!(
        leaf.as_str(),
        "bash" | "command_execution" | "exec_command" | "exec"
    ) {
        return string_field(input, "description")
            .filter(|description| !description.trim().is_empty())
            .map(|description| vec![format!("Purpose: {}", compact_text(description, 180))])
            .unwrap_or_default();
    }
    if name.to_ascii_lowercase().contains("web")
        && let Some(query) = web_search_query(input)
    {
        return vec![format!("Query: {}", compact_text(&query, 180))];
    }
    if name.starts_with("mcp__")
        && let Value::Object(fields) = input
    {
        return fields
            .iter()
            .filter(|(key, value)| !is_noise_param(key, value))
            .filter_map(|(key, value)| {
                let rendered = format_value(value);
                (!rendered.is_empty())
                    .then(|| format!("{}: {}", humanize_key(key), compact_text(&rendered, 180)))
            })
            .take(6)
            .collect();
    }
    Vec::new()
}

fn summarize_tool_result(
    name: &str,
    input: &Value,
    output: &str,
    is_error: bool,
) -> Option<String> {
    let readable = if tool_leaf_name(name) == "exec" {
        tool_output_code_view(name, output)
            .map(|(_, text)| text)
            .unwrap_or_default()
    } else {
        readable_result_text(output)
    };
    let trimmed = readable.trim();
    if trimmed.is_empty() || trimmed == "null" {
        return None;
    }
    if !is_error
        && is_edit_tool(name, "Edit")
        && let Some((path, old, new)) = edit_replacement(input)
    {
        return Some(edit_change_summary(&path, old, new));
    }
    if !is_error
        && is_command_tool(name)
        && let Some(changes) = introduced_changes(output)
    {
        return Some(introduced_change_summary(&changes));
    }
    if is_mcp_resource_probe(name) {
        if is_error {
            return Some(mcp_resource_error_detail(trimmed));
        }
        let key = if tool_leaf_name(name) == "list_mcp_resources" {
            "resources"
        } else {
            "resourceTemplates"
        };
        if let Ok(Value::Object(fields)) = serde_json::from_str::<Value>(trimmed)
            && let Some(items) = fields.get(key).and_then(Value::as_array)
        {
            let noun = if key == "resources" {
                "resource"
            } else {
                "resource template"
            };
            return Some(format!(
                "{} {noun}{}",
                items.len(),
                if items.len() == 1 { "" } else { "s" }
            ));
        }
    }
    if is_error {
        let cause = trimmed
            .split_once("\nCaused by:")
            .map_or(trimmed, |(_, cause)| cause.trim());
        return cause
            .lines()
            .find(|line| !line.trim().is_empty())
            .map(|line| {
                compact_text(
                    line.trim()
                        .strip_prefix("Mcp error: -32000: ")
                        .unwrap_or(line.trim()),
                    120,
                )
            });
    }
    if let Some(tool) = subagent_tool(name, input) {
        // The tool call can be finished while the recipient is still working.
        // Unknown shapes keep their full output but make no completion claim.
        return serde_json::from_str::<Value>(trimmed)
            .ok()
            .and_then(|value| subagent_result_summary(tool, &value));
    }
    if git_call(name, input).is_some() {
        return concise_git_result(trimmed);
    }
    if let Ok(Value::Object(fields)) = serde_json::from_str::<Value>(trimmed) {
        if let Some(status) = fields.get("status").and_then(Value::as_str) {
            return Some(status.replace('_', " "));
        }
        for key in [
            "documents",
            "messages",
            "records",
            "results",
            "items",
            "sources",
            "files",
            "matches",
        ] {
            if let Some(items) = fields.get(key).and_then(Value::as_array) {
                let label = if items.len() == 1 {
                    key.trim_end_matches('s')
                } else {
                    key
                };
                return Some(format!("{} {label}", items.len()));
            }
        }
    }
    if let Some(captures) = coverage_summary(trimmed) {
        return Some(captures);
    }
    let leaf = tool_leaf_name(name);
    let lines = trimmed
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    if matches!(leaf.as_str(), "grep" | "glob") {
        if trimmed.contains("No matches found") {
            return Some("no matches".to_string());
        }
        return Some(format!(
            "{} {}",
            lines.len(),
            if lines.len() == 1 { "match" } else { "matches" }
        ));
    }
    if name.to_ascii_lowercase().contains("web") {
        return Some(format!(
            "{} {}",
            lines.len(),
            if lines.len() == 1 {
                "result"
            } else {
                "results"
            }
        ));
    }
    if matches!(
        leaf.as_str(),
        "bash" | "command_execution" | "exec_command" | "exec"
    ) {
        return Some(if lines.len() == 1 && lines[0].chars().count() < 80 {
            lines[0].to_string()
        } else {
            "completed".to_string()
        });
    }
    Some(if lines.len() == 1 && lines[0].chars().count() < 80 {
        lines[0].to_string()
    } else {
        "completed".to_string()
    })
}

fn subagent_result_summary(tool: SubagentTool, value: &Value) -> Option<String> {
    let accepted = value.get("accepted").and_then(Value::as_bool) == Some(true)
        || string_field(value, "type") == Some("accepted");
    let count = |key: &str, noun: &str| {
        let count = value.get(key)?.as_array()?.len();
        Some(format!(
            "{count} {noun}{}",
            if count == 1 { "" } else { "s" }
        ))
    };
    match tool {
        SubagentTool::Spawn | SubagentTool::Scout => value
            .get("agent")
            .unwrap_or(value)
            .get("session_id")
            .map(|_| "spawn accepted".to_string()),
        SubagentTool::List => count("agents", "agent"),
        SubagentTool::Inspect => count("events", "event").map(|summary| {
            if value.get("has_more").and_then(Value::as_bool) == Some(true) {
                format!("{summary} · more available")
            } else {
                summary
            }
        }),
        SubagentTool::Configure => value
            .get("agent")
            .map(|_| "configuration updated".to_string()),
        SubagentTool::GetGoal => {
            let goal = value.get("goal")?;
            if goal.is_null() {
                Some("no goal".to_string())
            } else {
                string_field(goal, "status").map(|status| format!("goal {status}"))
            }
        }
        SubagentTool::ControlGoal => accepted.then(|| {
            if value.get("applied").and_then(Value::as_bool) == Some(true) {
                "goal control applied".to_string()
            } else {
                "goal control accepted · application unverified".to_string()
            }
        }),
        SubagentTool::Interrupt | SubagentTool::Stop => accepted.then(|| {
            let operation = if tool == SubagentTool::Interrupt {
                "interrupt"
            } else {
                "stop"
            };
            format!("{operation} accepted · worker state unverified")
        }),
        SubagentTool::SendMessage | SubagentTool::Followup => {
            let queued = value.get("queued").and_then(Value::as_bool) == Some(true);
            (accepted || queued).then(|| {
                let receipt = string_field(value, "delivery_state")
                    .map(|state| state.replace('_', " "))
                    .unwrap_or_else(|| if queued { "queued" } else { "accepted" }.to_string());
                let action =
                    if value.get("action_requested").and_then(Value::as_bool) == Some(false) {
                        "notification only"
                    } else {
                        "recipient action unverified"
                    };
                format!("{receipt} · {action}")
            })
        }
        SubagentTool::Wait => {
            let reason = match string_field(value, "reason")? {
                "child_settled" => "child state changed",
                "child_message" => "child message received",
                "child_update" => "child updates received",
                "input_pending" => "input pending",
                "no_active_children" => "no working children",
                "timeout" => "wait timed out",
                "cancelled" => "wait cancelled",
                _ => return None,
            };
            let mut summary = reason.to_string();
            if let Some(working) = value.get("working_children").and_then(Value::as_u64) {
                summary.push_str(&format!(" · {working} working"));
            }
            if let Some(waiting) = value
                .get("parked_on_watchers")
                .and_then(Value::as_u64)
                .filter(|count| *count > 0)
            {
                summary.push_str(&format!(" · {waiting} waiting on watchers"));
            }
            Some(summary)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GitAction {
    WorktreeAdd,
    WorktreeList,
    WorktreeRemove,
    WorktreePrune,
    WorktreeLock,
    WorktreeUnlock,
    Add,
    Status,
    Diff,
    Log,
    Branch,
    Switch,
    Checkout,
    Commit,
    Fetch,
    Pull,
    Push,
    Merge,
    Rebase,
    Show,
    Tag,
    Remote,
    RepositoryInfo,
}

impl GitAction {
    fn label(self) -> &'static str {
        match self {
            Self::WorktreeAdd => "Add worktree",
            Self::WorktreeList => "List worktrees",
            Self::WorktreeRemove => "Remove worktree",
            Self::WorktreePrune => "Prune worktrees",
            Self::WorktreeLock => "Lock worktree",
            Self::WorktreeUnlock => "Unlock worktree",
            Self::Add => "Git add",
            Self::Status => "Git status",
            Self::Diff => "Git diff",
            Self::Log => "Git log",
            Self::Branch => "Git branch",
            Self::Switch => "Switch branch",
            Self::Checkout => "Check out revision",
            Self::Commit => "Commit changes",
            Self::Fetch => "Fetch changes",
            Self::Pull => "Pull changes",
            Self::Push => "Push changes",
            Self::Merge => "Merge branch",
            Self::Rebase => "Rebase branch",
            Self::Show => "View commit",
            Self::Tag => "Git tags",
            Self::Remote => "Git remotes",
            Self::RepositoryInfo => "Repository info",
        }
    }
}

struct GitCall {
    label: String,
    detail: String,
}

fn git_call(name: &str, input: &Value) -> Option<GitCall> {
    if let Some(command) = command_from_input(input)
        && let Some(call) = if tool_leaf_name(name) == "git" {
            git_summary(&format!("git {command}"))
        } else {
            git_summary(command)
        }
    {
        return Some(call);
    }
    let action = git_action_from_tool_name(name)?;
    Some(GitCall {
        label: action.label().to_string(),
        detail: git_tool_detail(action, input),
    })
}

fn git_action_from_tool_name(name: &str) -> Option<GitAction> {
    let lower = name.to_ascii_lowercase();
    let leaf = tool_leaf_name(name);
    let direct_git_tool = leaf.starts_with("git_")
        || leaf.starts_with("git-")
        || lower
            .strip_prefix("mcp__")
            .and_then(|rest| rest.split_once("__"))
            .is_some_and(|(server, _)| server == "git");
    if !direct_git_tool {
        return None;
    }
    let normalized = leaf
        .strip_prefix("git_")
        .or_else(|| leaf.strip_prefix("git-"))
        .unwrap_or(&leaf)
        .replace('-', "_");
    git_action_from_parts(&normalized.split('_').collect::<Vec<_>>())
}

struct GitInvocation {
    action: GitAction,
    arguments: Vec<String>,
}

fn git_summary(command: &str) -> Option<GitCall> {
    let normalized_command = unwrapped_shell_command(command);
    let words = shell_words(&normalized_command);
    let invocations = git_invocations(command);
    let first = invocations.first()?;
    if words
        .split(|word| is_shell_operator(word))
        .filter(|segment| {
            segment
                .iter()
                .any(|word| word.rsplit('/').next() == Some("git"))
        })
        .any(|segment| git_invocation(segment).is_none())
    {
        return None;
    }
    let same_action = invocations
        .iter()
        .all(|invocation| invocation.action == first.action);
    let mut auxiliary_detail = git_auxiliary_detail(&words)?;
    let label = if !auxiliary_detail.is_empty() {
        "Inspect repository".to_string()
    } else if invocations.len() == 1 {
        first.action.label().to_string()
    } else if same_action {
        repeated_git_label(first.action)
    } else if invocations
        .iter()
        .all(|invocation| git_action_is_read_only(invocation.action))
    {
        "Inspect repository".to_string()
    } else {
        "Run Git operations".to_string()
    };
    let detail = if same_action {
        let mut detail = invocations
            .iter()
            .map(|invocation| git_invocation_detail(invocation.action, &invocation.arguments))
            .filter(|detail| !detail.is_empty())
            .collect::<Vec<_>>();
        detail.append(&mut auxiliary_detail);
        detail.join(", ")
    } else {
        let mut detail = invocations
            .iter()
            .map(|invocation| {
                let detail = git_invocation_detail(invocation.action, &invocation.arguments);
                if detail.is_empty() {
                    git_action_name(invocation.action).to_string()
                } else {
                    format!("{}: {detail}", git_action_name(invocation.action))
                }
            })
            .collect::<Vec<_>>();
        detail.append(&mut auxiliary_detail);
        detail.join(", ")
    };
    Some(GitCall { label, detail })
}

/// Return read-only commands composed after a Git invocation. A shell
/// pipeline is treated as presentation plumbing (`git show … | sed …`), but
/// a command joined with `&&` or `;` is part of the user's actual operation
/// and should be visible in the summary. Any unknown or mutating command
/// makes the Git-specific projection unsafe, so the caller falls back to the
/// generic execution summary instead of hiding it.
fn git_auxiliary_detail(words: &[String]) -> Option<Vec<String>> {
    let mut details = Vec::new();
    for (operator, segment) in shell_command_segments(words) {
        if segment.is_empty() || git_invocation(&segment).is_some() {
            continue;
        }
        if operator == Some("|") || is_shell_setup_segment(&segment) {
            continue;
        }
        let command = segment.join(" ");
        if !command_is_read_only(&command) {
            return None;
        }
        let detail = if let Some(query) = search_query(&command) {
            format!("search: {}", compact_text(&query, 120))
        } else {
            format!("read: {}", compact_text(&command, 120))
        };
        details.push(detail);
    }
    Some(details)
}

fn shell_command_segments(words: &[String]) -> Vec<(Option<&str>, Vec<String>)> {
    let mut segments = Vec::new();
    let mut segment = Vec::new();
    let mut operator = None;
    for word in words {
        if is_shell_operator(word) {
            if !segment.is_empty() {
                segments.push((operator, std::mem::take(&mut segment)));
            }
            operator = Some(word.as_str());
        } else {
            segment.push(word.clone());
        }
    }
    if !segment.is_empty() {
        segments.push((operator, segment));
    }
    segments
}

fn is_shell_setup_segment(segment: &[String]) -> bool {
    let Some(command) = segment.first().and_then(|word| word.rsplit('/').next()) else {
        return true;
    };
    matches!(command, "cd" | "true" | "false" | ":")
}

fn git_invocations(command: &str) -> Vec<GitInvocation> {
    let words = shell_words(command);
    if let Some(script) = shell_script(&words) {
        return git_invocations(script);
    }
    words
        .split(|word| is_shell_operator(word))
        .filter_map(git_invocation)
        .collect()
}

fn git_invocation(segment: &[String]) -> Option<GitInvocation> {
    let git_index = segment.iter().enumerate().find_map(|(index, word)| {
        (word.rsplit('/').next() == Some("git")
            && segment[..index]
                .iter()
                .all(|prefix| prefix == "env" || prefix.contains('=')))
        .then_some(index)
    })?;
    let mut parts = segment[git_index + 1..]
        .iter()
        .map(String::as_str)
        .peekable();
    while let Some(part) = parts.peek().copied() {
        if matches!(
            part,
            "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace"
        ) {
            parts.next();
            parts.next();
        } else if part.starts_with('-') {
            parts.next();
        } else {
            break;
        }
    }
    let arguments = parts.map(str::to_string).collect::<Vec<_>>();
    let refs = arguments.iter().map(String::as_str).collect::<Vec<_>>();
    Some(GitInvocation {
        action: git_action_from_parts(&refs)?,
        arguments,
    })
}

fn git_action_from_parts(parts: &[&str]) -> Option<GitAction> {
    match parts {
        ["worktree", "add", ..] => Some(GitAction::WorktreeAdd),
        ["worktree", "list", ..] => Some(GitAction::WorktreeList),
        ["worktree", "remove", ..] => Some(GitAction::WorktreeRemove),
        ["worktree", "prune", ..] => Some(GitAction::WorktreePrune),
        ["worktree", "lock", ..] => Some(GitAction::WorktreeLock),
        ["worktree", "unlock", ..] => Some(GitAction::WorktreeUnlock),
        ["add", ..] => Some(GitAction::Add),
        ["status", ..] => Some(GitAction::Status),
        ["diff", ..] => Some(GitAction::Diff),
        ["log", ..] => Some(GitAction::Log),
        ["branch", ..] => Some(GitAction::Branch),
        ["switch", ..] => Some(GitAction::Switch),
        ["checkout", ..] => Some(GitAction::Checkout),
        ["commit", ..] => Some(GitAction::Commit),
        ["fetch", ..] => Some(GitAction::Fetch),
        ["pull", ..] => Some(GitAction::Pull),
        ["push", ..] => Some(GitAction::Push),
        ["merge", ..] => Some(GitAction::Merge),
        ["rebase", ..] => Some(GitAction::Rebase),
        ["show", ..] => Some(GitAction::Show),
        ["tag", ..] => Some(GitAction::Tag),
        ["remote", ..] => Some(GitAction::Remote),
        ["rev", "parse", ..]
        | ["rev-parse", ..]
        | ["rev_parse", ..]
        | ["config", ..]
        | ["describe", ..]
        | ["symbolic", "ref", ..]
        | ["symbolic-ref", ..]
        | ["symbolic_ref", ..]
        | ["ls", "files", ..]
        | ["ls-files", ..]
        | ["ls_files", ..]
        | ["ls", "tree", ..]
        | ["ls-tree", ..]
        | ["ls_tree", ..] => Some(GitAction::RepositoryInfo),
        _ => None,
    }
}

fn git_invocation_detail(action: GitAction, arguments: &[String]) -> String {
    let mut details = Vec::new();
    let skip = if matches!(
        action,
        GitAction::WorktreeAdd
            | GitAction::WorktreeList
            | GitAction::WorktreeRemove
            | GitAction::WorktreePrune
            | GitAction::WorktreeLock
            | GitAction::WorktreeUnlock
    ) {
        2
    } else {
        1
    };
    let mut arguments = arguments.iter().skip(skip);
    let mut after_separator = false;
    while let Some(argument) = arguments.next() {
        if argument == "--" {
            after_separator = true;
            continue;
        }
        if !after_separator && argument.starts_with('-') {
            if git_option_takes_value(action, argument)
                && let Some(value) = arguments.next()
                && git_option_value_is_detail(action, argument)
            {
                details.push(value.clone());
            }
            continue;
        }
        details.push(argument.clone());
    }
    compact_text(&details.join(" "), 160)
}

fn git_option_takes_value(action: GitAction, option: &str) -> bool {
    match option {
        "-b" => matches!(
            action,
            GitAction::WorktreeAdd | GitAction::Branch | GitAction::Switch | GitAction::Checkout
        ),
        "-m" | "--message" => matches!(action, GitAction::Commit),
        "-n" | "--max-count" => matches!(action, GitAction::Log | GitAction::Show),
        "-S" | "-L" | "--grep" | "--since" | "--until" => {
            matches!(action, GitAction::Log | GitAction::Diff | GitAction::Show)
        }
        "--author" | "--committer" | "--date" | "--format" | "--pretty" => {
            matches!(action, GitAction::Log | GitAction::Show)
        }
        "--output" | "--upload-pack" | "--whence" => true,
        _ => false,
    }
}

fn git_option_value_is_detail(action: GitAction, option: &str) -> bool {
    matches!(
        (action, option),
        (
            GitAction::WorktreeAdd | GitAction::Switch | GitAction::Checkout,
            "-b"
        ) | (GitAction::Commit, "-m" | "--message")
    )
}

fn repeated_git_label(action: GitAction) -> String {
    match action {
        GitAction::Status => "Inspect working tree",
        GitAction::Diff => "Compare revisions",
        GitAction::Log => "Review history",
        GitAction::Branch => "Inspect branches",
        GitAction::Show => "View commits",
        GitAction::Tag => "Inspect tags",
        GitAction::Remote => "Inspect remotes",
        GitAction::RepositoryInfo => "Inspect repository",
        GitAction::WorktreeList => "Inspect worktrees",
        _ => "Run Git operations",
    }
    .to_string()
}

fn git_action_is_read_only(action: GitAction) -> bool {
    matches!(
        action,
        GitAction::WorktreeList
            | GitAction::Status
            | GitAction::Diff
            | GitAction::Log
            | GitAction::Branch
            | GitAction::Show
            | GitAction::Tag
            | GitAction::Remote
            | GitAction::RepositoryInfo
    )
}

fn git_action_name(action: GitAction) -> &'static str {
    match action {
        GitAction::WorktreeAdd => "add worktree",
        GitAction::WorktreeList => "list worktrees",
        GitAction::WorktreeRemove => "remove worktree",
        GitAction::WorktreePrune => "prune worktrees",
        GitAction::WorktreeLock => "lock worktree",
        GitAction::WorktreeUnlock => "unlock worktree",
        GitAction::Add => "add",
        GitAction::Status => "status",
        GitAction::Diff => "diff",
        GitAction::Log => "log",
        GitAction::Branch => "branch",
        GitAction::Switch => "switch",
        GitAction::Checkout => "checkout",
        GitAction::Commit => "commit",
        GitAction::Fetch => "fetch",
        GitAction::Pull => "pull",
        GitAction::Push => "push",
        GitAction::Merge => "merge",
        GitAction::Rebase => "rebase",
        GitAction::Show => "show",
        GitAction::Tag => "tag",
        GitAction::Remote => "remote",
        GitAction::RepositoryInfo => "repository info",
    }
}

fn git_tool_detail(_action: GitAction, input: &Value) -> String {
    [
        "path", "worktree", "branch", "ref", "revision", "remote", "name", "message",
    ]
    .into_iter()
    .filter_map(|key| string_field(input, key))
    .filter(|value| !value.trim().is_empty())
    .take(2)
    .map(str::to_string)
    .collect::<Vec<_>>()
    .join(" · ")
}

fn concise_git_result(output: &str) -> Option<String> {
    let lines = output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    match lines.as_slice() {
        [] => None,
        [line] if line.chars().count() < 80 => Some((*line).to_string()),
        _ => Some(format!("{} lines", lines.len())),
    }
}

fn readable_result_text(value: &str) -> String {
    let Ok(Value::Object(fields)) = serde_json::from_str::<Value>(value) else {
        return value.to_string();
    };
    if let Some(structured) = fields
        .get("structuredContent")
        .filter(|structured| !structured.is_null())
    {
        return serde_json::to_string_pretty(structured).unwrap_or_else(|_| value.to_string());
    }
    if let Some(Value::Array(content)) = fields.get("content") {
        let text = content
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .filter(|text| !text.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        if !text.is_empty() {
            return text;
        }
    }
    value.to_string()
}

fn coverage_summary(value: &str) -> Option<String> {
    let marker = value.to_ascii_lowercase();
    let matched = marker.find("matched:")?;
    let rest = marker[matched + "matched:".len()..].trim_start();
    let (found, rest) = rest.split_once('/')?;
    let found = found.trim().parse::<usize>().ok()?;
    let total = rest.split_whitespace().next()?.parse::<usize>().ok()?;
    Some(format!("{found}/{total} files covered"))
}

fn is_internal_tool(name: &str) -> bool {
    matches!(
        tool_leaf_name(name).replace(['-', '_'], "").as_str(),
        "contextcompaction"
            | "enteredreviewmode"
            | "exitedreviewmode"
            | "hookprompt"
            | "usermessage"
            | "supportrunsuggestion"
            | "suggestrun"
    )
}

fn format_mcp_tool_name(name: &str) -> String {
    let mut parts = name.splitn(3, "__");
    let _ = parts.next();
    let server = parts.next().unwrap_or("MCP");
    let action = parts.next().unwrap_or(name);
    let (service, action) = [
        "gmail", "outlook", "drive", "calendar", "sheets", "docs", "slack", "notion", "teams",
    ]
    .into_iter()
    .find_map(|service| {
        action
            .strip_prefix(&format!("{service}_"))
            .map(|action| (service, action))
    })
    .unwrap_or((server, action));
    let service = service.replace(['_', '-'], " ");
    let action = match action {
        "list_mcp_resources" => "List MCP resources".to_string(),
        "list_mcp_resource_templates" => "List MCP resource templates".to_string(),
        _ => action.replace(['_', '-'], " "),
    };
    format!("{} · {}", title_case(&service), action)
}

fn mcp_resource_error_detail(output: &str) -> String {
    let first_line = output
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("MCP resource lookup failed")
        .trim();
    let normalized = first_line.to_ascii_lowercase();
    if normalized.contains("not ready") {
        return "MCP server not ready".to_string();
    }
    if normalized.contains("unsupported method") {
        return "MCP resources unavailable".to_string();
    }
    compact_text(first_line, 100)
}

fn high_signal_detail(input: &Value) -> Option<String> {
    let Value::Object(fields) = input else {
        return input.as_str().map(|value| compact_text(value, 200));
    };
    [
        "description",
        "recipient_name",
        "title",
        "query",
        "q",
        "url",
        "pattern",
        "path",
        "file_path",
        "filename",
        "file_name",
        "attachment_filename",
        "document_id",
        "name",
        "subject",
        "prompt",
    ]
    .into_iter()
    .find_map(|key| {
        fields
            .get(key)
            .filter(|value| !is_noise_param(key, value))
            .map(format_value)
            .filter(|value| !value.is_empty())
    })
}

fn is_noise_param(key: &str, value: &Value) -> bool {
    let normalized = key.to_ascii_lowercase();
    if matches!(
        normalized.as_str(),
        "id" | "ids"
            | "uuid"
            | "token"
            | "cursor"
            | "etag"
            | "hash"
            | "checksum"
            | "connection"
            | "limit"
            | "offset"
            | "page"
            | "page_size"
            | "max_results"
            | "raw"
            | "payload"
            | "metadata"
            | "message_id"
            | "attachment_id"
    ) || normalized.ends_with("_token")
        || normalized.ends_with("_cursor")
    {
        return true;
    }
    value.as_str().is_some_and(|value| {
        uuid::Uuid::parse_str(value.trim()).is_ok()
            || (value.len() >= 12 && value.chars().all(|character| character.is_ascii_hexdigit()))
    })
}

fn format_value(value: &Value) -> String {
    match value {
        Value::String(value) => compact_text(value, 200),
        Value::Number(_) | Value::Bool(_) => value.to_string(),
        Value::Array(items) => items
            .iter()
            .map(format_value)
            .filter(|value| !value.is_empty())
            .take(4)
            .collect::<Vec<_>>()
            .join(", "),
        Value::Object(fields) => fields
            .iter()
            .filter_map(|(key, value)| {
                let value = format_value(value);
                (!value.is_empty()).then(|| format!("{key}: {value}"))
            })
            .take(2)
            .collect::<Vec<_>>()
            .join(" · "),
        Value::Null => String::new(),
    }
}

fn humanize_key(value: &str) -> String {
    title_case(&value.replace(['_', '-'], " "))
}

fn title_case(value: &str) -> String {
    let mut value = value.to_string();
    if let Some(first) = value.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    value
}

fn tool_leaf_name(name: &str) -> String {
    name.rsplit("__")
        .next()
        .unwrap_or(name)
        .rsplit('.')
        .next()
        .unwrap_or(name)
        .to_ascii_lowercase()
}

fn string_field<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input.get(key).and_then(Value::as_str)
}

fn source_location(input: &Value) -> String {
    let path = input_path(input).unwrap_or("source");
    match (
        input.get("line").and_then(Value::as_u64),
        input.get("character").and_then(Value::as_u64),
    ) {
        (Some(line), Some(character)) => format!("{path}:{line}:{character}"),
        _ => path.to_string(),
    }
}

fn read_tool_detail(input: &Value) -> Option<String> {
    let path = input_path(input)?;
    let range = read_line_range(input).map(|(start, end)| format!(":{start}-{end}"));
    Some(format!("{path}{}", range.unwrap_or_default()))
}

fn read_output_detail(input: &Value, output: &str) -> Option<String> {
    let value = serde_json::from_str::<Value>(output).ok()?;
    let path = input_path(input)
        .or_else(|| value.get("path").and_then(Value::as_str))
        .or_else(|| value.get("file_path").and_then(Value::as_str))?;
    let range = read_line_range(&value)?;
    Some(format!("{path}:{}-{}", range.0, range.1))
}

fn read_line_range(input: &Value) -> Option<(u64, u64)> {
    let start = first_number(
        input,
        &[
            "offset_line",
            "start_line",
            "line_start",
            "offsetLine",
            "startLine",
            "line",
        ],
    );
    let end = first_number(input, &["end_line", "line_end", "endLine"]);
    let limit = first_number(
        input,
        &["limit_lines", "line_count", "num_lines", "limitLines"],
    );
    match (start, end, limit) {
        (Some(start), Some(end), _) => Some((start, end)),
        (Some(start), None, Some(limit)) if limit > 0 => {
            Some((start, start.saturating_add(limit - 1)))
        }
        (None, Some(end), _) => Some((1, end)),
        (None, None, Some(limit)) if limit > 0 => Some((1, limit)),
        _ => None,
    }
}

fn first_number(input: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .find_map(|key| input.get(key).and_then(Value::as_u64))
}

fn format_duration(milliseconds: u64) -> String {
    if milliseconds >= 1_000 && milliseconds.is_multiple_of(1_000) {
        format!("{}s", milliseconds / 1_000)
    } else {
        format!("{milliseconds}ms")
    }
}

fn python_shell_wrapper(input: &Value) -> Option<&str> {
    if runtime_label(input) != "Python" {
        return None;
    }
    // Only relabel a literal shell call, optionally printed. Leave other
    // Python (including expressions that build the command) labeled as code.
    static WRAPPER: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r#"\A(?P<print>print\(\s*)?borg\.(?:sh|exec)\(\s*"#,
            r#"(?:'([^'\\\r\n]+)'|"([^"\\\r\n]+)")\s*\)(?P<close>\s*\))?\z"#,
        ))
        .expect("valid shell wrapper pattern")
    });
    let captures = WRAPPER.captures(string_field(input, "code")?.trim())?;
    if captures.name("print").is_some() != captures.name("close").is_some() {
        return None;
    }
    captures
        .get(2)
        .or_else(|| captures.get(3))
        .map(|m| m.as_str())
}

fn runtime_label(input: &Value) -> &'static str {
    match string_field(input, "runtime") {
        Some("javascript") => "JavaScript",
        Some("typescript") => "TypeScript",
        _ => "Python",
    }
}

fn command_from_input(input: &Value) -> Option<&str> {
    ["cmd", "command", "script"]
        .iter()
        .find_map(|key| input.get(key).and_then(Value::as_str))
}

fn input_path(input: &Value) -> Option<&str> {
    ["path", "file_path", "filePath", "filepath", "filename"]
        .iter()
        .find_map(|key| input.get(key).and_then(Value::as_str))
}

fn edit_detail(input: &Value) -> Option<String> {
    if let Some((path, old, new)) = edit_replacement(input) {
        return Some(edit_change_summary(&path, old, new));
    }
    input_path(input)
        .map(str::to_string)
        .or_else(|| edit_source(input).and_then(patch_path))
        .or_else(|| {
            let mut paths = Vec::new();
            collect_edit_paths(input, &mut paths);
            summarize_edit_paths(&paths)
        })
}

fn collect_edit_paths<'a>(input: &'a Value, paths: &mut Vec<&'a str>) {
    match input {
        Value::Array(items) => {
            for item in items {
                collect_edit_paths(item, paths);
            }
        }
        Value::Object(fields) => {
            if let Some(path) = ["path", "file_path", "filePath", "filepath", "filename"]
                .iter()
                .find_map(|key| fields.get(*key).and_then(Value::as_str))
                && !paths.contains(&path)
            {
                paths.push(path);
            }
            for key in ["input", "changes"] {
                if let Some(value) = fields.get(key) {
                    collect_edit_paths(value, paths);
                }
            }
        }
        _ => {}
    }
}

fn display_edit_path(path: &str) -> String {
    let path = Path::new(path);
    if path.is_absolute() {
        path.file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy()
            .into_owned()
    } else {
        path.to_string_lossy().into_owned()
    }
}

fn summarize_edit_paths(paths: &[&str]) -> Option<String> {
    let display = display_edit_path;
    match paths {
        [] => None,
        [path] => Some(display(path)),
        [first, second] => Some(format!("{} + {}", display(first), display(second))),
        [first, rest @ ..] => Some(format!("{} + {} more", display(first), rest.len())),
    }
}

fn search_query(command: &str) -> Option<String> {
    let words = shell_words(command);
    if let Some(script) = shell_script(&words) {
        return search_query(script);
    }
    search_query_in_words(words)
}

/// Classify a command as a search only when searching is the whole of its
/// work: one `rg`/`grep` invocation, alone or inside a pipeline whose other
/// stages are read-only filters. A chain that also runs unrelated commands
/// stays an execution, because labelling it "Searched" would hide everything
/// else it did. Quoted arguments and nested `sh -c` scripts are resolved by
/// the existing shell parse rather than matched as raw text.
fn search_chain_query(command: &str) -> Option<String> {
    let words = shell_words(command);
    if let Some(script) = shell_script(&words) {
        return search_chain_query(script);
    }
    let mut search = None;
    let mut executed = 0usize;
    for (operator, segment) in shell_command_segments(&words) {
        if segment.is_empty() || is_shell_setup_segment(&segment) {
            continue;
        }
        // `;`, `&&` and `||` start a new command; only a pipeline keeps
        // feeding the same search.
        if executed > 0 && operator != Some("|") {
            return None;
        }
        executed += 1;
        let executable = segment.first().and_then(|word| word.rsplit('/').next());
        if matches!(executable, Some("rg" | "grep")) {
            if search.is_none() {
                search = Some(segment);
            }
            continue;
        }
        if !command_is_read_only(&segment.join(" ")) {
            return None;
        }
    }
    search.and_then(search_query_in_words)
}

fn search_query_in_words(words: Vec<String>) -> Option<String> {
    let search_index = words
        .iter()
        .position(|word| matches!(word.rsplit('/').next(), Some("rg" | "grep")))?;
    let mut words = words.into_iter().skip(search_index + 1);
    while let Some(word) = words.next() {
        if word == "-e" || word == "--regexp" {
            return words.next();
        }
        if let Some(query) = word
            .strip_prefix("-e")
            .filter(|query| !query.is_empty())
            .or_else(|| word.strip_prefix("--regexp="))
        {
            return Some(query.to_string());
        }
        if search_option_takes_value(&word) {
            let _ = words.next();
            continue;
        }
        if word == "--" {
            return words.next();
        }
        if !word.starts_with('-') {
            return Some(word);
        }
    }
    None
}

fn shell_script(words: &[String]) -> Option<&str> {
    let shell = words.first()?.rsplit('/').next()?;
    matches!(shell, "bash" | "sh" | "zsh" | "dash")
        .then_some(())
        .and_then(|()| {
            words
                .windows(2)
                .find(|pair| {
                    pair[0] == "-c"
                        || (pair[0].starts_with('-')
                            && !pair[0].starts_with("--")
                            && pair[0][1..].contains('c'))
                })
                .map(|pair| pair[1].as_str())
        })
}

/// Classify only shell commands whose primary effect is reading data and
/// whose syntax does not compose additional commands or redirections. This is
/// intentionally conservative: a command that is not obviously a read stays
/// an execution so the UI never hides a potentially mutating operation.
fn command_is_read_only(command: &str) -> bool {
    let command = unwrapped_shell_command(command);
    if command_has_shell_control_operator(&command) {
        return false;
    }
    let words = shell_words(&command);
    let Some(executable) = words.first().and_then(|word| word.rsplit('/').next()) else {
        return false;
    };
    let arguments = &words[1..];
    match executable {
        "cat" | "head" | "tail" | "cut" | "tr" | "sort" | "uniq" | "wc" | "od" | "xxd" | "file"
        | "ls" | "pwd" | "stat" | "du" => true,
        "sed" => !arguments.iter().any(|argument| {
            argument == "--in-place"
                || argument == "-i"
                || argument.starts_with("--in-place=")
                || argument.starts_with("-i")
        }),
        "awk" | "gawk" => !command.contains("system(") && !command.contains("system ("),
        "find" => !arguments.iter().any(|argument| {
            matches!(
                argument.as_str(),
                "-delete" | "-exec" | "-execdir" | "-ok" | "-okdir"
            )
        }),
        "rg" | "grep" => true,
        _ => false,
    }
}

fn command_has_shell_control_operator(command: &str) -> bool {
    let mut quote = None;
    let mut escaped = false;
    for character in command.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if character == '\\' && quote != Some('\'') {
            escaped = true;
            continue;
        }
        if quote == Some(character) {
            quote = None;
            continue;
        }
        if quote.is_none() && matches!(character, '\'' | '"') {
            quote = Some(character);
            continue;
        }
        if quote.is_none() && matches!(character, ';' | '|' | '>' | '<' | '&') {
            return true;
        }
    }
    escaped || quote.is_some()
}

fn without_leading_cd(command: &str) -> &str {
    split_leading_cd(command)
        .map(|(_, rest)| rest)
        .filter(|rest| !rest.trim().is_empty())
        .unwrap_or(command)
}

/// `python3 - <<'PY' …` and the like: the language and the first line of the
/// script that says what it does (imports and blank lines say nothing).
fn inline_script(command: &str) -> Option<(&'static str, &str)> {
    static SCRIPT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"^\s*(python3?|bun|node|deno)\b[^\n<]*<<-?\s*['"]?\w+['"]?[^\n]*\n"#)
            .expect("valid inline script pattern")
    });
    let found = SCRIPT.captures(command)?;
    let runtime = match &found[1] {
        "python" | "python3" => "Python",
        "bun" => "Bun",
        "deno" => "Deno",
        _ => "Node",
    };
    let body = &command[found.get(0)?.end()..];
    let line = body
        .lines()
        .map(str::trim)
        .find(|line| {
            !line.is_empty()
                && !line.starts_with('#')
                && !line.starts_with("//")
                && !line.starts_with("import ")
                && !line.starts_with("from ")
                && !line.starts_with("const ")
                && !line.contains(" require(")
        })
        .unwrap_or_default();
    Some((runtime, line))
}

/// `cat > FILE <<EOF`, `cat <<'EOF' > FILE` and `tee FILE <<EOF` write FILE.
fn heredoc_write_target(command: &str) -> Option<&str> {
    static WRITE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r#"^\s*(?:(?:cat|tee)\s+>?\s*([^\s<>|;&]+)\s*<<|cat\s*<<-?\s*['"]?\w+['"]?\s*>\s*([^\s<>|;&]+))"#,
        )
        .expect("valid heredoc write pattern")
    });
    let found = WRITE.captures(command)?;
    Some(found.get(1).or_else(|| found.get(2))?.as_str())
}

/// Which file, and which lines, a simple read shows: `sed -n 'A,Bp' FILE`,
/// `head -n N FILE`, `tail -n N FILE`, `nl -ba FILE` or `cat FILE`.
fn read_target(command: &str) -> Option<String> {
    let words = shell_words(command);
    if words.iter().any(|word| is_shell_operator(word)) {
        return None;
    }
    let (program, arguments) = words.split_first()?;
    let file = arguments.last().filter(|file| !file.starts_with('-'))?;
    let count = |flag: &str| {
        arguments
            .windows(2)
            .find(|pair| pair[0] == flag)
            .and_then(|pair| pair[1].parse::<usize>().ok())
            .or_else(|| {
                arguments
                    .iter()
                    .find_map(|word| word.strip_prefix('-')?.parse::<usize>().ok())
            })
    };
    match program.rsplit('/').next()? {
        "sed" => {
            let range = arguments.iter().find_map(|word| {
                let (from, to) = word.strip_suffix('p')?.split_once(',')?;
                Some(format!("{from}-{to}"))
            })?;
            Some(format!("{file}:{range}"))
        }
        "head" => {
            Some(count("-n").map_or_else(|| file.clone(), |lines| format!("{file}:1-{lines}")))
        }
        "tail" => {
            Some(count("-n").map_or_else(|| file.clone(), |lines| format!("{file} (last {lines})")))
        }
        "cat" | "nl" | "bat" | "less"
            if arguments
                .iter()
                .filter(|word| !word.starts_with('-'))
                .count()
                == 1 =>
        {
            Some(file.clone())
        }
        _ => None,
    }
}

/// A command's result in a few words for its row: how many matches a search
/// found, a failing exit status, tests passed or failed, lines changed, or how
/// many lines a read showed.
fn command_outcome(input: &Value, output: &str) -> Option<String> {
    static TESTS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(\d+) (passed|failed)").expect("valid test count pattern")
    });
    let command = without_leading_cd(command_from_input(input)?);
    let value = serde_json::from_str::<Value>(&readable_result_text(output)).ok()?;
    if value.get("running").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    if value.get("timed_out").and_then(Value::as_bool) == Some(true) {
        return Some("timed out".to_string());
    }
    let exit = value.get("exit_code").and_then(Value::as_i64);
    let stdout = value.get("stdout").and_then(Value::as_str).unwrap_or("");
    let stderr = value.get("stderr").and_then(Value::as_str).unwrap_or("");
    let truncated = value
        .get("stdout_omitted_bytes")
        .and_then(Value::as_u64)
        .is_some_and(|omitted| omitted > 0);
    let lines = stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .count();
    let more = if truncated { "+" } else { "" };
    if search_chain_query(command).is_some() {
        return Some(match (exit, lines) {
            (Some(1), 0) | (_, 0) => "no matches".to_string(),
            (_, 1) => "1 match".to_string(),
            (_, lines) => format!("{lines}{more} matches"),
        });
    }
    if let Some(code) = exit.filter(|code| *code != 0) {
        return Some(format!("exit {code}"));
    }
    if let Some(changes) = introduced_changes(output) {
        let added: usize = changes.iter().map(|change| change.added).sum();
        let removed: usize = changes.iter().map(|change| change.removed).sum();
        return Some(format!("+{added} -{removed}"));
    }
    let (mut passed, mut failed) = (0, 0);
    for found in TESTS.captures_iter(&format!("{stdout}\n{stderr}")) {
        let count: usize = found[1].parse().unwrap_or(0);
        if &found[2] == "passed" {
            passed += count;
        } else {
            failed += count;
        }
    }
    if failed > 0 {
        return Some(format!("{failed} failed"));
    }
    if passed > 0 {
        return Some(format!("{passed} passed"));
    }
    (command_is_read_only(command) && lines > 0).then(|| format!("{lines}{more} lines"))
}

/// Where a command ran: its own leading `cd`, or the directory the shell
/// reported for it.
fn command_cwd(input: &Value, output: Option<&str>) -> Option<String> {
    if let Some((directory, _)) = command_from_input(input).and_then(split_leading_cd) {
        return Some(directory.to_string());
    }
    let output = serde_json::from_str::<Value>(&readable_result_text(output?)).ok()?;
    output
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// A command's leading `cd DIR` and what follows it (`cd DIR && rest`,
/// `cd DIR; rest` or a bare `cd DIR`). The shell tool remembers `DIR` for later
/// commands, and rows show `rest` under the directory instead of the prefix.
pub(crate) fn split_leading_cd(command: &str) -> Option<(&str, &str)> {
    static LEADING_CD: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r#"^\s*cd[ \t]+(?:"([^"]+)"|'([^']+)'|([^\s;&|'"]+))[ \t]*(?:(?:&&|;|\r?\n)\s*|$)"#,
        )
        .expect("valid leading cd pattern")
    });
    let captures = LEADING_CD.captures(command)?;
    let directory = captures
        .get(1)
        .or_else(|| captures.get(2))
        .or_else(|| captures.get(3))?
        .as_str();
    Some((directory, &command[captures.get(0)?.end()..]))
}

fn unwrapped_shell_command(command: &str) -> String {
    let words = shell_words(command);
    shell_script(&words).unwrap_or(command).to_string()
}

fn search_option_takes_value(option: &str) -> bool {
    matches!(
        option,
        "-A" | "-B"
            | "-C"
            | "-f"
            | "-g"
            | "-j"
            | "-m"
            | "-t"
            | "--after-context"
            | "--before-context"
            | "--context"
            | "--exclude"
            | "--file"
            | "--glob"
            | "--iglob"
            | "--include"
            | "--max-count"
            | "--type"
    )
}

fn shell_words(command: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    let mut escaped = false;
    let mut characters = command.chars().peekable();
    while let Some(character) = characters.next() {
        if escaped {
            current.push(character);
            escaped = false;
        } else if character == '\\' && quote != Some('\'') {
            escaped = true;
        } else if quote == Some(character) {
            quote = None;
        } else if quote.is_none() && matches!(character, '\'' | '"') {
            quote = Some(character);
        } else if quote.is_none() && matches!(character, ';' | '|' | '&' | '<' | '>') {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
            let mut operator = character.to_string();
            if characters.peek() == Some(&character) && matches!(character, '|' | '&' | '<' | '>') {
                operator.push(characters.next().expect("peeked shell operator"));
            }
            words.push(operator);
        } else if quote.is_none() && character.is_whitespace() {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
        } else {
            current.push(character);
        }
    }
    if escaped {
        current.push('\\');
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn is_shell_operator(word: &str) -> bool {
    matches!(
        word,
        ";" | "&&" | "||" | "|" | "&" | "<" | ">" | "<<" | ">>"
    )
}

fn humanize_tool_name(name: &str) -> String {
    let leaf = tool_leaf_name(name);
    let words = leaf
        .split(['_', '-'])
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if words.is_empty() {
        "Tool".to_string()
    } else {
        title_case(&words)
    }
}

fn concise_tool_input(input: &Value) -> String {
    match input {
        Value::Object(fields) if fields.is_empty() => "no arguments".to_string(),
        Value::Object(fields) => {
            let values = fields
                .iter()
                .take(3)
                .map(|(key, value)| match value {
                    Value::String(value) => {
                        format!("{key}: {}", compact_text(value, 60))
                    }
                    Value::Array(items) => format!("{key}: {} items", items.len()),
                    Value::Object(items) => format!("{key}: {} fields", items.len()),
                    value => format!("{key}: {value}"),
                })
                .collect::<Vec<_>>()
                .join(" · ");
            compact_text(&values, 160)
        }
        Value::String(value) => compact_text(value, 160),
        Value::Array(items) => format!("{} items", items.len()),
        Value::Null => "no arguments".to_string(),
        value => compact_text(&value.to_string(), 160),
    }
}

fn patch_path(source: &str) -> Option<String> {
    source.lines().find_map(|line| {
        ["*** Update File: ", "*** Add File: ", "*** Delete File: "]
            .iter()
            .find_map(|prefix| line.strip_prefix(prefix).map(str::to_string))
    })
}

fn edit_source(value: &Value) -> Option<&str> {
    match value {
        Value::String(source) => looks_like_patch(source).then_some(source),
        Value::Array(items) => items.iter().find_map(edit_source),
        Value::Object(fields) => fields
            .get("diff")
            .or_else(|| fields.get("patch"))
            .and_then(Value::as_str)
            .or_else(|| fields.get("input").and_then(edit_source))
            .or_else(|| fields.get("changes").and_then(edit_source)),
        _ => None,
    }
}

/// True for the tool names that run a command, whose result may carry the
/// change the command introduced rather than a diff of its own.
pub fn is_command_tool(name: &str) -> bool {
    matches!(
        tool_leaf_name(name).as_str(),
        "bash" | "command_execution" | "exec_command" | "exec" | "shell"
    )
}

struct IntroducedChange {
    path: String,
    added: usize,
    removed: usize,
    diff: String,
}

/// The change a command action introduced, as the lane that ran it recorded it.
///
/// A command reports stdout, not a patch, so the change is gathered by the lane
/// that owns the workdir and the timing: `changes` is only present when the
/// action actually changed something it can attribute.
fn introduced_changes(output: &str) -> Option<Vec<IntroducedChange>> {
    // The envelope is the result itself; only fall back to the readable text for
    // a result that wraps its payload.
    let value = serde_json::from_str::<Value>(output.trim())
        .ok()
        .or_else(|| serde_json::from_str::<Value>(readable_result_text(output).trim()).ok())?;
    let Value::Object(fields) = value else {
        return None;
    };
    let changes = fields.get("changes")?.as_array()?;
    let parsed = changes
        .iter()
        .filter_map(|entry| {
            let path = entry.get("path")?.as_str()?.to_string();
            Some(IntroducedChange {
                path,
                added: entry.get("added").and_then(Value::as_u64).unwrap_or(0) as usize,
                removed: entry.get("removed").and_then(Value::as_u64).unwrap_or(0) as usize,
                diff: entry
                    .get("diff")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            })
        })
        .collect::<Vec<_>>();
    (!parsed.is_empty()).then_some(parsed)
}

/// The collapsed-row summary for a command that changed files: which files, and
/// by how much, in place of the command's own closing sentence.
fn introduced_change_summary(changes: &[IntroducedChange]) -> String {
    let added: usize = changes.iter().map(|change| change.added).sum();
    let removed: usize = changes.iter().map(|change| change.removed).sum();
    let named = changes
        .iter()
        .map(|change| display_edit_path(&change.path))
        .collect::<Vec<_>>();
    let files = match named.as_slice() {
        [only] => only.clone(),
        [first, rest @ ..] => format!("{first} + {} more", rest.len()),
        [] => "files".to_string(),
    };
    match (added, removed) {
        (added, 0) => format!("{files} +{added}"),
        (0, removed) => format!("{files} -{removed}"),
        (added, removed) => format!("{files} +{added} -{removed}"),
    }
}

/// The before/after pair an edit tool carries instead of a patch.
///
/// Claude's native Edit spells the three fields in snake_case and OpenCode's
/// edit spells the same fields in camelCase, so both are read here rather than
/// leaving one provider's edit to fall back to a raw JSON preview.
fn edit_replacement(value: &Value) -> Option<(String, &str, &str)> {
    match value {
        Value::Array(items) => items.iter().find_map(edit_replacement),
        Value::Object(fields) => {
            let path = ["file_path", "filePath", "path", "filename"]
                .into_iter()
                .find_map(|key| fields.get(key).and_then(Value::as_str));
            let old = ["old_string", "oldString", "old_text"]
                .into_iter()
                .find_map(|key| fields.get(key).and_then(Value::as_str));
            let new = ["new_string", "newString", "new_text"]
                .into_iter()
                .find_map(|key| fields.get(key).and_then(Value::as_str));
            if let (Some(path), Some(old), Some(new)) = (path, old, new) {
                return Some((path.to_string(), old, new));
            }
            fields
                .get("input")
                .and_then(edit_replacement)
                .or_else(|| fields.get("changes").and_then(edit_replacement))
        }
        _ => None,
    }
}

/// Project a replacement pair into the diff body used by patch-based edit
/// tools. An identical pair is not a change, and an empty side is an insertion
/// or a deletion rather than a hunk that removes nothing.
fn claude_edit_diff(value: &Value) -> Option<(String, String)> {
    let (path, old, new) = edit_replacement(value)?;
    (old != new).then(|| {
        let diff = replacement_diff(old, new, &path);
        (path, diff)
    })
}

/// The one-line summary of a replacement pair: what changed, and by how much.
fn edit_change_summary(path: &str, old: &str, new: &str) -> String {
    let name = display_edit_path(path);
    if old == new {
        return format!("{name} no change");
    }
    match (new.lines().count(), old.lines().count()) {
        (added, 0) => format!("{name} +{added}"),
        (0, removed) => format!("{name} -{removed}"),
        (added, removed) => format!("{name} +{added} -{removed}"),
    }
}

fn replacement_diff(old: &str, new: &str, path: &str) -> String {
    let mut lines = vec![format!("--- {path}"), format!("+++ {path}")];
    lines.extend(prefixed_diff_lines('-', old));
    lines.extend(prefixed_diff_lines('+', new));
    lines.join("\n")
}

fn prefixed_diff_lines(prefix: char, source: &str) -> Vec<String> {
    source
        .split_inclusive('\n')
        .map(|line| format!("{prefix}{}", line.trim_end_matches('\n')))
        .collect()
}

fn edit_path(value: &Value) -> Option<String> {
    match value {
        Value::Array(items) => items.iter().find_map(edit_path),
        Value::Object(fields) => ["path", "file_path", "filename"]
            .into_iter()
            .find_map(|key| fields.get(key).and_then(Value::as_str))
            .map(str::to_string)
            .or_else(|| fields.get("input").and_then(edit_path))
            .or_else(|| fields.get("changes").and_then(edit_path)),
        _ => None,
    }
}

fn looks_like_patch(source: &str) -> bool {
    patch_source(source).is_some()
}

fn patch_source(source: &str) -> Option<&str> {
    let mut offset = 0;
    for line in source.split_inclusive('\n') {
        let line = line.trim_end_matches('\n');
        if line == "*** Begin Patch"
            || line.starts_with("@@")
            || line.starts_with("diff --git ")
            || line.starts_with("--- ")
            || line.starts_with("+++ ")
        {
            return Some(&source[offset..]);
        }
        offset +=
            line.len() + usize::from(source.as_bytes().get(offset + line.len()) == Some(&b'\n'));
    }
    None
}

#[cfg(test)]
mod tests {
    #[test]
    fn wait_agent_timeout_is_labeled_as_a_limit_not_elapsed_time() {
        let presentation = super::project_tool_presentation(
            "mcp__borg_agent__wait_agent",
            &serde_json::json!({"timeout_ms": 900_000}),
            None,
            false,
        );
        assert_eq!(presentation.detail, "up to 15m");
    }

    #[test]
    fn command_rows_name_what_the_command_did_and_how_it_went() {
        let row = |cmd: &str, output: Option<Value>| {
            let output = output.map(|output| output.to_string());
            let presentation =
                project_tool_presentation("exec", &json!({"cmd": cmd}), output.as_deref(), false);
            (
                presentation.label,
                presentation.detail,
                presentation.outcome,
                presentation.cwd,
            )
        };
        let (label, detail, outcome, cwd) = row(
            "cd ~/abundance-wt/ore-cues && rg -n 'class OreGeology' Source",
            Some(json!({"exit_code": 0, "stdout": "a.h:1:x\nb.h:2:y\n"})),
        );
        assert_eq!(
            (label.as_str(), cwd.as_deref()),
            ("Search", Some("~/abundance-wt/ore-cues"))
        );
        assert!(detail.contains("class OreGeology"));
        assert_eq!(outcome.as_deref(), Some("2 matches"));

        let (label, detail, _, _) = row("cat > Scripts/build.py <<'EOF'\nprint(1)\nEOF", None);
        assert_eq!(
            (label.as_str(), detail.as_str()),
            ("Write", "Scripts/build.py")
        );

        let (label, detail, _, _) = row(
            "python3 - <<'PY'\nimport json\np = Path('src/main.cpp')\nPY",
            None,
        );
        assert_eq!(
            (label.as_str(), detail.as_str()),
            ("Run Python", "p = Path('src/main.cpp')")
        );

        let (_, _, outcome, _) = row(
            "cargo test",
            Some(json!({"exit_code": 101, "stdout": "test result: FAILED. 3 passed; 1 failed"})),
        );
        assert_eq!(outcome.as_deref(), Some("exit 101"));
    }

    #[test]
    fn a_leading_cd_is_split_from_the_command_it_prefixes() {
        assert_eq!(
            split_leading_cd("cd ~/abundance-wt/ore-cues && git fetch -q origin"),
            Some(("~/abundance-wt/ore-cues", "git fetch -q origin"))
        );
        assert_eq!(split_leading_cd("cd 'my dir'; ls"), Some(("my dir", "ls")));
        assert_eq!(split_leading_cd("cd src"), Some(("src", "")));
        // A newline is a shell command separator too: failing to split it
        // makes the next exec silently return to the workspace root.
        assert_eq!(split_leading_cd("cd src\npwd"), Some(("src", "pwd")));
        assert_eq!(
            split_leading_cd("cd 'my dir'\r\nls"),
            Some(("my dir", "ls"))
        );
        assert_eq!(split_leading_cd("cd src \t\n  pwd"), Some(("src", "pwd")));
        // A directory on the next line is not an argument to cd.
        assert_eq!(split_leading_cd("cd\nsrc"), None);
        assert_eq!(split_leading_cd("cdx && ls"), None);
        assert_eq!(split_leading_cd("git status && cd x"), None);
    }

    #[test]
    fn mixed_shell_chains_are_not_searches() {
        for command in [
            "sed -n 1,20p src/lib.rs; rg pattern src; python3 -c 1",
            "rg pattern src && cargo test",
            "sh -c \"rg pattern src; cargo test\"",
        ] {
            assert_eq!(
                super::tool_call_summary("exec", &serde_json::json!({"cmd": command})).0,
                "Run"
            );
        }
        for command in [
            "rg pattern src; cat README.md",
            "rg pattern src | head -20; git status",
        ] {
            assert_ne!(
                super::project_tool_presentation(
                    "exec",
                    &serde_json::json!({"cmd": command}),
                    None,
                    false
                )
                .category,
                super::ToolPresentationCategory::Search
            );
        }
        assert_eq!(
            super::tool_call_summary(
                "exec",
                &serde_json::json!({"cmd": "rg pattern src | head -20; git status"})
            )
            .0,
            "Inspect repository"
        );
        assert_eq!(
            super::tool_call_summary(
                "exec",
                &serde_json::json!({"cmd": "rg pattern src | head -20"})
            )
            .0,
            "Search"
        );
    }

    use serde_json::json;

    use super::*;

    #[test]
    fn projects_cli_command_search_and_diff_contracts() {
        let search = project_tool_presentation(
            "functions.exec_command",
            &json!({"cmd": "/usr/bin/bash -c \"rg -n 'tool.?call' crates/borg-cli\""}),
            None,
            false,
        );
        assert_eq!(search.label, "Search");
        assert_eq!(search.detail, "“tool.?call”");

        let edit = project_tool_presentation(
            "functions.apply_patch",
            &json!("*** Begin Patch\n*** Update File: src/main.rs\n@@\n-old\n+new"),
            Some(r#"[{"diff":"@@ -1 +1 @@\n-old\n+new","path":"src/main.rs"}]"#),
            false,
        );
        assert_eq!(edit.label, "Edit");
        assert_eq!(edit.detail, "src/main.rs");
        assert_eq!(
            edit.input.as_ref().map(|body| body.language.as_str()),
            Some("diff:rs")
        );
        assert_eq!(edit.output, None);
    }

    #[test]
    fn presents_image_tools_with_action_labels_across_provider_name_variants() {
        for name in ["view_image", "imageview"] {
            let presentation = project_tool_presentation(name, &json!({}), None, false);
            assert_eq!(presentation.label, "View image", "{name}");
            assert_eq!(presentation.category, ToolPresentationCategory::Image);
        }

        for name in ["image_generation", "imagegeneration"] {
            let presentation = project_tool_presentation(name, &json!({}), None, false);
            assert_eq!(presentation.label, "Generate image", "{name}");
            assert_eq!(presentation.category, ToolPresentationCategory::Image);
        }
    }

    #[test]
    fn classifies_instant_and_long_running_action_labels() {
        for label in [
            "Read",
            "Read plan",
            "Inspect repository",
            "Workspace diagnostics",
            "Create goal",
            "View image",
        ] {
            assert!(tool_action_is_instant(label, None), "{label}");
        }
        for label in [
            "Run",
            "Reasoning",
            "Search",
            "Search web",
            "Edit",
            "Update plan",
            "Generate image",
        ] {
            assert!(!tool_action_is_instant(label, None), "{label}");
        }
        assert!(!tool_action_is_instant("Reasoning", Some("reasoning")));
    }

    #[test]
    fn presents_tool_search_and_read_line_ranges_compactly() {
        let tools = tool_call_summary(
            "toolsearch",
            &json!({"query": "select:mcp__borg_agent__get_goal"}),
        );
        assert_eq!(
            tools,
            (
                "Search tools".to_string(),
                "select:mcp__borg_agent__get_goal".to_string()
            )
        );

        let read = tool_call_summary(
            "mcp__borg__read_file",
            &json!({
                "path": "docs/guide.md",
                "offset_line": 12,
                "limit_lines": 8
            }),
        );
        assert_eq!(
            read,
            ("Read".to_string(), "docs/guide.md:12-19".to_string())
        );

        let completed = project_tool_presentation(
            "mcp__borg__read_file",
            &json!({"path": "docs/guide.md"}),
            Some(r#"{"path":"docs/guide.md","start_line":12,"end_line":19}"#),
            false,
        );
        assert_eq!(completed.detail, "docs/guide.md:12-19");
    }

    #[test]
    fn does_not_present_unmarked_file_contents_as_a_diff() {
        let edit = project_tool_presentation(
            "Edit",
            &json!({
                "file_path": "src/main.rs",
                "diff": "fn main() {\n    println!(\"not a diff\");\n}\n"
            }),
            None,
            false,
        );

        assert_eq!(
            edit.input.as_ref().map(|body| body.language.as_str()),
            Some("json")
        );
    }

    #[test]
    fn presents_claude_edit_replacements_as_a_diff() {
        let edit = project_tool_presentation(
            "Edit",
            &json!({
                "replace_all": false,
                "file_path": "docs/review.md",
                "old_string": "old line\n",
                "new_string": "new line\n"
            }),
            None,
            false,
        );

        assert_eq!(
            edit.input.as_ref().map(|body| body.language.as_str()),
            Some("diff:md")
        );
        assert_eq!(
            edit.input.as_ref().map(|body| body.text.as_str()),
            Some("--- docs/review.md\n+++ docs/review.md\n-old line\n+new line")
        );
    }

    #[test]
    fn a_command_that_changed_files_shows_the_change_and_keeps_its_own_name() {
        let output = json!({
            "content": [{"type": "text", "text": "formatted 3 files
        "}],
            "changes": [{
                "path": "src/main.rs",
                "added": 2,
                "removed": 1,
                "diff": "--- a/src/main.rs
+++ b/src/main.rs
-old
+new
+extra"
            }]
        })
        .to_string();
        let command = project_tool_presentation(
            "bash",
            &json!({"command": "cargo fmt"}),
            Some(&output),
            false,
        );

        assert_eq!(command.result.as_deref(), Some("src/main.rs +2 -1"));
        assert_eq!(command.detail, "cargo fmt");
        assert_eq!(
            command.output.as_ref().map(|body| body.language.as_str()),
            Some("diff:rs")
        );
        assert!(
            command
                .output
                .as_ref()
                .is_some_and(|body| body.text.contains("+extra"))
        );
        // The command is still readable from its own result text.
        assert!(readable_result_text(&output).contains("formatted 3 files"));
    }

    #[test]
    fn a_command_that_changed_nothing_is_presented_as_it_always_was() {
        let command = project_tool_presentation(
            "bash",
            &json!({"command": "cargo test"}),
            Some(
                "running 3 tests
all green
",
            ),
            false,
        );

        assert_eq!(command.detail, "cargo test");
        assert_eq!(
            command.output.as_ref().map(|body| body.language.as_str()),
            Some("text")
        );
        assert_eq!(
            command.output.as_ref().map(|body| body.text.as_str()),
            Some(
                "running 3 tests
all green"
            )
        );
    }

    #[test]
    fn presents_open_code_camel_case_replacement_as_a_diff() {
        let edit = project_tool_presentation(
            "edit",
            &json!({
                "filePath": "/home/shulgin/abundance/Source/Abundance/Private/ABCharacter.cpp",
                "oldString": "  if (Lamp) {\n    Lamp->Set(false);\n  }",
                "newString": "  if (Lamp && Lamp->IsVisible()) {\n    Lamp->Set(false);\n  }"
            }),
            Some("\"Edit applied successfully.\""),
            false,
        );

        assert_eq!(edit.label, "Edit");
        assert_eq!(edit.detail, "ABCharacter.cpp +3 -3");
        assert_eq!(
            edit.input.as_ref().map(|body| body.language.as_str()),
            Some("diff:cpp")
        );
        assert_eq!(
            edit.input.as_ref().map(|body| body.text.as_str()),
            Some(
                "--- /home/shulgin/abundance/Source/Abundance/Private/ABCharacter.cpp\n\
                 +++ /home/shulgin/abundance/Source/Abundance/Private/ABCharacter.cpp\n\
                 -  if (Lamp) {\n-    Lamp->Set(false);\n-  }\n\
                 +  if (Lamp && Lamp->IsVisible()) {\n+    Lamp->Set(false);\n+  }"
            )
        );
        assert_eq!(edit.result.as_deref(), Some("ABCharacter.cpp +3 -3"));
    }

    #[test]
    fn an_edit_that_changes_nothing_says_so_instead_of_showing_a_diff() {
        let edit = project_tool_presentation(
            "edit",
            &json!({"filePath": "a/b.cpp", "oldString": "same\n", "newString": "same\n"}),
            Some("\"Edit applied successfully.\""),
            false,
        );

        assert_eq!(edit.detail, "a/b.cpp no change");
        assert_eq!(edit.result.as_deref(), Some("a/b.cpp no change"));
        assert_ne!(
            edit.input.as_ref().map(|body| body.language.as_str()),
            Some("diff:cpp")
        );
    }

    #[test]
    fn an_empty_old_string_renders_insertions_rather_than_a_removal() {
        let edit = project_tool_presentation(
            "edit",
            &json!({"filePath": "notes/todo.md", "oldString": "", "newString": "first\nsecond\n"}),
            None,
            false,
        );

        assert_eq!(edit.detail, "notes/todo.md +2");
        assert_eq!(
            edit.input.as_ref().map(|body| body.text.as_str()),
            Some("--- notes/todo.md\n+++ notes/todo.md\n+first\n+second")
        );
    }

    #[test]
    fn a_failed_edit_shows_the_request_and_claims_no_change() {
        let edit = project_tool_presentation(
            "edit",
            &json!({"filePath": "a/b.cpp", "oldString": "old\n", "newString": "new\n"}),
            Some("\"no match found in a/b.cpp\""),
            true,
        );

        assert_eq!(
            edit.input.as_ref().map(|body| body.language.as_str()),
            Some("json")
        );
        let result = edit.result.as_deref().unwrap_or_default();
        assert!(result.contains("no match found"), "{result}");
    }

    #[test]
    fn names_files_in_native_multi_edit_envelopes() {
        let edit = project_tool_presentation(
            "Edit",
            &json!({
                "changes": [
                    {
                        "path": "/home/user/project/src/packed_oblivious_moe_frontier.rs",
                        "kind": {"type": "update"},
                        "diff": "@@ -1 +1 @@\n-old\n+new"
                    },
                    {
                        "path": "/home/user/project/src/tests.rs",
                        "kind": {"type": "update"},
                        "diff": "@@ -1 +1 @@\n-old test\n+new test"
                    }
                ]
            }),
            Some(""),
            false,
        );

        assert_eq!(edit.detail, "packed_oblivious_moe_frontier.rs + tests.rs");
        let input = edit.input.expect("native edit diff");
        assert_eq!(input.language, "diff");
        assert!(
            input.text.contains(
                "*** Update File: /home/user/project/src/packed_oblivious_moe_frontier.rs"
            )
        );
        assert!(
            input
                .text
                .contains("*** Update File: /home/user/project/src/tests.rs")
        );
        assert!(input.text.contains("-old\n+new"));
        assert!(input.text.contains("-old test\n+new test"));
    }

    #[test]
    fn presents_native_edit_file_replacements_as_a_diff() {
        let edit = project_tool_presentation(
            "edit_file",
            &json!({
                "path": "src/main.rs",
                "old_text": "old line\n",
                "new_text": "new line\n"
            }),
            None,
            false,
        );

        assert_eq!(edit.category, ToolPresentationCategory::Edit);
        assert_eq!(
            edit.input.as_ref().map(|body| body.language.as_str()),
            Some("diff:rs")
        );
        assert_eq!(
            edit.input.as_ref().map(|body| body.text.as_str()),
            Some("--- src/main.rs\n+++ src/main.rs\n-old line\n+new line")
        );
    }

    #[test]
    fn presents_native_new_file_writes_as_addition_diffs() {
        let write = project_tool_presentation(
            "write_file",
            &json!({
                "path": "src/new.rs",
                "content": "fn main() {}\n"
            }),
            None,
            false,
        );

        assert_eq!(write.category, ToolPresentationCategory::Edit);
        assert_eq!(
            write.input.as_ref().map(|body| body.language.as_str()),
            Some("diff:rs")
        );
        assert!(
            write
                .input
                .as_ref()
                .is_some_and(|body| body.text.contains("+fn main() {}"))
        );
    }

    #[test]
    fn projects_completed_file_creation_from_edit_result() {
        let edit = project_tool_presentation(
            "Edit",
            &json!({
                "diff": null,
                "file_path": "src/new.rs",
                "paths": ["src/new.rs"]
            }),
            Some(r#"[{"diff":"fn main() {}\n","kind":{"type":"add"},"path":"src/new.rs"}]"#),
            false,
        );

        assert_eq!(edit.label, "Create file");
        assert_eq!(edit.detail, "src/new.rs");
        let output = edit.output.expect("created file diff");
        assert_eq!(output.language, "diff:rs");
        assert_eq!(
            output.text,
            "--- /dev/null\n+++ src/new.rs\n@@ -0,0 +1,1 @@\n+fn main() {}"
        );
    }

    #[test]
    fn projects_wrapped_file_change_envelope_as_diff() {
        let edit = project_tool_presentation(
            "mcp__borg_agent__write_file",
            &json!({}),
            Some(
                r##"{
                    "changes": [{
                        "path": "tmp/runtime-modularity-design.md",
                        "kind": {"type": "add"},
                        "diff": "# Borg Modular Runtime Design\n\nStatus: design discussion"
                    }]
                }"##,
            ),
            false,
        );

        assert_eq!(edit.label, "Create file");
        assert_eq!(edit.detail, "tmp/runtime-modularity-design.md");
        let output = edit.output.expect("wrapped file-change diff");
        assert_eq!(output.language, "diff:md");
        assert!(output.text.contains("+# Borg Modular Runtime Design"));
    }

    #[test]
    fn strips_unmarked_file_contents_before_the_first_real_hunk() {
        let edit = project_tool_presentation(
            "Edit",
            &json!({
                "file_path": "src/main.rs",
                "diff": "fn unrelated() {}\nmore unchanged code\n@@ -8 +8 @@\n-old\n+new"
            }),
            None,
            false,
        );

        assert_eq!(
            edit.input.as_ref().map(|body| body.text.as_str()),
            Some("@@ -8 +8 @@\n-old\n+new")
        );
    }

    #[test]
    fn folds_product_specific_context_into_the_shared_projection() {
        let gmail = project_tool_presentation(
            "mcp__borg__gmail_read_attachment",
            &json!({
                "filename": "Employment Contract.pdf",
                "message_id": "opaque",
                "attachment_id": "opaque"
            }),
            Some("contract text"),
            false,
        );
        assert_eq!(gmail.label, "Read Gmail attachment");
        assert_eq!(gmail.detail, "Employment Contract.pdf");
        assert_eq!(gmail.category, ToolPresentationCategory::Read);
    }

    // These are shared projection contracts: valid tool JSON previously rendered
    // as Generic or "completed" depending on its transport or English label.
    #[test]
    fn canonical_agent_tools_ignore_display_labels_and_transport() {
        use super::SubagentTool;

        let input = json!({
            "action": "read files",
            "task_name": "audit",
            "target": "/root/audit",
            "session_id": "child-session",
        });
        for (name, tool) in [
            ("spawn_agent", SubagentTool::Spawn),
            ("scout", SubagentTool::Scout),
            ("list_agents", SubagentTool::List),
            ("inspect_agent", SubagentTool::Inspect),
            ("configure_agent", SubagentTool::Configure),
            ("get_agent_goal", SubagentTool::GetGoal),
            ("control_agent_goal", SubagentTool::ControlGoal),
            ("interrupt_agent", SubagentTool::Interrupt),
            ("stop_agent", SubagentTool::Stop),
            ("wait_agent", SubagentTool::Wait),
            ("send_message", SubagentTool::SendMessage),
            ("followup_task", SubagentTool::Followup),
        ] {
            let direct = project_tool_presentation(name, &input, None, false);
            assert_eq!(direct.label, tool.label());
            assert!(super::is_subagent_tool(&direct.label), "{name}");
            for identity in [
                name.to_string(),
                format!("functions.{name}"),
                format!("mcp__borg_agent__{name}"),
            ] {
                assert_eq!(super::subagent_tool(&identity, &input), Some(tool));
                assert_eq!(
                    super::tool_category(&identity, "unrelated display label", &input),
                    ToolPresentationCategory::Agent,
                );
                for wrapper in [
                    "capability",
                    "functions.capability",
                    "mcp__borg_agent__capability",
                ] {
                    let wrapped = json!({
                        "action": "read files",
                        "name": identity,
                        "arguments": input,
                    });
                    assert_eq!(super::subagent_tool(wrapper, &wrapped), Some(tool));
                    let presentation = project_tool_presentation(wrapper, &wrapped, None, false);
                    assert_eq!(presentation.category, ToolPresentationCategory::Agent);
                    assert_eq!(presentation.label, direct.label);
                    assert_eq!(presentation.detail, direct.detail);
                    let bare = json!({"name": identity});
                    assert_eq!(super::subagent_tool(wrapper, &bare), Some(tool));
                    assert_eq!(
                        project_tool_presentation(wrapper, &bare, None, false).category,
                        ToolPresentationCategory::Agent,
                    );
                }
            }
        }
        assert_eq!(
            super::tool_category("unknown_tool", "Configure agent", &json!({})),
            ToolPresentationCategory::Generic,
        );
        for input in [
            json!({"search": "spawn_agent"}),
            json!({"search": "tools", "name": "spawn_agent", "arguments": {}}),
            json!({"name": "capability", "arguments": {"name": "spawn_agent"}}),
        ] {
            assert_eq!(super::subagent_tool("capability", &input), None);
            assert_ne!(
                project_tool_presentation("capability", &input, None, false).category,
                ToolPresentationCategory::Agent,
            );
        }
    }

    #[test]
    fn agent_result_summaries_preserve_operation_and_worker_distinction() {
        let snapshot = json!({
            "session_id": "child-session", "task_name": "/root/audit", "status": "running",
            "provider": "codex", "model": "worker-model", "effort": "high",
            "fast": false, "ultrafast": false, "final_text": null,
        });
        for (name, value, expected) in [
            ("spawn_agent", snapshot.clone(), "spawn accepted"),
            ("scout", snapshot.clone(), "spawn accepted"),
            (
                "list_agents",
                json!({"agents": [snapshot.clone()]}),
                "1 agent",
            ),
            (
                "configure_agent",
                json!({"agent": snapshot}),
                "configuration updated",
            ),
            (
                "inspect_agent",
                json!({
                    "canonical": {"session_id": "child-session", "revision": 10},
                    "events": [{"sequence": 8, "body": {"type": "message", "text": "report"}}],
                    "next_after_sequence": 8, "has_more": true,
                }),
                "1 event · more available",
            ),
            (
                "get_agent_goal",
                json!({
                    "session_id": "child-session", "goal": {"status": "complete"},
                    "execution_status": "running",
                }),
                "goal complete",
            ),
            ("get_agent_goal", json!({"goal": null}), "no goal"),
            (
                "control_agent_goal",
                json!({
                    "accepted": true, "applied": null, "before_revision": 10,
                }),
                "goal control accepted · application unverified",
            ),
            (
                "interrupt_agent",
                json!({"accepted": true}),
                "interrupt accepted · worker state unverified",
            ),
            (
                "stop_agent",
                json!({
                    "type": "accepted", "agent": {"status": "running"},
                }),
                "stop accepted · worker state unverified",
            ),
            (
                "send_message",
                json!({
                    "queued": true, "delivery_state": "queued_idle", "action_requested": false,
                }),
                "queued idle · notification only",
            ),
            (
                "followup_task",
                json!({
                    "accepted": true, "delivery_state": "dispatched", "action_requested": true,
                }),
                "dispatched · recipient action unverified",
            ),
        ] {
            let input = json!({"target": "/root/audit"});
            // Native, MCP structured, and MCP text results must retain their
            // complete bodies while presenting the same operation outcome.
            for output in [
                value.to_string(),
                json!({"structuredContent": value}).to_string(),
                json!({"content": [{"type": "text", "text": value.to_string()}]}).to_string(),
            ] {
                for (identity, arguments) in [
                    (name, input.clone()),
                    ("capability", json!({"name": name, "arguments": input})),
                ] {
                    let presentation =
                        project_tool_presentation(identity, &arguments, Some(&output), false);
                    assert_eq!(presentation.result.as_deref(), Some(expected), "{name}");
                    let body = presentation
                        .output
                        .expect("canonical output remains available");
                    assert_eq!(
                        serde_json::from_str::<serde_json::Value>(&body.text).unwrap(),
                        value
                    );
                }
            }
        }
        for value in [json!({"accepted": false}), json!({"status": "completed"})] {
            let presentation = project_tool_presentation(
                "control_agent_goal",
                &json!({}),
                Some(&value.to_string()),
                false,
            );
            assert_eq!(presentation.result, None);
        }
        let error = project_tool_presentation(
            "interrupt_agent",
            &json!({}),
            Some("permission denied"),
            true,
        );
        assert_eq!(error.result.as_deref(), Some("permission denied"));
    }

    #[test]
    fn agent_wait_summaries_report_reason_and_live_work() {
        for (reason, expected) in [
            ("child_settled", "child state changed"),
            ("child_message", "child message received"),
            ("child_update", "child updates received"),
            ("input_pending", "input pending"),
            ("no_active_children", "no working children"),
            ("timeout", "wait timed out"),
            ("cancelled", "wait cancelled"),
        ] {
            let output = json!({
                "reason": reason, "waited_ms": 100,
                "changes": [], "messages": [], "agents": [], "agents_mode": "delta",
                "working_children": 0, "parked_on_watchers": 1,
            });
            let presentation = project_tool_presentation(
                "mcp__borg_agent__wait_agent",
                &json!({}),
                Some(&output.to_string()),
                false,
            );
            assert_eq!(
                presentation.result,
                Some(format!("{expected} · 0 working · 1 waiting on watchers")),
            );
        }
        for state in [
            "dispatched",
            "relay_pending",
            "queued_offline",
            "queued_idle",
        ] {
            let output = json!({"accepted": true, "delivery_state": state});
            let presentation = project_tool_presentation(
                "followup_task",
                &json!({}),
                Some(&output.to_string()),
                false,
            );
            assert_eq!(
                presentation.result,
                Some(format!(
                    "{} · recipient action unverified",
                    state.replace('_', " ")
                )),
            );
        }
    }

    #[test]
    fn projects_provider_subagent_activity_without_raw_identifiers() {
        let activity = project_tool_presentation(
            "SubagentActivity",
            &json!({
                "agentThreadId": "019fbb79-33be-7592-9982-f79f9f20f1fc",
                "agentPath": "/root/capability_architecture_rank",
                "kind": "interrupted"
            }),
            None,
            false,
        );

        assert_eq!(activity.label, "Agent interrupted");
        assert_eq!(activity.detail, "capability_architecture_rank");
        assert_eq!(activity.category, ToolPresentationCategory::Agent);
    }

    /// Every `capability` call was titled "Capability", so a run of them said
    /// nothing about what was happening. The row has to name the action.
    #[test]
    fn a_capability_row_is_titled_by_the_capability_it_invokes() {
        let titled = |target: &str| {
            tool_call_summary(
                "capability",
                &serde_json::json!({"name": target, "arguments": {}}),
            )
            .0
        };
        assert_eq!(titled("lsp_workspace_diagnostics"), "Workspace diagnostics");
        assert_eq!(titled("list_instances"), "List instances");
        assert_eq!(titled("get_goal"), "Read goal");
        assert_eq!(titled("wait_agent"), "Wait for agents");
        assert_eq!(titled("send_message"), "Send message to agent");
        assert_eq!(titled("followup_task"), "Follow up with agent");
        // The wrapper's own fields are not the action: the row shows what the
        // wrapped call does, exactly as the direct call would.
        assert_eq!(
            tool_call_summary(
                "capability",
                &serde_json::json!({
                    "action": "search web",
                    "name": "web_search",
                    "arguments": {"query": "ratatui wrap", "max_results": 5},
                }),
            ),
            ("Search web".to_string(), "“ratatui wrap”".to_string())
        );
        assert_eq!(
            project_tool_presentation(
                "capability",
                &serde_json::json!({
                    "name": "web_search",
                    "arguments": {"query": "ratatui wrap"},
                }),
                None,
                false,
            )
            .body_rows,
            vec!["Query: ratatui wrap".to_string()]
        );
        // Without arguments the wrapper's own fields are all there is to show.
        assert_eq!(
            tool_call_summary(
                "capability",
                &serde_json::json!({"action": "search web", "name": "web_search"}),
            )
            .1,
            "action: search web · name: web_search"
        );
        // A wrapper of itself is not unwrapped, so nesting cannot recurse.
        let detail = tool_call_summary(
            "capability",
            &serde_json::json!({"name": "capability", "arguments": {"name": "web_search"}}),
        )
        .1;
        // Workspace features can enable JSON insertion order; both fields must remain.
        let mut fields: Vec<_> = detail.split(" · ").collect();
        fields.sort_unstable();
        assert_eq!(fields, ["arguments: 1 fields", "name: capability"]);
        // Nothing to name falls back rather than rendering an empty title.
        assert_eq!(
            tool_call_summary("capability", &serde_json::json!({"search": "x"})).0,
            "Search tools"
        );
    }

    #[test]
    fn humanizes_underscored_mcp_server_names() {
        let decision = project_tool_presentation(
            "mcp__borg_agent__record_workspace_decision",
            &json!({"decision":"opaque IO close state on host failure"}),
            None,
            false,
        );

        assert_eq!(decision.label, "Borg agent · record workspace decision");
        assert!(!decision.label.contains('_'));
    }

    #[test]
    fn resource_probes_are_compact_and_hide_transport_payloads() {
        let probe = project_tool_presentation(
            "mcp__borg_agent__list_mcp_resources",
            &json!({"server": "borg_agent"}),
            Some("resources/list failed: MCP server 'borg_agent' was not ready for this step"),
            true,
        );

        assert_eq!(probe.label, "Borg agent · List MCP resources");
        assert_eq!(probe.detail, "MCP server not ready");
        assert_eq!(probe.category, ToolPresentationCategory::Read);
        assert_eq!(probe.input, None);
        assert_eq!(probe.output, None);
        assert_eq!(probe.result.as_deref(), Some("MCP server not ready"));
        assert_eq!(
            tool_output_code_view("mcp__borg_agent__list_mcp_resources", r#"{"resources":[]}"#),
            None
        );
    }

    #[test]
    fn empty_resource_probe_results_have_a_small_summary() {
        let probe = project_tool_presentation(
            "mcp__borg_agent__list_mcp_resource_templates",
            &json!({"server": "borg_agent"}),
            Some(r#"{"resourceTemplates":[]}"#),
            false,
        );

        assert_eq!(probe.label, "Borg agent · List MCP resource templates");
        assert_eq!(probe.detail, "");
        assert_eq!(probe.result.as_deref(), Some("0 resource templates"));
    }

    #[test]
    fn preserves_real_tool_errors_without_rendering_null_as_a_result() {
        let real_error = project_tool_presentation(
            "mcp__borg_agent__update_goal",
            &json!({"status": "blocked"}),
            Some("goal update was rejected"),
            true,
        );
        assert_eq!(
            real_error.result.as_deref(),
            Some("goal update was rejected")
        );

        let missing_error = project_tool_presentation(
            "mcp__borg_agent__update_goal",
            &json!({"status": "blocked"}),
            Some("null"),
            true,
        );
        assert_eq!(missing_error.result, None);
    }

    #[test]
    fn goal_controls_hide_empty_json_input_and_use_the_compact_result() {
        let presentation =
            project_tool_presentation("mcp__borg_agent__get_goal", &json!({}), None, false);
        assert_eq!(presentation.label, "Read goal");
        assert_eq!(presentation.detail, "");
        assert_eq!(presentation.category, ToolPresentationCategory::Goal);
        assert_eq!(presentation.input, None);
    }

    #[test]
    fn presents_model_consultation_as_an_agent_action() {
        let presentation = project_tool_presentation(
            "mcp__borg_agent__consult_model",
            &json!({"profile": "claude", "prompt": "Review the tradeoffs."}),
            Some(r#"{"provider":"claude","response":"Use the narrower interface."}"#),
            false,
        );
        assert_eq!(presentation.label, "Consult model");
        assert_eq!(presentation.detail, "claude · second opinion");
        assert_eq!(presentation.category, ToolPresentationCategory::Agent);
    }

    #[test]
    fn presents_persistent_peer_consultation_without_exposing_raw_thread_ids() {
        let presentation = project_tool_presentation(
            "mcp__borg_agent__consult_peer",
            &json!({"prompt": "Review the tradeoffs."}),
            Some(
                r#"{"persistent":true,"provider":"claude","thread":"/root/claude","response":"Use the narrower interface."}"#,
            ),
            false,
        );
        assert_eq!(presentation.label, "Consult peer");
        assert_eq!(presentation.detail, "opposite provider · persistent peer");
        assert_eq!(presentation.category, ToolPresentationCategory::Agent);
        assert!(!presentation.detail.contains("/root/claude"));
    }

    #[test]
    fn generic_code_view_unwraps_structured_mcp_results() {
        let output = json!({
            "_meta": null,
            "content": [{
                "type": "text",
                "text": "[{\"message_id\":\"message-1\",\"text\":\"hello\"}]"
            }],
            "structuredContent": [{
                "message_id": "message-1",
                "text": "hello"
            }]
        })
        .to_string();

        let (language, rendered) =
            tool_output_code_view("mcp__example__messages", &output).expect("tool output");

        assert_eq!(language, "json");
        assert_eq!(
            serde_json::from_str::<Value>(&rendered).unwrap(),
            json!([{"message_id": "message-1", "text": "hello"}])
        );
        assert!(!rendered.contains("structuredContent"));
        assert!(!rendered.contains("_meta"));
    }

    #[test]
    fn presents_common_git_shell_commands_with_raw_commands_intact() {
        let cases = [
            ("git status --short", "Git status", ""),
            (
                "git add src/lib.rs src/main.rs",
                "Git add",
                "src/lib.rs src/main.rs",
            ),
            (
                "git worktree add -b topic ../topic main",
                "Add worktree",
                "topic ../topic main",
            ),
            (
                "bash -lc 'git worktree list --porcelain'",
                "List worktrees",
                "",
            ),
            ("git -C /repo diff --stat HEAD~1", "Git diff", "HEAD~1"),
            ("cd /repo && git switch feature", "Switch branch", "feature"),
            ("git rev-parse --show-toplevel", "Repository info", ""),
            (
                "git show HEAD; git show HEAD:src/main.rs | sed -n '1,180p'",
                "View commits",
                "HEAD, HEAD:src/main.rs",
            ),
            (
                "git status && rg '!*target*' . | sed -n '1,160p'",
                "Inspect repository",
                "search: !*target*",
            ),
            (
                "git status && git diff --stat HEAD",
                "Inspect repository",
                "status, diff: HEAD",
            ),
        ];

        for (command, label, detail) in cases {
            let presentation = project_tool_presentation(
                "functions.exec_command",
                &json!({"cmd": command}),
                None,
                false,
            );
            assert_eq!(presentation.label, label, "{command}");
            assert_eq!(presentation.detail, detail, "{command}");
            assert_eq!(presentation.category, ToolPresentationCategory::Execute);
            assert_eq!(
                presentation.input.as_ref().map(|body| body.text.as_str()),
                (!command.starts_with("bash "))
                    .then_some(command)
                    .or(Some("git worktree list --porcelain")),
                "{command}"
            );
        }
    }

    #[test]
    fn presents_safe_read_only_shell_commands_as_reads() {
        let read = project_tool_presentation(
            "functions.exec_command",
            &json!({"cmd": "sed -n '1,400p' docs/model-adaptation/CLOSED-ROUTES.md"}),
            None,
            false,
        );
        assert_eq!(read.label, "Read");
        assert_eq!(read.category, ToolPresentationCategory::Read);
        assert_eq!(read.detail, "docs/model-adaptation/CLOSED-ROUTES.md:1-400");

        let wrapped = project_tool_presentation(
            "functions.exec_command",
            &json!({"cmd": "bash -lc 'sed -n \"1,4p\" README.md'"}),
            None,
            false,
        );
        assert_eq!(wrapped.label, "Read");
        assert_eq!(wrapped.category, ToolPresentationCategory::Read);
    }

    #[test]
    fn keeps_mutating_or_composed_shell_commands_as_execution() {
        for command in [
            "sed -i 's/old/new/' README.md",
            "sed -n '1,4p' README.md && rm -f /tmp/output",
        ] {
            let presentation = project_tool_presentation(
                "functions.exec_command",
                &json!({"cmd": command}),
                None,
                false,
            );
            assert_eq!(presentation.label, "Run", "{command}");
            assert_eq!(
                presentation.category,
                ToolPresentationCategory::Execute,
                "{command}"
            );
        }
    }

    #[test]
    fn composed_git_commands_keep_each_operation_visible() {
        let presentation = project_tool_presentation(
            "functions.exec_command",
            &json!({
                "cmd": "git add docs/model-adaptation/review.md && git commit -m 'Prefer donor-preserving functionality'",
                "description": "docs/model-adaptation/review.md · && · git · commit · Prefer donor-preserving functionality"
            }),
            None,
            false,
        );
        assert_eq!(presentation.label, "Run Git operations");
        assert_eq!(
            presentation.detail,
            "add: docs/model-adaptation/review.md, commit: Prefer donor-preserving functionality"
        );
        assert_eq!(presentation.category, ToolPresentationCategory::Execute);
    }

    #[test]
    fn presents_direct_git_and_mcp_tool_names() {
        let cases = [
            (
                "git_worktree_remove",
                json!({"path": "../old"}),
                "Remove worktree",
                "../old",
            ),
            (
                "mcp__git__worktree_lock",
                json!({"worktree": "../topic"}),
                "Lock worktree",
                "../topic",
            ),
            (
                "mcp__git__push",
                json!({"remote": "origin", "branch": "main"}),
                "Push changes",
                "main · origin",
            ),
            (
                "git_add",
                json!({"path": "src/main.rs"}),
                "Git add",
                "src/main.rs",
            ),
            ("mcp__git__remote", json!({}), "Git remotes", ""),
        ];

        for (name, input, label, detail) in cases {
            let presentation = project_tool_presentation(name, &input, None, false);
            assert_eq!(presentation.label, label, "{name}");
            assert_eq!(presentation.detail, detail, "{name}");
            assert_eq!(presentation.category, ToolPresentationCategory::Execute);
        }

        let git = project_tool_presentation(
            "git",
            &json!({"command": "branch --show-current"}),
            None,
            false,
        );
        assert_eq!(git.label, "Git branch");
        assert_eq!(git.detail, "");
    }

    #[test]
    fn git_results_report_observed_output_and_preserve_errors() {
        let removed = project_tool_presentation(
            "functions.exec_command",
            &json!({"cmd": "git worktree remove ../old"}),
            Some(""),
            false,
        );
        assert_eq!(removed.result, None);

        let failed = project_tool_presentation(
            "functions.exec_command",
            &json!({"cmd": "git worktree remove ../old"}),
            Some("fatal: '../old' is not a working tree"),
            true,
        );
        assert_eq!(
            failed.result.as_deref(),
            Some("fatal: '../old' is not a working tree")
        );
        assert_eq!(
            failed.output.as_ref().map(|body| body.text.as_str()),
            Some("fatal: '../old' is not a working tree")
        );
    }

    #[test]
    fn background_process_helpers_share_provider_handle_and_output_contracts() {
        assert!(tool_can_start_background_process("functions.exec"));
        assert!(!tool_can_start_background_process("spawn_agent"));
        let child_result = json!({
            "structuredContent": {
                "session_id": "child-1",
                "parent_session_id": "root-1",
                "status": "ready",
                "reused": true
            }
        })
        .to_string();
        assert!(
            !project_tool_presentation(
                "mcp__borg_agent__spawn_agent",
                &json!({}),
                Some(&child_result),
                false
            )
            .backgrounded
        );
        assert!(
            !project_tool_presentation(
                "get_tool_context",
                &json!({}),
                Some(
                    &json!({"session_id":"ordinary-session", "assigned_directory":"/tmp"})
                        .to_string()
                ),
                false
            )
            .backgrounded
        );
        assert!(
            project_tool_presentation(
                "wait_agent",
                &json!({}),
                Some(&json!({"watch_id":"job-1", "background":true, "running":true}).to_string()),
                false
            )
            .backgrounded
        );
        let process_result =
            json!({"session_id": "process-1", "running": true, "exit_code": null}).to_string();
        for tool in ["functions.exec", "functions.wait", "functions.write_stdin"] {
            assert!(
                project_tool_presentation(tool, &json!({}), Some(&process_result), false)
                    .backgrounded
            );
        }

        assert_eq!(
            tool_output_background_handle("Script running with cell ID build-1"),
            Some("build-1".to_string())
        );
        assert_eq!(
            tool_process_followup_handle("functions.wait", Some(&json!({"cell_id": "build-1"}))),
            Some("build-1".to_string())
        );
        assert_eq!(
            tool_output_background_handle(
                &json!({"session_id": "build-1", "exit_code": 0, "output": "done"}).to_string()
            ),
            None,
            "a terminal command result must not remain in the active-shell counter"
        );
        assert_eq!(
            tool_output_background_handle(
                &json!({
                    "structuredContent": {
                        "cell_id": "build-1",
                        "running": false,
                        "output": "done"
                    }
                })
                .to_string()
            ),
            None,
            "a completed structured process result must not remain active"
        );
        let wrapped = json!({
            "content": [{"type": "text", "text": json!({"output": "one\ntwo"}).to_string()}]
        })
        .to_string();
        assert_eq!(tool_process_output_text(&wrapped), "one\ntwo");
        assert_eq!(
            tool_output_background_handle(
                "search.rs:42: Script running with cell ID already-finished"
            ),
            None,
            "quoted lifecycle text in ordinary command output is not a live process"
        );
    }
}
