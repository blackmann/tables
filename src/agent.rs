//! Talks to a coding agent (Claude Code, Codex) over the Agent Client
//! Protocol: one subprocess and one session per chat tab. Ported from Chat's
//! client and cut down to what a database chat needs. The protocol's types stop
//! here; the chat tab sees only the plain commands and events below.
use agent_client_protocol::{
    AcpAgent, AcpAgentConfig, Agent, Client, ErrorCode, LineDirection,
    schema::ProtocolVersion,
    v1::{
        ConnectionTo,
        schema::{
            CancelNotification, ClientCapabilities, ContentBlock, Implementation, InitializeRequest, McpServer, McpServerStdio,
            NewSessionRequest, PermissionOptionKind, PromptRequest, RequestPermissionOutcome, RequestPermissionRequest,
            RequestPermissionResponse, SelectedPermissionOutcome, SessionConfigKind, SessionConfigOption, SessionConfigOptionCategory,
            SessionConfigSelectOptions, SessionModeState, SessionNotification, SessionUpdate, SetSessionConfigOptionRequest,
            SetSessionModeRequest, StopReason, TextContent, ToolCallContent, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields,
        },
    },
};
use futures::{
    StreamExt,
    channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded},
};
use std::{
    collections::HashMap,
    ffi::OsStr,
    future::Future,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

const CODEX_ACP_PACKAGE: &str = "@agentclientprotocol/codex-acp";
const CLAUDE_ACP_PACKAGE: &str = "@agentclientprotocol/claude-agent-acp";

/// How to start an agent that speaks ACP on its stdio.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentSpec {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Brand {
    Claude,
    Codex,
}

impl AgentSpec {
    fn new(name: &str, command: &str, args: &[&str]) -> Self {
        Self { name: name.into(), command: command.into(), args: args.iter().map(|a| a.to_string()).collect() }
    }

    /// Claude Code and Codex, through their ACP adapters.
    pub fn defaults() -> Vec<Self> {
        vec![Self::new("Claude Code", "npx", &["-y", CLAUDE_ACP_PACKAGE]), Self::new("Codex", "npx", &["-y", CODEX_ACP_PACKAGE])]
    }

    pub fn by_name(name: &str) -> Option<Self> {
        Self::defaults().into_iter().find(|s| s.name == name)
    }

    pub fn brand(&self) -> Brand {
        if self.uses_codex_adapter() { Brand::Codex } else { Brand::Claude }
    }

    /// The command that signs this agent in from a terminal.
    fn sign_in(&self) -> Option<String> {
        if self.uses_claude_adapter() {
            Some(format!("npx -y {CLAUDE_ACP_PACKAGE} --cli auth login"))
        } else if self.uses_codex_adapter() {
            Some("npx -y @openai/codex login".into())
        } else {
            None
        }
    }

    /// An agent that needs signing in says only "Authentication required";
    /// that one is told apart so the tab can say what to do about it.
    fn failure(&self, error: agent_client_protocol::Error) -> Failure {
        if error.code == ErrorCode::AUTH_REQUIRED {
            Failure::SignedOut { agent: self.name.clone(), command: self.sign_in() }
        } else {
            Failure::Other(error.to_string())
        }
    }

    fn uses(&self, bin: &str, package: &str) -> bool {
        Path::new(&self.command).file_name() == Some(OsStr::new(bin))
            || self.args.iter().any(|a| a == package || a.strip_prefix(package).is_some_and(|s| s.starts_with('@')))
    }

    fn uses_claude_adapter(&self) -> bool {
        self.uses("claude-agent-acp", CLAUDE_ACP_PACKAGE)
    }

    fn uses_codex_adapter(&self) -> bool {
        self.uses("codex-acp", CODEX_ACP_PACKAGE)
    }
}

/// What a session setting is for, so the composer knows where to show it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Mode,
    Model,
    Effort,
    Other,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Choice {
    pub id: String,
    pub name: String,
    pub detail: Option<String>,
}

/// A session setting with a fixed set of values: the model, the reasoning effort.
#[derive(Clone, Debug, PartialEq)]
pub struct Setting {
    pub id: String,
    pub name: String,
    pub role: Role,
    pub current: String,
    pub choices: Vec<Choice>,
}

impl Setting {
    pub fn current_name(&self) -> &str {
        let Some(choice) = self.choices.iter().find(|c| c.id == self.current) else {
            return &self.current;
        };
        // Claude's "Default (recommended)" model describes itself with the model it runs.
        match &choice.detail {
            Some(detail) if self.role == Role::Model && choice.id == "default" && !detail.is_empty() => detail,
            _ => &choice.name,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Pending,
    Running,
    Done,
    Failed,
}

/// The parts of a tool call an update may change; `None` leaves a part as it was.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolPatch {
    pub title: Option<String>,
    pub status: Option<Status>,
    /// Text the tool produced, e.g. command output.
    pub output: Option<String>,
    /// The tool's raw name and arguments, when the agent says.
    pub raw: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Answer {
    pub id: String,
    pub name: String,
    pub allow: bool,
}

/// Why a turn or a connection failed.
#[derive(Clone, Debug, PartialEq)]
pub enum Failure {
    /// The agent isn't signed in. `command` signs it in from a terminal.
    SignedOut { agent: String, command: Option<String> },
    Other(String),
}

impl Failure {
    pub fn text(&self) -> String {
        match self {
            Failure::SignedOut { agent, command: Some(c) } => format!("{agent} isn't signed in. Run `{c}` in a terminal, then try again."),
            Failure::SignedOut { agent, command: None } => format!("{agent} isn't signed in."),
            Failure::Other(m) => m.clone(),
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum Event {
    /// The session is open and takes prompts.
    Ready { agent: String, settings: Vec<Setting> },
    Text(String),
    Thought(String),
    Tool { id: String, patch: ToolPatch },
    Settings(Vec<Setting>),
    /// The agent wants a decision before it goes on.
    Permission { id: u64, tool: String, title: String, answers: Vec<Answer> },
    /// The turn is over; `Err` carries why it failed.
    TurnEnded(Result<Stop, Failure>),
    /// The connection is gone, with the reason if it wasn't asked for.
    Closed(Option<Failure>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    Finished,
    Cancelled,
    Refused,
    /// Ran out of tokens or turns.
    Limit,
}

#[derive(Debug)]
pub enum Command {
    Prompt(String),
    Cancel,
    Set { setting: String, choice: String },
    /// Answer a permission request; `None` dismisses it.
    Answer { id: u64, answer: Option<String> },
}

/// Open a connection: returns the command and event ends, and the future that
/// drives it. Dropping that future kills the agent process. `tool` is the
/// arguments this binary takes to run as the agent's MCP server.
pub fn connect(
    spec: AgentSpec,
    cwd: PathBuf,
    tool: Vec<String>,
    prompt: String,
) -> (UnboundedSender<Command>, UnboundedReceiver<Event>, impl Future<Output = ()> + Send + 'static) {
    let (command_tx, command_rx) = unbounded();
    let (event_tx, event_rx) = unbounded();
    let run = async move {
        let result = run(spec.clone(), cwd, tool, prompt, command_rx, event_tx.clone()).await;
        let _ = event_tx.unbounded_send(Event::Closed(result.err().map(|e| spec.failure(e))));
    };
    (command_tx, event_rx, run)
}

/// Session `_meta`: the Claude adapter appends `systemPrompt.append` to Claude
/// Code's own prompt. Other agents get the same text with the first message.
fn session_meta(spec: &AgentSpec, prompt: &str) -> Option<serde_json::Map<String, serde_json::Value>> {
    spec.uses_claude_adapter().then(|| {
        let mut meta = serde_json::Map::new();
        meta.insert("systemPrompt".into(), serde_json::json!({ "append": prompt }));
        meta
    })
}

/// Whether the agent's own prompt carries the session guidance, so the first
/// message needn't.
pub fn takes_system_prompt(spec: &AgentSpec) -> bool {
    spec.uses_claude_adapter()
}

async fn run(
    spec: AgentSpec,
    cwd: PathBuf,
    tool: Vec<String>,
    system: String,
    mut commands: UnboundedReceiver<Command>,
    events: UnboundedSender<Event>,
) -> Result<(), agent_client_protocol::Error> {
    let path = shell_path();
    // Found here rather than at spawn, so a missing command is named along
    // with where it was looked for instead of surfacing as "os error 2".
    let Some(command) = which(&spec.command, path.as_deref()) else {
        let message = format!("`{}` wasn't found. Install Node.js (it brings `npx`), then try again.", spec.command);
        return Err(agent_client_protocol::Error::new(ErrorCode::INTERNAL_ERROR, message));
    };
    let mut config = AcpAgentConfig::new(command).args(spec.args.iter().cloned());
    if let Some(path) = path {
        config = config.env("PATH", path);
    }
    // This app, started again as an MCP server, gives the agent the database.
    let servers: Vec<McpServer> = tool_exe()
        .map(|exe| McpServer::Stdio(McpServerStdio::new(crate::db_tool::SERVER, exe).args(tool)))
        .into_iter()
        .collect();
    let meta = session_meta(&spec, &system);
    let mut agent = AcpAgent::new(config);
    if std::env::var_os("TABLES_ACP_LOG").is_some() {
        agent = agent.with_debug(|line, direction| {
            let arrow = match direction {
                LineDirection::Stdin => "→",
                LineDirection::Stdout => "←",
                LineDirection::Stderr => "!",
            };
            eprintln!("{arrow} {line}");
        });
    }
    // Permission requests wait here until the user answers.
    let waiting = Arc::new(Mutex::new(HashMap::new()));
    let next_id = Arc::new(AtomicU64::new(0));
    Client
        .v1()
        .name("tables")
        .on_receive_notification(
            {
                let events = events.clone();
                async move |notification: SessionNotification, _cx| {
                    if let Some(event) = translate(notification.update) {
                        let _ = events.unbounded_send(event);
                    }
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            {
                let (events, waiting, next_id) = (events.clone(), waiting.clone(), next_id.clone());
                async move |request: RequestPermissionRequest, responder, _cx| {
                    let id = next_id.fetch_add(1, Ordering::SeqCst) + 1;
                    waiting.lock().unwrap().insert(id, responder);
                    let _ = events.unbounded_send(Event::Permission {
                        id,
                        tool: request.tool_call.tool_call_id.to_string(),
                        title: request.tool_call.fields.title.clone().unwrap_or_else(|| "Allow this action?".into()),
                        answers: request
                            .options
                            .iter()
                            .map(|o| Answer {
                                id: o.option_id.to_string(),
                                name: o.name.clone(),
                                allow: matches!(o.kind, PermissionOptionKind::AllowOnce | PermissionOptionKind::AllowAlways),
                            })
                            .collect(),
                    });
                    let _ = events.unbounded_send(Event::Tool { id: request.tool_call.tool_call_id.to_string(), patch: patch(request.tool_call.fields) });
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(agent, async move |connection: ConnectionTo<Agent>| {
            let ready = connection
                .send_request(
                    InitializeRequest::new(ProtocolVersion::V1)
                        .client_info(Implementation::new("tables", env!("CARGO_PKG_VERSION")))
                        .client_capabilities(ClientCapabilities::new()),
                )
                .block_task()
                .await?;
            let session = connection.send_request(NewSessionRequest::new(cwd).mcp_servers(servers).meta(meta)).block_task().await?;
            let session_id = session.session_id;
            let _ = events.unbounded_send(Event::Ready {
                agent: ready.agent_info.map(|i| i.title.unwrap_or(i.name)).unwrap_or_else(|| spec.name.clone()),
                settings: settings(session.config_options.unwrap_or_default(), session.modes),
            });
            // Long requests run as tasks so commands (cancel above all) keep flowing.
            while let Some(command) = commands.next().await {
                match command {
                    Command::Prompt(text) => {
                        let request = PromptRequest::new(session_id.clone(), vec![ContentBlock::Text(TextContent::new(text))]);
                        let response = connection.send_request(request);
                        let (events, spec) = (events.clone(), spec.clone());
                        connection.spawn(async move {
                            let result = response.block_task().await;
                            let _ = events.unbounded_send(Event::TurnEnded(match result {
                                Ok(response) => Ok(match response.stop_reason {
                                    StopReason::EndTurn => Stop::Finished,
                                    StopReason::Cancelled => Stop::Cancelled,
                                    StopReason::Refusal => Stop::Refused,
                                    _ => Stop::Limit,
                                }),
                                Err(e) => Err(spec.failure(e)),
                            }));
                            Ok(())
                        })?;
                    }
                    Command::Cancel => {
                        // A cancelled turn must not leave permission requests hanging.
                        for (_, responder) in waiting.lock().unwrap().drain() {
                            let _ = responder.respond(RequestPermissionResponse::new(RequestPermissionOutcome::Cancelled));
                        }
                        connection.send_notification(CancelNotification::new(session_id.clone()))?;
                    }
                    Command::Answer { id, answer } => {
                        if let Some(responder) = waiting.lock().unwrap().remove(&id) {
                            let _ = responder.respond(RequestPermissionResponse::new(match answer {
                                Some(option) => RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(option)),
                                None => RequestPermissionOutcome::Cancelled,
                            }));
                        }
                    }
                    Command::Set { setting, choice } => {
                        let (connection, events, session_id) = (connection.clone(), events.clone(), session_id.clone());
                        connection.clone().spawn(async move {
                            // Agents confirm by sending the settings back; a refusal changes nothing.
                            if setting == LEGACY_MODE {
                                let _ = connection.send_request(SetSessionModeRequest::new(session_id, choice)).block_task().await;
                            } else {
                                let request = SetSessionConfigOptionRequest::new(session_id, setting, choice.as_str());
                                if let Ok(response) = connection.send_request(request).block_task().await {
                                    let _ = events.unbounded_send(Event::Settings(settings(response.config_options, None)));
                                }
                            }
                            Ok(())
                        })?;
                    }
                }
            }
            Ok(())
        })
        .await
}

const LEGACY_MODE: &str = "\0mode";

/// The binary that serves the database tools: this one, except under test,
/// where it's the app built alongside.
fn tool_exe() -> Option<PathBuf> {
    #[cfg(test)]
    return Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/debug/tables"));
    #[cfg(not(test))]
    std::env::current_exe().ok()
}

fn settings(options: Vec<SessionConfigOption>, modes: Option<SessionModeState>) -> Vec<Setting> {
    let mut out: Vec<Setting> = options
        .into_iter()
        .filter_map(|option| {
            let SessionConfigKind::Select(select) = option.kind else {
                return None;
            };
            let choices = match select.options {
                SessionConfigSelectOptions::Ungrouped(options) => options,
                SessionConfigSelectOptions::Grouped(groups) => groups.into_iter().flat_map(|g| g.options).collect(),
                _ => Vec::new(),
            };
            Some(Setting {
                id: option.id.to_string(),
                name: option.name,
                role: match option.category {
                    Some(SessionConfigOptionCategory::Mode) => Role::Mode,
                    Some(SessionConfigOptionCategory::Model) => Role::Model,
                    Some(SessionConfigOptionCategory::ThoughtLevel) => Role::Effort,
                    _ => Role::Other,
                },
                current: select.current_value.to_string(),
                choices: choices.into_iter().map(|c| Choice { id: c.value.to_string(), name: c.name, detail: c.description }).collect(),
            })
        })
        .collect();
    if let Some(modes) = modes
        && !out.iter().any(|s| s.role == Role::Mode)
    {
        out.insert(
            0,
            Setting {
                id: LEGACY_MODE.into(),
                name: "Mode".into(),
                role: Role::Mode,
                current: modes.current_mode_id.to_string(),
                choices: modes.available_modes.into_iter().map(|m| Choice { id: m.id.to_string(), name: m.name, detail: m.description }).collect(),
            },
        );
    }
    out
}

fn text(block: ContentBlock) -> Option<String> {
    match block {
        ContentBlock::Text(t) => Some(t.text),
        _ => None,
    }
}

fn patch(fields: ToolCallUpdateFields) -> ToolPatch {
    let output = fields.content.map(|content| {
        let mut said = String::new();
        for item in content {
            if let ToolCallContent::Content(c) = item
                && let Some(t) = text(c.content)
            {
                said.push_str(&t);
            }
        }
        said
    });
    ToolPatch {
        title: fields.title,
        status: fields.status.map(|s| match s {
            ToolCallStatus::Pending => Status::Pending,
            ToolCallStatus::InProgress => Status::Running,
            ToolCallStatus::Completed => Status::Done,
            ToolCallStatus::Failed => Status::Failed,
            _ => Status::Running,
        }),
        output,
        raw: fields.raw_input.map(|v| v.to_string()),
    }
}

fn translate(update: SessionUpdate) -> Option<Event> {
    Some(match update {
        SessionUpdate::AgentMessageChunk(chunk) => Event::Text(text(chunk.content)?),
        SessionUpdate::AgentThoughtChunk(chunk) => Event::Thought(text(chunk.content)?),
        SessionUpdate::ToolCall(call) => {
            let update = ToolCallUpdate::from(call);
            Event::Tool { id: update.tool_call_id.to_string(), patch: patch(update.fields) }
        }
        SessionUpdate::ToolCallUpdate(update) => Event::Tool { id: update.tool_call_id.to_string(), patch: patch(update.fields) },
        SessionUpdate::ConfigOptionUpdate(update) => Event::Settings(settings(update.config_options, None)),
        _ => return None,
    })
}

fn which(command: &str, path: Option<&str>) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let runnable = |p: &Path| std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    if command.contains('/') {
        let p = PathBuf::from(command);
        return runnable(&p).then_some(p);
    }
    let path = path.map(str::to_string).or_else(|| std::env::var("PATH").ok())?;
    std::env::split_paths(&path).map(|dir| dir.join(command)).find(|p| runnable(p))
}

/// The user's shell PATH. An app launched from the Dock gets a bare PATH that
/// has neither `npx` nor anything a version manager installed.
pub fn shell_path() -> Option<String> {
    static PATH: OnceLock<Option<String>> = OnceLock::new();
    PATH.get_or_init(|| {
        let shell = std::env::var("SHELL").ok()?;
        // Markers fence the value off from whatever the shell's startup files print.
        let output = std::process::Command::new(shell)
            .args(["-l", "-i", "-c", "printf '<<%s>>' \"$PATH\""])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        let printed = String::from_utf8_lossy(&output.stdout);
        let path = printed.rsplit_once("<<")?.1.split_once(">>")?.0;
        (!path.is_empty()).then(|| path.to_string())
    })
    .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_both_agents_and_how_to_sign_them_in() {
        let [claude, codex] = AgentSpec::defaults().try_into().unwrap();
        assert_eq!((claude.brand(), codex.brand()), (Brand::Claude, Brand::Codex));
        let refused = || agent_client_protocol::Error::new(ErrorCode::AUTH_REQUIRED, "Authentication required");
        assert!(matches!(claude.failure(refused()), Failure::SignedOut { command: Some(c), .. } if c.contains("auth login")));
        assert!(matches!(codex.failure(refused()), Failure::SignedOut { command: Some(c), .. } if c.contains("codex login")));
        assert!(takes_system_prompt(&claude) && !takes_system_prompt(&codex));
    }
}

/// Talks to the real agents through their adapters, with the database tools
/// answered by a stand-in. Needs Node and signed-in agents:
/// `cargo test live_ -- --ignored --nocapture`.
#[cfg(test)]
mod live {
    use super::*;
    use crate::db_tool::{self, Call, Reply};
    use futures::executor::block_on;

    fn ask(spec: AgentSpec) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = calls.clone();
        if db_tool::socket().is_none() {
            db_tool::listen(move |request, answer| {
                seen.lock().unwrap().push(format!("{:?}", request.call));
                let text: String = match request.call {
                    Call::ListTables => "pets (table): id integer, name text, kind text".into(),
                    Call::DescribeTable { .. } => "pets\nColumns:\n- id integer PRIMARY KEY\n- name text\n- kind text".into(),
                    Call::RunQuery { sql } if sql.to_lowercase().contains("count") => "count\n42\n(1 row)".into(),
                    Call::RunQuery { .. } => "kind | n\ncat | 30\ndog | 12\n(2 rows)".into(),
                };
                let _ = answer.send(Reply::ok(text));
            })
            .unwrap();
        }
        let guidance = "You're in Tables, a database client. Use the `tables` MCP tools to answer. Don't use the shell.".to_string();
        let (commands, mut events, run) = connect(spec.clone(), std::env::temp_dir(), db_tool::args(db_tool::socket().unwrap(), 1), guidance);
        commands.unbounded_send(Command::Prompt("How many pets are there? Use run_query.".into())).unwrap();
        let collect = async move {
            let mut reply = String::new();
            while let Some(event) = events.next().await {
                match event {
                    Event::Text(t) => reply.push_str(&t),
                    Event::Tool { id, patch } => eprintln!("tool {id}: {:?} {:?} raw={:?}", patch.title, patch.status, patch.raw),
                    Event::Permission { id, title, answers, .. } => {
                        eprintln!("permission: {title} {answers:?}");
                        let allow = answers.iter().find(|a| a.allow).map(|a| a.id.clone());
                        commands.unbounded_send(Command::Answer { id, answer: allow }).unwrap();
                    }
                    Event::Ready { agent, settings } => eprintln!("ready: {agent}, {} settings", settings.len()),
                    Event::TurnEnded(r) => return r.map(|_| reply).map_err(|f| f.text()),
                    Event::Closed(f) => return Err(f.map(|f| f.text()).unwrap_or_default()),
                    _ => {}
                }
            }
            Err("no reply".into())
        };
        let result = block_on(async {
            match futures::future::select(Box::pin(run), Box::pin(collect)).await {
                futures::future::Either::Left(((), collect)) => collect.await,
                futures::future::Either::Right((r, _)) => r,
            }
        });
        eprintln!("{} said: {result:?}\ncalls: {:?}", spec.name, calls.lock().unwrap());
        assert!(result.unwrap().contains("42"));
    }

    #[test]
    #[ignore]
    fn live_claude() {
        ask(AgentSpec::defaults().remove(0));
    }

    #[test]
    #[ignore]
    fn live_codex() {
        ask(AgentSpec::defaults().remove(1));
    }
}
