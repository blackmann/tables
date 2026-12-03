//! The database tools a chat tab's agent calls: `list_tables`,
//! `describe_table` and `run_query`. The agent starts this binary again as a
//! stdio MCP server (`tables --db-tool <socket> <chat>`); each call is passed to
//! the running app over a Unix socket and answered there, against the chat
//! tab's own connection. A write waits until the user approves or denies it.
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    sync::OnceLock,
};

/// The flag that starts the binary as the tool server instead of the app.
pub const FLAG: &str = "--db-tool";
/// The MCP server's name, as the agent sees it (Claude names the tools `mcp__tables__…`).
pub const SERVER: &str = "tables";
pub const TOOLS: [&str; 3] = ["list_tables", "describe_table", "run_query"];

/// What the agent asks of the chat tab's connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "call", rename_all = "snake_case")]
pub enum Call {
    ListTables,
    DescribeTable { table: String },
    RunQuery { sql: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub chat: u64,
    #[serde(flatten)]
    pub call: Call,
}

/// The app's answer: text for the agent, and whether it's an error.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
    pub text: String,
    pub error: bool,
}

impl Reply {
    pub fn ok(text: impl Into<String>) -> Self {
        Self { text: text.into(), error: false }
    }
    pub fn error(text: impl Into<String>) -> Self {
        Self { text: text.into(), error: true }
    }
}

/// Where the app answers a call.
pub type Answer = std::sync::mpsc::Sender<Reply>;

static SOCKET: OnceLock<PathBuf> = OnceLock::new();

/// Where the app listens, once it does.
pub fn socket() -> Option<&'static Path> {
    SOCKET.get().map(PathBuf::as_path)
}

/// Listen for calls; each arrives on `send` with somewhere to answer. Calls
/// get a thread each, since a write can wait on the user for a long time.
pub fn listen(send: impl Fn(Request, Answer) + Send + Sync + 'static) -> std::io::Result<()> {
    let path = std::env::temp_dir().join(format!("tables-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    let _ = SOCKET.set(path);
    let send = std::sync::Arc::new(send);
    std::thread::Builder::new().name("db-tool".into()).spawn(move || {
        for stream in listener.incoming().flatten() {
            let send = send.clone();
            let _ = std::thread::Builder::new().name("db-tool-call".into()).spawn(move || answer(&stream, &*send));
        }
    })?;
    Ok(())
}

fn answer(stream: &UnixStream, send: &dyn Fn(Request, Answer)) {
    let mut line = String::new();
    if BufReader::new(stream).read_line(&mut line).is_err() {
        return;
    }
    let reply = match serde_json::from_str::<Request>(&line) {
        Ok(request) => {
            let (tx, rx) = std::sync::mpsc::channel();
            send(request, tx);
            // Dropped unanswered means the tab closed or the turn was cancelled.
            rx.recv().unwrap_or_else(|_| Reply::error("The chat stopped before this finished."))
        }
        Err(e) => Reply::error(format!("Bad request: {e}")),
    };
    let mut stream = stream;
    let _ = stream.write_all((serde_json::to_string(&reply).unwrap_or_default() + "\n").as_bytes());
}

/// Remove the socket as the app quits.
pub fn cleanup() {
    if let Some(path) = socket() {
        let _ = std::fs::remove_file(path);
    }
}

/// The arguments the agent starts the tool server with.
pub fn args(socket: &Path, chat: u64) -> Vec<String> {
    vec![FLAG.to_owned(), socket.to_string_lossy().into_owned(), chat.to_string()]
}

fn exchange(socket: &Path, request: &Request) -> Reply {
    let go = || -> Result<Reply, String> {
        let mut stream = UnixStream::connect(socket).map_err(|e| format!("Tables isn't listening: {e}"))?;
        let mut line = serde_json::to_string(request).map_err(|e| e.to_string())?;
        line.push('\n');
        stream.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
        let mut reply = String::new();
        BufReader::new(&stream).read_line(&mut reply).map_err(|e| e.to_string())?;
        serde_json::from_str(&reply).map_err(|_| format!("Tables answered oddly: {}", reply.trim()))
    };
    go().unwrap_or_else(Reply::error)
}

fn describe() -> Vec<Value> {
    let tool = |name: &str, description: &str, properties: Value, required: &[&str]| {
        json!({"name": name, "description": description, "inputSchema": {"type": "object", "properties": properties, "required": required}})
    };
    vec![
        tool(
            "list_tables",
            "List the tables and views in the open database's current schema, with each one's columns and types. \
             Start here to learn the schema.",
            json!({}),
            &[],
        ),
        tool(
            "describe_table",
            "Describe one table or view in full: columns (type, nullability, default, primary key, foreign keys), \
             indexes, the tables that reference it, and its DDL.",
            json!({"table": {"type": "string", "description": "The table's name, as list_tables gives it."}}),
            &["table"],
        ),
        tool(
            "run_query",
            "Run SQL against the open database and get the results back. The user sees every query and its results \
             in the chat. Read statements (SELECT, WITH, VALUES) run at once. Anything that writes (INSERT, UPDATE, \
             DELETE, DDL) waits for the user to approve it, and is refused if they deny it, so explain the change \
             before asking. Results are cut to the first 200 rows; aggregate or add LIMIT for big tables.",
            json!({"sql": {"type": "string", "description": "One or more statements, separated by semicolons, in the database's own dialect."}}),
            &["sql"],
        ),
    ]
}

fn call(name: &str, args: &Value) -> Result<Call, String> {
    let text = |key: &str| args[key].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    match name {
        "list_tables" => Ok(Call::ListTables),
        "describe_table" => text("table").map(|table| Call::DescribeTable { table }).ok_or_else(|| "`table` is required.".into()),
        "run_query" => text("sql").map(|sql| Call::RunQuery { sql }).ok_or_else(|| "`sql` is required.".into()),
        _ => Err(format!("Unknown tool {name}.")),
    }
}

/// Answer one JSON-RPC message; `None` for notifications.
fn handle(message: &Value, socket: &Path, chat: u64) -> Option<Value> {
    let id = message.get("id")?.clone();
    let method = message["method"].as_str().unwrap_or_default();
    let result = match method {
        "initialize" => json!({
            "protocolVersion": message["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": SERVER, "version": env!("CARGO_PKG_VERSION")},
        }),
        "ping" => json!({}),
        "tools/list" => json!({"tools": describe()}),
        "tools/call" => {
            let name = message["params"]["name"].as_str().unwrap_or_default();
            let reply = match call(name, &message["params"]["arguments"]) {
                Ok(call) => exchange(socket, &Request { chat, call }),
                Err(why) => Reply::error(why),
            };
            json!({"content": [{"type": "text", "text": reply.text}], "isError": reply.error})
        }
        _ => return Some(json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("Unknown method {method}")}})),
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

/// Run as the tool server: `FLAG socket chat`, MCP over stdio.
pub fn serve(args: &[String]) {
    let (Some(socket), Some(chat)) = (args.first(), args.get(1).and_then(|t| t.parse().ok())) else {
        eprintln!("usage: tables {FLAG} <socket> <chat>");
        std::process::exit(2);
    };
    let mut out = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let Ok(message) = serde_json::from_str::<Value>(&line) else { continue };
        if let Some(reply) = handle(&message, Path::new(socket), chat) {
            let _ = writeln!(out, "{reply}");
            let _ = out.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_its_tools_and_checks_arguments() {
        let socket = Path::new("/nonexistent");
        let list = handle(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}), socket, 1).unwrap();
        let names: Vec<&str> = list["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, TOOLS);
        let bad = handle(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "run_query", "arguments": {}}}), socket, 1).unwrap();
        assert_eq!(bad["result"]["isError"], true);
        assert!(handle(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}), socket, 1).is_none());
    }

    #[test]
    fn calls_reach_the_app_and_come_back() {
        listen(|request, answer| {
            let text = match request.call {
                Call::RunQuery { sql } => format!("chat {} ran {sql}", request.chat),
                other => format!("{other:?}"),
            };
            let _ = answer.send(Reply::ok(text));
        })
        .unwrap();
        let call = json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "run_query", "arguments": {"sql": "select 1"}}});
        let reply = handle(&call, socket().unwrap(), 7).unwrap();
        assert_eq!(reply["result"]["content"][0]["text"], "chat 7 ran select 1");
        assert_eq!(reply["result"]["isError"], false);
    }
}
