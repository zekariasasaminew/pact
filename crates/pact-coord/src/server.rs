use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use rmcp::handler::server::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, Content, ServerCapabilities, ServerInfo};
use rmcp::{tool, tool_handler, tool_router, ErrorData as McpError, ServerHandler, ServiceExt};
use rusqlite::Connection;
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

use crate::{checks, handoffs, leases, messages, operations};
use crate::handoffs::HandoffDecision;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ClaimFilesParams {
    /// Glob patterns (e.g. "src/**/*.rs") you're about to edit.
    pub globs: Vec<String>,
    /// How long the claim lasts, in seconds. Defaults to 15 minutes if
    /// omitted. Must be positive and at most 86400 (24 hours).
    pub ttl_seconds: Option<i64>,
    /// Opt-in strict mode: reject the claim outright (isError: true) if it
    /// overlaps another agent's active lease, instead of the default
    /// advisory behavior (accepted: true, with has_conflicts/conflicts
    /// for you to judge). A rejected claim is never recorded -- nothing
    /// changes for anyone if you get this back. Defaults to false.
    pub fail_on_conflict: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReleaseFilesParams {
    /// Glob patterns previously passed to claim_files.
    pub globs: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RequestHandoffParams {
    /// Recipient's agent id (workspace id).
    pub to: String,
    /// Glob patterns or file paths you're asking `to` to hand over, hold
    /// off on, or otherwise coordinate on -- the actual scope of the ask.
    pub files: Vec<String>,
    /// Why you're asking -- free text, shown to the recipient.
    pub message: String,
    /// How long before this request auto-expires if never responded to,
    /// in seconds. Defaults to 10 minutes if omitted. Must be positive
    /// and at most 86400 (24 hours).
    pub ttl_seconds: Option<i64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RespondHandoffParams {
    pub request_id: i64,
    /// "accept", "reject", or "narrow".
    pub decision: String,
    /// Required when decision is "narrow": the narrower file scope
    /// you're actually willing to hand over instead of the original ask.
    /// The requester sees this and can send a fresh request_handoff
    /// scoped to it if they want to accept the counter-offer.
    pub narrowed_files: Option<Vec<String>>,
    /// Optional free-text explanation, shown to the requester.
    pub message: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SendMessageParams {
    /// Recipient's agent id (workspace id). Omit to broadcast to all agents.
    pub to: Option<String>,
    pub subject: String,
    pub body: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RunCheckParams {
    /// The check to run, as one shell command line (cmd on Windows, sh
    /// elsewhere), e.g. "npx tsc --noEmit" or "cargo test -p mycrate".
    pub command: String,
    /// Kill the command and everything it started after this many
    /// seconds. Defaults to 600; at most 1800.
    pub timeout_seconds: Option<u64>,
}

/// Longest `wait_for_files` waits, and its default.
const MAX_FILE_WAIT_SECONDS: u64 = 120;
const FILE_WAIT_POLL: std::time::Duration = std::time::Duration::from_millis(250);

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WaitForFilesParams {
    /// Paths relative to your working directory, e.g. "src/db.py".
    pub files: Vec<String>,
    /// Stop waiting after this many seconds. Defaults to 120, the most
    /// allowed.
    pub timeout_seconds: Option<u64>,
}

#[derive(Clone)]
pub struct CoordServer {
    conn: Arc<Mutex<Connection>>,
    agent_id: String,
    workspace_root: PathBuf,
    check_slots: usize,
    /// Where check slots live; `None` means `checks::slot_dir()`, shared
    /// by every pact process on the machine. Tests use their own.
    check_slot_dir: Option<PathBuf>,
    tool_router: ToolRouter<Self>,
}

fn text_result(body: String) -> Result<CallToolResult, McpError> {
    Ok(CallToolResult::success(vec![Content::text(body)]))
}

/// `isError: true` on the MCP result, so a calling model can tell a real
/// tool-level failure (a malformed glob, a store/DB error) apart from a
/// normal successful response by the standard MCP convention, instead of
/// having to string-match a body that happens to start with "error:".
/// Every handler below previously funneled its `Err` path through
/// `text_result` -- a real failure, but `isError: false` -- same as a
/// success.
fn error_result(body: String) -> Result<CallToolResult, McpError> {
    Ok(CallToolResult::error(vec![Content::text(body)]))
}

/// Best-effort operation-log write -- a logging failure must never break
/// the tool call it's attached to, so this only warns, matching the
/// `set_agent_pid` precedent in `pact-core` for "record this, but don't
/// let recording it become a new way to fail."
fn log_op(conn: &Connection, op_type: &str, agent_id: &str, detail: serde_json::Value) {
    if let Err(err) = operations::log_operation(conn, op_type, Some(agent_id), &detail) {
        tracing::warn!("failed to record {op_type} operation for {agent_id}: {err:#}");
    }
}

#[tool_router]
impl CoordServer {
    pub fn new(conn: Connection, agent_id: String, workspace_root: PathBuf) -> Self {
        Self {
            conn: Arc::new(Mutex::new(conn)),
            agent_id,
            workspace_root,
            check_slots: checks::DEFAULT_CHECK_SLOTS,
            check_slot_dir: None,
            tool_router: Self::tool_router(),
        }
    }

    /// How many `run_check` commands may run at once on this machine.
    pub fn with_check_slots(mut self, slots: usize) -> Self {
        self.check_slots = slots.max(1);
        self
    }

    #[cfg(test)]
    fn with_check_slot_dir(mut self, dir: PathBuf) -> Self {
        self.check_slot_dir = Some(dir);
        self
    }

    #[tool(
        description = "Run a check (tests, type-check, lint, build or any other verification command) in your working directory. Run every check through this tool, never directly in your shell: other agents on this machine run checks too, and this tool waits for a free check slot so they do not all run at once. The command runs with CI=true and no stdin, and is killed with everything it started after timeout_seconds (default 600, at most 1800). Returns JSON with exit_code (null when killed), timed_out, waited_ms (time spent waiting for a slot), ran_ms, slots and output (the last 200 lines of stdout and stderr combined). A failing check is a normal result: read exit_code."
    )]
    async fn run_check(&self, Parameters(params): Parameters<RunCheckParams>) -> Result<CallToolResult, McpError> {
        let timeout_seconds = params.timeout_seconds.unwrap_or(checks::DEFAULT_TIMEOUT_SECONDS);
        if timeout_seconds == 0 || timeout_seconds > checks::MAX_TIMEOUT_SECONDS {
            return error_result(format!(
                "error: timeout_seconds must be between 1 and {}, got {timeout_seconds}",
                checks::MAX_TIMEOUT_SECONDS
            ));
        }
        if params.command.trim().is_empty() {
            return error_result("error: command is empty".to_string());
        }
        let slot_dir = match &self.check_slot_dir {
            Some(dir) => dir.clone(),
            None => match checks::slot_dir() {
                Ok(dir) => dir,
                Err(e) => return error_result(format!("error: {e:#}")),
            },
        };
        let timeout = std::time::Duration::from_secs(timeout_seconds);
        let report = match checks::run_check(&slot_dir, self.check_slots, &params.command, &self.workspace_root, timeout).await {
            Ok(report) => report,
            Err(e) => return error_result(format!("error: {e:#}")),
        };
        log_op(
            &self.conn.lock().unwrap(),
            "check",
            &self.agent_id,
            serde_json::json!({
                "command": params.command,
                "exit_code": report.exit_code,
                "timed_out": report.timed_out,
                "waited_ms": report.waited_ms,
                "ran_ms": report.ran_ms,
            }),
        );
        text_result(serde_json::to_string_pretty(&report).unwrap_or_else(|e| format!("error serializing result: {e}")))
    }

    #[tool(
        description = "Wait until files another agent is writing exist in your working directory. Returns the moment all of them exist, or after timeout_seconds (default 120, the most allowed). Use this instead of sleeping or polling in your shell. Returns JSON with missing (the files that still do not exist, empty on success) and waited_ms."
    )]
    async fn wait_for_files(&self, Parameters(params): Parameters<WaitForFilesParams>) -> Result<CallToolResult, McpError> {
        let timeout_seconds = params.timeout_seconds.unwrap_or(MAX_FILE_WAIT_SECONDS);
        if timeout_seconds == 0 || timeout_seconds > MAX_FILE_WAIT_SECONDS {
            return error_result(format!(
                "error: timeout_seconds must be between 1 and {MAX_FILE_WAIT_SECONDS}, got {timeout_seconds}"
            ));
        }
        if params.files.is_empty() || params.files.iter().any(|file| file.trim().is_empty()) {
            return error_result("error: files must name at least one path, and no path may be empty".to_string());
        }
        let started = std::time::Instant::now();
        let timeout = std::time::Duration::from_secs(timeout_seconds);
        let missing = loop {
            let missing: Vec<&String> = params.files.iter().filter(|file| !self.workspace_root.join(file.trim()).exists()).collect();
            let left = timeout.saturating_sub(started.elapsed());
            if missing.is_empty() || left.is_zero() {
                break missing;
            }
            tokio::time::sleep(FILE_WAIT_POLL.min(left)).await;
        };
        let report = serde_json::json!({ "missing": missing, "waited_ms": started.elapsed().as_millis() as u64 });
        log_op(
            &self.conn.lock().unwrap(),
            "wait_for_files",
            &self.agent_id,
            serde_json::json!({ "files": params.files, "missing": report["missing"], "waited_ms": report["waited_ms"] }),
        );
        text_result(report.to_string())
    }

    #[tool(
        description = "Claim an advisory lease on file glob patterns you're about to edit, so other agents can see you're working on them. By default this is never enforced against other agents -- the claim is recorded (accepted: true) even when another agent already holds an overlapping one; check has_conflicts/conflicts in the response yourself and decide what to do (e.g. message the other agent or avoid the overlap). Pass fail_on_conflict: true to instead reject an overlapping claim outright (isError: true, nothing recorded) rather than accepting it advisorily."
    )]
    fn claim_files(
        &self,
        Parameters(params): Parameters<ClaimFilesParams>,
    ) -> Result<CallToolResult, McpError> {
        let conn = self.conn.lock().unwrap();
        match leases::claim_files(
            &conn,
            &self.workspace_root,
            &self.agent_id,
            &params.globs,
            params.ttl_seconds,
            params.fail_on_conflict.unwrap_or(false),
        ) {
            Ok(result) => {
                log_op(
                    &conn,
                    "claim",
                    &self.agent_id,
                    serde_json::json!({
                        "patterns": params.globs,
                        "has_conflicts": result.has_conflicts,
                    }),
                );
                text_result(
                    serde_json::to_string_pretty(&result)
                        .unwrap_or_else(|e| format!("error serializing result: {e}")),
                )
            }
            Err(e) => error_result(format!("error: {e:#}")),
        }
    }

    #[tool(
        description = "Release file glob patterns you previously claimed with claim_files. Matches either the exact pattern string you originally claimed, or any pattern here that overlaps the same actual files -- so releasing a broader or differently-worded glob than the original claim still works."
    )]
    fn release_files(
        &self,
        Parameters(params): Parameters<ReleaseFilesParams>,
    ) -> Result<CallToolResult, McpError> {
        let conn = self.conn.lock().unwrap();
        match leases::release_files(&conn, &self.workspace_root, &self.agent_id, &params.globs) {
            Ok(n) => {
                log_op(
                    &conn,
                    "release",
                    &self.agent_id,
                    serde_json::json!({ "patterns": params.globs, "released": n }),
                );
                text_result(format!("released {n} lease(s)"))
            }
            Err(e) => error_result(format!("error: {e:#}")),
        }
    }

    #[tool(
        description = "Send a message to another agent by its workspace id, or broadcast to all agents by omitting `to`. Use this to tell other agents about changes that affect them -- e.g. a changed function signature they depend on."
    )]
    fn send_message(
        &self,
        Parameters(params): Parameters<SendMessageParams>,
    ) -> Result<CallToolResult, McpError> {
        let conn = self.conn.lock().unwrap();
        match messages::send_message(
            &conn,
            &self.agent_id,
            params.to.as_deref(),
            &params.subject,
            &params.body,
        ) {
            Ok(id) => {
                let op_type = if params.to.is_some() { "message" } else { "broadcast" };
                log_op(
                    &conn,
                    op_type,
                    &self.agent_id,
                    serde_json::json!({ "to": params.to, "subject": params.subject }),
                );
                text_result(format!("sent message {id}"))
            }
            Err(e) => error_result(format!("error: {e:#}")),
        }
    }

    #[tool(
        description = "Check for messages sent to you directly or broadcast to all agents, since you last checked."
    )]
    fn check_messages(&self) -> Result<CallToolResult, McpError> {
        let conn = self.conn.lock().unwrap();
        match messages::check_messages(&conn, &self.agent_id) {
            Ok(msgs) => text_result(
                serde_json::to_string_pretty(&msgs).unwrap_or_else(|e| format!("error serializing result: {e}")),
            ),
            Err(e) => error_result(format!("error: {e:#}")),
        }
    }

    #[tool(
        description = "List every currently-unexpired file lease in this coordination session -- pattern, holder, and expiry -- across all agents, not just your own. Use this to check what's claimed before deciding whether to claim something yourself, without guessing from claim_files' conflict responses alone. Read-only: unlike check_messages, calling this never marks anything as read or changes any state."
    )]
    fn list_claims(&self) -> Result<CallToolResult, McpError> {
        let conn = self.conn.lock().unwrap();
        match leases::list_active_leases(&conn) {
            Ok(active) => text_result(
                serde_json::to_string_pretty(&active).unwrap_or_else(|e| format!("error serializing result: {e}")),
            ),
            Err(e) => error_result(format!("error: {e:#}")),
        }
    }

    #[tool(
        description = "Ask another agent to hand over, hold off on, or otherwise coordinate on a specific set of files -- a structured alternative to a prose send_message, with a real status you (and they) can poll: pending, accepted, rejected, narrowed (they're offering a smaller/different scope instead -- see the narrowed_files field on what check_handoffs returns), expired (they never responded in time), or cancelled. This does not block -- it returns immediately with a request_id and expires_at; check on it later with check_handoffs, the same way you'd poll check_messages. If narrowed, and you want to accept the counter-offer, send a fresh request_handoff scoped to the narrowed files."
    )]
    fn request_handoff(
        &self,
        Parameters(params): Parameters<RequestHandoffParams>,
    ) -> Result<CallToolResult, McpError> {
        let conn = self.conn.lock().unwrap();
        match handoffs::request_handoff(&conn, &self.agent_id, &params.to, &params.files, &params.message, params.ttl_seconds) {
            Ok(result) => {
                log_op(
                    &conn,
                    "handoff_request",
                    &self.agent_id,
                    serde_json::json!({ "to": params.to, "files": params.files, "request_id": result.request_id }),
                );
                text_result(
                    serde_json::to_string_pretty(&result).unwrap_or_else(|e| format!("error serializing result: {e}")),
                )
            }
            Err(e) => error_result(format!("error: {e:#}")),
        }
    }

    #[tool(
        description = "Check for handoff requests relevant to you since you last checked -- both new requests addressed to you (which you can act on with respond_handoff) and responses to requests you sent. A request you sent doesn't show up here while it's still pending (you already know you sent it); it appears once the other agent accepts, rejects, narrows, or it expires."
    )]
    fn check_handoffs(&self) -> Result<CallToolResult, McpError> {
        let conn = self.conn.lock().unwrap();
        match handoffs::check_handoffs(&conn, &self.agent_id) {
            Ok(requests) => text_result(
                serde_json::to_string_pretty(&requests).unwrap_or_else(|e| format!("error serializing result: {e}")),
            ),
            Err(e) => error_result(format!("error: {e:#}")),
        }
    }

    #[tool(
        description = "Respond to a pending handoff request addressed to you. decision must be exactly \"accept\", \"reject\", or \"narrow\" -- narrow requires narrowed_files (the smaller/different scope you're actually willing to hand over instead of the original ask). Only the request's own recipient can respond, and only while it's still pending -- an already-expired, already-responded, or already-cancelled request errors instead of silently being overwritten."
    )]
    fn respond_handoff(
        &self,
        Parameters(params): Parameters<RespondHandoffParams>,
    ) -> Result<CallToolResult, McpError> {
        let conn = self.conn.lock().unwrap();
        let decision = match params.decision.as_str() {
            "accept" => HandoffDecision::Accept,
            "reject" => HandoffDecision::Reject,
            "narrow" => HandoffDecision::Narrow(params.narrowed_files.clone().unwrap_or_default()),
            other => {
                return error_result(format!("error: decision must be \"accept\", \"reject\", or \"narrow\", got \"{other}\""));
            }
        };
        match handoffs::respond_handoff(&conn, params.request_id, &self.agent_id, decision, params.message.as_deref()) {
            Ok(()) => {
                log_op(
                    &conn,
                    "handoff_respond",
                    &self.agent_id,
                    serde_json::json!({ "request_id": params.request_id, "decision": params.decision }),
                );
                text_result(format!("responded to handoff request {}", params.request_id))
            }
            Err(e) => error_result(format!("error: {e:#}")),
        }
    }
}

#[tool_handler]
impl ServerHandler for CoordServer {
    /// Called by rmcp while answering the client's `initialize` request --
    /// the one point in this protocol every real MCP client reaches
    /// before any tool call, regardless of whether it ever calls one.
    /// Logging a `coord_connect` operation here (issue #235) is what lets
    /// `pact coord-status` tell "no leases because nobody's claimed
    /// anything yet" apart from "no leases because this agent's MCP
    /// client never connected at all" -- previously indistinguishable, and
    /// a real production run hit exactly the second case silently.
    fn get_info(&self) -> ServerInfo {
        let conn = self.conn.lock().unwrap();
        log_op(&conn, "coord_connect", &self.agent_id, serde_json::json!({}));
        ServerInfo {
            capabilities: ServerCapabilities::builder().enable_tools().build(),
            ..Default::default()
        }
    }
}

pub async fn serve(conn: Connection, agent_id: String, workspace_root: PathBuf, check_slots: usize) -> anyhow::Result<()> {
    let server = CoordServer::new(conn, agent_id, workspace_root).with_check_slots(check_slots);
    serve_with_io(server, tokio::io::stdin(), tokio::io::stdout()).await
}

const PIPE_BUFFER_BYTES: usize = 64 * 1024;

/// Serves `server` over any newline-delimited JSON-RPC byte streams, with a
/// handshake shim between the client and rmcp -- see docs/design/coord.md, pact-coord
/// section "Pre-initialize requests are answered, not fatal" (issue #291).
/// Until the client's `initialize` request has been forwarded, any other
/// request is answered here with JSON-RPC -32601 and never reaches rmcp,
/// whose strict handshake would otherwise exit the whole server;
/// notifications in that window are dropped. Everything after `initialize`
/// passes through untouched.
pub async fn serve_with_io<R, W>(server: CoordServer, reader: R, writer: W) -> anyhow::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (mut to_rmcp, rmcp_reads) = tokio::io::duplex(PIPE_BUFFER_BYTES);
    let (rmcp_writes, from_rmcp) = tokio::io::duplex(PIPE_BUFFER_BYTES);
    let writer = Arc::new(tokio::sync::Mutex::new(writer));

    let inbound_writer = writer.clone();
    let inbound = tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        let mut initialize_seen = false;
        while let Some(line) = lines.next_line().await? {
            if !initialize_seen {
                match classify_pre_initialize(&line) {
                    PreInitialize::Initialize => initialize_seen = true,
                    PreInitialize::OtherRequest { id, method } => {
                        tracing::info!("answering pre-initialize request `{method}` with -32601 instead of letting rmcp exit (issue #291)");
                        let reply = serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32601, "message": format!("Method not found: {method}") },
                        });
                        write_line(&inbound_writer, &reply.to_string()).await?;
                        continue;
                    }
                    PreInitialize::OtherNotification { method } => {
                        tracing::info!("dropping pre-initialize notification `{method}` (issue #291)");
                        continue;
                    }
                    PreInitialize::PassThrough => {}
                }
            }
            to_rmcp.write_all(line.as_bytes()).await?;
            to_rmcp.write_all(b"\n").await?;
        }
        to_rmcp.shutdown().await?;
        anyhow::Ok(())
    });

    let outbound_writer = writer.clone();
    let outbound = tokio::spawn(async move {
        let mut lines = BufReader::new(from_rmcp).lines();
        while let Some(line) = lines.next_line().await? {
            write_line(&outbound_writer, &line).await?;
        }
        anyhow::Ok(())
    });

    let service = server.serve((rmcp_reads, rmcp_writes)).await?;
    service.waiting().await?;
    inbound.abort();
    // rmcp drops its writer when its task ends; the pump then sees EOF. The timeout only
    // guards against a transport that is never dropped, so exit cannot hang on it.
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), outbound).await;
    Ok(())
}

async fn write_line<W: AsyncWrite + Unpin>(writer: &tokio::sync::Mutex<W>, line: &str) -> std::io::Result<()> {
    let mut writer = writer.lock().await;
    writer.write_all(line.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await
}

#[derive(Debug, PartialEq)]
enum PreInitialize {
    Initialize,
    OtherRequest { id: serde_json::Value, method: String },
    OtherNotification { method: String },
    PassThrough,
}

fn classify_pre_initialize(line: &str) -> PreInitialize {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
        return PreInitialize::PassThrough;
    };
    let Some(method) = value.get("method").and_then(serde_json::Value::as_str) else {
        return PreInitialize::PassThrough;
    };
    if method == "initialize" {
        return PreInitialize::Initialize;
    }
    match value.get("id") {
        Some(id) if !id.is_null() => PreInitialize::OtherRequest { id: id.clone(), method: method.to_string() },
        _ => PreInitialize::OtherNotification { method: method.to_string() },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE leases (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                pattern TEXT NOT NULL,
                holder TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                expires_at INTEGER NOT NULL
            );
            CREATE UNIQUE INDEX leases_holder_pattern ON leases(holder, pattern);
            CREATE TABLE messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                from_agent TEXT NOT NULL,
                to_agent TEXT,
                subject TEXT NOT NULL,
                body TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );
            CREATE TABLE read_cursors (
                agent_id TEXT PRIMARY KEY,
                last_seen_message_id INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE operations (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                created_at INTEGER NOT NULL,
                op_type TEXT NOT NULL,
                workspace_id TEXT,
                detail TEXT NOT NULL
            );
            CREATE TABLE handoff_requests (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                from_agent TEXT NOT NULL,
                to_agent TEXT NOT NULL,
                requested_files TEXT NOT NULL,
                message TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'pending',
                created_at INTEGER NOT NULL,
                expires_at INTEGER NOT NULL,
                responded_at INTEGER,
                response_message TEXT,
                narrowed_files TEXT,
                activity_seq INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE handoff_read_cursors (
                agent_id TEXT PRIMARY KEY,
                last_seen_handoff_id INTEGER NOT NULL DEFAULT 0
            );",
        )
        .unwrap();
        conn
    }

    async fn next_json(lines: &mut tokio::io::Lines<BufReader<tokio::io::DuplexStream>>) -> serde_json::Value {
        let line = tokio::time::timeout(std::time::Duration::from_secs(10), lines.next_line())
            .await
            .expect("timed out waiting for a server line")
            .unwrap()
            .expect("server closed the stream");
        serde_json::from_str(&line).unwrap()
    }

    async fn send(client: &mut tokio::io::DuplexStream, line: &str) {
        client.write_all(line.as_bytes()).await.unwrap();
        client.write_all(b"\n").await.unwrap();
    }

    /// Issue #291: Copilot CLI 1.0.85+ opens with the MCP 2026-07-28
    /// `server/discover` request and falls back to the legacy `initialize`
    /// once that is refused. rmcp 0.16 exits on any first message that is
    /// not `initialize`, so the shim must answer discover itself and the
    /// legacy handshake and tool listing must still complete afterwards.
    #[tokio::test]
    async fn pre_initialize_server_discover_is_answered_and_the_legacy_handshake_still_completes() {
        let server = CoordServer::new(test_conn(), "agent-a".to_string(), std::env::temp_dir());
        let (mut client_tx, server_rx) = tokio::io::duplex(PIPE_BUFFER_BYTES);
        let (server_tx, client_rx) = tokio::io::duplex(PIPE_BUFFER_BYTES);
        let served = tokio::spawn(serve_with_io(server, server_rx, server_tx));
        let mut replies = BufReader::new(client_rx).lines();

        send(&mut client_tx, r#"{"jsonrpc":"2.0","id":0,"method":"server/discover","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28"}}}"#).await;
        let discover = next_json(&mut replies).await;
        assert_eq!(discover["id"], 0);
        assert_eq!(discover["error"]["code"], -32601, "got: {discover}");

        send(&mut client_tx, r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}"#).await;
        let init = next_json(&mut replies).await;
        assert_eq!(init["id"], 1);
        assert!(init["result"]["capabilities"]["tools"].is_object(), "got: {init}");

        send(&mut client_tx, r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).await;
        send(&mut client_tx, r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#).await;
        let tools = next_json(&mut replies).await;
        let names: Vec<&str> = tools["result"]["tools"].as_array().expect("tools array").iter().filter_map(|t| t["name"].as_str()).collect();
        assert!(names.contains(&"claim_files"), "got: {names:?}");

        drop(client_tx);
        tokio::time::timeout(std::time::Duration::from_secs(10), served)
            .await
            .expect("server did not exit after the client closed its stream")
            .unwrap()
            .unwrap();
    }

    #[test]
    fn classify_pre_initialize_distinguishes_initialize_other_requests_notifications_and_junk() {
        assert_eq!(classify_pre_initialize(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#), PreInitialize::Initialize);
        assert_eq!(
            classify_pre_initialize(r#"{"jsonrpc":"2.0","id":"abc","method":"server/discover"}"#),
            PreInitialize::OtherRequest { id: serde_json::json!("abc"), method: "server/discover".to_string() }
        );
        assert_eq!(
            classify_pre_initialize(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#),
            PreInitialize::OtherNotification { method: "notifications/initialized".to_string() }
        );
        assert_eq!(classify_pre_initialize("not json"), PreInitialize::PassThrough);
        assert_eq!(classify_pre_initialize(r#"{"jsonrpc":"2.0","id":3,"result":{}}"#), PreInitialize::PassThrough);
    }

    #[test]
    fn get_info_logs_a_coord_connect_operation_for_this_agent() {
        let server = CoordServer::new(test_conn(), "agent-a".to_string(), std::env::temp_dir());
        let _ = ServerHandler::get_info(&server);

        let conn = server.conn.lock().unwrap();
        let connected = crate::operations::connected_workspace_ids(&conn).unwrap();
        assert!(connected.contains("agent-a"), "expected get_info to log a coord_connect for agent-a, got: {connected:?}");
    }

    #[test]
    fn claim_files_sets_is_error_on_malformed_glob() {
        let server = CoordServer::new(test_conn(), "agent-a".to_string(), std::env::temp_dir());
        let result = server
            .claim_files(Parameters(ClaimFilesParams { globs: vec!["[".to_string()], ttl_seconds: None, fail_on_conflict: None }))
            .unwrap();
        assert_eq!(result.is_error, Some(true));
    }

    #[test]
    fn claim_files_leaves_is_error_false_on_success() {
        let server = CoordServer::new(test_conn(), "agent-a".to_string(), std::env::temp_dir());
        let result = server
            .claim_files(Parameters(ClaimFilesParams { globs: vec!["some.txt".to_string()], ttl_seconds: None, fail_on_conflict: None }))
            .unwrap();
        assert_eq!(result.is_error, Some(false));
    }

    #[test]
    fn claim_files_with_fail_on_conflict_still_succeeds_when_nothing_conflicts() {
        // The actual rejection behavior is covered directly in
        // leases.rs's own tests (real overlapping claims, two holders
        // sharing one connection) -- this only confirms fail_on_conflict
        // threads through the MCP layer without breaking the ordinary
        // non-conflicting path.
        let server = CoordServer::new(test_conn(), "agent-a".to_string(), std::env::temp_dir());
        let result = server
            .claim_files(Parameters(ClaimFilesParams {
                globs: vec!["some.txt".to_string()],
                ttl_seconds: None,
                fail_on_conflict: Some(true),
            }))
            .unwrap();
        assert_eq!(result.is_error, Some(false));
    }

    #[test]
    fn claim_files_sets_is_error_on_invalid_ttl() {
        let server = CoordServer::new(test_conn(), "agent-a".to_string(), std::env::temp_dir());
        let result = server
            .claim_files(Parameters(ClaimFilesParams { globs: vec!["some.txt".to_string()], ttl_seconds: Some(-1), fail_on_conflict: None }))
            .unwrap();
        assert_eq!(result.is_error, Some(true));
    }

    #[test]
    fn release_files_sets_is_error_on_malformed_glob() {
        let server = CoordServer::new(test_conn(), "agent-a".to_string(), std::env::temp_dir());
        let result = server
            .release_files(Parameters(ReleaseFilesParams { globs: vec!["[".to_string()] }))
            .unwrap();
        assert_eq!(result.is_error, Some(true));
    }

    #[test]
    fn list_claims_is_empty_with_no_active_leases() {
        let server = CoordServer::new(test_conn(), "agent-a".to_string(), std::env::temp_dir());
        let result = server.list_claims().unwrap();
        assert_eq!(result.is_error, Some(false));
        assert_eq!(serde_json::from_str::<Vec<leases::ActiveLease>>(result_text(&result)).unwrap(), vec![]);
    }

    #[test]
    fn list_claims_shows_an_active_lease_regardless_of_who_holds_it() {
        // Unlike check_messages, list_claims has no self/other distinction
        // -- it's a full snapshot of coordination state, so one agent's
        // own claim showing up in its own list_claims call is correct,
        // not a self-message leaking through.
        let server = CoordServer::new(test_conn(), "agent-a".to_string(), std::env::temp_dir());
        server
            .claim_files(Parameters(ClaimFilesParams { globs: vec!["some.txt".to_string()], ttl_seconds: None, fail_on_conflict: None }))
            .unwrap();

        let result = server.list_claims().unwrap();
        assert_eq!(result.is_error, Some(false));
        let active: Vec<leases::ActiveLease> = serde_json::from_str(result_text(&result)).unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].holder, "agent-a");
        assert_eq!(active[0].pattern, "some.txt");
    }

    #[test]
    fn request_handoff_sets_is_error_on_empty_files() {
        let server = CoordServer::new(test_conn(), "agent-a".to_string(), std::env::temp_dir());
        let result = server
            .request_handoff(Parameters(RequestHandoffParams {
                to: "agent-b".to_string(),
                files: vec![],
                message: "please".to_string(),
                ttl_seconds: None,
            }))
            .unwrap();
        assert_eq!(result.is_error, Some(true));
    }

    #[test]
    fn request_handoff_succeeds_and_target_sees_it_via_check_handoffs() {
        let requester = CoordServer::new(test_conn(), "agent-a".to_string(), std::env::temp_dir());
        let result = requester
            .request_handoff(Parameters(RequestHandoffParams {
                to: "agent-b".to_string(),
                files: vec!["src/*.rs".to_string()],
                message: "can I take these?".to_string(),
                ttl_seconds: None,
            }))
            .unwrap();
        assert_eq!(result.is_error, Some(false));

        let target = CoordServer { conn: requester.conn.clone(), agent_id: "agent-b".to_string(), workspace_root: std::env::temp_dir(), check_slots: 1, check_slot_dir: None, tool_router: CoordServer::tool_router() };
        let incoming = target.check_handoffs().unwrap();
        assert_eq!(incoming.is_error, Some(false));
        let requests: Vec<handoffs::HandoffRequest> = serde_json::from_str(result_text(&incoming)).unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].from, "agent-a");
        assert_eq!(requests[0].message, "can I take these?");
    }

    #[test]
    fn respond_handoff_rejects_an_unknown_decision_string() {
        let requester = CoordServer::new(test_conn(), "agent-a".to_string(), std::env::temp_dir());
        requester
            .request_handoff(Parameters(RequestHandoffParams { to: "agent-b".to_string(), files: vec!["x.txt".to_string()], message: "please".to_string(), ttl_seconds: None }))
            .unwrap();

        let target = CoordServer { conn: requester.conn.clone(), agent_id: "agent-b".to_string(), workspace_root: std::env::temp_dir(), check_slots: 1, check_slot_dir: None, tool_router: CoordServer::tool_router() };
        let result = target
            .respond_handoff(Parameters(RespondHandoffParams { request_id: 1, decision: "maybe".to_string(), narrowed_files: None, message: None }))
            .unwrap();
        assert_eq!(result.is_error, Some(true));
    }

    #[test]
    fn respond_handoff_accept_flows_through_to_the_requester() {
        let requester = CoordServer::new(test_conn(), "agent-a".to_string(), std::env::temp_dir());
        requester
            .request_handoff(Parameters(RequestHandoffParams { to: "agent-b".to_string(), files: vec!["x.txt".to_string()], message: "please".to_string(), ttl_seconds: None }))
            .unwrap();

        let target = CoordServer { conn: requester.conn.clone(), agent_id: "agent-b".to_string(), workspace_root: std::env::temp_dir(), check_slots: 1, check_slot_dir: None, tool_router: CoordServer::tool_router() };
        let response = target
            .respond_handoff(Parameters(RespondHandoffParams { request_id: 1, decision: "accept".to_string(), narrowed_files: None, message: Some("go ahead".to_string()) }))
            .unwrap();
        assert_eq!(response.is_error, Some(false));

        let outgoing = requester.check_handoffs().unwrap();
        let requests: Vec<handoffs::HandoffRequest> = serde_json::from_str(result_text(&outgoing)).unwrap();
        assert_eq!(requests.len(), 1);
        assert!(matches!(requests[0].status, handoffs::HandoffStatus::Accepted));
    }

    fn result_text(result: &CallToolResult) -> &str {
        match result.content.first() {
            Some(content) => content.as_text().map(|t| t.text.as_str()).unwrap_or_default(),
            None => "",
        }
    }

    fn check_server(slots: usize) -> (CoordServer, PathBuf) {
        let slot_dir = std::env::temp_dir().join(format!("pact-check-slots-{}", uuid::Uuid::new_v4()));
        let server = CoordServer::new(test_conn(), "agent-a".to_string(), std::env::temp_dir())
            .with_check_slots(slots)
            .with_check_slot_dir(slot_dir.clone());
        (server, slot_dir)
    }

    async fn check(server: &CoordServer, command: &str, timeout_seconds: Option<u64>) -> (CallToolResult, serde_json::Value) {
        let result = server.run_check(Parameters(RunCheckParams { command: command.to_string(), timeout_seconds })).await.unwrap();
        let json = serde_json::from_str(result_text(&result)).unwrap_or(serde_json::Value::Null);
        (result, json)
    }

    /// `seconds` of wall time, without quoting (cmd and sh differ there).
    fn sleep_command(seconds: u32) -> String {
        if cfg!(windows) { format!("ping -n {} 127.0.0.1 >NUL", seconds + 1) } else { format!("sleep {seconds}") }
    }

    /// Issue #461: with one slot, two checks called together run one after
    /// the other, and on a current-thread runtime, so the waiting call
    /// never blocks the other.
    #[tokio::test]
    async fn run_check_with_one_slot_runs_concurrent_checks_one_at_a_time() {
        let (server, slot_dir) = check_server(1);
        let command = sleep_command(1);
        let ((first, a), (second, b)) = tokio::join!(check(&server, &command, None), check(&server, &command, None));
        assert_eq!(first.is_error, Some(false));
        assert_eq!(second.is_error, Some(false));
        let (waiter, runner) = if a["waited_ms"].as_u64() > b["waited_ms"].as_u64() { (&a, &b) } else { (&b, &a) };
        assert!(runner["ran_ms"].as_u64().unwrap() >= 500, "the sleep must take real time: {runner}");
        assert!(
            waiter["waited_ms"].as_u64().unwrap() + 100 >= runner["ran_ms"].as_u64().unwrap(),
            "the second check must wait out the first: waiter {waiter}, runner {runner}"
        );
        assert_eq!(a["exit_code"], 0);
        assert_eq!(a["slots"], 1);

        let conn = server.conn.lock().unwrap();
        let logged = operations::query_operations(&conn, &operations::HistoryFilter { op_type: Some("check".into()), ..Default::default() }).unwrap();
        assert_eq!(logged.len(), 2);
        assert_eq!(logged[0].detail["command"], command);
        drop(conn);
        let _ = std::fs::remove_dir_all(slot_dir);
    }

    #[tokio::test]
    async fn run_check_returns_a_failing_checks_exit_code_and_output_tail_as_a_normal_result() {
        let (server, slot_dir) = check_server(2);
        let command = if cfg!(windows) {
            "(for /L %i in (1,1,250) do @echo line %i) & echo boom 1>&2 & exit /b 3"
        } else {
            "for i in $(seq 1 250); do echo line $i; done; echo boom >&2; exit 3"
        };
        let (result, json) = check(&server, command, None).await;
        assert_eq!(result.is_error, Some(false), "a failing check is not a tool failure");
        assert_eq!(json["exit_code"], 3, "{json}");
        assert_eq!(json["timed_out"], false);
        let output = json["output"].as_str().unwrap();
        assert!(output.starts_with("[51 earlier lines cut]\n"), "{output}");
        assert!(output.contains("line 250") && output.contains("boom"), "stdout and stderr both land in the output: {output}");
        let _ = std::fs::remove_dir_all(slot_dir);
    }

    #[tokio::test]
    async fn run_check_kills_a_check_at_its_timeout_and_rejects_a_timeout_over_the_maximum() {
        let (server, slot_dir) = check_server(2);
        let started = std::time::Instant::now();
        let (result, json) = check(&server, &sleep_command(8), Some(1)).await;
        assert_eq!(result.is_error, Some(false));
        assert_eq!(json["timed_out"], true, "{json}");
        assert!(json["exit_code"].is_null(), "{json}");
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "the check must be killed, not waited out: {:?}", started.elapsed());

        let (too_long, _) = check(&server, "echo hi", Some(checks::MAX_TIMEOUT_SECONDS + 1)).await;
        assert_eq!(too_long.is_error, Some(true));
        let _ = std::fs::remove_dir_all(slot_dir);
    }

    #[tokio::test]
    async fn wait_for_files_returns_when_the_last_file_lands_and_names_what_is_missing_at_the_timeout() {
        let root = std::env::temp_dir().join(format!("pact-wait-files-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let (server, slot_dir) = check_server(1);
        let server = CoordServer { workspace_root: root.clone(), ..server };
        let wait = |files: &[&str], timeout_seconds| {
            server.wait_for_files(Parameters(WaitForFilesParams { files: files.iter().map(|f| f.to_string()).collect(), timeout_seconds }))
        };
        std::fs::write(root.join("a.py"), "").unwrap();
        let started = std::time::Instant::now();
        let write_later = async {
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            std::fs::write(root.join("b.py"), "").unwrap();
        };
        let (landed, ()) = tokio::join!(wait(&["a.py", "b.py"], None), write_later);
        let landed: serde_json::Value = serde_json::from_str(result_text(&landed.unwrap())).unwrap();
        assert_eq!(landed["missing"], serde_json::json!([]));
        assert!(landed["waited_ms"].as_u64().unwrap() >= 300, "{landed}");
        assert!(started.elapsed() < std::time::Duration::from_secs(10), "it must return when the file lands");

        let absent: serde_json::Value = serde_json::from_str(result_text(&wait(&["a.py", "never.py"], Some(1)).await.unwrap())).unwrap();
        assert_eq!(absent["missing"], serde_json::json!(["never.py"]));
        assert_eq!(wait(&[], None).await.unwrap().is_error, Some(true));
        assert_eq!(wait(&["a.py"], Some(MAX_FILE_WAIT_SECONDS + 1)).await.unwrap().is_error, Some(true));
        let _ = std::fs::remove_dir_all(slot_dir);
        let _ = std::fs::remove_dir_all(root);
    }
}
