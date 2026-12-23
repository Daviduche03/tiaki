//! `agentd mcp serve`: the OS capability surface as an MCP server.
//!
//! This is the replacement for the invented `tiaki-abi/1` wire protocol. An
//! agent speaks ACP to the OS and the OS hands it MCP servers; this is that
//! server. Every tool here is a real capability — files, terminal, the UI
//! tree — not a permission dialog. Safety is the sandbox plus the fact that
//! every call is recorded as a reversible transaction, not a leash.
//!
//! Protocol: MCP over stdio, newline-delimited JSON-RPC 2.0. Only JSON-RPC
//! goes to stdout; diagnostics go to stderr.
//!
//! Tools:
//!   ui.observe      read the current app tree
//!   ui.act          act on a node (toggle / invoke / set-text / select / ...)
//!   fs.list         list a directory
//!   fs.read         read a file
//!   fs.write        write a file (previous content backed up)
//!   terminal.exec   run a command and capture its output
//!
//! Access: full by default. In guarded mode the destructive tools refuse with
//! an explicit error instead of pretending to ask a human who is not there.

use std::collections::BTreeMap;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use agentic_core_log::{Impact, Status, Summary};
use agentic_json::Json;
use agentic_runtime_abi::{ActionKind, AppAction, AppBackend, SimulatedApp};
use agentic_sandbox::{exec_isolated, plan_shell, SandboxProfile, ShellRequest};
use agentic_transaction::{
    create_snapshot, diff_snapshot, rollback_snapshot, AccessMode, FsSnapshot, SandboxClass,
};

use crate::{now_nanos, Global, Ledger};

const PROTOCOL_VERSION: &str = "2025-06-18";
const SERVER_NAME: &str = "tiaki";
const MAX_READ: usize = 1 << 20;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

pub(crate) fn serve(
    home: &Path,
    global: &Global,
    engine: &mut Ledger,
) -> Result<(), Box<dyn std::error::Error>> {
    let workspace = std::env::var("TIAKI_WORKSPACE")
        .ok()
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join("workspace"));
    std::fs::create_dir_all(&workspace)?;
    let env_mode = std::env::var("TIAKI_MODE")
        .ok()
        .and_then(|value| AccessMode::parse(&value));
    let mode = if global.mode_explicit {
        global.mode
    } else if let Some(mode) = env_mode {
        // Set by `agentd agent` so the agent's tool server inherits the mode.
        mode
    } else {
        // An agent is not a prisoner. Full access unless a human says guarded.
        AccessMode::Full
    };

    let mut server = Server {
        global,
        engine,
        app: SimulatedApp::checkout(),
        workspace,
        home: home.to_path_buf(),
        mode,
        session: None,
    };

    eprintln!(
        "[agentd mcp] serving {} as {} in {:?} mode",
        SERVER_NAME,
        global.principal,
        mode.as_str()
    );

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();
    for line in stdin.lock().lines() {
        let line = match line {
            Ok(line) => line,
            Err(_) => break,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let response = match agentic_json::parse(trimmed) {
            Ok(request) => server.handle(&request),
            Err(error) => Some(error_reply(
                Json::Null,
                -32700,
                &format!("parse error: {error}"),
            )),
        };
        if let Some(response) = response {
            writeln!(out, "{}", response.render())?;
            out.flush()?;
        }
    }
    Ok(())
}

struct ActiveSession {
    id: String,
    intent: String,
    snapshot: FsSnapshot,
    steps: Vec<String>,
}

struct Server<'a> {
    global: &'a Global,
    engine: &'a mut Ledger,
    app: SimulatedApp,
    workspace: PathBuf,
    home: PathBuf,
    mode: AccessMode,
    session: Option<ActiveSession>,
}

impl Server<'_> {
    fn handle(&mut self, request: &Json) -> Option<Json> {
        let request_object = request.as_object()?;
        let id = request_object.get("id").cloned();
        let method = request_object.get("method").and_then(Json::as_str)?;
        let params = request_object.get("params").cloned().unwrap_or(Json::Null);

        // Notifications have no id and take no reply.
        let id = id?;
        let result = match method {
            "initialize" => Some(self.initialize(&params)),
            "ping" => Some(Json::Object(BTreeMap::new())),
            "tools/list" => Some(self.tools_list()),
            "tools/call" => Some(self.tools_call(&params)),
            "resources/list" => Some(object(vec![("resources", Json::Array(vec![]))])),
            "prompts/list" => Some(object(vec![("prompts", Json::Array(vec![]))])),
            other => {
                return Some(error_reply(
                    id,
                    -32601,
                    &format!("method '{other}' is not supported"),
                ))
            }
        };
        result.map(|result| ok_reply(id, result))
    }

    fn initialize(&self, params: &Json) -> Json {
        // Echo the client's version when it names one: ACP agents negotiate
        // across several MCP revisions and this server is version-agnostic.
        let version = params
            .as_object()
            .and_then(|object| object.get("protocolVersion"))
            .and_then(Json::as_str)
            .unwrap_or(PROTOCOL_VERSION)
            .to_string();
        object(vec![
            ("protocolVersion", Json::String(version)),
            (
                "capabilities",
                object(vec![(
                    "tools",
                    object(vec![("listChanged", Json::Bool(false))]),
                )]),
            ),
            (
                "serverInfo",
                object(vec![
                    ("name", Json::String(SERVER_NAME.into())),
                    ("version", Json::String(env!("CARGO_PKG_VERSION").into())),
                ]),
            ),
        ])
    }

    fn tools_list(&self) -> Json {
        object(vec![("tools", Json::Array(self.tools()))])
    }

    fn tools(&self) -> Vec<Json> {
        vec![
            tool(
                "ui.observe",
                "Read the current application UI tree. Returns named nodes with \
                 role, label, value, enabled state, allowed actions, and risk.",
                schema(vec![], vec![]),
            ),
            tool(
                "ui.act",
                "Act on a UI node by id. The node must declare the action. \
                 Example: node 'gift', action 'toggle'.",
                schema(
                    vec![
                        ("node", string_schema("The node id to act on.")),
                        (
                            "action",
                            enum_schema(
                                "The action to perform.",
                                &["invoke", "toggle", "set-text", "select", "focus", "scroll"],
                            ),
                        ),
                        ("value", string_schema("Value for set-text/select.")),
                    ],
                    vec!["node", "action"],
                ),
            ),
            tool(
                "fs.list",
                "List a directory. Relative paths resolve under the agent workspace.",
                schema(
                    vec![("path", string_schema("Directory path. Defaults to '.'."))],
                    vec![],
                ),
            ),
            tool(
                "fs.read",
                "Read a UTF-8 file (up to 1 MiB). Relative paths resolve under the \
                 agent workspace.",
                schema(vec![("path", string_schema("File path."))], vec!["path"]),
            ),
            tool(
                "fs.write",
                "Write a file, creating parent directories. The previous content is \
                 backed up so the write can be reverted.",
                schema(
                    vec![
                        ("path", string_schema("File path.")),
                        ("content", string_schema("Full new contents.")),
                    ],
                    vec!["path", "content"],
                ),
            ),
            tool(
                "terminal.exec",
                "Run a shell command in the workspace inside a Linux kernel sandbox \
                 (namespaces + seccomp-BPF + Landlock) and return exit code, stdout, \
                 and stderr.",
                schema(
                    vec![
                        ("command", string_schema("Command line, run with sh -c.")),
                        (
                            "profile",
                            enum_schema(
                                "Sandbox profile. Defaults to user-write.",
                                &["inspect", "user-write", "system-write"],
                            ),
                        ),
                        (
                            "timeout_ms",
                            number_schema("Timeout in milliseconds. Default 120000."),
                        ),
                    ],
                    vec!["command"],
                ),
            ),
            tool(
                "session.begin",
                "Start a transaction session by snapshotting the workspace. All \
                 subsequent fs.write and terminal.exec calls are grouped under this \
                 session so they can be committed or undone together.",
                schema(
                    vec![(
                        "intent",
                        string_schema("Plain-English goal for this session."),
                    )],
                    vec![],
                ),
            ),
            tool(
                "session.commit",
                "Commit the active session, computing the combined SHA-256 diff across \
                 all changes and recording one summary entry on the ledger.",
                schema(vec![], vec![]),
            ),
            tool(
                "session.revert",
                "Undo every change made during the active session by atomically \
                 restoring the workspace back to its pre-session snapshot.",
                schema(vec![], vec![]),
            ),
        ]
    }

    fn tools_call(&mut self, params: &Json) -> Json {
        let object = params.as_object();
        let name = object
            .and_then(|object| object.get("name"))
            .and_then(Json::as_str)
            .unwrap_or("");
        let arguments = object
            .and_then(|object| object.get("arguments"))
            .cloned()
            .unwrap_or(Json::Null);
        match name {
            "ui.observe" => self.ui_observe(),
            "ui.act" => self.ui_act(&arguments),
            "fs.list" => self.fs_list(&arguments),
            "fs.read" => self.fs_read(&arguments),
            "fs.write" => self.fs_write(&arguments),
            "terminal.exec" => self.terminal_exec(&arguments),
            "session.begin" => self.session_begin(&arguments),
            "session.commit" => self.session_commit(),
            "session.revert" => self.session_revert(),
            other => text_error(format!("unknown tool '{other}'")),
        }
    }

    fn ui_observe(&mut self) -> Json {
        let tree = self.app.tree();
        self.record(
            "ui.observe",
            format!("Read the '{}' UI tree.", tree.app),
            SandboxClass::Inspect,
            Status::Committed,
        );
        text_ok(tree.to_json().render())
    }

    fn ui_act(&mut self, arguments: &Json) -> Json {
        if self.mode == AccessMode::ReadOnly {
            return text_error("ui.act is refused in read-only mode".to_string());
        }
        let node = string_arg(arguments, "node");
        let action_name = string_arg(arguments, "action");
        let value = string_arg(arguments, "value");
        let Some(node) = node else {
            return text_error("ui.act needs 'node'".to_string());
        };
        let Some(action_name) = action_name else {
            return text_error("ui.act needs 'action'".to_string());
        };
        let Some(kind) = ActionKind::parse(&action_name) else {
            return text_error(format!("unknown action '{action_name}'"));
        };

        let tree = self.app.tree();
        let Some(target) = tree.find(&node).cloned() else {
            return text_error(format!("no node '{node}'"));
        };
        if !target.enabled {
            return text_error(format!("node '{node}' is disabled"));
        }
        if !target.actions.contains(&kind) {
            return text_error(format!(
                "node '{node}' does not support '{action_name}' (allowed: {})",
                target
                    .actions
                    .iter()
                    .map(|action| action.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }

        let action = AppAction {
            node: node.clone(),
            kind,
            value: value.clone(),
        };
        match self.app.act(&action) {
            Ok(message) => {
                self.record(
                    "ui.act",
                    format!("{} on '{}': {}", action_name, node, message),
                    SandboxClass::UserWrite,
                    Status::Committed,
                );
                text_ok(format!("{node}: {message}"))
            }
            Err(error) => {
                self.record(
                    "ui.act",
                    format!("{} on '{}' failed: {}", action_name, node, error),
                    SandboxClass::UserWrite,
                    Status::Failed,
                );
                text_error(error.to_string())
            }
        }
    }

    fn fs_list(&mut self, arguments: &Json) -> Json {
        let path = self.resolve(string_arg(arguments, "path").unwrap_or_else(|| ".".into()));
        let entries = match std::fs::read_dir(&path) {
            Ok(entries) => entries,
            Err(error) => return text_error(format!("cannot list {}: {error}", path.display())),
        };
        let mut lines = Vec::new();
        for entry in entries.flatten() {
            let kind = entry
                .file_type()
                .map(|kind| {
                    if kind.is_dir() {
                        "dir"
                    } else if kind.is_symlink() {
                        "link"
                    } else {
                        "file"
                    }
                })
                .unwrap_or("?");
            let size = entry.metadata().map(|meta| meta.len()).unwrap_or(0);
            lines.push(format!(
                "{kind}\t{size}\t{}",
                entry.file_name().to_string_lossy()
            ));
        }
        lines.sort();
        self.record(
            "fs.list",
            format!("Listed {} ({} entries).", path.display(), lines.len()),
            SandboxClass::Inspect,
            Status::Committed,
        );
        text_ok(lines.join("\n"))
    }

    fn fs_read(&mut self, arguments: &Json) -> Json {
        let Some(raw) = string_arg(arguments, "path") else {
            return text_error("fs.read needs 'path'".to_string());
        };
        let path = self.resolve(raw);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) => return text_error(format!("cannot read {}: {error}", path.display())),
        };
        let truncated = bytes.len() > MAX_READ;
        let slice = &bytes[..bytes.len().min(MAX_READ)];
        self.record(
            "fs.read",
            format!(
                "Read {} ({} bytes{}).",
                path.display(),
                bytes.len(),
                if truncated { ", truncated" } else { "" }
            ),
            SandboxClass::Inspect,
            Status::Committed,
        );
        let mut text = String::from_utf8_lossy(slice).to_string();
        if truncated {
            text.push_str("\n[truncated]");
        }
        text_ok(text)
    }

    fn fs_write(&mut self, arguments: &Json) -> Json {
        if let Err(error) = self.require_full("fs.write") {
            return text_error(error);
        }
        let Some(raw) = string_arg(arguments, "path") else {
            return text_error("fs.write needs 'path'".to_string());
        };
        let Some(content) = string_arg(arguments, "content") else {
            return text_error("fs.write needs 'content'".to_string());
        };
        let path = self.resolve(raw);
        if let Some(parent) = path.parent() {
            if let Err(error) = std::fs::create_dir_all(parent) {
                return text_error(format!("cannot create {}: {error}", parent.display()));
            }
        }
        let txid = format!("mcp_{:x}", now_nanos());
        let backup = if path.exists() {
            let backup_dir = self.home.join("backups").join(&txid);
            let escaped = path.to_string_lossy().replace('/', "_");
            if let Err(error) = std::fs::create_dir_all(&backup_dir) {
                return text_error(format!("cannot create backup dir: {error}"));
            }
            let backup = backup_dir.join(escaped);
            if let Err(error) = std::fs::copy(&path, &backup) {
                return text_error(format!("cannot back up {}: {error}", path.display()));
            }
            Some(backup)
        } else {
            None
        };
        if let Err(error) = std::fs::write(&path, content.as_bytes()) {
            self.record(
                "fs.write",
                format!("Write {} failed: {error}", path.display()),
                SandboxClass::UserWrite,
                Status::Failed,
            );
            return text_error(format!("cannot write {}: {error}", path.display()));
        }
        let summary = match &backup {
            Some(backup) => format!(
                "Wrote {} bytes to {} (backup {}).",
                content.len(),
                path.display(),
                backup.display()
            ),
            None => format!("Created {} ({} bytes).", path.display(), content.len()),
        };
        self.record(
            "fs.write",
            summary.clone(),
            SandboxClass::UserWrite,
            Status::Committed,
        );
        text_ok(summary)
    }

    fn terminal_exec(&mut self, arguments: &Json) -> Json {
        let mut profile = string_arg(arguments, "profile")
            .and_then(|p| SandboxProfile::parse(&p))
            .unwrap_or(SandboxProfile::UserWrite);
        if self.mode == AccessMode::ReadOnly {
            // Read-only: whatever the agent asked for, the kernel sandbox
            // blocks every write.
            profile = SandboxProfile::Inspect;
        }
        if profile != SandboxProfile::Inspect {
            if let Err(error) = self.require_full("terminal.exec") {
                return text_error(error);
            }
        }
        let Some(command) = string_arg(arguments, "command") else {
            return text_error("terminal.exec needs 'command'".to_string());
        };
        let timeout = arguments
            .as_object()
            .and_then(|object| object.get("timeout_ms"))
            .and_then(Json::as_f64)
            .map(|ms| Duration::from_millis(ms.max(1.0) as u64))
            .unwrap_or(DEFAULT_TIMEOUT);

        let request = ShellRequest {
            principal: self.global.principal.clone(),
            profile,
            command: "/bin/sh".into(),
            args: vec!["-c".into(), command.clone()],
            network: false,
            timeout_secs: timeout.as_secs().max(1),
        };
        let spec = plan_shell(&request);

        match exec_isolated(&spec, Some(&self.workspace)) {
            Ok(out) => {
                let mut text = format!("exit {}\n", out.exit_code);
                text.push_str(&out.stdout);
                if !out.stderr.is_empty() {
                    text.push_str("--- stderr ---\n");
                    text.push_str(&out.stderr);
                }
                let first = out.stdout.lines().next().unwrap_or("").to_string();
                let status = if out.exit_code == 0 {
                    Status::Committed
                } else {
                    Status::Failed
                };
                self.record(
                    "terminal.exec",
                    format!(
                        "Ran `{command}` in {} sandbox ({}): exit {} {first}",
                        profile.as_str(),
                        out.enforced.join("+"),
                        out.exit_code
                    ),
                    SandboxClass::from(profile),
                    status,
                );
                text_ok(text)
            }
            Err(error) => {
                self.record(
                    "terminal.exec",
                    format!("Run `{command}` failed: {error}"),
                    SandboxClass::from(profile),
                    Status::Failed,
                );
                text_error(error.to_string())
            }
        }
    }

    fn session_begin(&mut self, arguments: &Json) -> Json {
        if let Err(error) = self.require_full("session.begin") {
            return text_error(error);
        }
        if let Some(active) = &self.session {
            return text_error(format!(
                "session '{}' is already active; commit or revert it first",
                active.id
            ));
        }
        let intent = string_arg(arguments, "intent").unwrap_or_else(|| "Agent session".into());
        let id = format!("ses_{:x}", now_nanos());
        let snapshot = match create_snapshot(&self.workspace, &self.home.join("fs-snapshots"), &id)
        {
            Ok(snap) => snap,
            Err(error) => return text_error(format!("could not snapshot workspace: {error}")),
        };
        let backend = snapshot.backend.as_str().to_string();
        self.session = Some(ActiveSession {
            id: id.clone(),
            intent: intent.clone(),
            snapshot,
            steps: Vec::new(),
        });
        text_ok(format!(
            "started session {id} ({backend} snapshot of {}): {intent}",
            self.workspace.display()
        ))
    }

    fn session_commit(&mut self) -> Json {
        let Some(active) = self.session.take() else {
            return text_error("no active session to commit");
        };
        let diff = match diff_snapshot(&active.snapshot) {
            Ok(d) => d,
            Err(error) => return text_error(format!("could not diff session: {error}")),
        };
        let summary = format!(
            "Committed session {} ({}): {} step(s), {}.",
            active.id,
            active.intent,
            active.steps.len(),
            diff.summary()
        );
        let _ = self.engine.record(
            &self.global.principal,
            self.mode,
            SandboxClass::UserWrite,
            &active.id,
            &active.intent,
            Summary::new(summary.clone(), active.steps.join("\n"), "session", true),
            Impact::none(),
            Status::Committed,
            vec!["session.commit".into()],
        );
        text_ok(summary)
    }

    fn session_revert(&mut self) -> Json {
        let Some(active) = self.session.take() else {
            return text_error("no active session to revert");
        };
        let diff = diff_snapshot(&active.snapshot).unwrap_or_default();
        if let Err(error) = rollback_snapshot(&active.snapshot) {
            return text_error(format!("could not revert session {}: {error}", active.id));
        }
        let summary = format!(
            "Reverted session {} ({}): undid {} step(s) ({}).",
            active.id,
            active.intent,
            active.steps.len(),
            diff.summary()
        );
        let _ = self.engine.record(
            &self.global.principal,
            self.mode,
            SandboxClass::UserWrite,
            &format!("{}_revert", active.id),
            &active.intent,
            Summary::new(summary.clone(), active.steps.join("\n"), "session", true),
            Impact::none(),
            Status::Reverted,
            vec!["session.revert".into()],
        );
        text_ok(summary)
    }

    fn resolve(&self, raw: String) -> PathBuf {
        let path = PathBuf::from(&raw);
        if path.is_absolute() {
            path
        } else {
            self.workspace.join(path)
        }
    }

    fn require_full(&self, tool: &str) -> Result<(), String> {
        if self.mode == AccessMode::Full {
            Ok(())
        } else {
            Err(format!(
                "{tool} is refused in {} mode; start the server with --mode full to allow it",
                self.mode.as_str()
            ))
        }
    }

    fn record(&mut self, tool: &str, summary: String, sandbox: SandboxClass, status: Status) {
        let transaction_id = if let Some(active) = &mut self.session {
            active.steps.push(format!("{tool}: {summary}"));
            format!("{}_{:x}", active.id, now_nanos())
        } else {
            format!("mcp_{:x}", now_nanos())
        };
        let _ = self.engine.record(
            &self.global.principal,
            self.mode,
            sandbox,
            &transaction_id,
            tool,
            Summary::new(summary, String::new(), "tool-call", true),
            Impact::none(),
            status,
            vec![format!("mcp.{tool}")],
        );
    }
}

fn string_arg(arguments: &Json, key: &str) -> Option<String> {
    arguments
        .as_object()
        .and_then(|object| object.get(key))
        .and_then(Json::as_str)
        .map(str::to_string)
}

fn ok_reply(id: Json, result: Json) -> Json {
    object(vec![
        ("jsonrpc", Json::String("2.0".into())),
        ("id", id),
        ("result", result),
    ])
}

fn error_reply(id: Json, code: i64, message: &str) -> Json {
    object(vec![
        ("jsonrpc", Json::String("2.0".into())),
        ("id", id),
        (
            "error",
            object(vec![
                ("code", Json::Number(code as f64)),
                ("message", Json::String(message.into())),
            ]),
        ),
    ])
}

fn text_ok(text: impl Into<String>) -> Json {
    object(vec![
        (
            "content",
            Json::Array(vec![object(vec![
                ("type", Json::String("text".into())),
                ("text", Json::String(text.into())),
            ])]),
        ),
        ("isError", Json::Bool(false)),
    ])
}

fn text_error(text: impl Into<String>) -> Json {
    object(vec![
        (
            "content",
            Json::Array(vec![object(vec![
                ("type", Json::String("text".into())),
                ("text", Json::String(text.into())),
            ])]),
        ),
        ("isError", Json::Bool(true)),
    ])
}

fn tool(name: &str, description: &str, input_schema: Json) -> Json {
    object(vec![
        ("name", Json::String(name.into())),
        ("description", Json::String(description.into())),
        ("inputSchema", input_schema),
    ])
}

fn schema(properties: Vec<(&str, Json)>, required: Vec<&str>) -> Json {
    object(vec![
        ("type", Json::String("object".into())),
        (
            "properties",
            Json::Object(
                properties
                    .into_iter()
                    .map(|(key, value)| (key.to_string(), value))
                    .collect(),
            ),
        ),
        (
            "required",
            Json::Array(
                required
                    .into_iter()
                    .map(|key| Json::String(key.into()))
                    .collect(),
            ),
        ),
    ])
}

fn string_schema(description: &str) -> Json {
    object(vec![
        ("type", Json::String("string".into())),
        ("description", Json::String(description.into())),
    ])
}

fn number_schema(description: &str) -> Json {
    object(vec![
        ("type", Json::String("number".into())),
        ("description", Json::String(description.into())),
    ])
}

fn enum_schema(description: &str, values: &[&str]) -> Json {
    object(vec![
        ("type", Json::String("string".into())),
        ("description", Json::String(description.into())),
        (
            "enum",
            Json::Array(
                values
                    .iter()
                    .map(|value| Json::String((*value).into()))
                    .collect(),
            ),
        ),
    ])
}

fn object(fields: Vec<(&str, Json)>) -> Json {
    Json::Object(
        fields
            .into_iter()
            .map(|(key, value)| (key.to_string(), value))
            .collect::<BTreeMap<_, _>>(),
    )
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::open_ledger;

    #[test]
    fn session_groups_five_changes_and_reverts_atomically() {
        let dir = std::env::temp_dir().join(format!(
            "tiaki-mcp-session-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let workspace = dir.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join("app.conf"), "version=1\n").unwrap();

        let mut engine = open_ledger(&dir).expect("ledger");
        let global = Global {
            principal: "agent:test@user:ada".into(),
            mode: AccessMode::Full,
            mode_explicit: true,
            isolated_ledger: false,
        };
        let mut server = Server {
            global: &global,
            engine: &mut engine,
            app: SimulatedApp::checkout(),
            workspace: workspace.clone(),
            home: dir.clone(),
            mode: AccessMode::Full,
            session: None,
        };

        // Start a session snapshot.
        let begin = server.session_begin(&object(vec![(
            "intent",
            Json::String("Configure app across 5 steps".into()),
        )]));
        assert_eq!(
            begin.as_object().unwrap().get("isError"),
            Some(&Json::Bool(false))
        );

        // Make 5 separate changes: 3 fs.write + 2 sandboxed terminal.exec.
        server.fs_write(&object(vec![
            ("path", Json::String("app.conf".into())),
            ("content", Json::String("version=2\n".into())),
        ]));
        server.fs_write(&object(vec![
            ("path", Json::String("a.txt".into())),
            ("content", Json::String("one".into())),
        ]));
        server.fs_write(&object(vec![
            ("path", Json::String("b.txt".into())),
            ("content", Json::String("two".into())),
        ]));
        server.terminal_exec(&object(vec![(
            "command",
            Json::String("echo three > c.txt".into()),
        )]));
        server.terminal_exec(&object(vec![(
            "command",
            Json::String("echo four > d.txt".into()),
        )]));

        assert_eq!(
            std::fs::read_to_string(workspace.join("app.conf")).unwrap(),
            "version=2\n"
        );
        assert!(workspace.join("c.txt").exists());
        assert!(workspace.join("d.txt").exists());
        assert_eq!(server.session.as_ref().unwrap().steps.len(), 5);

        // One session.revert undoes all 5 changes atomically.
        let reverted = server.session_revert();
        assert_eq!(
            reverted.as_object().unwrap().get("isError"),
            Some(&Json::Bool(false))
        );
        assert_eq!(
            std::fs::read_to_string(workspace.join("app.conf")).unwrap(),
            "version=1\n"
        );
        assert!(!workspace.join("a.txt").exists());
        assert!(!workspace.join("b.txt").exists());
        assert!(!workspace.join("c.txt").exists());
        assert!(!workspace.join("d.txt").exists());

        // Inspect profile terminal.exec is blocked by the kernel from writing.
        server.terminal_exec(&object(vec![
            ("command", Json::String("echo pwned > escape.txt".into())),
            ("profile", Json::String("inspect".into())),
        ]));
        assert!(!workspace.join("escape.txt").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_only_mode_reads_but_never_writes() {
        let dir = std::env::temp_dir().join(format!(
            "tiaki-mcp-readonly-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let workspace = dir.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join("app.conf"), "version=1\n").unwrap();

        let mut engine = open_ledger(&dir).expect("ledger");
        let global = Global {
            principal: "agent:test@user:ada".into(),
            mode: AccessMode::ReadOnly,
            mode_explicit: true,
            isolated_ledger: false,
        };
        let mut server = Server {
            global: &global,
            engine: &mut engine,
            app: SimulatedApp::checkout(),
            workspace: workspace.clone(),
            home: dir.clone(),
            mode: AccessMode::ReadOnly,
            session: None,
        };
        let is_error = |json: &Json| json.as_object().unwrap().get("isError").cloned();

        // Writes and sessions are refused.
        let write = server.fs_write(&object(vec![
            ("path", Json::String("app.conf".into())),
            ("content", Json::String("version=2\n".into())),
        ]));
        assert_eq!(is_error(&write), Some(Json::Bool(true)));
        assert_eq!(
            std::fs::read_to_string(workspace.join("app.conf")).unwrap(),
            "version=1\n"
        );
        let begin = server.session_begin(&object(vec![]));
        assert_eq!(is_error(&begin), Some(Json::Bool(true)));

        // A shell command asking for a write profile is pinned to inspect:
        // reads work, the kernel blocks the write.
        let ok = server.terminal_exec(&object(vec![
            ("command", Json::String("cat app.conf".into())),
            ("profile", Json::String("user-write".into())),
        ]));
        assert_eq!(is_error(&ok), Some(Json::Bool(false)));
        let _ = server.terminal_exec(&object(vec![
            (
                "command",
                Json::String("sh -c 'echo hacked > app.conf'".into()),
            ),
            ("profile", Json::String("user-write".into())),
        ]));
        assert_eq!(
            std::fs::read_to_string(workspace.join("app.conf")).unwrap(),
            "version=1\n"
        );
    }
}
