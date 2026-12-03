//! A chat tab: a conversation with a coding agent (Claude Code or Codex, over
//! ACP) that works on this window's connection through the database tools in
//! `db_tool`. Reads run as the agent asks; writes wait for the user here, and
//! on production for Touch ID as well.
use crate::agent::{self, AgentSpec, Brand, Command, Event, Failure, Role, Setting, Status, Stop};
use crate::db::{self, Outcome, Page, config::Env};
use crate::db_tool::{self, Answer, Call, Reply};
use crate::icons::Glyph;
use crate::menu::{Entry, Item as MenuItem};
use crate::session::Session;
use crate::tab::TabEvent;
use crate::theme::{Palette, mono, palette, scaled_mono, scaled_ui};
use crate::ui::*;
use futures::StreamExt;
use futures::channel::mpsc::UnboundedSender;
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::input::{Input, InputState};
use gpui_component::text::TextView;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

actions!(chat, [SendMessage, StopTurn]);

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("enter", SendMessage, Some("ChatView > Input")),
        KeyBinding::new("shift-enter", gpui_component::input::Enter { secondary: false }, Some("ChatView > Input")),
        KeyBinding::new("ctrl-c", StopTurn, Some("ChatView")),
    ]);
}

/// Rows the agent gets back from one query; the rest are counted, not sent.
const AGENT_ROWS: usize = 200;
/// Longer cell values are cut for the agent.
const AGENT_CELL: usize = 200;
/// Rows drawn under a query in the chat.
const SHOWN_ROWS: usize = 100;
/// How long an agent's write waits on the user before the agent is told to
/// stop and hear the outcome later. Agents give up on a tool call after a
/// while (Codex after a minute), so this stays well under that.
const DECIDE_WAIT: Duration = Duration::from_secs(40);
/// What the agent hears when the user hasn't decided in time.
const DEFERRED: &str = "The write is waiting for the user's approval in Tables and hasn't run yet. Stop here: \
    tell the user in one short sentence that it's waiting for their OK, and end your turn. You'll get the outcome \
    in the next message.";

/// Every open chat tab, by the id its agent's tools carry.
#[derive(Default)]
struct Chats(HashMap<u64, WeakEntity<ChatView>>);
impl Global for Chats {}

static NEXT_CHAT: AtomicU64 = AtomicU64::new(1);

/// Take the agents' tool calls and hand each to its chat tab.
pub fn listen(cx: &mut App) {
    cx.set_global(Chats::default());
    let (tx, mut calls) = futures::channel::mpsc::unbounded::<(db_tool::Request, Answer)>();
    if let Err(e) = db_tool::listen(move |request, answer| {
        let _ = tx.unbounded_send((request, answer));
    }) {
        eprintln!("Chat tabs can't reach the database: {e}");
        return;
    }
    cx.spawn(async move |cx| {
        while let Some((request, answer)) = calls.next().await {
            let _ = cx.update(|cx| {
                let chat = cx.global::<Chats>().0.get(&request.chat).and_then(|w| w.upgrade());
                match chat {
                    Some(chat) => chat.update(cx, |c, cx| c.on_call(request.call, answer, cx)),
                    None => {
                        let _ = answer.send(Reply::error("That chat tab is closed."));
                    }
                }
            });
        }
    })
    .detach();
}

enum DbKind {
    List,
    Describe(String),
    Query(String),
}

enum DbState {
    Running(Instant),
    /// A write, waiting for the user; the agent's call waits on `answer`.
    Waiting,
    /// Waiting on Touch ID.
    Confirming,
    Denied,
    /// `page` holds the rows kept for showing and how many there were in all.
    Done { summary: String, page: Option<(Page, usize)>, elapsed: Duration },
    Failed(String),
}

struct DbItem {
    kind: DbKind,
    state: DbState,
    /// The agent's call, while it's still waiting. A write still `Waiting`
    /// without one was deferred: its outcome goes to the agent as a message.
    answer: Option<Answer>,
    open: bool,
}

enum Item {
    User(String),
    Agent(String),
    /// One of the agent's own tools (not the database's).
    Tool { id: String, title: String, status: Status, output: String, open: bool },
    Db(DbItem),
    Permission { id: u64, title: String, answers: Vec<agent::Answer>, picked: Option<String> },
    Notice { text: String, error: bool },
}

/// The agent process and how to reach it.
struct Live {
    commands: UnboundedSender<Command>,
    _driver: Task<()>,
    _listener: Task<()>,
}

pub struct ChatView {
    pub session: Entity<Session>,
    pub id: u64,
    pub title: String,
    pub agent: AgentSpec,
    items: Vec<Item>,
    composer: Entity<InputState>,
    live: Option<Live>,
    /// The agent's name as it gave it, once connected.
    agent_name: Option<String>,
    settings: Vec<Setting>,
    pub working: bool,
    thinking: bool,
    /// Agent tool calls that are really the database tools, shown as their own cards.
    hidden: HashSet<String>,
    /// Outcomes of deferred writes, sent once the agent's turn is over.
    queued: Vec<String>,
    /// The agent's next words start a new paragraph: a tool ran or a turn began.
    split: bool,
    scroll: ScrollHandle,
    focus: FocusHandle,
    _tasks: Vec<Task<()>>,
}

impl EventEmitter<TabEvent> for ChatView {}

impl Focusable for ChatView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Drop for ChatView {
    fn drop(&mut self) {
        // Calls still waiting hear the tab is gone when their answers drop.
        for item in &mut self.items {
            if let Item::Db(d) = item {
                d.answer.take();
            }
        }
    }
}

impl ChatView {
    pub fn new(session: Entity<Session>, agent: AgentSpec, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let id = NEXT_CHAT.fetch_add(1, Ordering::Relaxed);
        let name = session.read(cx).config.name.clone();
        let composer = cx.new(|cx| InputState::new(window, cx).multi_line(true).auto_grow(2, 10).placeholder(format!("Ask about {name}…")));
        let weak = cx.entity().downgrade();
        if let Some(chats) = cx.try_global::<Chats>() {
            let mut map = chats.0.clone();
            map.retain(|_, w| w.upgrade().is_some());
            map.insert(id, weak);
            cx.set_global(Chats(map));
        }
        ChatView {
            session,
            id,
            title: "New chat".into(),
            agent,
            items: vec![],
            composer,
            live: None,
            agent_name: None,
            settings: vec![],
            working: false,
            thinking: false,
            hidden: HashSet::new(),
            queued: vec![],
            split: false,
            scroll: ScrollHandle::new(),
            focus: cx.focus_handle(),
            _tasks: vec![],
        }
    }

    pub fn focus_composer(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.composer.update(cx, |s, cx| s.focus(window, cx));
    }

    /// What the status bar says while the agent works.
    pub fn status(&self) -> Option<String> {
        let waiting = self.items.iter().filter(|i| matches!(i, Item::Db(DbItem { state: DbState::Waiting, .. }) | Item::Permission { picked: None, .. })).count();
        if waiting > 0 {
            Some(format!("{waiting} waiting for your OK"))
        } else if self.working {
            Some(format!("{} is working", self.agent_label()))
        } else {
            None
        }
    }

    fn agent_label(&self) -> String {
        self.agent_name.clone().unwrap_or_else(|| self.agent.name.clone())
    }

    fn production(&self, cx: &App) -> bool {
        self.session.read(cx).config.env == Env::Production
    }

    /// What the agent is told about where it is and how to work here.
    fn guidance(&self, cx: &App) -> String {
        let s = self.session.read(cx);
        let c = &s.config;
        let engine = c.engine.label();
        let place = if c.engine.is_server() {
            format!("database `{}` on {}", c.database, c.host)
        } else {
            format!("the file {}", c.path)
        };
        let schema = if c.engine.has_schemas() { format!(", schema `{}`", s.schema) } else { String::new() };
        format!(
            "You are running inside Tables, a database client. The user is talking to you in a chat tab attached to \
             their {engine} connection \"{name}\" ({env}): {place}{schema}{version}.\n\n\
             Work with the database only through the `tables` MCP tools: `list_tables` and `describe_table` to learn \
             the schema, and `run_query` to run SQL in {engine}'s dialect. Don't reach the database any other way \
             (no psql, sqlite3, clickhouse-client, scripts or files), and don't read or change files on disk: the user \
             wants answers about their data.\n\n\
             The user sees every query you run and its results in the chat, so don't paste result tables back; say \
             what they show. Anything that writes waits for the user to approve it in the app{prod}; explain a change \
             before running it, and if it's denied, don't retry unless asked. Keep answers short. When you hand the \
             user SQL to keep, put it in a ```sql block.",
            name = c.name,
            env = c.env.label(),
            version = if s.version.is_empty() { String::new() } else { format!(" ({})", s.version.lines().next().unwrap_or("")) },
            prod = if c.env == Env::Production { " (this is production, so be careful and precise)" } else { "" },
        )
    }

    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.composer.read(cx).value().trim().to_string();
        if text.is_empty() || self.working {
            return;
        }
        self.composer.update(cx, |s, cx| s.set_value("", window, cx));
        if !self.items.iter().any(|i| matches!(i, Item::User(_))) {
            let one = text.split_whitespace().collect::<Vec<_>>().join(" ");
            self.title = crate::grid::ellipsize(&one, 40);
        }
        self.items.push(Item::User(text.clone()));
        self.prompt(text, cx);
        self.scroll.scroll_to_bottom();
    }

    /// Send the agent a message, starting it first if it isn't running.
    fn prompt(&mut self, text: String, cx: &mut Context<Self>) {
        let prompt = if self.live.is_none() {
            let guidance = self.guidance(cx);
            let first = if agent::takes_system_prompt(&self.agent) { text } else { format!("<context>\n{guidance}\n</context>\n\n{text}") };
            self.start(guidance, cx);
            first
        } else {
            text
        };
        if let Some(live) = &self.live {
            let _ = live.commands.unbounded_send(Command::Prompt(prompt));
        }
        self.working = true;
        self.thinking = false;
        self.split = true;
        cx.emit(TabEvent::Changed);
        cx.notify();
    }

    /// Tell the agent how a deferred write went: now if it's idle, or once its turn ends.
    fn follow_up(&mut self, text: String, cx: &mut Context<Self>) {
        if self.live.is_none() {
            return;
        }
        if self.working {
            self.queued.push(text);
        } else {
            self.prompt(text, cx);
        }
    }

    /// Start the agent with a new session.
    fn start(&mut self, guidance: String, cx: &mut Context<Self>) {
        let Some(socket) = db_tool::socket() else {
            self.notice("Tables couldn't open its tool socket, so the agent can't reach the database.".into(), true, cx);
            return;
        };
        let cwd = agent_dir();
        let (commands, mut events, run) = agent::connect(self.agent.clone(), cwd, db_tool::args(socket, self.id), guidance);
        let driver = cx.background_executor().spawn(run);
        let listener = cx.spawn(async move |this, cx| {
            while let Some(event) = events.next().await {
                if this.update(cx, |c, cx| c.on_event(event, cx)).is_err() {
                    break;
                }
            }
        });
        self.agent_name = None;
        self.settings.clear();
        self.hidden.clear();
        self.live = Some(Live { commands, _driver: driver, _listener: listener });
    }

    fn command(&self, command: Command) {
        if let Some(live) = &self.live {
            let _ = live.commands.unbounded_send(command);
        }
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        if !self.working {
            return;
        }
        self.deny_all("The user stopped the turn.", false);
        self.command(Command::Cancel);
        cx.notify();
    }

    /// Deny the writes the agent is waiting on, and with `deferred` the ones
    /// it stopped waiting for too.
    fn deny_all(&mut self, why: &str, deferred: bool) {
        for item in &mut self.items {
            match item {
                Item::Db(d) if matches!(d.state, DbState::Waiting) && (deferred || d.answer.is_some()) => {
                    if let Some(a) = d.answer.take() {
                        let _ = a.send(Reply::error(why));
                    }
                    d.state = DbState::Denied;
                }
                Item::Permission { picked, .. } if picked.is_none() => *picked = Some(String::new()),
                _ => {}
            }
        }
    }

    fn notice(&mut self, text: String, error: bool, cx: &mut Context<Self>) {
        self.items.push(Item::Notice { text, error });
        cx.notify();
    }

    fn at_bottom(&self) -> bool {
        let (offset, max) = (self.scroll.offset(), self.scroll.max_offset());
        f(-offset.y) >= f(max.height) - 48.
    }

    fn on_event(&mut self, event: Event, cx: &mut Context<Self>) {
        let follow = self.at_bottom();
        match event {
            Event::Ready { settings, .. } => {
                self.agent_name = Some(self.agent.name.clone());
                self.settings = settings;
            }
            Event::Text(t) => {
                self.thinking = false;
                match self.items.last_mut() {
                    Some(Item::Agent(s)) if !self.split => s.push_str(&t),
                    _ => self.items.push(Item::Agent(t)),
                }
                self.split = false;
            }
            Event::Thought(_) => self.thinking = true,
            Event::Tool { id, patch } => {
                self.split = true;
                let ours = |s: &str| s.contains(db_tool::SERVER) && db_tool::TOOLS.iter().any(|t| s.contains(t));
                // Claude loads the tools with ToolSearch first; that's plumbing, not work to show.
                let plumbing = patch.title.as_deref() == Some("ToolSearch");
                if plumbing || patch.title.as_deref().is_some_and(ours) || patch.raw.as_deref().is_some_and(ours) {
                    self.hidden.insert(id.clone());
                }
                if self.hidden.contains(&id) {
                    return;
                }
                self.thinking = false;
                let found = self.items.iter_mut().rev().find_map(|i| match i {
                    Item::Tool { id: tid, title, status, output, .. } if *tid == id => Some((title, status, output)),
                    _ => None,
                });
                match found {
                    Some((title, status, output)) => {
                        if let Some(t) = patch.title {
                            *title = t;
                        }
                        if let Some(s) = patch.status {
                            *status = s;
                        }
                        if let Some(o) = patch.output {
                            *output = o;
                        }
                    }
                    None => self.items.push(Item::Tool {
                        id,
                        title: patch.title.unwrap_or_else(|| "Tool".into()),
                        status: patch.status.unwrap_or(Status::Pending),
                        output: patch.output.unwrap_or_default(),
                        open: false,
                    }),
                }
            }
            Event::Settings(s) => self.settings = s,
            Event::Permission { id, tool, title, answers } => {
                // The database tools ask for themselves, writes included, so the
                // agent's own prompt for them would only ask twice.
                let ours = self.hidden.contains(&tool) || (title.contains(db_tool::SERVER) && db_tool::TOOLS.iter().any(|t| title.contains(t)));
                if ours {
                    let allow = answers.iter().find(|a| a.allow).map(|a| a.id.clone());
                    self.command(Command::Answer { id, answer: allow });
                    return;
                }
                self.items.push(Item::Permission { id, title, answers, picked: None });
            }
            Event::TurnEnded(result) => {
                self.working = false;
                self.thinking = false;
                match result {
                    Ok(Stop::Finished | Stop::Cancelled) => {}
                    Ok(Stop::Refused) => self.notice(format!("{} declined to go on.", self.agent_label()), true, cx),
                    Ok(Stop::Limit) => self.notice(format!("{} hit its limit for this turn.", self.agent_label()), true, cx),
                    Err(f) => self.notice(f.text(), true, cx),
                }
                // A write still waiting stays open; its outcome follows as a message.
                for item in &mut self.items {
                    match item {
                        Item::Db(d) if matches!(d.state, DbState::Waiting | DbState::Confirming) => {
                            if let Some(a) = d.answer.take() {
                                let _ = a.send(Reply::ok(DEFERRED));
                            }
                        }
                        Item::Permission { picked, .. } if picked.is_none() => *picked = Some(String::new()),
                        _ => {}
                    }
                }
                if !self.queued.is_empty() {
                    let text = std::mem::take(&mut self.queued).join("\n\n");
                    self.prompt(text, cx);
                }
            }
            Event::Closed(failure) => {
                self.working = false;
                self.thinking = false;
                self.live = None;
                self.queued.clear();
                self.deny_all("The agent stopped.", true);
                match failure {
                    Some(f @ Failure::SignedOut { .. }) => self.notice(f.text(), true, cx),
                    Some(f) => self.notice(format!("{} stopped: {}", self.agent_label(), f.text()), true, cx),
                    None => {}
                }
            }
        }
        if follow {
            self.scroll.scroll_to_bottom();
        }
        cx.emit(TabEvent::Changed);
        cx.notify();
    }

    // ── the database tools ────────────────────────────────────────────────

    fn on_call(&mut self, call: Call, answer: Answer, cx: &mut Context<Self>) {
        let follow = self.at_bottom();
        match call {
            Call::ListTables => {
                let (text, n) = self.list_tables(cx);
                let _ = answer.send(Reply::ok(text));
                let summary = format!("{n} {}", if n == 1 { "table" } else { "tables" });
                self.items.push(Item::Db(DbItem { kind: DbKind::List, state: DbState::Done { summary, page: None, elapsed: Duration::ZERO }, answer: None, open: false }));
            }
            Call::DescribeTable { table } => {
                let at = self.items.len();
                self.items.push(Item::Db(DbItem { kind: DbKind::Describe(table.clone()), state: DbState::Running(Instant::now()), answer: Some(answer), open: false }));
                let s = self.session.read(cx);
                let (schema, t) = (s.schema.clone(), table.clone());
                let task = s.run(cx, move |d| d.detail(&schema, &t));
                let started = Instant::now();
                self._tasks.push(cx.spawn(async move |this, cx| {
                    let res = task.await;
                    let _ = this.update(cx, |c, cx| {
                        let Some(Item::Db(d)) = c.items.get_mut(at) else { return };
                        let reply = match res {
                            Ok(detail) => {
                                d.state = DbState::Done { summary: format!("{} columns", detail.columns.len()), page: None, elapsed: started.elapsed() };
                                Reply::ok(describe(&table, &detail))
                            }
                            Err(e) => {
                                d.state = DbState::Failed(e.to_string());
                                Reply::error(e.to_string())
                            }
                        };
                        if let Some(a) = d.answer.take() {
                            let _ = a.send(reply);
                        }
                        cx.notify();
                    });
                }));
            }
            Call::RunQuery { sql } => {
                let writes = !db::split_statements(&sql).iter().all(|s| db::reads_only(s));
                let at = self.items.len();
                self.items.push(Item::Db(DbItem {
                    kind: DbKind::Query(sql.clone()),
                    state: if writes { DbState::Waiting } else { DbState::Running(Instant::now()) },
                    answer: Some(answer),
                    open: true,
                }));
                if !writes {
                    self.execute(at, cx);
                } else {
                    self._tasks.push(cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(DECIDE_WAIT).await;
                        let _ = this.update(cx, |c, _| {
                            if let Some(Item::Db(d)) = c.items.get_mut(at)
                                && matches!(d.state, DbState::Waiting | DbState::Confirming)
                                && let Some(a) = d.answer.take()
                            {
                                let _ = a.send(Reply::ok(DEFERRED));
                            }
                        });
                    }));
                }
            }
        }
        if follow {
            self.scroll.scroll_to_bottom();
        }
        cx.emit(TabEvent::Changed);
        cx.notify();
    }

    fn list_tables(&self, cx: &App) -> (String, usize) {
        let s = self.session.read(cx);
        if s.relations.is_empty() {
            let why = if s.loading { "The schema is still loading; try again in a moment." } else { "There are no tables in this schema." };
            return (why.into(), 0);
        }
        let mut out = String::new();
        if s.config.engine.has_schemas() {
            out += &format!("Schema `{}`", s.schema);
            if s.schemas.len() > 1 {
                out += &format!(" (others: {})", s.schemas.iter().filter(|x| **x != s.schema).cloned().collect::<Vec<_>>().join(", "));
            }
            out += "\n\n";
        }
        for r in &s.relations {
            let kind = if r.kind == db::RelationKind::View { "view" } else { "table" };
            let rows = r.rows.map(|n| format!(", ~{n} rows")).unwrap_or_default();
            let cols = s.columns.get(&r.name).map(|c| c.iter().map(|(n, t)| format!("{n} {t}")).collect::<Vec<_>>().join(", ")).unwrap_or_default();
            out += &format!("{} ({kind}{rows}): {cols}\n", r.name);
            if out.len() > 60_000 {
                out += "… (cut short; use describe_table for the rest)\n";
                break;
            }
        }
        (out, s.relations.len())
    }

    /// Run the query at `at`, approved or a read.
    fn execute(&mut self, at: usize, cx: &mut Context<Self>) {
        let Some(Item::Db(DbItem { kind: DbKind::Query(sql), state, .. })) = self.items.get_mut(at) else { return };
        *state = DbState::Running(Instant::now());
        let sql = sql.clone();
        cx.emit(TabEvent::Ran(sql.clone()));
        let started = Instant::now();
        let task = self.session.read(cx).run(cx, move |d| d.execute(&sql));
        self._tasks.push(cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |c, cx| {
                let follow = c.at_bottom();
                let Some(Item::Db(d)) = c.items.get_mut(at) else { return };
                let (done, err) = match res {
                    Ok(done) => (done, None),
                    Err((done, stmt, e)) => (done, Some((stmt, e.to_string()))),
                };
                let (text, summary, page) = outcomes(&done, err.as_ref());
                d.state = match &err {
                    Some((_, e)) => DbState::Failed(e.clone()),
                    None => DbState::Done { summary, page, elapsed: started.elapsed() },
                };
                let sql = match &d.kind {
                    DbKind::Query(sql) => sql.clone(),
                    _ => String::new(),
                };
                match d.answer.take() {
                    Some(a) => {
                        let _ = a.send(Reply { text, error: err.is_some() });
                    }
                    None => c.follow_up(format!("The user approved the write you asked for earlier, and it ran:\n\n```sql\n{}\n```\n\nResult:\n{text}", sql.trim()), cx),
                }
                if follow {
                    c.scroll.scroll_to_bottom();
                }
                cx.emit(TabEvent::Changed);
                cx.notify();
            });
        }));
    }

    fn approve(&mut self, at: usize, cx: &mut Context<Self>) {
        if !matches!(self.items.get(at), Some(Item::Db(DbItem { state: DbState::Waiting, .. }))) {
            return;
        }
        if !self.production(cx) {
            self.execute(at, cx);
            return;
        }
        if let Some(Item::Db(d)) = self.items.get_mut(at) {
            d.state = DbState::Confirming;
        }
        cx.notify();
        let task = cx.background_spawn(async move { crate::auth::confirm("run the agent's writes against production") });
        self._tasks.push(cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |c, cx| match res {
                Ok(()) => c.execute(at, cx),
                Err(e) => {
                    if let Some(Item::Db(d)) = c.items.get_mut(at) {
                        d.state = DbState::Waiting;
                    }
                    cx.emit(TabEvent::Toast(format!("Not confirmed: {e}")));
                    cx.notify();
                }
            });
        }));
    }

    fn deny(&mut self, at: usize, cx: &mut Context<Self>) {
        let Some(Item::Db(d)) = self.items.get_mut(at) else { return };
        if !matches!(d.state, DbState::Waiting) {
            return;
        }
        d.state = DbState::Denied;
        let sql = match &d.kind {
            DbKind::Query(sql) => sql.clone(),
            _ => String::new(),
        };
        match d.answer.take() {
            Some(a) => {
                let _ = a.send(Reply::error("The user denied this write, so nothing changed. Don't run it again unless they ask."));
            }
            None => self.follow_up(format!("The user denied the write you asked for earlier, so nothing changed:\n\n```sql\n{}\n```\n\nDon't run it again unless they ask.", sql.trim()), cx),
        }
        cx.emit(TabEvent::Changed);
        cx.notify();
    }

    fn answer_permission(&mut self, at: usize, option: Option<String>, cx: &mut Context<Self>) {
        let Some(Item::Permission { id, picked, .. }) = self.items.get_mut(at) else { return };
        if picked.is_some() {
            return;
        }
        *picked = Some(option.clone().unwrap_or_default());
        let id = *id;
        self.command(Command::Answer { id, answer: option });
        cx.notify();
    }

    // ── menus ─────────────────────────────────────────────────────────────

    fn agent_menu(&self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let weak = cx.entity().downgrade();
        let current = self.agent.name.clone();
        let build: crate::menu::Builder = Rc::new(move |_| {
            let mut v = vec![Entry::Label("Agent".into())];
            for spec in AgentSpec::defaults() {
                let weak = weak.clone();
                let name = spec.name.clone();
                v.push(Entry::Item(MenuItem::new(spec.name.clone()).checked(spec.name == current).on_click(move |_, cx| {
                    let _ = weak.update(cx, |c, cx| {
                        if let Some(spec) = AgentSpec::by_name(&name) {
                            c.agent = spec;
                            cx.emit(TabEvent::PickAgent(name.clone()));
                            cx.notify();
                        }
                    });
                })));
            }
            v
        });
        cx.emit(TabEvent::Menu { position, build, width: 220. });
    }

    fn setting_menu(&self, setting: usize, position: Point<Pixels>, cx: &mut Context<Self>) {
        let Some(s) = self.settings.get(setting).cloned() else { return };
        let weak = cx.entity().downgrade();
        let build: crate::menu::Builder = Rc::new(move |_| {
            let mut v = vec![Entry::Label(s.name.clone().into())];
            for choice in &s.choices {
                let (weak, setting, id) = (weak.clone(), s.id.clone(), choice.id.clone());
                let mut item = MenuItem::new(choice.name.clone()).checked(choice.id == s.current);
                if let Some(d) = &choice.detail {
                    item = item.detail(d.clone());
                }
                v.push(Entry::Item(item.on_click(move |_, cx| {
                    let _ = weak.update(cx, |c, cx| {
                        if let Some(s) = c.settings.iter_mut().find(|s| s.id == setting) {
                            s.current = id.clone();
                        }
                        c.command(Command::Set { setting: setting.clone(), choice: id.clone() });
                        cx.notify();
                    });
                })));
            }
            v
        });
        cx.emit(TabEvent::Menu { position, build, width: 300. });
    }
}

/// Where agents start. They're told to stay off the disk; an empty folder of
/// their own keeps them away from anything that matters if they don't.
fn agent_dir() -> std::path::PathBuf {
    let base = std::env::var("TABLES_HOME").map(std::path::PathBuf::from).unwrap_or_else(|_| {
        std::path::PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into())).join("Library/Application Support/Tables")
    });
    let dir = base.join("agent");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn describe(table: &str, d: &db::TableDetail) -> String {
    let mut out = format!("{table}\n\nColumns:\n");
    for c in &d.columns {
        let mut line = format!("- {} {}", c.name, c.data_type);
        if c.primary_key {
            line += " PRIMARY KEY";
        }
        if !c.nullable {
            line += " NOT NULL";
        }
        if c.unique {
            line += " UNIQUE";
        }
        if let Some(def) = &c.default {
            line += &format!(" DEFAULT {def}");
        }
        if let Some((t, col)) = &c.foreign {
            line += &format!(" → {t}.{col}");
        }
        if !c.enum_values.is_empty() {
            line += &format!(" (one of: {})", c.enum_values.join(", "));
        }
        if let Some(comment) = c.comment.as_ref().filter(|s| !s.is_empty()) {
            line += &format!(" -- {comment}");
        }
        out += &line;
        out.push('\n');
    }
    if !d.indexes.is_empty() {
        out += "\nIndexes:\n";
        for i in &d.indexes {
            let kind = if i.primary { "primary" } else if i.unique { "unique" } else { "index" };
            out += &format!("- {} ({kind}, {}): {}\n", i.name, i.method, i.columns.join(", "));
        }
    }
    if !d.referenced_by.is_empty() {
        out += "\nReferenced by:\n";
        for (t, c) in &d.referenced_by {
            out += &format!("- {t}.{c}\n");
        }
    }
    if !d.ddl.is_empty() {
        out += &format!("\nDDL:\n{}\n", d.ddl);
    }
    out
}

fn cell(v: &db::Value) -> String {
    let s = v.display().replace(['\n', '\r', '\t'], " ");
    if s.chars().count() > AGENT_CELL { format!("{}…", s.chars().take(AGENT_CELL).collect::<String>()) } else { s }
}

/// What the agent hears of a script's results, a one-line summary for the
/// card, and the last result set to show under it.
fn outcomes(done: &[(String, Outcome)], err: Option<&(String, String)>) -> (String, String, Option<(Page, usize)>) {
    let mut text = String::new();
    let mut summary = String::new();
    let mut page = None;
    for (stmt, o) in done {
        if done.len() > 1 {
            text += &format!("-- {}\n", crate::grid::ellipsize(&stmt.split_whitespace().collect::<Vec<_>>().join(" "), 120));
        }
        match o {
            Outcome::Rows(p) => {
                let n = p.rows.len();
                summary = format!("{} {}", fmt_int(n as i64), if n == 1 { "row" } else { "rows" });
                text += &p.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>().join(" | ");
                text.push('\n');
                for r in p.rows.iter().take(AGENT_ROWS) {
                    text += &r.iter().map(cell).collect::<Vec<_>>().join(" | ");
                    text.push('\n');
                }
                if n > AGENT_ROWS {
                    text += &format!("… {} more rows not shown ({n} in all)\n", n - AGENT_ROWS);
                } else {
                    text += &format!("({summary})\n");
                }
                let mut shown = p.clone();
                shown.rows.truncate(SHOWN_ROWS);
                page = Some((shown, n));
            }
            Outcome::Done { command, rows, .. } => {
                summary = match rows {
                    Some(n) => format!("{command} {}", fmt_int(*n as i64)),
                    None => command.clone(),
                };
                text += &format!("{summary}\n");
            }
        }
        text.push('\n');
    }
    if let Some((stmt, e)) = err {
        text += &format!("Error in `{}`: {e}\n", crate::grid::ellipsize(&stmt.split_whitespace().collect::<Vec<_>>().join(" "), 200));
        summary = "failed".into();
    }
    if done.len() > 1 && err.is_none() {
        summary = format!("{} statements", done.len());
    }
    (text.trim_end().to_string(), summary, page)
}

// ── drawing ──────────────────────────────────────────────────────────────

fn avatar(brand: Brand, size: f32) -> Div {
    let (bg, letter) = match brand {
        Brand::Claude => (0xd97757, "C"),
        Brand::Codex => (0x10a37f, "X"),
    };
    div()
        .flex_shrink_0()
        .size(px(size))
        .rounded(px(size * 0.28))
        .bg(rgb(bg))
        .flex()
        .items_center()
        .justify_center()
        .text_color(rgb(0xffffff))
        .text_size(px(size * 0.5))
        .font_weight(FontWeight::BOLD)
        .child(letter)
}

fn code_block(c: Palette, sql: &str) -> Div {
    div()
        .px(px(12.))
        .py(px(9.))
        .bg(rgb(c.panel))
        .font_family(mono())
        .text_size(px(scaled_mono(12.)))
        .text_color(rgb(c.code))
        .child(sql.trim().to_string())
}

fn picker(c: Palette, id: impl Into<ElementId>) -> Stateful<Div> {
    row()
        .id(id)
        .h(px(24.))
        .gap(px(6.))
        .px(px(7.))
        .rounded(px(6.))
        .text_size(px(scaled_ui(12.)))
        .text_color(rgb(c.muted))
        .hover(|s| s.bg(rgb(c.hover)).text_color(rgb(c.text)))
        .cursor_default()
}

impl ChatView {
    fn render_grid(&self, c: Palette, at: usize, page: &Page, total: usize) -> AnyElement {
        let widths: Vec<f32> = page
            .columns
            .iter()
            .enumerate()
            .map(|(i, col)| {
                let longest = page.rows.iter().map(|r| r.get(i).map(|v| v.display().chars().count()).unwrap_or(0)).max().unwrap_or(0).max(col.name.chars().count());
                (longest as f32 * 7.4 + 22.).clamp(60., 320.)
            })
            .collect();
        let right: Vec<bool> = page.columns.iter().map(|col| db::Kind::from_type(&col.type_name).right_aligned()).collect();
        let head = row().h(px(26.)).bg(rgb(c.chrome)).border_b_1().border_color(rgb(c.border)).children(page.columns.iter().enumerate().map(|(i, col)| {
            div().w(px(widths[i])).flex_shrink_0().px(px(10.)).truncate().text_color(rgb(c.muted)).font_weight(FontWeight::MEDIUM).when(right[i], |s| s.text_right()).child(col.name.clone())
        }));
        let body = page.rows.iter().enumerate().map(|(n, r)| {
            row().h(px(26.)).border_b_1().border_color(rgb(c.row_border)).when(n % 2 == 1, |s| s.bg(hx(c.hover).opacity(0.25))).children(r.iter().enumerate().map(|(i, v)| {
                let null = v.is_null();
                div()
                    .w(px(widths.get(i).copied().unwrap_or(100.)))
                    .flex_shrink_0()
                    .px(px(10.))
                    .truncate()
                    .when(right.get(i).copied().unwrap_or(false), |s| s.text_right())
                    .when(null, |s| s.text_color(rgb(c.quiet)).italic())
                    .child(v.display().replace('\n', " "))
            }))
        });
        let more = total.saturating_sub(page.rows.len());
        col()
            .child(
                div()
                    .id(("grid", at))
                    .max_h(px(300.))
                    .overflow_scroll()
                    .text_size(px(scaled_ui(12.5)))
                    .child(col().min_w_full().child(head).children(body)),
            )
            .when(more > 0, |s| s.child(row().px(px(10.)).h(px(24.)).text_size(px(scaled_ui(11.5))).text_color(rgb(c.quiet)).child(format!("Showing {} of {} rows", fmt_int(page.rows.len() as i64), fmt_int(total as i64)))))
            .into_any_element()
    }

    fn render_db(&self, c: Palette, at: usize, d: &DbItem, cx: &mut Context<Self>) -> AnyElement {
        let prod = self.production(cx);
        // A write waiting for a decision gets the approval card.
        if let (DbKind::Query(sql), DbState::Waiting | DbState::Confirming) = (&d.kind, &d.state) {
            let confirming = matches!(d.state, DbState::Confirming);
            let sql2 = sql.clone();
            return col()
                .mb(px(10.))
                .rounded(px(8.))
                .border_1()
                .border_color(hx(c.amber).opacity(0.5))
                .overflow_hidden()
                .child(
                    row()
                        .gap(px(8.))
                        .px(px(12.))
                        .py(px(8.))
                        .bg(rgb(c.amber_tint))
                        .text_color(rgb(c.amber))
                        .font_weight(FontWeight::MEDIUM)
                        .child(icon(Glyph::Warn, 14., c.amber))
                        .child(format!("{} wants to change data", self.agent_label()))
                        .child(div().flex_1())
                        .when(prod, |s| {
                            let (fg, bg) = env_color(c, Env::Production);
                            s.child(chip("PRODUCTION", fg, bg))
                        }),
                )
                .child(code_block(c, sql))
                .child(
                    row()
                        .gap(px(8.))
                        .px(px(12.))
                        .py(px(8.))
                        .border_t_1()
                        .border_color(rgb(c.border))
                        .child(button(c, ("open-sql", at), Some(Glyph::Sql), Some("Open in SQL tab"), Tone::Ghost).on_click(cx.listener(move |_, _, _, cx| cx.emit(TabEvent::OpenQuery(sql2.clone())))))
                        .child(div().flex_1())
                        .when(confirming, |s| s.child(text(12.).text_color(rgb(c.quiet)).child("Waiting for Touch ID…")))
                        .child(button(c, ("deny", at), None, Some("Deny"), Tone::Plain).on_click(cx.listener(move |v, _, _, cx| v.deny(at, cx))))
                        .child(
                            button(c, ("approve", at), Some(if prod { Glyph::Fingerprint } else { Glyph::Play }), Some("Run"), Tone::Primary)
                                .when(confirming, |s| s.opacity(0.6))
                                .on_click(cx.listener(move |v, _, _, cx| v.approve(at, cx))),
                        ),
                )
                .into_any_element();
        }
        let (name, arg) = match &d.kind {
            DbKind::List => ("list_tables", self.session.read(cx).schema.clone()),
            DbKind::Describe(t) => ("describe_table", t.clone()),
            DbKind::Query(sql) => ("run_query", crate::grid::ellipsize(&sql.split_whitespace().collect::<Vec<_>>().join(" "), 90)),
        };
        let (meta, mark): (String, Option<(Glyph, u32)>) = match &d.state {
            DbState::Running(t) => (format!("running {}", fmt_ms(t.elapsed())), None),
            DbState::Done { summary, elapsed, .. } if elapsed.is_zero() => (summary.clone(), Some((Glyph::Check, c.green))),
            DbState::Done { summary, elapsed, .. } => (format!("{summary} · {}", fmt_ms(*elapsed)), Some((Glyph::Check, c.green))),
            DbState::Failed(_) => ("failed".into(), Some((Glyph::Close, c.red))),
            DbState::Denied => ("denied".into(), Some((Glyph::Close, c.quiet))),
            _ => (String::new(), None),
        };
        let expandable = matches!(d.kind, DbKind::Query(_)) || matches!(d.state, DbState::Failed(_));
        let open = d.open && expandable;
        let header = row()
            .id(("db-head", at))
            .h(px(30.))
            .px(px(10.))
            .gap(px(8.))
            .text_size(px(scaled_ui(12.)))
            .text_color(rgb(c.muted))
            .when(expandable, |s| s.hover(|s| s.bg(rgb(c.hover))))
            .child(icon(if open { Glyph::Down } else { Glyph::Right }, 12., if expandable { c.quiet } else { c.background }))
            .child(div().font_family(mono()).text_size(px(scaled_mono(12.))).text_color(rgb(c.text)).child(name))
            .child(div().flex_1().min_w_0().truncate().font_family(mono()).text_size(px(scaled_mono(12.))).text_color(rgb(c.quiet)).child(arg))
            .child(div().flex_shrink_0().text_color(rgb(c.quiet)).child(meta))
            .when_some(mark, |s, (g, col)| s.child(icon(g, 12., col)))
            .when(expandable, |s| {
                s.on_click(cx.listener(move |v, _, _, cx| {
                    if let Some(Item::Db(d)) = v.items.get_mut(at) {
                        d.open = !d.open;
                    }
                    cx.notify();
                }))
            });
        let mut card = col().mb(px(8.)).rounded(px(8.)).border_1().border_color(rgb(c.border)).bg(rgb(c.background)).overflow_hidden().child(header);
        if open {
            let body = col().border_t_1().border_color(rgb(c.border));
            let body = match (&d.kind, &d.state) {
                (DbKind::Query(sql), state) => {
                    let sql2 = sql.clone();
                    let sql3 = sql.clone();
                    let mut b = body.child(code_block(c, sql));
                    match state {
                        DbState::Done { page: Some((p, total)), .. } if !p.columns.is_empty() => b = b.child(div().border_t_1().border_color(rgb(c.border)).child(self.render_grid(c, at, p, *total))),
                        DbState::Failed(e) => b = b.child(div().px(px(12.)).py(px(8.)).border_t_1().border_color(rgb(c.border)).text_color(rgb(c.red)).text_size(px(scaled_ui(12.))).child(e.clone())),
                        DbState::Denied => b = b.child(div().px(px(12.)).py(px(8.)).border_t_1().border_color(rgb(c.border)).text_color(rgb(c.quiet)).text_size(px(scaled_ui(12.))).child("You denied this; nothing changed.")),
                        _ => {}
                    }
                    b.child(
                        row()
                            .gap(px(6.))
                            .px(px(6.))
                            .py(px(5.))
                            .border_t_1()
                            .border_color(rgb(c.border))
                            .child(div().flex_1())
                            .child(button(c, ("open", at), Some(Glyph::Sql), Some("Open in SQL tab"), Tone::Ghost).on_click(cx.listener(move |_, _, _, cx| cx.emit(TabEvent::OpenQuery(sql2.clone())))))
                            .child(button(c, ("copy", at), Some(Glyph::Copy), Some("Copy SQL"), Tone::Ghost).on_click(cx.listener(move |_, _, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(sql3.clone()));
                                cx.emit(TabEvent::Toast("Copied SQL".into()));
                            }))),
                    )
                }
                (_, DbState::Failed(e)) => body.child(div().px(px(12.)).py(px(8.)).text_color(rgb(c.red)).text_size(px(scaled_ui(12.))).child(e.clone())),
                _ => body,
            };
            card = card.child(body);
        }
        card.into_any_element()
    }

    fn render_item(&self, c: Palette, at: usize, item: &Item, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        match item {
            Item::User(t) => row()
                .w_full()
                .justify_end()
                .my(px(10.))
                .child(div().max_w(px(560.)).px(px(12.)).py(px(8.)).rounded(px(10.)).bg(rgb(c.panel)).border_1().border_color(rgb(c.border)).child(t.clone()))
                .into_any_element(),
            Item::Agent(t) => div()
                .mb(px(8.))
                .child(TextView::markdown(("agent-text", at), t.clone(), window, cx).selectable(true))
                .into_any_element(),
            Item::Db(d) => self.render_db(c, at, d, cx),
            Item::Tool { title, status, output, open, .. } => {
                let mark = match status {
                    Status::Done => Some((Glyph::Check, c.green)),
                    Status::Failed => Some((Glyph::Close, c.red)),
                    _ => None,
                };
                let has_output = !output.trim().is_empty();
                let open = *open && has_output;
                col()
                    .mb(px(8.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(rgb(c.border))
                    .overflow_hidden()
                    .child(
                        row()
                            .id(("tool", at))
                            .h(px(30.))
                            .px(px(10.))
                            .gap(px(8.))
                            .text_size(px(scaled_ui(12.)))
                            .text_color(rgb(c.muted))
                            .when(has_output, |s| s.hover(|s| s.bg(rgb(c.hover))))
                            .child(icon(Glyph::Terminal, 12., c.quiet))
                            .child(div().flex_1().min_w_0().truncate().child(title.clone()))
                            .when(matches!(status, Status::Pending | Status::Running), |s| s.child(text(11.5).text_color(rgb(c.quiet)).child("running")))
                            .when_some(mark, |s, (g, col)| s.child(icon(g, 12., col)))
                            .on_click(cx.listener(move |v, _, _, cx| {
                                if let Some(Item::Tool { open, .. }) = v.items.get_mut(at) {
                                    *open = !*open;
                                }
                                cx.notify();
                            })),
                    )
                    .when(open, |s| s.child(div().border_t_1().border_color(rgb(c.border)).child(code_block(c, &crate::grid::ellipsize(output, 4000)))))
                    .into_any_element()
            }
            Item::Permission { title, answers, picked, .. } => {
                let decided = picked.is_some();
                col()
                    .mb(px(10.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(if decided { rgb(c.border).into() } else { hx(c.amber).opacity(0.5) })
                    .overflow_hidden()
                    .child(
                        row()
                            .gap(px(8.))
                            .px(px(12.))
                            .py(px(8.))
                            .when(!decided, |s| s.bg(rgb(c.amber_tint)).text_color(rgb(c.amber)))
                            .when(decided, |s| s.text_color(rgb(c.muted)))
                            .child(icon(Glyph::Shield, 14., if decided { c.quiet } else { c.amber }))
                            .child(div().flex_1().min_w_0().child(title.clone())),
                    )
                    .when(!decided, |s| {
                        s.child(
                            row()
                                .gap(px(8.))
                                .px(px(12.))
                                .py(px(8.))
                                .border_t_1()
                                .border_color(rgb(c.border))
                                .child(div().flex_1())
                                .child(button(c, ("perm-deny", at), None, Some("Deny"), Tone::Plain).on_click(cx.listener(move |v, _, _, cx| v.answer_permission(at, None, cx))))
                                .children(answers.iter().enumerate().filter(|(_, a)| a.allow).map(|(i, a)| {
                                    let id = a.id.clone();
                                    button(c, ElementId::NamedInteger(format!("perm-{at}").into(), i as u64), None, Some(&a.name), if i == 0 { Tone::Primary } else { Tone::Plain })
                                        .on_click(cx.listener(move |v, _, _, cx| v.answer_permission(at, Some(id.clone()), cx)))
                                })),
                        )
                    })
                    .into_any_element()
            }
            Item::Notice { text: t, error } => row()
                .gap(px(8.))
                .mb(px(10.))
                .px(px(12.))
                .py(px(8.))
                .rounded(px(8.))
                .bg(rgb(if *error { c.red_tint } else { c.panel }))
                .text_color(rgb(if *error { c.red } else { c.muted }))
                .text_size(px(scaled_ui(12.5)))
                .child(icon(Glyph::Warn, 14., if *error { c.red } else { c.muted }))
                .child(div().flex_1().min_w_0().child(t.clone()))
                .into_any_element(),
        }
    }

    fn render_composer(&self, c: Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let brand = self.agent.brand();
        let locked = self.live.is_some();
        let settings = self.settings.iter().enumerate().filter(|(_, s)| matches!(s.role, Role::Model | Role::Effort)).map(|(i, s)| {
            picker(c, ("setting", i))
                .child(s.current_name().to_string())
                .child(icon(Glyph::Down, 12., c.quiet))
                .on_mouse_down(MouseButton::Left, cx.listener(move |v, e: &MouseDownEvent, _, cx| v.setting_menu(i, e.position, cx)))
        });
        col()
            .rounded(px(10.))
            .border_1()
            .border_color(rgb(c.border))
            .bg(rgb(c.panel))
            .child(div().px(px(4.)).pt(px(4.)).child(Input::new(&self.composer).appearance(false)))
            .child(
                row()
                    .gap(px(4.))
                    .px(px(6.))
                    .pb(px(6.))
                    .child(
                        picker(c, "agent")
                            .child(avatar(brand, 15.))
                            .child(self.agent_label())
                            .when(!locked, |s| s.child(icon(Glyph::Down, 12., c.quiet)))
                            .when(!locked, |s| s.on_mouse_down(MouseButton::Left, cx.listener(|v, e: &MouseDownEvent, _, cx| v.agent_menu(e.position, cx)))),
                    )
                    .children(settings)
                    .child(picker(c, "writes").text_color(rgb(c.amber)).child(icon(Glyph::Shield, 12., c.amber)).child("Writes ask first"))
                    .child(div().flex_1())
                    .child(if self.working {
                        div()
                            .id("stop")
                            .size(px(28.))
                            .rounded(px(7.))
                            .bg(rgb(c.text))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(icon(Glyph::Stop, 12., c.background))
                            .on_click(cx.listener(|v, _, _, cx| v.stop(cx)))
                    } else {
                        div()
                            .id("send")
                            .size(px(28.))
                            .rounded(px(7.))
                            .bg(rgb(c.blue))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(icon(Glyph::Up, 14., c.primary_text))
                            .on_click(cx.listener(|v, _, window, cx| v.send(window, cx)))
                    }),
            )
    }

    fn render_empty(&self, c: Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let name = self.session.read(cx).config.name.clone();
        let suggestions = ["Which tables are the biggest?", "Which tables have no primary key?", "Summarize what this database stores", "Find duplicate rows in a table"];
        div().flex_1().flex().items_center().justify_center().child(
            col()
                .w(px(560.))
                .items_center()
                .child(div().size(px(40.)).rounded(px(10.)).bg(hx(c.purple).opacity(0.14)).flex().items_center().justify_center().child(icon(Glyph::Spark, 18., c.purple)))
                .child(text(17.).mt(px(12.)).mb(px(4.)).font_weight(FontWeight::SEMIBOLD).child(format!("Ask {name}")))
                .child(div().mb(px(18.)).text_color(rgb(c.muted)).text_center().child("The agent can look at tables and run read queries on this connection. Writes always ask first."))
                .child(div().w_full().child(self.render_composer(c, cx)))
                .child(div().w_full().mt(px(12.)).flex().flex_wrap().gap(px(8.)).children(suggestions.iter().enumerate().map(|(i, s)| {
                    let s = s.to_string();
                    div()
                        .id(("suggest", i))
                        .w(relative(0.485))
                        .px(px(10.))
                        .py(px(8.))
                        .rounded(px(8.))
                        .border_1()
                        .border_color(rgb(c.border))
                        .text_color(rgb(c.muted))
                        .text_size(px(scaled_ui(12.5)))
                        .hover(|st| st.bg(rgb(c.hover)).text_color(rgb(c.text)))
                        .child(s.clone())
                        .on_click(cx.listener(move |v, _, window, cx| {
                            v.composer.update(cx, |st, cx| st.set_value(s.clone(), window, cx));
                            v.send(window, cx);
                        }))
                }))),
        )
    }
}

impl Render for ChatView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let c = palette(cx);
        let root = col()
            .id("chat")
            .key_context("ChatView")
            .track_focus(&self.focus)
            .size_full()
            .on_action(cx.listener(|v, _: &SendMessage, window, cx| v.send(window, cx)))
            .on_action(cx.listener(|v, _: &StopTurn, _, cx| v.stop(cx)));
        if self.items.is_empty() {
            return root.child(self.render_empty(c, cx));
        }
        let items: Vec<AnyElement> = self.items.iter().enumerate().map(|(i, item)| self.render_item(c, i, item, window, cx)).collect();
        let brand = self.agent.brand();
        let waiting = self.working && !self.items.iter().any(|i| matches!(i, Item::Db(DbItem { state: DbState::Waiting, .. }) | Item::Permission { picked: None, .. }));
        root.child(
            div().id("thread").flex_1().min_h_0().overflow_y_scroll().track_scroll(&self.scroll).child(
                col()
                    .w_full()
                    .max_w(px(820.))
                    .mx_auto()
                    .px(px(28.))
                    .pt(px(18.))
                    .pb(px(12.))
                    .child(row().gap(px(7.)).mb(px(4.)).text_size(px(scaled_ui(12.))).text_color(rgb(c.muted)).child(avatar(brand, 18.)).child(self.agent_label()))
                    .children(items)
                    .when(waiting, |s| {
                        s.child(
                            row()
                                .gap(px(8.))
                                .my(px(4.))
                                .text_size(px(scaled_ui(12.)))
                                .text_color(rgb(c.quiet))
                                .child(dot(c.purple, 6.))
                                .child(if self.thinking { "Thinking…" } else if self.agent_name.is_none() { "Starting the agent…" } else { "Working…" }),
                        )
                    }),
            ),
        )
        .child(div().flex_shrink_0().w_full().max_w(px(820.)).mx_auto().px(px(28.)).pt(px(6.)).pb(px(14.)).child(self.render_composer(c, cx)))
    }
}

#[cfg(test)]
mod tests {
    use super::{Outcome, Page, SHOWN_ROWS, outcomes};
    use crate::db::{ResultColumn, Value};
    use std::time::Duration;

    #[test]
    fn results_reach_the_agent_cut_to_size() {
        let page = Page {
            columns: vec![ResultColumn { name: "id".into(), type_name: "int".into() }, ResultColumn { name: "note".into(), type_name: "text".into() }],
            rows: (0..250).map(|i| vec![Value::Int(i), Value::Text("a\nb".into())]).collect(),
            elapsed: Duration::ZERO,
        };
        let (text, summary, shown) = outcomes(&[("select".into(), Outcome::Rows(page))], None);
        assert_eq!(summary, "250 rows");
        assert!(text.starts_with("id | note\n0 | a b\n"));
        assert!(text.contains("50 more rows not shown"));
        let (shown, total) = shown.unwrap();
        assert_eq!((shown.rows.len(), total), (SHOWN_ROWS, 250));
    }

    #[test]
    fn writes_and_errors_are_summed_up() {
        let done = vec![("update t set x = 1".into(), Outcome::Done { command: "UPDATE".into(), rows: Some(14), elapsed: Duration::ZERO })];
        let (text, summary, _) = outcomes(&done, None);
        assert_eq!((text.as_str(), summary.as_str()), ("UPDATE 14", "UPDATE 14"));
        let (text, summary, _) = outcomes(&[], Some(&("selec 1".into(), "syntax error".into())));
        assert!(text.contains("syntax error") && summary == "failed");
    }
}
