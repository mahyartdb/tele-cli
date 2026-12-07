use clap::Parser;
use grammers_client::tl;
use grammers_client::update::Update;
use std::collections::HashMap;
use std::future::Future;
use std::io::Write;
use std::pin::Pin;

use crate::client::ServeShares;
use crate::commands::listen::{
    event_row, getstate_probe_error, handle_stream_failure, is_empty_update, poll_timeout,
    streak_after_update, update_peer, StreamFailureCtx,
};
use crate::error::{TeleError, TeleResult, EXIT_OK};
use crate::executor::GlobalFlags;
use crate::output;

use std::sync::OnceLock;
use std::time::Duration;

pub const SERVE_PROTOCOL: u32 = 1;
pub const SERVE_PROTOCOL_MIN: u32 = 1;

const SERVE_EVENTS: &[&str] = &["NewMessage", "MessageEdited"];

const SERVE_MAX_RECONNECT_ATTEMPTS: u32 = 5;

const SERVE_DEDUPE_CAP: usize = 10_000;

const SERVE_INTAKE_CAPACITY: usize = 64;
const MUTATE_QUEUE_CAPACITY: usize = 64;
const READ_QUEUE_CAPACITY: usize = 64;
const READ_POOL_SIZE: usize = 2;
const RESPONSE_CAPACITY: usize = 64;
const SERVE_OUTPUT_CAPACITY: usize = 256;
const SERVE_MAX_ACCOUNTS: usize = 32;
const ACCOUNT_TICK_CAPACITY: usize = 256;

type ServeResponseSender = tokio::sync::mpsc::Sender<serde_json::Value>;

type ShareMap = std::sync::RwLock<HashMap<String, ServeShares>>;

pub(crate) struct ServePool {
    shares: ShareMap,
    resync: HashMap<String, tokio::sync::mpsc::Sender<()>>,
}

impl ServePool {
    fn shares_for(&self, account: &str) -> Result<ServeShares, serde_json::Value> {
        self.shares
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(account)
            .cloned()
            .ok_or_else(|| {
                err_json(
                    "ServeError",
                    format!("account {account} is not connected right now"),
                )
            })
    }

    fn publish(&self, account: &str, shares: ServeShares) {
        self.shares
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(account.to_string(), shares);
    }

    fn unpublish(&self, account: &str) {
        self.shares
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(account);
    }

    fn served(&self) -> Vec<String> {
        let mut names: Vec<String> = self.resync.keys().cloned().collect();
        names.sort();
        names
    }
}

enum AccountTick {
    Ready {
        name: String,
        identity: Option<serde_json::Value>,
    },
    Reconnected {
        name: String,
    },
    Event {
        ev: serde_json::Value,
        /// Events dropped because the consumer stalled past the send
        /// budget. Carried with the next event so the loss is visible.
        dropped: u32,
    },
    Fatal {
        err: TeleError,
    },
}

pub(crate) const OP_TIMEOUT_SIMPLE: Duration = Duration::from_secs(30);
pub(crate) const OP_TIMEOUT_PAGINATED: Duration = Duration::from_secs(120);

/// How long an account task waits for the main loop to accept an event.
///
/// The wait is bounded because grammers hands the client an unbounded
/// update channel: parking on the send forever would let that channel
/// grow without limit while the consumer (a slow stdout reader) is
/// stuck. Past this budget the event is dropped and counted, and the
/// count rides along with the next event so the driver can see the gap.
const ACCOUNT_TICK_SEND_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) type CappedDedupe<K> = crate::capped_map::CappedMap<K, ()>;
pub(crate) type ServeDedupe = CappedDedupe<(String, i64, i32, i32)>;

pub(crate) fn dedupe_key(
    account: &str,
    chat_id: Option<i64>,
    msg_id: i32,
    pts: i32,
) -> (String, i64, i32, i32) {
    (account.to_string(), chat_id.unwrap_or(0), msg_id, pts)
}

pub(crate) fn serve_dedupe_key(
    account: &str,
    chat_id: Option<i64>,
    msg_id: i32,
    raw: &tl::enums::Update,
) -> Option<(String, i64, i32, i32)> {
    let (_, _, pts) = crate::commands::listen::dedupe_key(chat_id, msg_id, raw)?;
    Some(dedupe_key(account, chat_id, msg_id, pts))
}

pub(crate) const SERVE_MAX_FRAME_LEN: usize = 1024 * 1024;

pub(crate) fn frame_size_error() -> serde_json::Value {
    err_json(
        "ServeError",
        format!("stdin frame exceeds {SERVE_MAX_FRAME_LEN}-byte cap; send smaller requests"),
    )
}

pub(crate) fn scan_serve_bytes(
    chunk: &[u8],
    line: &mut Vec<u8>,
    overflowed: &mut bool,
) -> Vec<Result<String, serde_json::Value>> {
    let mut out = Vec::new();
    for &b in chunk {
        if b == b'\n' {
            if std::mem::take(overflowed) {
                line.clear();
                out.push(Err(frame_size_error()));
            } else {
                let frame = String::from_utf8_lossy(line)
                    .trim_end_matches('\r')
                    .to_string();
                line.clear();
                out.push(Ok(frame));
            }
        } else if line.len() < SERVE_MAX_FRAME_LEN {
            line.push(b);
        } else {
            *overflowed = true;
        }
    }
    out
}

/// Frames still pending when stdin ends: a final line without its newline is
/// a request, so it gets the same scan (and an oversized tail its size error).
/// A cleanly terminated stream leaves nothing and must not produce a frame.
pub(crate) fn flush_serve_tail(
    line: &mut Vec<u8>,
    overflowed: &mut bool,
) -> Vec<Result<String, serde_json::Value>> {
    if line.is_empty() && !*overflowed {
        return Vec::new();
    }
    scan_serve_bytes(b"\n", line, overflowed)
}

pub(crate) const SERVE_SEEN_IDS_CAP: usize = 100_000;

pub(crate) fn check_request_id_capped(
    seen: &mut std::collections::HashSet<u64>,
    id: u64,
    cap: usize,
) -> Result<(), serde_json::Value> {
    if seen.contains(&id) {
        return Err(err_json(
            "ServeError",
            format!("duplicate request id {id}; request ids must be unique per connection"),
        ));
    }
    if seen.len() >= cap {
        return Err(err_json(
            "ServeError",
            format!(
                "request id budget exhausted ({cap} unique ids per connection); reconnect to start a new id space"
            ),
        ));
    }
    seen.insert(id);
    Ok(())
}

pub(crate) fn check_request_id(
    seen: &mut std::collections::HashSet<u64>,
    id: u64,
) -> Result<(), serde_json::Value> {
    check_request_id_capped(seen, id, SERVE_SEEN_IDS_CAP)
}

#[cfg(test)]
pub(crate) fn pts_from_state(state: &grammers_session::updates::State) -> i32 {
    match &state.message_box {
        Some(mb) => match mb {
            grammers_session::updates::MessageBox::Common { pts } => *pts,
            grammers_session::updates::MessageBox::Secondary { qts } => *qts,
            grammers_session::updates::MessageBox::Channel { pts, .. } => *pts,
        },
        None => 0,
    }
}

pub(crate) type ServeFuture =
    Pin<Box<dyn Future<Output = Result<serde_json::Value, serde_json::Value>> + Send>>;

pub(crate) type ServeRunner = fn(ServeShares, serde_json::Value) -> ServeFuture;

pub(crate) type Planner = fn(&str, serde_json::Value) -> Result<Plan, serde_json::Value>;

pub(crate) type SchemaFn = fn() -> serde_json::Value;

pub(crate) fn params_schema<P: rmcp::schemars::JsonSchema>() -> serde_json::Value {
    use rmcp::schemars::generate::SchemaSettings;
    let gen = SchemaSettings::draft2020_12().into_generator();
    let root = gen.into_root_schema_for::<P>();
    serde_json::to_value(root).unwrap_or_else(|_| serde_json::json!({}))
}

#[derive(Debug)]
pub(crate) enum Plan {
    DryRun(serde_json::Value),
    Execute(serde_json::Value),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lane {
    Mutate,
    Read,
}

pub(crate) struct JobCompletionGuard {
    pub(crate) id: u64,
    pub(crate) op: &'static str,
    pub(crate) responses: tokio::sync::mpsc::Sender<serde_json::Value>,
    pub(crate) completed: bool,
    pub(crate) executed: bool,
    pub(crate) retry_unsafe: bool,
    pub(crate) started: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl JobCompletionGuard {
    const DROP_RETRY_BUDGET: std::time::Duration = std::time::Duration::from_secs(2);

    fn emit_undelivered(&mut self) {
        if self.completed {
            return;
        }
        let envelope = undelivered_envelope(
            self.id,
            self.op,
            self.executed
                || (self.retry_unsafe && self.started.load(std::sync::atomic::Ordering::SeqCst)),
        );
        if self.responses.try_send(envelope.clone()).is_ok() {
            return;
        }
        // The response channel is saturated (a full drain is exactly that
        // state). A bare try_send would silently drop the id-correlated
        // envelope, so retry on the current runtime while drain_and_flush
        // keeps freeing slots; give up after a bounded budget so the channel
        // can still close and the drain can finish.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let responses = self.responses.clone();
            handle.spawn(async move {
                let deadline = std::time::Instant::now() + Self::DROP_RETRY_BUDGET;
                while std::time::Instant::now() < deadline {
                    match responses.try_send(envelope.clone()) {
                        Ok(()) => return,
                        Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                        }
                        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => return,
                    }
                }
            });
        }
    }
}

impl Drop for JobCompletionGuard {
    fn drop(&mut self) {
        self.emit_undelivered();
    }
}

struct Job {
    id: u64,
    op: &'static str,
    timeout: Option<Duration>,
    future: ServeFuture,
    guard: JobCompletionGuard,
}

#[allow(unpredictable_function_pointer_comparisons)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OpRoute {
    pub(crate) op: &'static str,
    pub(crate) lane: Lane,
    pub(crate) timeout: Option<Duration>,
    pub(crate) read_only: bool,
    pub(crate) destructive: bool,
    pub(crate) retry_safe: bool,
    pub(crate) summary: &'static str,
    pub(crate) planner: Planner,
    pub(crate) runner: ServeRunner,
    pub(crate) schema_fn: SchemaFn,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct RouteTable {
    map: HashMap<&'static str, OpRoute>,
    names: String,
}

impl RouteTable {
    pub(crate) fn names(&self) -> &str {
        &self.names
    }
    pub(crate) fn find(&self, op: &str) -> Option<OpRoute> {
        self.map.get(op).copied()
    }
}

pub(crate) fn build_route_table() -> RouteTable {
    let routes = serve_op_routes();
    let mut map = HashMap::with_capacity(routes.len());
    let mut names: Vec<String> = Vec::with_capacity(routes.len());
    for r in routes {
        names.push(r.op.to_string());
        map.insert(r.op, r);
    }
    names.sort_unstable();
    let names = names.join(", ");
    RouteTable { map, names }
}

pub(crate) fn route_table() -> &'static RouteTable {
    static TABLE: OnceLock<RouteTable> = OnceLock::new();
    TABLE.get_or_init(build_route_table)
}

pub(crate) fn undelivered_envelope(
    id: u64,
    op: &str,
    may_have_executed: bool,
) -> serde_json::Value {
    let mut error = err_json(
        "StreamDown",
        format!("op {op} abandoned: stream down before response"),
    );
    if may_have_executed {
        error["may_have_executed"] = serde_json::Value::from(true);
    }
    response_err(Some(id), error)
}

fn queue_full_envelope(id: u64, op: &str, lane: Lane) -> serde_json::Value {
    response_err(
        Some(id),
        err_json(
            "QueueFull",
            format!(
                "op {op} rejected: {} lane queue is full; slow down or retry with backoff",
                lane_name(lane)
            ),
        ),
    )
}

const RESPONSE_RETRY_BUDGET: std::time::Duration = std::time::Duration::from_secs(2);
const RESPONSE_RETRY_SLEEP: std::time::Duration = std::time::Duration::from_millis(20);

async fn try_send_with_retry(
    responses: &ServeResponseSender,
    value: serde_json::Value,
    budget: std::time::Duration,
) -> bool {
    if responses.try_send(value.clone()).is_ok() {
        return true;
    }
    let deadline = std::time::Instant::now() + budget;
    while std::time::Instant::now() < deadline {
        match responses.try_send(value.clone()) {
            Ok(()) => return true,
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                tokio::time::sleep(RESPONSE_RETRY_SLEEP).await;
            }
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => return false,
        }
    }
    false
}

async fn send_reply(responses: &ServeResponseSender, id: u64, reply: serde_json::Value) -> bool {
    if try_send_with_retry(responses, reply, RESPONSE_RETRY_BUDGET).await {
        return true;
    }
    output::log_line(
        "warn",
        &format!("serve: dropped reply for request {id}: response channel stayed saturated"),
    );
    false
}

const INLINE_OPS: &[(&str, &str, bool, bool, bool)] = &[
    (
        "ops.list",
        "list every serve op with its hints and summary",
        true,
        false,
        true,
    ),
    ("ping", "liveness probe returning pong", true, false, true),
    (
        "stream.resync",
        "restart the update stream with catch-up replay",
        true,
        false,
        true,
    ),
];

#[derive(Parser)]
pub struct ServeArgs {
    #[arg(
        long,
        value_delimiter = ',',
        default_value = "NewMessage",
        help = "events to stream (subset: NewMessage, MessageEdited)"
    )]
    events: Vec<String>,
    #[arg(
        long,
        default_value_t = false,
        help = "catch up from last persisted update state (replays missed history); default is live-only from now (no replay, no history)"
    )]
    catch_up: bool,
}

#[derive(Debug, PartialEq)]
pub enum ServeIn {
    Hello {
        protocol: u32,
    },
    Action {
        id: u64,
        op: String,
        params: serde_json::Value,
    },
}

pub(crate) fn err_json(kind: &str, message: impl Into<String>) -> serde_json::Value {
    serde_json::json!({ "type": kind, "message": message.into() })
}

pub fn parse_incoming(line: &str) -> Result<ServeIn, serde_json::Value> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Err(err_json("ServeError", "empty line"));
    }
    let value: serde_json::Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(e) => return Err(err_json("ParseError", format!("invalid JSON: {e}"))),
    };
    let Some(obj) = value.as_object() else {
        return Err(err_json("ParseError", "line must be a JSON object"));
    };
    let kind = obj.get("type").and_then(|v| v.as_str()).unwrap_or_default();
    if kind == "hello" {
        let protocol = obj
            .get("protocol")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| err_json("VersionMismatch", "hello requires an integer protocol"))?;
        let protocol = match u32::try_from(protocol) {
            Ok(p) => p,
            Err(_) => return Err(version_error(u32::MAX)),
        };
        if !(SERVE_PROTOCOL_MIN..=SERVE_PROTOCOL).contains(&protocol) {
            return Err(version_error(protocol));
        }
        return Ok(ServeIn::Hello { protocol });
    }
    let id = obj
        .get("id")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| err_json("ServeError", "request requires an integer id"))?;
    let op = obj
        .get("op")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .trim()
        .to_string();
    if op.is_empty() {
        return Err(err_json("ServeError", "request requires a non-empty op"));
    }
    let params = match obj.get("params") {
        None => serde_json::json!({}),
        Some(v) if v.is_object() => v.clone(),
        Some(_) => return Err(err_json("ServeError", "params must be a JSON object")),
    };
    Ok(ServeIn::Action { id, op, params })
}

pub(crate) fn apply_seq(row: &mut serde_json::Value, counter: &mut u64) -> u64 {
    *counter += 1;
    row["seq"] = serde_json::json!(*counter);
    *counter
}

pub fn hello_out_accounts(
    accounts: &[(String, Option<serde_json::Value>)],
    last_seq: Option<u64>,
) -> serde_json::Value {
    let (default_name, default_identity) = accounts
        .first()
        .cloned()
        .unwrap_or_else(|| (String::new(), None));
    let mut out = serde_json::json!({
        "type": "hello",
        "protocol": SERVE_PROTOCOL,
        "min_protocol": SERVE_PROTOCOL_MIN,
        "max_protocol": SERVE_PROTOCOL,
        "account": default_name,
        "last_seq": last_seq,
    });
    if let Some(identity) = default_identity {
        out["identity"] = identity;
    }
    let listed: Vec<serde_json::Value> = accounts
        .iter()
        .map(|(name, identity)| {
            let mut row = serde_json::json!({ "name": name });
            if let Some(identity) = identity {
                row["identity"] = identity.clone();
            }
            row
        })
        .collect();
    out["accounts"] = serde_json::Value::Array(listed);
    out
}

pub(crate) fn select_op_account(
    served: &[String],
    params: &mut serde_json::Value,
) -> Result<String, serde_json::Value> {
    let requested = match params.get("account") {
        None => None,
        Some(serde_json::Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Err(err_json(
                    "ServeError",
                    "account must be a non-empty string when present",
                ));
            }
            Some(trimmed.to_string())
        }
        Some(_) => {
            return Err(err_json(
                "ServeError",
                "account must be a string naming one of the served accounts",
            ))
        }
    };
    if let Some(obj) = params.as_object_mut() {
        obj.remove("account");
    }
    match requested {
        None => {
            if served.len() > 1 {
                Err(err_json(
                    "ServeError",
                    format!(
                        "account is required when multiple accounts are served; this connection serves: {}",
                        served.join(", ")
                    ),
                ))
            } else {
                Ok(served.first().cloned().unwrap_or_default())
            }
        }
        Some(name) => {
            if served.iter().any(|s| s == &name) {
                Ok(name)
            } else {
                Err(err_json(
                    "ServeError",
                    format!(
                        "unknown account {name}; this connection serves: {}",
                        served.join(", ")
                    ),
                ))
            }
        }
    }
}

pub(crate) fn resync_targets(
    served: &[String],
    params: &mut serde_json::Value,
) -> Result<Vec<String>, serde_json::Value> {
    if params.get("account").is_some() || served.len() <= 1 {
        select_op_account(served, params).map(|a| vec![a])
    } else {
        Ok(served.to_vec())
    }
}

pub(crate) fn validate_serve_selection(names: &[String]) -> TeleResult<()> {
    if names.is_empty() {
        return Err(TeleError::Usage(
            "no accounts selected: use --account <name> or --tag <tag>".to_string(),
        ));
    }
    if names.len() > SERVE_MAX_ACCOUNTS {
        return Err(TeleError::Usage(format!(
            "tele serve supports at most {SERVE_MAX_ACCOUNTS} accounts per process, got {}",
            names.len()
        )));
    }
    Ok(())
}

fn last_seq_of(seq: &u64) -> Option<u64> {
    if *seq == 0 {
        None
    } else {
        Some(*seq)
    }
}

pub(crate) struct DeserFailure {
    pub(crate) message: String,
    pub(crate) param: Option<String>,
}

fn field_from_serde_message(msg: &str) -> Option<String> {
    for pat in ["unknown field `", "missing field `", "duplicate field `"] {
        if let Some((_, rest)) = msg.split_once(pat) {
            if let Some(name) = rest.split('`').next() {
                if !name.is_empty() {
                    return Some(name.to_string());
                }
            }
        }
    }
    None
}

fn is_type_error(msg: &str) -> bool {
    msg.contains("invalid type") || msg.contains("invalid value")
}

fn probe_typed_offender<P: serde::de::DeserializeOwned>(raw: &serde_json::Value) -> Option<String> {
    let obj = raw.as_object()?;
    for key in obj.keys() {
        let mut probe = obj.clone();
        probe.remove(key);
        let blames_key = match P::deserialize(&serde_json::Value::Object(probe)) {
            Ok(_) => true,
            Err(e) => !is_type_error(&e.to_string()),
        };
        if blames_key {
            return Some(key.clone());
        }
    }
    None
}

pub(crate) fn deser_params<P: serde::de::DeserializeOwned>(
    raw: &serde_json::Value,
) -> Result<P, DeserFailure> {
    P::deserialize(raw).map_err(|e| {
        let message = e.to_string();
        let mut param = field_from_serde_message(&message);
        if param.is_none() && is_type_error(&message) {
            param = probe_typed_offender::<P>(raw);
        }
        DeserFailure { message, param }
    })
}

pub fn response_ok(id: u64, data: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "type": "response",
        "id": id,
        "ok": true,
        "data": data,
    })
}

pub fn response_err(id: Option<u64>, error: serde_json::Value) -> serde_json::Value {
    let mut out = serde_json::Map::new();
    out.insert("type".into(), serde_json::Value::from("response"));
    if let Some(id) = id {
        out.insert("id".into(), serde_json::json!(id));
    }
    out.insert("ok".into(), serde_json::Value::from(false));
    out.insert("error".into(), error);
    serde_json::Value::Object(out)
}

fn version_error(theirs: u32) -> serde_json::Value {
    err_json(
        "VersionMismatch",
        format!(
            "script protocol {theirs} outside serve range {SERVE_PROTOCOL_MIN}-{SERVE_PROTOCOL}; update one side"
        ),
    )
}

fn identity_json(me: &grammers_client::peer::User) -> serde_json::Value {
    let phone = me.phone().map(crate::commands::account::redact_phone);
    serde_json::json!({
        "user_id": me.id().bare_id(),
        "username": me.username(),
        "first_name": me.first_name(),
        "phone_masked": phone,
    })
}

enum EmitOutcome {
    /// The row was handed to the writer thread; it will be written in order.
    Queued,
    /// The stdout consumer stayed stalled past the budget and the row was
    /// dropped. The drop is counted and surfaced in the shutdown log.
    Dropped,
}

struct JsonlWriter {
    tx: Option<tokio::sync::mpsc::Sender<String>>,
    dropped: std::sync::Arc<std::sync::Mutex<u32>>,
    error: std::sync::Arc<std::sync::Mutex<Option<TeleError>>>,
    handle: std::sync::Arc<std::sync::Mutex<Option<std::thread::JoinHandle<()>>>>,
    stall_budget: std::time::Duration,
}

impl JsonlWriter {
    /// Hand one row to the writer thread, waiting at most `stall_budget`.
    ///
    /// The handoff is bounded because the writer thread parks inside a
    /// blocking `writeln!` on a consumer that stopped reading: awaiting a
    /// per-line ack forever would hang the main loop, drain, and EOF
    /// shutdown alike. A row that cannot be handed over in time is dropped
    /// and counted (its correlation id then never appears on stdout).
    async fn emit(&self, value: &serde_json::Value) -> TeleResult<EmitOutcome> {
        let line = serde_json::to_string(value).map_err(TeleError::from)?;
        let Some(tx) = self.tx.as_ref() else {
            // Unreachable under the owner protocol: tx is only taken by
            // finish()/Drop, which hold exclusive &mut self. Kept defensive;
            // the wording names the invariant instead of claiming a panic
            // happened.
            return Err(TeleError::TaskPanic(
                "serve emit called after the writer was finished".to_string(),
            ));
        };
        match tokio::time::timeout(self.stall_budget, tx.send(line)).await {
            Ok(Ok(())) => Ok(EmitOutcome::Queued),
            Ok(Err(_)) => Err(self.writer_error()),
            Err(_) => {
                let dropped = self.add_dropped(1);
                output::log_line(
                    "warn",
                    &format!(
                        "serve: dropped a row: stdout stayed stalled for {}s ({dropped} dropped in total)",
                        self.stall_budget.as_secs()
                    ),
                );
                Ok(EmitOutcome::Dropped)
            }
        }
    }

    /// Close the writer and wait until every queued row is flushed, never
    /// past `deadline`.
    ///
    /// The writer channel has exactly one sender (this value), so closing it
    /// is what ends the writer thread. The op workers' response senders are
    /// unrelated to the writer flush, but they must already be gone so no
    /// response can still arrive behind it.
    async fn finish(mut self, deadline: tokio::time::Instant) -> Option<TeleError> {
        self.tx.take();
        let handle = self.handle.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(handle) = handle {
            // The writer thread can be inside a write to a consumer that
            // stopped reading, so the join is bounded: a reader that never
            // drains must not keep the process alive after the stream ends.
            let (done_tx, done_rx) = tokio::sync::oneshot::channel();
            let spawned = std::thread::Builder::new()
                .name("serve-writer-join".to_string())
                .spawn(move || {
                    let _ = handle.join();
                    let _ = done_tx.send(());
                });
            match spawned {
                Ok(_) => {
                    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                    match tokio::time::timeout(remaining, done_rx).await {
                        Ok(_) => {}
                        Err(_) => output::log_line(
                            "warn",
                            "serve: stdout did not drain before the shutdown deadline",
                        ),
                    }
                }
                Err(e) => output::log_line(
                    "warn",
                    &format!("serve: could not join the jsonl writer: {e}"),
                ),
            }
        }
        self.take_diagnostics()
    }

    fn take_diagnostics(&self) -> Option<TeleError> {
        log_writer_diagnostics(&self.dropped, &self.error)
    }

    #[cfg(test)]
    fn take_dropped(&self) -> u32 {
        let mut guard = self.dropped.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *guard)
    }

    fn add_dropped(&self, delta: u32) -> u32 {
        let mut guard = self.dropped.lock().unwrap_or_else(|e| e.into_inner());
        *guard = guard.saturating_add(delta);
        *guard
    }

    fn writer_error(&self) -> TeleError {
        let guard = self.error.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(e) if e.is_broken_pipe() => TeleError::BrokenPipe,
            Some(e) => TeleError::Other(e.message()),
            None => TeleError::TaskPanic("serve writer thread stopped".to_string()),
        }
    }
}

fn log_writer_diagnostics(
    dropped: &std::sync::Arc<std::sync::Mutex<u32>>,
    error: &std::sync::Arc<std::sync::Mutex<Option<TeleError>>>,
) -> Option<TeleError> {
    let stranded = {
        let mut guard = dropped.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *guard)
    };
    if stranded > 0 {
        output::log_line(
            "warn",
            &format!("serve: {stranded} row(s) were dropped before the stream ended"),
        );
    }
    let err = error.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(err) = &err {
        if !err.is_broken_pipe() {
            output::log_line(
                "error",
                &format!("serve: stdout writer failed: {}", err.message()),
            );
        }
    }
    err.filter(|e| !e.is_broken_pipe())
}

impl Drop for JsonlWriter {
    fn drop(&mut self) {
        // Reached when no async finish() can run (Ctrl+C drops the serve
        // future, and several error paths return early). Closing the sender
        // is what ends the writer thread; the join runs on a helper thread
        // so a stalled stdout cannot block process teardown.
        self.tx.take();
        let handle = self.handle.lock().unwrap_or_else(|e| e.into_inner()).take();
        // Publish the drop count synchronously: if teardown ends the process
        // before the detached join finishes, the loss must still be visible.
        let stranded = {
            let mut guard = self.dropped.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        if stranded > 0 {
            output::log_line(
                "warn",
                &format!("serve: {stranded} row(s) were dropped before the stream ended"),
            );
        }
        let dropped = std::sync::Arc::clone(&self.dropped);
        let error = std::sync::Arc::clone(&self.error);
        if let Some(handle) = handle {
            let spawned = std::thread::Builder::new()
                .name("serve-writer-join".to_string())
                .spawn(move || {
                    let _ = handle.join();
                    // finish() reports these on the EOF path; a teardown
                    // that skips finish() must not lose the drop count or
                    // a non-broken-pipe writer failure. stderr only, and
                    // the slots are taken so a later finish() cannot
                    // double-log.
                    log_writer_diagnostics(&dropped, &error);
                });
            if let Err(e) = spawned {
                output::log_line(
                    "warn",
                    &format!("serve: could not join the jsonl writer: {e}"),
                );
            }
        } else {
            // finish() already joined the thread and must have logged the
            // diagnostics; nothing left to report here.
            log_writer_diagnostics(&dropped, &error);
        }
    }
}

/// One writer thread owns stdout for the whole serve run, so rows keep the
/// order they were submitted in and the queue bound is the only buffer
/// between the op lanes and stdout.
fn spawn_writer<F, W>(open: F, capacity: usize, stall_budget: std::time::Duration) -> JsonlWriter
where
    F: FnOnce() -> W + Send + 'static,
    W: Write,
{
    let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(capacity);
    let error = std::sync::Arc::new(std::sync::Mutex::new(None));
    let writer_error = std::sync::Arc::clone(&error);
    let handle = std::thread::Builder::new()
        .name("serve-jsonl-writer".to_string())
        .spawn(move || {
            let mut out = open();
            while let Some(line) = rx.blocking_recv() {
                let written = writeln!(out, "{line}")
                    .and_then(|()| out.flush())
                    .map_err(TeleError::from);
                if let Err(e) = written {
                    *writer_error
                        .lock()
                        .unwrap_or_else(|inner| inner.into_inner()) = Some(e);
                    break;
                }
            }
        })
        .expect("spawn serve jsonl writer thread");
    JsonlWriter {
        tx: Some(tx),
        dropped: std::sync::Arc::new(std::sync::Mutex::new(0)),
        error,
        handle: std::sync::Arc::new(std::sync::Mutex::new(Some(handle))),
        stall_budget,
    }
}

fn spawn_jsonl_writer() -> JsonlWriter {
    spawn_writer(
        || std::io::stdout().lock(),
        SERVE_OUTPUT_CAPACITY,
        SERVE_WRITE_STALL_BUDGET,
    )
}

#[macro_export]
macro_rules! serve_runner {
    ($name:ident, $core:path, $params:ty) => {
        fn $name(
            shares: $crate::client::ServeShares,
            raw: serde_json::Value,
        ) -> $crate::commands::serve::ServeFuture {
            Box::pin(async move {
                let params: $params = $crate::commands::serve::deser_params(&raw).map_err(|f| {
                    let mut err = $crate::commands::serve::err_json(
                        "ServeError",
                        format!("params: {}", f.message),
                    );
                    if let Some(p) = f.param {
                        err["param"] = serde_json::Value::from(p);
                    }
                    err
                })?;
                $core(&shares, params).await.map_err(|e| e.as_json())
            })
        }
    };
}

#[macro_export]
macro_rules! serve_route {
    ($op:literal, $lane:expr, $timeout:expr, $read_only:expr, $destructive:expr, $retry_safe:expr, $summary:literal, $params:ty, $args:ty, $validate:expr, $dry:expr, $runner:expr, $schema:expr) => {
        $crate::commands::serve::OpRoute {
            op: $op,
            lane: $lane,
            timeout: $timeout,
            read_only: $read_only,
            destructive: $destructive,
            retry_safe: $retry_safe,
            summary: $summary,
            planner: |op: &str, raw: serde_json::Value| {
                let parsed: $params = $crate::commands::serve::prep(op, raw.clone())?;
                let args: $args = (&parsed).into();
                $validate(&args).map_err(|e| e.as_json())?;
                if parsed.dry_run {
                    return Ok($crate::commands::serve::Plan::DryRun(
                        $dry(&args).map_err(|e| e.as_json())?,
                    ));
                }
                Ok($crate::commands::serve::Plan::Execute(raw))
            },
            runner: $runner,
            schema_fn: $schema,
        }
    };
}

pub(crate) fn serve_op_routes() -> Vec<OpRoute> {
    let mut routes = crate::commands::msg::msg_serve_routes();
    routes.extend(crate::commands::dialog::dialog_serve_routes());
    routes.extend(crate::commands::cache::cache_serve_routes());
    routes.extend(crate::commands::topic::topic_serve_routes());
    routes.extend(crate::commands::profile::profile_serve_routes());
    routes.extend(crate::commands::privacy::privacy_serve_routes());
    routes.extend(crate::commands::contact::contact_serve_routes());
    routes.extend(crate::commands::stickers::stickers_serve_routes());
    routes.extend(crate::commands::stories::stories_serve_routes());
    routes.extend(crate::commands::raw::raw_serve_routes());
    routes.extend(crate::commands::chat::chat_serve_routes());
    routes.extend(crate::commands::account::account_serve_routes());
    routes
}

pub(crate) fn prep<P: serde::de::DeserializeOwned>(
    op: &str,
    raw: serde_json::Value,
) -> Result<P, serde_json::Value> {
    deser_params(&raw).map_err(|f| {
        let mut err = err_json(
            "ServeError",
            format!("op {op}: invalid params: {}", f.message),
        );
        if let Some(p) = f.param {
            err["param"] = serde_json::Value::from(p);
        }
        err
    })
}

fn not_implemented(op: &str) -> serde_json::Value {
    err_json(
        "NotImplemented",
        format!(
            "unknown op {op}; supported ops: ping, stream.resync, ops.list, {}",
            route_table().names()
        ),
    )
}

fn find_route(op: &str) -> Option<OpRoute> {
    route_table().find(op)
}

async fn execute_job(job: Job) -> (serde_json::Value, JobCompletionGuard) {
    let Job {
        id,
        op,
        timeout,
        future,
        mut guard,
    } = job;
    let started = std::sync::Arc::clone(&guard.started);
    let future = async move {
        started.store(true, std::sync::atomic::Ordering::SeqCst);
        future.await
    };
    let outcome = match timeout {
        Some(limit) => match tokio::time::timeout(limit, future).await {
            Ok(outcome) => outcome,
            Err(_) => {
                let mut err = err_json("Timeout", format!("op {op} timed out after {limit:?}"));
                err["may_have_executed"] = serde_json::Value::from(true);
                return (response_err(Some(id), err), guard);
            }
        },
        None => future.await,
    };
    // The op ran to completion; if the reply is then destroyed by a drain
    // abort the StreamDown must not claim otherwise, or drivers retry it.
    guard.executed = true;
    let value = match outcome {
        Ok(data) => response_ok(id, data),
        Err(error) => response_err(Some(id), error),
    };
    (value, guard)
}

async fn job_worker(
    mut jobs: tokio::sync::mpsc::Receiver<Job>,
    responses: tokio::sync::mpsc::Sender<serde_json::Value>,
) {
    while let Some(job) = jobs.recv().await {
        let (value, mut guard) = execute_job(job).await;
        if responses.send(value).await.is_ok() {
            guard.completed = true;
        }
    }
}

fn validate_no_params(op: &str, params: &serde_json::Value) -> Result<(), serde_json::Value> {
    let empty = params.as_object().map(|o| o.is_empty()).unwrap_or(false);
    if empty {
        Ok(())
    } else {
        Err(err_json("ServeError", format!("{op} takes no parameters")))
    }
}

fn op_group(op: &str) -> &str {
    if op.contains('.') {
        "transport"
    } else {
        op.split(' ').next().unwrap_or(op)
    }
}

pub(crate) fn ops_list_data() -> serde_json::Value {
    let mut rows: Vec<(String, serde_json::Value)> = Vec::new();
    for r in serve_op_routes() {
        rows.push((
            r.op.to_string(),
            serde_json::json!({
                "op": r.op,
                "summary": r.summary,
                "group": op_group(r.op),
                "read_only": r.read_only,
                "destructive": r.destructive,
                "retry_safe": r.retry_safe,
            }),
        ));
    }
    for (op, summary, read_only, destructive, retry_safe) in INLINE_OPS {
        rows.push((
            (*op).to_string(),
            serde_json::json!({
                "op": op,
                "summary": summary,
                "group": "transport",
                "read_only": read_only,
                "destructive": destructive,
                "retry_safe": retry_safe,
            }),
        ));
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    serde_json::json!({ "ops": rows.into_iter().map(|(_, v)| v).collect::<Vec<_>>() })
}

fn confirm_requested(raw: &serde_json::Value) -> bool {
    matches!(raw.get("confirm"), Some(serde_json::Value::Bool(true)))
}

fn strip_confirm(raw: &mut serde_json::Value) {
    if let Some(obj) = raw.as_object_mut() {
        obj.remove("confirm");
    }
}

fn confirm_required_error(op: &str, would: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "type": "ConfirmRequired",
        "message": format!("op {op} is destructive and requires confirm:true"),
        "would": would,
    })
}

pub(crate) fn apply_confirm_gate(
    op: &str,
    destructive: bool,
    planner: Planner,
    raw: &mut serde_json::Value,
) -> Result<(), serde_json::Value> {
    if destructive && !confirm_requested(raw) {
        let mut probe = raw.clone();
        if let Some(obj) = probe.as_object_mut() {
            obj.insert("dry_run".to_string(), serde_json::Value::Bool(true));
        }
        // A planner rejection (bad params) would otherwise hand the driver an
        // empty `would` and cost a round-trip to learn why; carry the reason
        // alongside the unchanged preview payload.
        let (would, would_error) = match planner(op, probe) {
            Ok(Plan::DryRun(data)) => (data, None),
            Ok(Plan::Execute(_)) => (serde_json::json!({}), None),
            Err(error) => (serde_json::json!({}), Some(error)),
        };
        strip_confirm(raw);
        let mut envelope = confirm_required_error(op, would);
        if let Some(error) = would_error {
            envelope["would_error"] = error;
        }
        return Err(envelope);
    }
    strip_confirm(raw);
    Ok(())
}

enum LaneSend {
    Queued,
    QueueFull(Job),
    Closed,
}

fn try_send_to_lane(
    job: Job,
    lane: Lane,
    mutations: &tokio::sync::mpsc::Sender<Job>,
    reads: &[tokio::sync::mpsc::Sender<Job>],
    read_counter: &std::sync::atomic::AtomicUsize,
    pending: &DispatcherPending,
) -> LaneSend {
    let id = job.id;
    match lane {
        Lane::Mutate => match mutations.try_send(job) {
            Ok(()) => {
                mark_answered(pending, id);
                LaneSend::Queued
            }
            Err(tokio::sync::mpsc::error::TrySendError::Full(job)) => LaneSend::QueueFull(job),
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => LaneSend::Closed,
        },
        Lane::Read => {
            if reads.is_empty() {
                return LaneSend::Closed;
            }
            let idx = read_counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                % reads.len().max(1);
            match reads[idx].try_send(job) {
                Ok(()) => {
                    mark_answered(pending, id);
                    LaneSend::Queued
                }
                Err(tokio::sync::mpsc::error::TrySendError::Full(returned)) => {
                    if reads.len() > 1 {
                        let sibling = (idx + 1) % reads.len();
                        match reads[sibling].try_send(returned) {
                            Ok(()) => {
                                mark_answered(pending, id);
                                LaneSend::Queued
                            }
                            Err(tokio::sync::mpsc::error::TrySendError::Full(job)) => {
                                LaneSend::QueueFull(job)
                            }
                            Err(tokio::sync::mpsc::error::TrySendError::Closed(job)) => {
                                // The primary was merely full; a dead sibling
                                // does not make the job undeliverable, so keep
                                // the retryable QueueFull signal.
                                LaneSend::QueueFull(job)
                            }
                        }
                    } else {
                        LaneSend::QueueFull(returned)
                    }
                }
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => LaneSend::Closed,
            }
        }
    }
}

fn lane_name(lane: Lane) -> &'static str {
    match lane {
        Lane::Mutate => "mutate",
        Lane::Read => "read",
    }
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_action(
    pool: &ServePool,
    served: &[String],
    mutations: &tokio::sync::mpsc::Sender<Job>,
    reads: &[tokio::sync::mpsc::Sender<Job>],
    read_counter: &std::sync::atomic::AtomicUsize,
    responses: &tokio::sync::mpsc::Sender<serde_json::Value>,
    pending: &DispatcherPending,
    id: u64,
    op: &str,
    params: serde_json::Value,
) -> TeleResult<()> {
    if op == "ping" {
        let response = response_ok(id, serde_json::json!({ "pong": true }));
        send_answered_reply(pending, responses, id, response).await;
        return Ok(());
    }
    if op == "stream.resync" {
        let mut params = params;
        let selected = match resync_targets(served, &mut params) {
            Ok(a) => a,
            Err(error) => {
                let response = response_err(Some(id), error);
                send_answered_reply(pending, responses, id, response).await;
                return Ok(());
            }
        };
        if let Err(error) = validate_no_params(op, &params) {
            let response = response_err(Some(id), error);
            send_answered_reply(pending, responses, id, response).await;
            return Ok(());
        }
        for name in &selected {
            if let Some(tx) = pool.resync.get(name) {
                // try_send: a full 1-slot buffer already means a resync is
                // pending for that account; a second queued request adds
                // nothing and send().await here would stall the whole
                // sequential dispatcher while the account is mid-reconnect
                // or flood-wait (its receiver is only polled in the event
                // loop), eventually hanging EOF shutdown.
                let _ = tx.try_send(());
            }
        }
        let response = response_ok(id, serde_json::json!({ "resync": "started" }));
        send_answered_reply(pending, responses, id, response).await;
        return Ok(());
    }
    if op == "ops.list" {
        if let Err(error) = validate_no_params(op, &params) {
            let response = response_err(Some(id), error);
            send_answered_reply(pending, responses, id, response).await;
            return Ok(());
        }
        let response = response_ok(id, ops_list_data());
        send_answered_reply(pending, responses, id, response).await;
        return Ok(());
    }
    let Some(route) = find_route(op) else {
        let response = response_err(Some(id), not_implemented(op));
        send_answered_reply(pending, responses, id, response).await;
        return Ok(());
    };
    let mut raw = params;
    let account = match select_op_account(served, &mut raw) {
        Ok(a) => a,
        Err(error) => {
            let response = response_err(Some(id), error);
            send_answered_reply(pending, responses, id, response).await;
            return Ok(());
        }
    };
    if let Err(error) = apply_confirm_gate(op, route.destructive, route.planner, &mut raw) {
        let response = response_err(Some(id), error);
        send_answered_reply(pending, responses, id, response).await;
        return Ok(());
    }
    match (route.planner)(op, raw) {
        Err(error) => {
            let response = response_err(Some(id), error);
            send_answered_reply(pending, responses, id, response).await;
            Ok(())
        }
        Ok(Plan::DryRun(data)) => {
            let response = response_ok(id, data);
            send_answered_reply(pending, responses, id, response).await;
            Ok(())
        }
        Ok(Plan::Execute(raw)) => {
            let shares = match pool.shares_for(&account) {
                Ok(shares) => shares,
                Err(error) => {
                    let response = response_err(Some(id), error);
                    send_answered_reply(pending, responses, id, response).await;
                    return Ok(());
                }
            };
            let job = Job {
                id,
                op: route.op,
                timeout: route.timeout,
                future: (route.runner)(shares, raw),
                guard: JobCompletionGuard {
                    id,
                    op: route.op,
                    responses: responses.clone(),
                    completed: false,
                    executed: false,
                    retry_unsafe: !route.retry_safe,
                    started: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                },
            };
            // The lane hand-off marks the id Answered before returning: the
            // queued Job's guard owns the answer, and an abort after the
            // hand-off must not leave the id for the EOF sweep to answer a
            // second time.
            let send_result =
                try_send_to_lane(job, route.lane, mutations, reads, read_counter, pending);
            match send_result {
                LaneSend::Queued => {}
                LaneSend::QueueFull(mut job) => {
                    let id = job.guard.id;
                    let op = job.guard.op;
                    let lane = route.lane;
                    job.guard.completed = true;
                    drop(job);
                    let envelope = queue_full_envelope(id, op, lane);
                    if try_send_with_retry(responses, envelope, RESPONSE_RETRY_BUDGET).await {
                        mark_answered(pending, id);
                    } else {
                        output::log_line(
                            "warn",
                            &format!(
                                "serve: dropped QueueFull reply for request {id} ({op}): response channel stayed saturated",
                            ),
                        );
                    }
                }
                LaneSend::Closed => {
                    // The dropped job's guard answered StreamDown on the way
                    // out, so the id has an owner even though the lane is
                    // gone.
                    mark_answered(pending, id);
                    output::log_line("warn", "serve: op queue closed before dispatch");
                }
            }
            Ok(())
        }
    }
}

/// Held back from the dispatcher wait and from drain phase 1 so the
/// abandoned-id sweep and the aborted guards' StreamDown flush always have a
/// live budget; it must cover the guard's own 2s response retry budget.
const SWEEP_RESERVE: std::time::Duration = std::time::Duration::from_millis(2_500);
/// Nothing polls the response channel while the dispatcher is being awaited,
/// so waiting out the whole budget starves inline replies blocked in
/// try_send_with_retry and leaves the drain no time to flush replies the
/// workers already computed. The sweep owns whatever the dispatcher did not
/// finish, so a wait past this cap buys nothing.
const DISPATCH_WAIT_CAP: std::time::Duration = std::time::Duration::from_secs(1);
/// The stdout writer thread parks inside a blocking writeln! when the
/// consumer stops reading; an emit that cannot hand its row over within
/// this budget drops the row and counts it instead of parking the caller
/// (and with it the whole serve loop) forever.
const SERVE_WRITE_STALL_BUDGET: std::time::Duration = std::time::Duration::from_secs(30);
const SERVE_FLUSH_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);

/// Hand one row to the writer inside a bounded window. A stall past the
/// window drops the row, counts it, and keeps draining: the deadline is the
/// caller's remaining budget, not a reason to abandon responses already in
/// hand.
async fn emit_bounded(
    writer: &JsonlWriter,
    value: &serde_json::Value,
    window: Duration,
) -> TeleResult<()> {
    match tokio::time::timeout(window, writer.emit(value)).await {
        Ok(outcome) => outcome.map(|_| ()),
        Err(_) => {
            let dropped = writer.add_dropped(1);
            output::log_line(
                "warn",
                &format!(
                    "serve: dropped a row at the drain deadline: stdout stayed stalled ({dropped} dropped in total)"
                ),
            );
            Ok(())
        }
    }
}

fn abort_workers(workers: &mut Vec<tokio::task::JoinHandle<()>>) {
    for worker in workers.drain(..) {
        worker.abort();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingState {
    Queued,
    Claimed,
    Answered,
}

struct PendingEntry {
    op: String,
    state: PendingState,
}

/// Ids handed to the dispatcher. A queued id has no Job, so no
/// JobCompletionGuard speaks for it if the stream ends first; a claimed id has
/// no guard either while dispatch_action is awaiting a reply or a lane slot.
/// The EOF sweep answers everything that never reached Answered.
type DispatcherPending = std::sync::Arc<std::sync::Mutex<HashMap<u64, PendingEntry>>>;

fn pending_lock(
    pending: &DispatcherPending,
) -> std::sync::MutexGuard<'_, HashMap<u64, PendingEntry>> {
    pending.lock().unwrap_or_else(|e| e.into_inner())
}

fn mark_claimed(pending: &DispatcherPending, id: u64) {
    if let Some(entry) = pending_lock(pending).get_mut(&id) {
        entry.state = PendingState::Claimed;
    }
}

fn mark_answered(pending: &DispatcherPending, id: u64) {
    if let Some(entry) = pending_lock(pending).get_mut(&id) {
        entry.state = PendingState::Answered;
    }
}

fn remove_answered(pending: &DispatcherPending, id: u64) {
    let mut map = pending_lock(pending);
    if map
        .get(&id)
        .is_some_and(|entry| entry.state == PendingState::Answered)
    {
        map.remove(&id);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DispatchEnqueue {
    Queued,
    Full,
    Closed,
}

/// Register and hand one action to the dispatcher. Registration happens
/// BEFORE the hand-off: the dispatcher can claim and answer the id before the
/// main loop regains control, and a late insert would leave a stale entry the
/// EOF sweep answers a second time.
fn enqueue_dispatch(
    pending: &DispatcherPending,
    dispatch_tx: &tokio::sync::mpsc::Sender<(u64, String, serde_json::Value)>,
    id: u64,
    op: &str,
    params: serde_json::Value,
) -> DispatchEnqueue {
    pending_lock(pending).insert(
        id,
        PendingEntry {
            op: op.to_string(),
            state: PendingState::Queued,
        },
    );
    match dispatch_tx.try_send((id, op.to_string(), params)) {
        Ok(()) => DispatchEnqueue::Queued,
        Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
            pending_lock(pending).remove(&id);
            DispatchEnqueue::Full
        }
        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
            pending_lock(pending).remove(&id);
            DispatchEnqueue::Closed
        }
    }
}

async fn send_answered_reply(
    pending: &DispatcherPending,
    responses: &ServeResponseSender,
    id: u64,
    reply: serde_json::Value,
) {
    if send_reply(responses, id, reply).await {
        mark_answered(pending, id);
    }
}

/// Answer ids the dispatcher queued or claimed but never answered. Runs on
/// the EOF path after the dispatcher is stopped and awaited, so no inline
/// reply can still be in flight; a row the stalled stdout cannot take is
/// dropped and counted like any other emit.
async fn emit_abandoned_dispatch(
    writer: &JsonlWriter,
    pending: &DispatcherPending,
    deadline: tokio::time::Instant,
) {
    let mut abandoned: Vec<(u64, String)> = {
        let mut map = pending_lock(pending);
        std::mem::take(&mut *map)
            .into_iter()
            .filter(|(_, entry)| entry.state != PendingState::Answered)
            .map(|(id, entry)| (id, entry.op))
            .collect()
    };
    abandoned.sort_by_key(|(id, _)| *id);
    for (id, op) in abandoned {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        // A writer failure at this point surfaces through finish()/Drop
        // diagnostics; the sweep itself must keep answering remaining ids.
        let _ = emit_bounded(writer, &undelivered_envelope(id, &op, false), remaining).await;
    }
}

/// Stop the dispatcher and answer every id it queued or claimed but never
/// answered. The wait keeps `SWEEP_RESERVE` back from the deadline and is
/// capped at `DISPATCH_WAIT_CAP`; after abort the task is awaited so no
/// inline reply is still in flight when the registry is taken.
async fn shutdown_dispatcher(
    dispatcher: &mut tokio::task::JoinHandle<()>,
    writer: &JsonlWriter,
    pending: &DispatcherPending,
    deadline: tokio::time::Instant,
) {
    let wait = deadline
        .saturating_duration_since(tokio::time::Instant::now())
        .saturating_sub(SWEEP_RESERVE)
        .min(DISPATCH_WAIT_CAP);
    if tokio::time::timeout(wait, &mut *dispatcher).await.is_err() {
        dispatcher.abort();
        let _ = (&mut *dispatcher).await;
    }
    emit_abandoned_dispatch(writer, pending, deadline).await;
}

async fn drain_and_flush(
    workers: &mut Vec<tokio::task::JoinHandle<()>>,
    writer: &JsonlWriter,
    response_rx: &mut tokio::sync::mpsc::Receiver<serde_json::Value>,
) -> TeleResult<()> {
    let deadline = tokio::time::Instant::now() + SERVE_FLUSH_BUDGET;
    drain_and_flush_until(workers, writer, response_rx, deadline).await
}

async fn drain_and_flush_until(
    workers: &mut Vec<tokio::task::JoinHandle<()>>,
    writer: &JsonlWriter,
    response_rx: &mut tokio::sync::mpsc::Receiver<serde_json::Value>,
    flush_deadline: tokio::time::Instant,
) -> TeleResult<()> {
    let now = tokio::time::Instant::now();
    let abort_at = now
        + flush_deadline
            .saturating_duration_since(now)
            .saturating_sub(SWEEP_RESERVE);
    // Phase 1: flush completed responses up to the abort point.
    loop {
        let now = tokio::time::Instant::now();
        if now >= abort_at {
            break;
        }
        let deadline = tokio::time::sleep_until(abort_at);
        tokio::pin!(deadline);
        // The select only waits for a response or the abort point. The emit
        // runs after it with a window measured from the current clock, so a
        // response that arrives late cannot inherit the window from loop
        // entry and push the emit past the flush deadline.
        let received = tokio::select! {
            biased;
            maybe = response_rx.recv() => maybe,
            _ = &mut deadline => break,
        };
        let Some(value) = received else {
            break;
        };
        let window = abort_at.saturating_duration_since(tokio::time::Instant::now());
        if let Err(e) = emit_bounded(writer, &value, window).await {
            abort_workers(workers);
            return Err(e);
        }
    }
    abort_workers(workers);
    // Phase 2: sweep the StreamDown envelopes the aborted jobs' guards
    // enqueue on drop, until the flush deadline or the channel closes.
    loop {
        let now = tokio::time::Instant::now();
        if now >= flush_deadline {
            break;
        }
        let remaining = flush_deadline.saturating_duration_since(now);
        match tokio::time::timeout(remaining, response_rx.recv()).await {
            Ok(Some(value)) => {
                let window = flush_deadline.saturating_duration_since(tokio::time::Instant::now());
                emit_bounded(writer, &value, window).await?;
            }
            Ok(None) | Err(_) => break,
        }
    }
    Ok(())
}

fn event_kind_allowed(update: &Update, kinds: &[String]) -> Option<&'static str> {
    match update {
        Update::NewMessage(_) => kinds
            .iter()
            .any(|k| k == "NewMessage")
            .then_some("NewMessage"),
        Update::MessageEdited(_) => kinds
            .iter()
            .any(|k| k == "MessageEdited")
            .then_some("MessageEdited"),
        _ => None,
    }
}

pub async fn run(args: &ServeArgs, flags: &GlobalFlags) -> TeleResult<i32> {
    for e in &args.events {
        if !SERVE_EVENTS.contains(&e.as_str()) {
            return Err(TeleError::Usage(format!(
                "unknown --events entry {e}; serve supports {} (full allowlist stays on tele listen)",
                SERVE_EVENTS.join(",")
            )));
        }
    }
    let mut names = crate::executor::select_accounts(flags)?;
    names.sort();
    names.dedup();
    validate_serve_selection(&names)?;
    if flags.dry_run {
        output::log_line("info", "[dry-run] would serve duplex JSONL");
        if flags.json || flags.jsonl {
            for name in &names {
                output::print_json_result(&event_row(
                    "Serve",
                    name,
                    None,
                    None,
                    Some(serde_json::json!({
                        "dry_run": true,
                        "would": format!(
                            "stream {} updates from account {name}",
                            args.events.join(",")
                        ),
                        "protocol": SERVE_PROTOCOL,
                    })),
                ))?;
            }
        }
        return Ok(EXIT_OK);
    }

    let config_path = flags.config_path.clone();
    let cfg = crate::config::load_config(config_path.as_deref())?;
    let connect_slots = std::sync::Arc::new(tokio::sync::Semaphore::new(
        crate::executor::effective_parallel(flags.parallel, cfg.parallel_max)? as usize,
    ));
    let creds = crate::config::credentials().map_err(|e| TeleError::Config(e.to_string()))?;
    let writer = spawn_jsonl_writer();

    let (tx, mut rx) =
        tokio::sync::mpsc::channel::<Result<String, serde_json::Value>>(SERVE_INTAKE_CAPACITY);
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut stdin = tokio::io::stdin();
        let mut line: Vec<u8> = Vec::with_capacity(4096);
        let mut overflowed = false;
        let mut chunk = vec![0u8; 4096];
        loop {
            match stdin.read(&mut chunk).await {
                Ok(0) | Err(_) => {
                    for frame in flush_serve_tail(&mut line, &mut overflowed) {
                        if tx.send(frame).await.is_err() {
                            return;
                        }
                    }
                    break;
                }
                Ok(n) => {
                    for frame in scan_serve_bytes(&chunk[..n], &mut line, &mut overflowed) {
                        if tx.send(frame).await.is_err() {
                            return;
                        }
                    }
                }
            }
        }
    });

    let mut pool = ServePool {
        shares: std::sync::RwLock::new(HashMap::new()),
        resync: HashMap::new(),
    };
    let mut resync_rxs: HashMap<String, tokio::sync::mpsc::Receiver<()>> = HashMap::new();
    for name in &names {
        let (resync_tx, resync_rx) = tokio::sync::mpsc::channel::<()>(1);
        pool.resync.insert(name.clone(), resync_tx);
        resync_rxs.insert(name.clone(), resync_rx);
    }
    let pool = std::sync::Arc::new(pool);

    let (tick_tx, mut tick_rx) = tokio::sync::mpsc::channel::<AccountTick>(ACCOUNT_TICK_CAPACITY);
    for name in &names {
        tokio::spawn(account_task(
            name.clone(),
            args.events.clone(),
            args.catch_up,
            creds.clone(),
            config_path.clone(),
            std::sync::Arc::clone(&pool),
            std::sync::Arc::clone(&connect_slots),
            resync_rxs.remove(name).expect("resync receiver"),
            tick_tx.clone(),
        ));
    }
    drop(tick_tx);

    let (mutations, mutation_rx) = tokio::sync::mpsc::channel::<Job>(MUTATE_QUEUE_CAPACITY);
    let mut read_senders = Vec::with_capacity(READ_POOL_SIZE);
    let mut read_receivers = Vec::with_capacity(READ_POOL_SIZE);
    for _ in 0..READ_POOL_SIZE {
        let (tx, rx) = tokio::sync::mpsc::channel::<Job>(READ_QUEUE_CAPACITY);
        read_senders.push(tx);
        read_receivers.push(rx);
    }
    let (response_tx, mut response_rx) =
        tokio::sync::mpsc::channel::<serde_json::Value>(RESPONSE_CAPACITY);
    let mut workers = Vec::new();
    workers.push(tokio::spawn(job_worker(mutation_rx, response_tx.clone())));
    for rx in read_receivers {
        workers.push(tokio::spawn(job_worker(rx, response_tx.clone())));
    }
    let (dispatch_tx, mut dispatch_rx) =
        tokio::sync::mpsc::channel::<(u64, String, serde_json::Value)>(SERVE_INTAKE_CAPACITY);
    let dispatcher_pending: DispatcherPending =
        std::sync::Arc::new(std::sync::Mutex::new(HashMap::new()));
    let disp_pending = std::sync::Arc::clone(&dispatcher_pending);
    let disp_response_tx = response_tx.clone();
    let disp_pool = std::sync::Arc::clone(&pool);
    let disp_mutations = mutations.clone();
    let disp_read_senders = read_senders.clone();
    let disp_read_counter = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let disp_read_counter_clone = std::sync::Arc::clone(&disp_read_counter);
    let mut dispatcher = tokio::spawn(async move {
        while let Some((id, op, params)) = dispatch_rx.recv().await {
            // Dequeue only claims the id: an abort can land inside
            // dispatch_action before any reply or Job guard exists, and the
            // EOF sweep must still answer that id.
            mark_claimed(&disp_pending, id);
            let served = disp_pool.served();
            let _ = dispatch_action(
                &disp_pool,
                &served,
                &disp_mutations,
                &disp_read_senders,
                &disp_read_counter_clone,
                &disp_response_tx,
                &disp_pending,
                id,
                &op,
                params,
            )
            .await;
            remove_answered(&disp_pending, id);
        }
    });
    let main_response_tx = response_tx.clone();
    drop(response_tx);

    let mut identities: HashMap<String, Option<serde_json::Value>> = HashMap::new();
    let mut greeted = false;
    let mut seq: u64 = 0;
    let mut seen_ids: std::collections::HashSet<u64> = std::collections::HashSet::new();
    let mut tick_open = true;
    let mut response_open = true;
    let hello_entries = |identities: &HashMap<String, Option<serde_json::Value>>| {
        let mut entries: Vec<(String, Option<serde_json::Value>)> = pool
            .served()
            .into_iter()
            .map(|name| (name.clone(), identities.get(&name).cloned().flatten()))
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        entries
    };
    loop {
        enum Tick {
            Line(String),
            SizeError(serde_json::Value),
            Eof,
            Account(AccountTick),
            Response(serde_json::Value),
        }
        let tick = tokio::select! {
            line = rx.recv() => match line {
                Some(Ok(l)) => Tick::Line(l),
                Some(Err(error)) => Tick::SizeError(error),
                None => Tick::Eof,
            },
            tick = tick_rx.recv(), if tick_open => match tick {
                Some(t) => Tick::Account(t),
                None => {
                    tick_open = false;
                    output::log_line("warn", "serve: all account tasks exited; event stream idle");
                    continue;
                }
            },
            response = response_rx.recv(), if response_open => match response {
                Some(value) => Tick::Response(value),
                None => {
                    response_open = false;
                    continue;
                }
            },
        };
        match tick {
            Tick::Eof => {
                output::log_line("info", "serve: stdin closed, shutting down");
                drop(dispatch_tx);
                drop(mutations);
                drop(read_senders);
                drop(main_response_tx);
                // One absolute deadline covers the dispatcher wait, the
                // abandoned-id sweep, the drain, and the writer join, so the
                // documented 10s EOF bound holds under backpressure.
                let eof_deadline = tokio::time::Instant::now() + SERVE_FLUSH_BUDGET;
                shutdown_dispatcher(&mut dispatcher, &writer, &dispatcher_pending, eof_deadline)
                    .await;
                drain_and_flush_until(&mut workers, &writer, &mut response_rx, eof_deadline)
                    .await?;
                if let Some(err) = writer.finish(eof_deadline).await {
                    return Err(err);
                }
                return Ok(EXIT_OK);
            }
            Tick::Line(line) => match parse_incoming(&line) {
                Err(error) => {
                    let reply = response_err(None, error);
                    if !try_send_with_retry(&main_response_tx, reply, RESPONSE_RETRY_BUDGET).await {
                        output::log_line(
                            "warn",
                            "serve: dropped parse-error reply: response channel stayed saturated",
                        );
                    }
                }
                Ok(ServeIn::Hello { protocol }) => {
                    let _ = protocol;
                    let reply = hello_out_accounts(&hello_entries(&identities), last_seq_of(&seq));
                    if !try_send_with_retry(&main_response_tx, reply, RESPONSE_RETRY_BUDGET).await {
                        output::log_line(
                            "warn",
                            "serve: dropped hello reply: response channel stayed saturated",
                        );
                    }
                }
                Ok(ServeIn::Action { id, op, params }) => {
                    if let Err(error) = check_request_id(&mut seen_ids, id) {
                        let reply = response_err(Some(id), error);
                        if !try_send_with_retry(&main_response_tx, reply, RESPONSE_RETRY_BUDGET)
                            .await
                        {
                            output::log_line(
                                "warn",
                                &format!("serve: dropped duplicate-id reply for request {id}"),
                            );
                        }
                        continue;
                    }
                    match enqueue_dispatch(&dispatcher_pending, &dispatch_tx, id, &op, params) {
                        DispatchEnqueue::Full => {
                            let reply = response_err(
                                Some(id),
                                err_json(
                                    "ServeError",
                                    "dispatcher queue full; driver is outpacing the op lanes",
                                ),
                            );
                            if !try_send_with_retry(&main_response_tx, reply, RESPONSE_RETRY_BUDGET)
                                .await
                            {
                                output::log_line(
                                    "warn",
                                    &format!(
                                        "serve: dropped dispatcher-queue-full reply for request {id}",
                                    ),
                                );
                            }
                        }
                        DispatchEnqueue::Closed => {
                            output::log_line("warn", "serve: dispatch queue closed");
                        }
                        DispatchEnqueue::Queued => {}
                    }
                }
            },
            Tick::SizeError(error) => {
                let reply = response_err(None, error);
                if !try_send_with_retry(&main_response_tx, reply, RESPONSE_RETRY_BUDGET).await {
                    output::log_line(
                        "warn",
                        "serve: dropped frame-size reply: response channel stayed saturated",
                    );
                }
            }
            Tick::Response(value) => match writer.emit(&value).await {
                Ok(_) => {}
                Err(e) if e.is_broken_pipe() => {
                    drop(dispatch_tx);
                    drop(mutations);
                    drop(read_senders);
                    drop(main_response_tx);
                    let _ = tokio::time::timeout(SERVE_FLUSH_BUDGET, &mut dispatcher).await;
                    dispatcher.abort();
                    drain_and_flush(&mut workers, &writer, &mut response_rx).await?;
                    return Ok(EXIT_OK);
                }
                Err(e) => {
                    drop(dispatch_tx);
                    drop(mutations);
                    drop(read_senders);
                    drop(main_response_tx);
                    let _ = tokio::time::timeout(SERVE_FLUSH_BUDGET, &mut dispatcher).await;
                    dispatcher.abort();
                    drain_and_flush(&mut workers, &writer, &mut response_rx).await?;
                    return Err(e);
                }
            },
            Tick::Account(AccountTick::Fatal { err }) => {
                drop(dispatch_tx);
                drop(mutations);
                drop(read_senders);
                drop(main_response_tx);
                // Same bounded teardown as EOF: ids queued or in flight when
                // the account died still owe the driver a StreamDown, and the
                // writer must flush what it already holds.
                let fatal_deadline = tokio::time::Instant::now() + SERVE_FLUSH_BUDGET;
                shutdown_dispatcher(
                    &mut dispatcher,
                    &writer,
                    &dispatcher_pending,
                    fatal_deadline,
                )
                .await;
                let _ =
                    drain_and_flush_until(&mut workers, &writer, &mut response_rx, fatal_deadline)
                        .await;
                let _ = writer.finish(fatal_deadline).await;
                return Err(err);
            }
            Tick::Account(AccountTick::Ready { name, identity }) => {
                identities.insert(name, identity);
                if greeted {
                    continue;
                }
                if identities.len() < pool.served().len() {
                    continue;
                }
                match writer
                    .emit(&hello_out_accounts(
                        &hello_entries(&identities),
                        last_seq_of(&seq),
                    ))
                    .await
                {
                    Ok(_) => greeted = true,
                    Err(e) if e.is_broken_pipe() => {
                        drop(dispatch_tx);
                        drop(mutations);
                        drop(read_senders);
                        drop(main_response_tx);
                        let _ = tokio::time::timeout(SERVE_FLUSH_BUDGET, &mut dispatcher).await;
                        dispatcher.abort();
                        drain_and_flush(&mut workers, &writer, &mut response_rx).await?;
                        return Ok(EXIT_OK);
                    }
                    Err(e) => return Err(e),
                }
            }
            Tick::Account(AccountTick::Reconnected { name }) => {
                if !greeted {
                    continue;
                }
                output::log_line("info", &format!("serve: account {name} reconnected"));
                let mut row = event_row("Reconnected", &name, None, None, None);
                apply_seq(&mut row, &mut seq);
                match writer.emit(&row).await {
                    Ok(_) => {}
                    Err(e) if e.is_broken_pipe() => {
                        drop(dispatch_tx);
                        drop(mutations);
                        drop(read_senders);
                        drop(main_response_tx);
                        let _ = tokio::time::timeout(SERVE_FLUSH_BUDGET, &mut dispatcher).await;
                        dispatcher.abort();
                        drain_and_flush(&mut workers, &writer, &mut response_rx).await?;
                        return Ok(EXIT_OK);
                    }
                    Err(e) => return Err(e),
                }
            }
            Tick::Account(AccountTick::Event { mut ev, dropped }) => {
                if dropped > 0 {
                    // The account could not hand over events while the
                    // consumer was stalled; say so on the wire instead of
                    // letting the gap pass unnoticed.
                    let account = ev
                        .get("account")
                        .and_then(|a| a.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let mut gap = event_row("Gap", &account, None, None, None);
                    gap["reason"] = serde_json::json!("consumer_stalled");
                    gap["dropped"] = serde_json::json!(dropped);
                    apply_seq(&mut gap, &mut seq);
                    if let Err(e) = writer.emit(&gap).await {
                        output::log_line("warn", &format!("serve: dropped Gap row: {e}"));
                    }
                }
                apply_seq(&mut ev, &mut seq);
                let mut emitted = false;
                for _ in 0..2 {
                    match writer.emit(&ev).await {
                        Ok(_) => {
                            emitted = true;
                            break;
                        }
                        Err(e) if e.is_broken_pipe() => {
                            drop(dispatch_tx);
                            drop(mutations);
                            drop(read_senders);
                            drop(main_response_tx);
                            let _ = tokio::time::timeout(SERVE_FLUSH_BUDGET, &mut dispatcher).await;
                            dispatcher.abort();
                            drain_and_flush(&mut workers, &writer, &mut response_rx).await?;
                            return Ok(EXIT_OK);
                        }
                        Err(_) => continue,
                    }
                }
                if !emitted {
                    output::log_line(
                        "warn",
                        &format!("serve: event row seq {} lost to stdout errors", ev["seq"]),
                    );
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn account_task(
    name: String,
    events: Vec<String>,
    catch_up: bool,
    creds: crate::config::Credentials,
    config_path: Option<std::path::PathBuf>,
    pool: std::sync::Arc<ServePool>,
    connect_slots: std::sync::Arc<tokio::sync::Semaphore>,
    resync_rx: tokio::sync::mpsc::Receiver<()>,
    ticks: tokio::sync::mpsc::Sender<AccountTick>,
) {
    let initial_catch_up = catch_up;
    let mut resync_rx = resync_rx;
    let mut failures: u32 = 0;
    let mut dropped: u32 = 0;
    let mut greeted = false;
    let mut dedupe = ServeDedupe::new(SERVE_DEDUPE_CAP);
    let mut resync_requested = false;
    let rate_limiter =
        match crate::client::ClientGuard::account_rate_limiter(&name, config_path.as_deref()) {
            Ok(rl) => rl,
            Err(e) => {
                let _ = ticks
                    .send(AccountTick::Fatal {
                        err: TeleError::from(e),
                    })
                    .await;
                return;
            }
        };
    loop {
        pool.unpublish(&name);
        let mut guard = loop {
            // ADR-008: --parallel caps simultaneous connects across accounts.
            // The permit covers connect + authorize only; holding it across
            // the stream loop would pin a slot for the whole session.
            let connect_permit = std::sync::Arc::clone(&connect_slots)
                .acquire_owned()
                .await
                .expect("serve connect semaphore is never closed");
            match crate::client::ClientGuard::connect_with_limiter(
                &name,
                creds.api_id,
                config_path.as_deref(),
                std::sync::Arc::clone(&rate_limiter),
            )
            .await
            {
                Ok(guard) => {
                    let authorized = crate::client::authorize(&guard.client).await;
                    drop(connect_permit);
                    if let Err(e) = authorized {
                        guard.close().await;
                        let _ = ticks.send(AccountTick::Fatal { err: e }).await;
                        return;
                    }
                    break guard;
                }
                Err(e) => {
                    drop(connect_permit);
                    if let Err(fatal) = handle_stream_failure(
                        &name,
                        TeleError::from(e),
                        &mut failures,
                        StreamFailureCtx::before_connect(None, None),
                        SERVE_MAX_RECONNECT_ATTEMPTS,
                    )
                    .await
                    {
                        let _ = ticks.send(AccountTick::Fatal { err: fatal }).await;
                        return;
                    }
                }
            }
        };
        let me = match guard.client.get_me().await {
            Ok(me) => me,
            Err(e) => {
                guard.close().await;
                let _ = ticks
                    .send(AccountTick::Fatal {
                        err: TeleError::Other(format!("serve: get_me failed: {e}")),
                    })
                    .await;
                return;
            }
        };
        let identity = identity_json(&me);
        let self_id = me.id();
        if let Err(e) = guard
            .client
            .invoke(&tl::functions::updates::GetState {})
            .await
        {
            let err = getstate_probe_error(e);
            guard.close().await;
            if matches!(err, TeleError::Auth(_)) {
                let _ = ticks.send(AccountTick::Fatal { err }).await;
                return;
            }
            if let Err(fatal) = handle_stream_failure(
                &name,
                err,
                &mut failures,
                StreamFailureCtx::before_connect(None, None),
                SERVE_MAX_RECONNECT_ATTEMPTS,
            )
            .await
            {
                let _ = ticks.send(AccountTick::Fatal { err: fatal }).await;
                return;
            }
            continue;
        }
        let receiver =
            std::mem::replace(&mut guard.updates, tokio::sync::mpsc::unbounded_channel().1);
        // Consume the resync flag BEFORE building the stream: the rebuild
        // triggered by stream.resync / StreamError must run with catch-up
        // replay, or the outage window is silently lost (the live-only
        // rebuild advances the persisted update state past it).
        let catch_up = std::mem::take(&mut resync_requested) || initial_catch_up;
        let mut stream = match guard
            .client
            .stream_updates(
                receiver,
                grammers_client::client::UpdatesConfiguration {
                    catch_up,
                    update_queue_limit: Some(1000),
                },
            )
            .await
        {
            Ok(s) => s,
            Err(e) => {
                guard.close().await;
                let _ = ticks
                    .send(AccountTick::Fatal {
                        err: TeleError::Other(e.to_string()),
                    })
                    .await;
                return;
            }
        };
        let connected_at = std::time::Instant::now();
        let shares = guard.shares();
        pool.publish(&name, shares);
        if greeted {
            output::log_line("info", &format!("serve: account {name} reconnected"));
            let _ = ticks
                .send(AccountTick::Reconnected { name: name.clone() })
                .await;
        } else {
            let _ = ticks
                .send(AccountTick::Ready {
                    name: name.clone(),
                    identity: Some(identity),
                })
                .await;
        }
        greeted = true;
        loop {
            enum Tick {
                Update(Box<Update>),
                StreamError(grammers_client::InvocationError),
                Resync,
            }
            let tick = tokio::select! {
                res = tokio::time::timeout(
                    poll_timeout(None, std::time::Instant::now()),
                    stream.next(),
                ) => match res {
                    Ok(Ok(u)) => Tick::Update(Box::new(u)),
                    Ok(Err(e)) => Tick::StreamError(e),
                    Err(_) => continue,
                },
                _ = resync_rx.recv() => Tick::Resync,
            };
            match tick {
                Tick::Resync => {
                    resync_requested = true;
                    break;
                }
                Tick::StreamError(e) => {
                    if let Err(fatal) = handle_stream_failure(
                        &name,
                        crate::error::invocation_error(e),
                        &mut failures,
                        StreamFailureCtx::live(connected_at.elapsed(), None, None),
                        SERVE_MAX_RECONNECT_ATTEMPTS,
                    )
                    .await
                    {
                        let _ = ticks.send(AccountTick::Fatal { err: fatal }).await;
                        return;
                    }
                    resync_requested = true;
                    break;
                }
                Tick::Update(update) => {
                    if let Err(e) = stream.sync_update_state().await {
                        output::log_line("warn", &format!("serve: sync_update_state failed: {e}"));
                    }
                    let empty = is_empty_update(update.raw());
                    failures = streak_after_update(failures, empty);
                    if empty {
                        continue;
                    }
                    let Some(kind) = event_kind_allowed(&update, &events) else {
                        continue;
                    };
                    let message = match &*update {
                        Update::NewMessage(m) | Update::MessageEdited(m) => m,
                        _ => continue,
                    };
                    let peer = update_peer(update.raw());
                    let chat_id = peer.and_then(|p| p.bare_id());
                    let key = serve_dedupe_key(&name, chat_id, message.id(), update.raw());
                    if key.as_ref().is_some_and(|key| dedupe.contains(key)) {
                        continue;
                    }
                    let row = match crate::serialize::message_to_json(message) {
                        Ok(mut r) => {
                            crate::serialize::enrich_message_row(&mut r, message);
                            crate::serialize::ensure_outer_peer_sender(&mut r, peer, None);
                            crate::serialize::fill_self_sender(&mut r, Some(self_id));
                            if let Some(key) = key {
                                dedupe.check(key);
                            }
                            r
                        }
                        Err(e) => {
                            output::log_line(
                                "warn",
                                &format!("serve: message_to_json failed: {}", e.message()),
                            );
                            continue;
                        }
                    };
                    let ev = event_row(kind, &name, chat_id, None, Some(row));
                    // The hop to the main loop is bounded, but grammers
                    // hands us an UNBOUNDED update channel: parking here
                    // forever would let it grow without limit while the
                    // consumer is stuck. So the send is bounded, and an
                    // event that cannot be handed over in time is dropped
                    // and counted instead of stalling the account.
                    match tokio::time::timeout(
                        ACCOUNT_TICK_SEND_TIMEOUT,
                        ticks.send(AccountTick::Event { ev, dropped }),
                    )
                    .await
                    {
                        Ok(Ok(())) => dropped = 0,
                        Ok(Err(_)) => return,
                        Err(_) => {
                            dropped += 1;
                            output::log_line(
                                "warn",
                                &format!(
                                    "serve: account {name} dropped {dropped} event(s): the consumer stalled for {}s",
                                    ACCOUNT_TICK_SEND_TIMEOUT.as_secs()
                                ),
                            );
                            continue;
                        }
                    }
                }
            }
        }
        // close() can take up to 3s; unpublishing first stops the pool from
        // advertising shares that are already being torn down.
        pool.unpublish(&name);
        guard.close().await;
    }
}
#[cfg(test)]
#[allow(clippy::await_holding_lock)]
mod tests {
    use super::*;
    use grammers_session::Session;

    #[tokio::test]
    async fn account_tick_send_is_bounded_so_the_update_channel_cannot_grow_without_limit() {
        // grammers hands the client an unbounded update channel, so the
        // account task must not park on the send forever: an event that
        // cannot be handed over within the budget is dropped and counted.
        let (tx, mut rx) = tokio::sync::mpsc::channel::<AccountTick>(1);
        tx.send(AccountTick::Event {
            ev: serde_json::json!({"event": "NewMessage"}),
            dropped: 0,
        })
        .await
        .unwrap();
        let stalled = tokio::time::timeout(
            ACCOUNT_TICK_SEND_TIMEOUT,
            tx.send(AccountTick::Event {
                ev: serde_json::json!({"event": "NewMessage"}),
                dropped: 0,
            }),
        )
        .await;
        assert!(stalled.is_err(), "the send must not wait forever");
        // The queued event is still there, so the account task would
        // carry its drop count forward with the next one.
        let first = rx.recv().await.unwrap();
        assert!(matches!(first, AccountTick::Event { dropped: 0, .. }));
    }

    #[test]
    fn hello_roundtrip_parses_protocol() {
        let parsed = parse_incoming("{\"type\":\"hello\",\"protocol\":1}").unwrap();
        assert_eq!(parsed, ServeIn::Hello { protocol: 1 });
    }

    #[test]
    fn hello_requires_integer_protocol() {
        let err = parse_incoming("{\"type\":\"hello\",\"protocol\":\"x\"}").unwrap_err();
        assert_eq!(err["type"], "VersionMismatch");
        let err = parse_incoming("{\"type\":\"hello\"}").unwrap_err();
        assert_eq!(err["type"], "VersionMismatch");
    }

    #[test]
    fn action_parses_with_params_defaulting_to_object() {
        let parsed = parse_incoming("{\"id\":7,\"op\":\"msg.send\"}").unwrap();
        assert_eq!(
            parsed,
            ServeIn::Action {
                id: 7,
                op: "msg.send".into(),
                params: serde_json::json!({}),
            }
        );
        let parsed = parse_incoming(
            "{\"id\":7,\"op\":\"msg.send\",\"params\":{\"chat\":\"@x\",\"text\":\"hi\"}}",
        )
        .unwrap();
        assert_eq!(
            parsed,
            ServeIn::Action {
                id: 7,
                op: "msg.send".into(),
                params: serde_json::json!({"chat":"@x","text":"hi"}),
            }
        );
    }

    #[test]
    fn action_rejects_missing_or_bad_fields() {
        assert_eq!(
            parse_incoming("{\"op\":\"msg.send\"}").unwrap_err()["type"],
            "ServeError"
        );
        assert_eq!(
            parse_incoming("{\"id\":7,\"op\":\"\"}").unwrap_err()["type"],
            "ServeError"
        );
        assert_eq!(
            parse_incoming("{\"id\":7,\"op\":\"msg.send\",\"params\":[1]}").unwrap_err()["type"],
            "ServeError"
        );
    }

    #[test]
    fn malformed_lines_are_error_values_not_panics() {
        for line in ["{bad", "", "   ", "[1,2]", "\"just a string\""] {
            let err = parse_incoming(line).unwrap_err();
            assert!(
                err["type"] == "ParseError" || err["type"] == "ServeError",
                "line {line:?} gave {err}"
            );
        }
    }

    #[test]
    fn response_shapes_carry_id_and_ok() {
        let ok = response_ok(9, serde_json::json!({"sent": true}));
        assert_eq!(ok["type"], "response");
        assert_eq!(ok["id"], 9);
        assert_eq!(ok["ok"], true);
        assert_eq!(ok["data"]["sent"], true);

        let err = response_err(Some(3), err_json("NotImplemented", "later"));
        assert_eq!(err["id"], 3);
        assert_eq!(err["ok"], false);
        assert_eq!(err["error"]["type"], "NotImplemented");

        let unattributed = response_err(None, err_json("ParseError", "nope"));
        assert!(unattributed.get("id").is_none());
        assert_eq!(unattributed["ok"], false);
    }

    #[test]
    fn hello_out_carries_protocol_account_range_and_identity() {
        let hello = hello_out_accounts(
            &[(
                "work".to_string(),
                Some(serde_json::json!({"user_id": 7, "username": "w"})),
            )],
            None,
        );
        assert_eq!(hello["type"], "hello");
        assert_eq!(hello["protocol"], SERVE_PROTOCOL);
        assert_eq!(hello["min_protocol"], SERVE_PROTOCOL_MIN);
        assert_eq!(hello["max_protocol"], SERVE_PROTOCOL);
        assert_eq!(hello["account"], "work");
        assert_eq!(hello["identity"]["user_id"], 7);

        let bare = hello_out_accounts(&[("work".to_string(), None)], None);
        assert!(bare.get("identity").is_none());
    }

    #[test]
    fn hello_out_echoes_last_seq_null_then_value() {
        let first = hello_out_accounts(&[("work".to_string(), None)], last_seq_of(&0));
        assert_eq!(first["last_seq"], serde_json::Value::Null);
        let later = hello_out_accounts(&[("work".to_string(), None)], last_seq_of(&7));
        assert_eq!(later["last_seq"], 7);
    }

    #[test]
    fn apply_seq_stamps_monotonic_per_connection_counter() {
        let mut counter = 0u64;
        let mut row = event_row("NewMessage", "work", Some(123), None, None);
        assert_eq!(apply_seq(&mut row, &mut counter), 1);
        assert_eq!(row["seq"], 1);
        let mut edited = event_row("MessageEdited", "work", Some(123), None, None);
        assert_eq!(apply_seq(&mut edited, &mut counter), 2);
        assert_eq!(edited["seq"], 2);
        let mut reconn = event_row("Reconnected", "work", None, None, None);
        assert_eq!(apply_seq(&mut reconn, &mut counter), 3);
        assert_eq!(reconn["seq"], 3);
        assert_eq!(counter, 3);
        let mut fresh_counter = 0u64;
        let mut other = serde_json::json!({});
        assert_eq!(apply_seq(&mut other, &mut fresh_counter), 1);
        assert_eq!(other["seq"], 1);
    }

    #[test]
    fn version_mismatch_message_names_range() {
        let msg = version_error(SERVE_PROTOCOL + 1)["message"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            msg.contains(&SERVE_PROTOCOL_MIN.to_string())
                && msg.contains(&SERVE_PROTOCOL.to_string())
        );
    }

    #[test]
    fn negotiated_hello_accepts_in_range_and_rejects_out_of_range() {
        let in_range = parse_incoming(r#"{"type":"hello","protocol":1}"#).unwrap();
        assert_eq!(in_range, ServeIn::Hello { protocol: 1 });
        let too_old_and_too_new = [
            r#"{"type":"hello","protocol":0}"#,
            r#"{"type":"hello","protocol":99}"#,
        ];
        for line in too_old_and_too_new {
            let err = parse_incoming(line).unwrap_err();
            assert_eq!(err["type"], "VersionMismatch", "{line}");
        }
    }

    #[test]
    fn serve_events_subset_is_locked() {
        assert_eq!(SERVE_EVENTS, &["NewMessage", "MessageEdited"]);
    }

    #[test]
    fn ping_op_is_dispatched_as_pong() {
        let parsed = parse_incoming("{\"id\":11,\"op\":\"ping\"}").unwrap();
        match parsed {
            ServeIn::Action { id, op, .. } => {
                assert_eq!((id, op.as_str()), (11, "ping"));
                assert_eq!(
                    response_ok(id, serde_json::json!({"pong": true}))["data"]["pong"],
                    true
                );
            }
            other => panic!("expected action, got {other:?}"),
        }
    }

    #[test]
    fn stream_resync_parses_with_empty_or_missing_params() {
        for line in [
            r#"{"id":3,"op":"stream.resync"}"#,
            r#"{"id":3,"op":"stream.resync","params":{}}"#,
        ] {
            match parse_incoming(line).unwrap() {
                ServeIn::Action { id, op, params } => {
                    assert_eq!((id, op.as_str()), (3, "stream.resync"));
                    assert_eq!(params, serde_json::json!({}));
                }
                other => panic!("expected action for {line}, got {other:?}"),
            }
        }
    }

    #[test]
    fn resync_rejects_non_empty_params_with_serve_error() {
        assert!(validate_no_params("stream.resync", &serde_json::json!({})).is_ok());
        let err =
            validate_no_params("stream.resync", &serde_json::json!({"force": true})).unwrap_err();
        assert_eq!(err["type"], "ServeError");
        assert!(err["message"].as_str().unwrap().contains("no parameters"));
    }

    #[test]
    fn resync_account_param_survives_target_selection_then_validation() {
        let served = vec!["alpha".to_string(), "beta".to_string()];
        let mut params = serde_json::json!({"account": "beta"});
        let selected = resync_targets(&served, &mut params).unwrap();
        assert_eq!(selected, vec!["beta".to_string()]);
        assert!(
            validate_no_params("stream.resync", &params).is_ok(),
            "account must be stripped before validate_no_params"
        );

        let mut ambiguous = serde_json::json!({});
        let targets = resync_targets(&served, &mut ambiguous).unwrap();
        assert_eq!(targets.len(), 2);
        assert!(validate_no_params("stream.resync", &ambiguous).is_ok());
    }

    #[test]
    fn ops_list_rejects_non_empty_params_with_serve_error() {
        assert!(validate_no_params("ops.list", &serde_json::json!({})).is_ok());
        let err = validate_no_params("ops.list", &serde_json::json!({"lane": "read"})).unwrap_err();
        assert_eq!(err["type"], "ServeError");
        let msg = err["message"].as_str().unwrap();
        assert!(msg.contains("ops.list"), "{msg}");
        assert!(msg.contains("no parameters"), "{msg}");
    }

    fn plan_for(op: &str, params: serde_json::Value) -> Result<Plan, serde_json::Value> {
        let route = find_route(op).unwrap_or_else(|| panic!("route missing for {op}"));
        let planner = route.planner;
        planner(op, params)
    }

    #[test]
    fn routes_table_is_locked_command_path_form() {
        let expected = [
            "account sessions list",
            "account sessions web",
            "account status",
            "account ttl get",
            "account ttl set",
            "cache clear",
            "cache search",
            "cache stats",
            "cache sync",
            "chat admin",
            "chat admin-log",
            "chat create",
            "chat edit",
            "chat invite",
            "chat join",
            "chat kick",
            "chat leave",
            "chat link",
            "chat participants",
            "chat permissions",
            "chat requests",
            "chat settings",
            "chat stats",
            "contact add",
            "contact block",
            "contact list",
            "contact remove",
            "contact unblock",
            "dialog archive",
            "dialog delete",
            "dialog draft",
            "dialog drafts",
            "dialog folder-create",
            "dialog folder-delete",
            "dialog folder-reorder",
            "dialog folders",
            "dialog list",
            "dialog pin",
            "msg click",
            "msg delete",
            "msg download",
            "msg edit",
            "msg export",
            "msg forward",
            "msg get",
            "msg pin",
            "msg poll-close",
            "msg poll-results",
            "msg poll-unread",
            "msg poll-votes",
            "msg react",
            "msg read",
            "msg scheduled",
            "msg scheduled-delete",
            "msg scheduled-send",
            "msg search",
            "msg send",
            "msg transcribe",
            "msg transcribe-rate",
            "msg translate",
            "msg typing",
            "msg vote",
            "privacy get",
            "privacy set",
            "profile emoji-status",
            "profile get",
            "profile photo",
            "profile photos",
            "profile set",
            "raw",
            "sticker install",
            "sticker list",
            "sticker remove",
            "sticker search",
            "sticker show",
            "story delete",
            "story edit",
            "story link",
            "story list",
            "story pin",
            "story reactions",
            "story read",
            "story send",
            "story unpin",
            "story viewers",
            "story views",
            "topic close",
            "topic create",
            "topic delete",
            "topic edit",
            "topic list",
            "topic pin",
            "topic reopen",
        ];
        let mut actual: Vec<String> = serve_op_routes().iter().map(|r| r.op.to_string()).collect();
        actual.sort_unstable();
        assert_eq!(actual, expected);
        let group_ok = |op: &str| {
            op.starts_with("msg ")
                || op.starts_with("dialog ")
                || op.starts_with("topic ")
                || op.starts_with("profile ")
                || op.starts_with("privacy ")
                || op.starts_with("contact ")
                || op.starts_with("sticker ")
                || op.starts_with("story ")
                || op.starts_with("chat ")
                || op.starts_with("account ")
                || op.starts_with("cache ")
                || op == "raw"
        };
        assert!(serve_op_routes().iter().all(|r| {
            group_ok(r.op)
                && !r.op.contains('.')
                && r.op
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c == ' ' || c == '-' || c.is_ascii_digit())
        }));
    }

    #[test]
    fn unknown_op_maps_to_not_implemented_listing_known_ops() {
        assert!(find_route("msg.send").is_none());
        assert!(find_route("chat join").is_some());
        assert!(find_route("ping").is_none());
        assert!(find_route("stream.resync").is_none());
        assert!(find_route("ops.list").is_none());
        let err = not_implemented("msg.send");
        assert_eq!(err["type"], "NotImplemented");
        let msg = err["message"].as_str().unwrap();
        assert!(msg.contains("msg.send"), "{msg}");
        assert!(msg.contains("msg send"), "{msg}");
        assert!(msg.contains("ping"), "{msg}");
        assert!(msg.contains("stream.resync"), "{msg}");
        assert!(msg.contains("ops.list"), "{msg}");
    }

    #[test]
    fn route_table_build_is_idempotent_and_lookup_is_stable() {
        let a = build_route_table();
        let b = build_route_table();
        assert_eq!(a, b);
        let mut expected: Vec<String> =
            serve_op_routes().iter().map(|r| r.op.to_string()).collect();
        expected.sort_unstable();
        let joined = expected.join(", ");
        assert_eq!(a.names(), joined);
        assert_eq!(b.names(), joined);
        for op in &expected {
            let ra = a.find(op);
            let rb = b.find(op);
            assert!(ra.is_some(), "{op} missing from table");
            assert_eq!(ra, rb, "lookup drift for {op}");
            let again = a.find(op).unwrap();
            assert_eq!(ra.unwrap(), again, "repeated lookup drift for {op}");
        }
        assert!(std::ptr::eq(route_table(), route_table()));
    }

    #[test]
    fn undelivered_envelope_is_id_correlated_stream_down_response() {
        let env = undelivered_envelope(41, "msg send", false);
        assert_eq!(env["type"], "response");
        assert_eq!(env["id"], 41);
        assert_eq!(env["ok"], false);
        assert_eq!(env["error"]["type"], "StreamDown");
        let message = env["error"]["message"].as_str().unwrap();
        assert!(message.contains("msg send"), "{message}");
        assert!(
            env["error"].get("may_have_executed").is_none(),
            "an id that never reached a Job must not claim execution: {env}"
        );
        assert_eq!(
            undelivered_envelope(41, "msg send", true)["error"]["may_have_executed"],
            true
        );
    }

    #[tokio::test]
    async fn guard_of_a_resolved_op_streams_down_with_may_have_executed() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<serde_json::Value>(RESPONSE_CAPACITY);
        let job = Job {
            id: 55,
            op: "msg send",
            timeout: None,
            future: Box::pin(async { Ok(serde_json::json!({ "sent": true })) }),
            guard: JobCompletionGuard {
                id: 55,
                op: "msg send",
                responses: tx.clone(),
                completed: false,
                executed: false,
                retry_unsafe: false,
                started: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
        };
        drop(tx);
        let (value, guard) = execute_job(job).await;
        assert_eq!(value["ok"], true, "the op resolved successfully");
        assert!(guard.executed, "a resolved op must mark its guard");
        drop(guard);
        let value = rx.recv().await.expect("guard must emit on drop");
        assert_eq!(value["error"]["type"], "StreamDown");
        assert_eq!(
            value["error"]["may_have_executed"], true,
            "an op that ran to completion must not read as never executed: {value}"
        );
    }

    #[tokio::test]
    async fn aborted_mid_rpc_retry_unsafe_op_streams_down_with_may_have_executed() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<serde_json::Value>(RESPONSE_CAPACITY);
        let job = Job {
            id: 56,
            op: "msg send",
            timeout: None,
            future: Box::pin(async {
                std::future::pending::<Result<serde_json::Value, serde_json::Value>>().await
            }),
            guard: JobCompletionGuard {
                id: 56,
                op: "msg send",
                responses: tx.clone(),
                completed: false,
                executed: false,
                retry_unsafe: true,
                started: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
        };
        drop(tx);
        let run = execute_job(job);
        let mut run = Box::pin(run);
        tokio::select! {
            _ = &mut run => unreachable!("the op never resolves"),
            _ = tokio::task::yield_now() => {}
        }
        drop(run);
        let value = rx.recv().await.expect("guard must emit on abort");
        assert_eq!(value["error"]["type"], "StreamDown");
        assert_eq!(
            value["error"]["may_have_executed"], true,
            "an op cancelled after its RPC was polled may have reached the server: {value}"
        );
    }

    #[tokio::test]
    async fn dropped_queued_job_emits_stream_down_envelope_without_running_future() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<serde_json::Value>(RESPONSE_CAPACITY);
        let job = Job {
            id: 12,
            op: "msg get",
            timeout: None,
            future: Box::pin(async {
                std::future::pending::<Result<serde_json::Value, serde_json::Value>>().await
            }),
            guard: JobCompletionGuard {
                id: 12,
                op: "msg get",
                responses: tx.clone(),
                completed: false,
                executed: false,
                retry_unsafe: false,
                started: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
        };
        drop(tx);
        drop(job);
        let value = rx.recv().await.expect("guard must emit on drop");
        assert_eq!(value["id"], 12);
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"]["type"], "StreamDown");
        assert!(rx.try_recv().is_err(), "exactly one failure envelope");
    }

    #[tokio::test]
    async fn completed_job_disarms_guard_so_no_duplicate_envelope() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<serde_json::Value>(RESPONSE_CAPACITY);
        let job = Job {
            id: 15,
            op: "msg get",
            timeout: None,
            future: Box::pin(async { Ok(serde_json::json!({ "done": true })) }),
            guard: JobCompletionGuard {
                id: 15,
                op: "msg get",
                responses: tx.clone(),
                completed: false,
                executed: false,
                retry_unsafe: false,
                started: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
        };
        drop(tx);
        let (value, _guard) = execute_job(job).await;
        assert_eq!(value["ok"], true);
        assert_eq!(value["data"]["done"], true);
        assert!(rx.try_recv().is_err(), "disarmed guard must stay silent");
    }

    #[tokio::test]
    async fn aborted_job_worker_emits_single_failure_envelope_for_in_flight_job() {
        let (mutation_tx, mutation_rx) = tokio::sync::mpsc::channel::<Job>(4);
        let (response_tx, mut response_rx) =
            tokio::sync::mpsc::channel::<serde_json::Value>(RESPONSE_CAPACITY);
        let worker_tx = response_tx.clone();
        let guard_tx = response_tx.clone();
        drop(response_tx);
        let worker = tokio::spawn(job_worker(mutation_rx, worker_tx));
        let job = Job {
            id: 21,
            op: "story send",
            timeout: None,
            future: Box::pin(async {
                std::future::pending::<Result<serde_json::Value, serde_json::Value>>().await
            }),
            guard: JobCompletionGuard {
                id: 21,
                op: "story send",
                responses: guard_tx,
                completed: false,
                executed: false,
                retry_unsafe: false,
                started: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
        };
        mutation_tx.send(job).await.unwrap();
        drop(mutation_tx);
        tokio::time::sleep(Duration::from_millis(50)).await;
        worker.abort();
        let _ = worker.await;
        let value = tokio::time::timeout(Duration::from_secs(2), response_rx.recv())
            .await
            .expect("aborted job must emit")
            .expect("envelope present");
        assert_eq!(value["id"], 21);
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"]["type"], "StreamDown");
        assert!(response_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn guard_drop_retries_when_response_channel_is_saturated() {
        let (response_tx, mut response_rx) =
            tokio::sync::mpsc::channel::<serde_json::Value>(RESPONSE_CAPACITY);
        for i in 0..RESPONSE_CAPACITY {
            response_tx
                .send(serde_json::json!({"filler": i}))
                .await
                .unwrap();
        }
        let guard = JobCompletionGuard {
            id: 77,
            op: "msg send",
            responses: response_tx.clone(),
            completed: false,
            executed: false,
            retry_unsafe: false,
            started: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };
        assert!(response_tx
            .try_send(serde_json::json!({"probe": 1}))
            .is_err());
        drop(response_tx);
        drop(guard);
        let mut saw_undelivered = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            while let Ok(value) = response_rx.try_recv() {
                if value.get("filler").is_none() {
                    assert_eq!(value["id"], 77);
                    assert_eq!(value["error"]["type"], "StreamDown");
                    saw_undelivered = true;
                }
            }
            if saw_undelivered {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            saw_undelivered,
            "saturated-channel guard drop must still emit"
        );
    }

    #[test]
    fn missing_required_param_yields_serve_error_naming_field() {
        let err = plan_for("msg edit", serde_json::json!({"chat": "@x"})).unwrap_err();
        assert_eq!(err["type"], "ServeError");
        let msg = err["message"].as_str().unwrap();
        assert!(msg.contains("msg edit"), "{msg}");
        assert!(msg.contains("id"), "{msg}");
        assert!(msg.contains("missing field"), "{msg}");

        let err = plan_for("msg react", serde_json::json!({"chat": "@x"})).unwrap_err();
        assert_eq!(err["type"], "ServeError");
        assert!(err["message"].as_str().unwrap().contains("id"));
    }

    #[test]
    fn defaulted_params_missing_key_fall_through_to_validation() {
        let err = plan_for("msg send", serde_json::json!({"text": "hi"})).unwrap_err();
        assert_eq!(err["type"], "ServeError");
        let msg = err["message"].as_str().unwrap();
        assert!(msg.contains("chat"), "{msg}");
        assert!(msg.contains("missing field"), "{msg}");

        let err = plan_for(
            "msg search",
            serde_json::json!({"global": false, "query": "x"}),
        )
        .unwrap_err();
        assert_eq!(err["type"], "UsageError");
    }

    #[test]
    fn wrong_typed_param_yields_serve_error_with_serde_message() {
        let err = plan_for(
            "msg edit",
            serde_json::json!({"chat": "@x", "id": "abc", "text": "t"}),
        )
        .unwrap_err();
        assert_eq!(err["type"], "ServeError");
        let msg = err["message"].as_str().unwrap();
        assert!(msg.contains("msg edit"), "{msg}");
        assert!(msg.contains("invalid type"), "{msg}");
        assert!(msg.contains("i32"), "{msg}");

        let err = plan_for(
            "msg get",
            serde_json::json!({"chat": "@x", "limit": "many"}),
        )
        .unwrap_err();
        assert_eq!(err["type"], "ServeError");
        assert!(err["message"].as_str().unwrap().contains("u32"));
    }

    #[test]
    fn unknown_param_yields_serve_error_naming_field() {
        let err = plan_for(
            "msg send",
            serde_json::json!({"chat": "@x", "mesage": "typo"}),
        )
        .unwrap_err();
        assert_eq!(err["type"], "ServeError");
        let msg = err["message"].as_str().unwrap();
        assert!(msg.contains("unknown field"), "{msg}");
        assert!(msg.contains("mesage"), "{msg}");
    }

    #[test]
    fn field_from_serde_message_extracts_backtick_patterns_only() {
        assert_eq!(
            field_from_serde_message("unknown field `mesage`, expected one of `chat`, `text`"),
            Some("mesage".to_string())
        );
        assert_eq!(
            field_from_serde_message("missing field `id`"),
            Some("id".to_string())
        );
        assert_eq!(
            field_from_serde_message("duplicate field `chat`"),
            Some("chat".to_string())
        );
        assert_eq!(
            field_from_serde_message(r#"invalid type: string "abc", expected i32"#),
            None
        );
        assert_eq!(field_from_serde_message("boom"), None);
    }

    #[test]
    fn param_key_extracted_for_unknown_missing_and_type_errors() {
        let err = plan_for(
            "msg edit",
            serde_json::json!({"chat": "@x", "id": 1, "text": "t", "extra": true}),
        )
        .unwrap_err();
        assert_eq!(err["param"], "extra");

        let err = plan_for("msg edit", serde_json::json!({"chat": "@x"})).unwrap_err();
        assert_eq!(err["param"], "id");

        let err = plan_for(
            "msg edit",
            serde_json::json!({"chat": "@x", "id": "abc", "text": "t"}),
        )
        .unwrap_err();
        assert_eq!(err["param"], "id");

        let err = plan_for(
            "msg get",
            serde_json::json!({"chat": "@x", "limit": "many"}),
        )
        .unwrap_err();
        assert_eq!(err["param"], "limit");
    }

    #[test]
    fn param_key_absent_when_no_offending_field_is_parsable() {
        let err = plan_for(
            "msg edit",
            serde_json::json!({"chat": "@x", "id": "a", "text": []}),
        )
        .unwrap_err();
        assert_eq!(err["type"], "ServeError");
        assert!(err.get("param").is_none(), "{}", err);

        let ok_shape = prep::<EditLikeProbe>("op", serde_json::json!([1, 2])).unwrap_err();
        assert!(ok_shape.get("param").is_none());
    }

    #[derive(Debug, serde::Deserialize)]
    #[allow(dead_code)]
    struct EditLikeProbe {
        chat: String,
    }

    #[test]
    fn validation_failure_yields_usage_error_envelope() {
        let err = plan_for(
            "msg send",
            serde_json::json!({"chat": "@x", "text": "hi", "format": "html"}),
        )
        .unwrap_err();
        assert_eq!(err["type"], "UsageError");
        assert!(err["message"].as_str().unwrap().contains("--format"),);

        let err = plan_for(
            "msg react",
            serde_json::json!({"chat": "", "id": 1, "remove": true}),
        )
        .unwrap_err();
        assert_eq!(err["type"], "UsageError");

        let err = plan_for("msg click", serde_json::json!({"chat": "@x", "id": 3})).unwrap_err();
        assert_eq!(err["type"], "UsageError");
        assert!(err["message"].as_str().unwrap().contains("--button"));
    }

    #[test]
    fn dry_run_param_roundtrips_through_planner_without_guard() {
        let plan = plan_for(
            "msg react",
            serde_json::json!({"chat": "@game", "id": 5, "reaction": "+1", "dry_run": true}),
        )
        .unwrap();
        let Plan::DryRun(data) = plan else {
            panic!("expected dry run plan");
        };
        assert_eq!(data["dry_run"], true);
        assert_eq!(data["id"], 5);
        assert_eq!(data["would"], "react +1 to message 5");

        let plan = plan_for(
            "msg delete",
            serde_json::json!({"chat": "@game", "all": true, "dry_run": true}),
        )
        .unwrap();
        let Plan::DryRun(data) = plan else {
            panic!("expected dry run plan");
        };
        assert_eq!(
            data["would"],
            "delete all messages in chat @game for yourself (channels always delete for everyone)"
        );
        assert_eq!(data["self_only"], false);

        let plan = plan_for(
            "msg send",
            serde_json::json!({"chat": "@game", "text": "gl hf", "dry_run": true}),
        )
        .unwrap();
        let Plan::DryRun(data) = plan else {
            panic!("expected dry run plan");
        };
        assert_eq!(data["dry_run"], true);
        assert_eq!(data["text"], "gl hf");
        assert_eq!(data["preview"], true);
        assert_eq!(data["format"], "plain");
    }

    #[test]
    fn execute_plan_carries_raw_params_to_runner() {
        let raw = serde_json::json!({"chat": "@game", "id": 7, "button_index": 2});
        let plan = plan_for("msg click", raw.clone()).unwrap();
        match plan {
            Plan::Execute(passed) => assert_eq!(passed, raw),
            other => panic!("expected execute plan, got {other:?}"),
        }
    }

    #[test]
    fn response_err_wraps_core_tele_errors_additively() {
        let flood = TeleError::Rpc(
            "rpc error 420: FLOOD_WAIT (value: 17)".to_string(),
            420,
            "FLOOD_WAIT".to_string(),
            Some(17),
        );
        let envelope = response_err(Some(9), flood.as_json());
        assert_eq!(envelope["ok"], false);
        assert_eq!(envelope["id"], 9);
        assert_eq!(envelope["error"]["name"], "FLOOD_WAIT");
        assert_eq!(envelope["error"]["seconds"], 17);
    }

    #[test]
    fn serve_default_is_live_only_catch_up_off() {
        let args = ServeArgs::try_parse_from(["serve"]).unwrap();
        assert!(!args.catch_up);
        let args2 = ServeArgs::try_parse_from(["serve", "--catch-up"]).unwrap();
        assert!(args2.catch_up);
    }

    #[test]
    fn serve_help_mentions_live_only_and_catch_up() {
        use clap::CommandFactory;
        let mut cmd = ServeArgs::command();
        let mut buf = Vec::new();
        cmd.write_help(&mut buf).unwrap();
        let help = String::from_utf8(buf).unwrap();
        assert!(help.contains("--catch-up"));
        assert!(help.contains("live-only"));
        assert!(help.contains("no replay"));
    }

    #[test]
    fn serve_dedupe_suppresses_replay_and_bounces_flaky_reconnect() {
        let mut d = ServeDedupe::new(SERVE_DEDUPE_CAP);
        assert!(!d.check(dedupe_key("work", Some(123), 5, 10)));
        assert!(d.check(dedupe_key("work", Some(123), 5, 10)));
        assert!(!d.check(dedupe_key("work", Some(123), 5, 11)));
        assert!(d.check(dedupe_key("work", Some(123), 5, 11)));
        assert!(!d.check(dedupe_key("work", Some(456), 5, 10)));
        assert!(d.check(dedupe_key("work", Some(456), 5, 10)));
        assert!(!d.check(dedupe_key("work", None, 9, 0)));
        assert!(d.check(dedupe_key("work", None, 9, 0)));
    }

    #[test]
    fn serve_dedupe_key_distinguishes_accounts() {
        let a = dedupe_key("alpha", Some(777), 5, 10);
        let b = dedupe_key("beta", Some(777), 5, 10);
        assert_ne!(a, b, "same chat/msg/pts on two accounts must not collide");
    }

    fn serve_raw_update(msg_id: i32, pts: i32) -> tl::enums::Update {
        tl::enums::Update::NewMessage(tl::types::UpdateNewMessage {
            message: tl::enums::Message::Message(tl::types::Message {
                out: false,
                mentioned: false,
                media_unread: false,
                silent: false,
                post: false,
                from_scheduled: false,
                legacy: false,
                edit_hide: false,
                pinned: false,
                noforwards: false,
                invert_media: false,
                offline: false,
                video_processing_pending: false,
                paid_suggested_post_stars: false,
                paid_suggested_post_ton: false,
                id: msg_id,
                from_id: None,
                from_boosts_applied: None,
                from_rank: None,
                peer_id: tl::enums::Peer::User(tl::types::PeerUser { user_id: 7 }),
                saved_peer_id: None,
                fwd_from: None,
                via_bot_id: None,
                via_business_bot_id: None,
                guestchat_via_from: None,
                reply_to: None,
                date: 0,
                message: String::new(),
                media: None,
                reply_markup: None,
                entities: None,
                views: None,
                forwards: None,
                replies: None,
                edit_date: None,
                post_author: None,
                grouped_id: None,
                reactions: None,
                restriction_reason: None,
                ttl_period: None,
                quick_reply_shortcut_id: None,
                effect: None,
                factcheck: None,
                report_delivery_until_date: None,
                paid_message_stars: None,
                suggested_post: None,
                schedule_repeat_period: None,
                summary_from_language: None,
                rich_message: None,
            }),
            pts,
            pts_count: 1,
        })
    }

    #[test]
    fn serve_dedupe_key_uses_raw_pts_not_post_sync_state() {
        let raw = serve_raw_update(42, 10);
        let a = serve_dedupe_key("work", Some(1), 42, &raw).unwrap();
        assert_eq!(a, ("work".to_string(), 1, 42, 10));
        let advanced = serve_raw_update(42, 11);
        let b = serve_dedupe_key("work", Some(1), 42, &advanced).unwrap();
        assert_ne!(a, b);
        let mut d = ServeDedupe::new(SERVE_DEDUPE_CAP);
        assert!(!d.check(a.clone()));
        assert!(d.check(serve_dedupe_key("work", Some(1), 42, &raw).unwrap()));
        assert!(!d.check(b));
    }

    #[test]
    fn serve_dedupe_key_none_for_pts_less_update() {
        assert!(serve_dedupe_key("work", Some(1), 1, &tl::enums::Update::PtsChanged).is_none());
    }

    #[test]
    fn scan_serve_bytes_passes_complete_and_partial_lines() {
        let mut line = Vec::new();
        let mut overflowed = false;
        let first = scan_serve_bytes(b"{\"a\":1}\n{\"b\":", &mut line, &mut overflowed);
        assert_eq!(first, vec![Ok("{\"a\":1}".to_string())]);
        let second = scan_serve_bytes(b"2}\n", &mut line, &mut overflowed);
        assert_eq!(second, vec![Ok("{\"b\":2}".to_string())]);
        assert!(!overflowed);
    }

    #[test]
    fn scan_serve_bytes_strips_carriage_return() {
        let mut line = Vec::new();
        let mut overflowed = false;
        assert_eq!(
            scan_serve_bytes(b"hi\r\n", &mut line, &mut overflowed),
            vec![Ok("hi".to_string())]
        );
    }

    #[test]
    fn scan_serve_bytes_rejects_oversized_frame_with_size_error() {
        let mut line = Vec::new();
        let mut overflowed = false;
        let big = vec![b'x'; SERVE_MAX_FRAME_LEN + 16];
        let mut frames = Vec::new();
        for chunk in big.chunks(4096) {
            frames.extend(scan_serve_bytes(chunk, &mut line, &mut overflowed));
        }
        assert!(frames.is_empty());
        frames.extend(scan_serve_bytes(b"\n", &mut line, &mut overflowed));
        assert_eq!(frames.len(), 1);
        let err = frames.pop().unwrap().unwrap_err();
        assert_eq!(err["type"], "ServeError");
        assert!(
            err["message"].as_str().unwrap().contains("byte cap"),
            "err: {err}"
        );
        assert!(!overflowed);
        assert_eq!(
            scan_serve_bytes(b"{}\n", &mut line, &mut overflowed),
            vec![Ok("{}".to_string())]
        );
    }

    #[test]
    fn frame_size_error_names_cap() {
        let err = frame_size_error();
        assert_eq!(err["type"], "ServeError");
        assert!(
            err["message"]
                .as_str()
                .unwrap()
                .contains(&SERVE_MAX_FRAME_LEN.to_string()),
            "err: {err}"
        );
    }

    #[test]
    fn flush_serve_tail_delivers_a_final_unterminated_line() {
        let mut line = Vec::new();
        let mut overflowed = false;
        scan_serve_bytes(b"{\"id\":1,\"op\":\"ping\"}", &mut line, &mut overflowed);
        assert_eq!(
            flush_serve_tail(&mut line, &mut overflowed),
            vec![Ok("{\"id\":1,\"op\":\"ping\"}".to_string())]
        );
        assert!(line.is_empty());
    }

    #[test]
    fn flush_serve_tail_reports_an_oversized_tail_and_stays_silent_on_a_clean_end() {
        let mut line = Vec::new();
        let mut overflowed = false;
        for _ in 0..=(SERVE_MAX_FRAME_LEN / 4096) {
            scan_serve_bytes(&[b'x'; 4096], &mut line, &mut overflowed);
        }
        let frames = flush_serve_tail(&mut line, &mut overflowed);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].as_ref().unwrap_err()["type"], "ServeError");
        assert!(!overflowed);
        assert!(
            flush_serve_tail(&mut line, &mut overflowed).is_empty(),
            "a cleanly terminated stream must not gain an empty-line frame"
        );
    }

    #[test]
    fn check_request_id_accepts_novel_ids_in_any_order() {
        let mut seen = std::collections::HashSet::new();
        assert!(check_request_id(&mut seen, 5).is_ok());
        assert!(check_request_id(&mut seen, 3).is_ok());
        assert!(check_request_id(&mut seen, 9).is_ok());
    }

    #[test]
    fn check_request_id_rejects_reused_id_with_serve_error() {
        let mut seen = std::collections::HashSet::new();
        assert!(check_request_id(&mut seen, 7).is_ok());
        let err = check_request_id(&mut seen, 7).unwrap_err();
        assert_eq!(err["type"], "ServeError");
        let msg = err["message"].as_str().unwrap();
        assert!(msg.contains("duplicate"), "msg: {msg}");
        assert!(msg.contains('7'), "msg: {msg}");
        assert!(msg.contains("unique"), "msg: {msg}");
    }

    #[test]
    fn seen_ids_are_bounded_per_connection() {
        let mut seen = std::collections::HashSet::new();
        for id in 0..=SERVE_SEEN_IDS_CAP as u64 {
            let result = check_request_id(&mut seen, id);
            if id < SERVE_SEEN_IDS_CAP as u64 {
                assert!(result.is_ok(), "id {id} within budget must be accepted");
            } else {
                let err = result.unwrap_err();
                assert_eq!(err["type"], "ServeError");
                let msg = err["message"].as_str().unwrap();
                assert!(msg.contains("budget"), "msg: {msg}");
                assert!(msg.contains("reconnect"), "msg: {msg}");
            }
        }
        assert_eq!(seen.len(), SERVE_SEEN_IDS_CAP);
    }

    #[test]
    fn seen_ids_at_cap_still_reject_duplicates() {
        let mut seen = std::collections::HashSet::new();
        for id in 0..4u64 {
            assert!(check_request_id_capped(&mut seen, id, 4).is_ok());
        }
        let dup = check_request_id_capped(&mut seen, 1, 4).unwrap_err();
        assert_eq!(dup["type"], "ServeError");
        assert!(
            dup["message"].as_str().unwrap().contains("duplicate"),
            "duplicate at cap must stay a duplicate, got {dup}"
        );
        let over = check_request_id_capped(&mut seen, 99, 4).unwrap_err();
        assert_eq!(over["type"], "ServeError");
        assert!(
            over["message"].as_str().unwrap().contains("budget"),
            "novel id past cap must name the budget, got {over}"
        );
        assert_eq!(seen.len(), 4, "rejected ids must not grow the set");
        assert!(!seen.contains(&99));
    }

    #[test]
    fn select_op_account_defaults_to_first_when_absent() {
        let served = vec!["alpha".to_string()];
        let mut params = serde_json::json!({"chat": "@x"});
        let picked = select_op_account(&served, &mut params).unwrap();
        assert_eq!(picked, "alpha");
        assert!(
            params.get("account").is_none(),
            "params must stay untouched"
        );
    }

    #[test]
    fn select_op_account_requires_account_when_ambiguous() {
        let served = vec!["alpha".to_string(), "beta".to_string()];
        let mut params = serde_json::json!({"chat": "@x"});
        let err = select_op_account(&served, &mut params).unwrap_err();
        assert_eq!(err["type"], "ServeError");
        let msg = err["message"].as_str().unwrap();
        assert!(msg.contains("alpha") && msg.contains("beta"), "msg: {msg}");
        assert!(
            params.get("account").is_none(),
            "params must stay untouched"
        );
    }

    #[test]
    fn stream_resync_selects_all_served_accounts_when_absent() {
        let served = vec!["alpha".to_string(), "beta".to_string()];
        let mut params = serde_json::json!({});
        let selected = resync_targets(&served, &mut params).unwrap();
        assert_eq!(selected, vec!["alpha".to_string(), "beta".to_string()]);
        assert!(params.get("account").is_none());
    }

    #[test]
    fn stream_resync_single_account_target_strips_param() {
        let served = vec!["alpha".to_string(), "beta".to_string()];
        let mut params = serde_json::json!({"account": "beta"});
        let selected = resync_targets(&served, &mut params).unwrap();
        assert_eq!(selected, vec!["beta".to_string()]);
        assert!(params.get("account").is_none());
    }

    #[test]
    fn stream_resync_rejects_unknown_account() {
        let served = vec!["alpha".to_string(), "beta".to_string()];
        let mut params = serde_json::json!({"account": "ghost"});
        let err = resync_targets(&served, &mut params).unwrap_err();
        assert_eq!(err["type"], "ServeError");
        let msg = err["message"].as_str().unwrap();
        assert!(msg.contains("ghost"), "msg: {msg}");
    }

    #[test]
    fn select_op_account_routes_requested_and_strips_param() {
        let served = vec!["alpha".to_string(), "beta".to_string()];
        let mut params = serde_json::json!({"account": "beta", "chat": "@x"});
        let picked = select_op_account(&served, &mut params).unwrap();
        assert_eq!(picked, "beta");
        assert!(
            params.get("account").is_none(),
            "account param must be stripped before op parsing"
        );
        assert_eq!(params["chat"], "@x");
    }

    #[test]
    fn select_op_account_rejects_unknown_account_with_served_list() {
        let served = vec!["alpha".to_string(), "beta".to_string()];
        let mut params = serde_json::json!({"account": "ghost"});
        let err = select_op_account(&served, &mut params).unwrap_err();
        assert_eq!(err["type"], "ServeError");
        let msg = err["message"].as_str().unwrap();
        assert!(msg.contains("ghost"), "msg: {msg}");
        assert!(msg.contains("alpha") && msg.contains("beta"), "msg: {msg}");
    }

    #[test]
    fn select_op_account_rejects_non_string_account() {
        let served = vec!["alpha".to_string()];
        let mut params = serde_json::json!({"account": 7});
        let err = select_op_account(&served, &mut params).unwrap_err();
        assert_eq!(err["type"], "ServeError");
    }

    #[test]
    fn select_op_account_blank_account_is_an_error() {
        let served = vec!["alpha".to_string()];
        let mut params = serde_json::json!({"account": "   "});
        assert!(select_op_account(&served, &mut params).is_err());
    }

    #[test]
    fn hello_out_accounts_keeps_legacy_fields_and_adds_accounts() {
        let id_a = serde_json::json!({"user_id": 1});
        let id_b = serde_json::json!({"user_id": 2});
        let hello = hello_out_accounts(
            &[
                ("alpha".to_string(), Some(id_a.clone())),
                ("beta".to_string(), Some(id_b.clone())),
            ],
            Some(3),
        );
        assert_eq!(hello["type"], "hello");
        assert_eq!(
            hello["account"], "alpha",
            "legacy field stays first account"
        );
        assert_eq!(hello["identity"], id_a);
        assert_eq!(hello["last_seq"], 3);
        let listed = hello["accounts"].as_array().expect("accounts array");
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0]["name"], "alpha");
        assert_eq!(listed[0]["identity"], id_a);
        assert_eq!(listed[1]["name"], "beta");
        assert_eq!(listed[1]["identity"], id_b);
    }

    #[test]
    fn hello_out_accounts_single_account_omits_identity_when_none() {
        let hello = hello_out_accounts(&[("work".to_string(), None)], None);
        assert_eq!(hello["account"], "work");
        assert!(hello.get("identity").is_none());
        assert_eq!(hello["accounts"][0]["name"], "work");
        assert!(hello["accounts"][0].get("identity").is_none());
    }

    #[test]
    fn serve_selection_accepts_multi_and_caps_at_32() {
        let two: Vec<String> = ["a".to_string(), "b".to_string()].into();
        assert!(validate_serve_selection(&two).is_ok());
        let many: Vec<String> = (0..33).map(|i| format!("a{i}")).collect();
        let err = validate_serve_selection(&many).unwrap_err();
        assert!(matches!(err, TeleError::Usage(_)), "err: {err}");
        assert!(validate_serve_selection(&[]).is_err());
    }

    #[test]
    fn serve_dedupe_evicts_oldest_beyond_cap() {
        let mut d = ServeDedupe::new(SERVE_DEDUPE_CAP);
        for i in 0..(SERVE_DEDUPE_CAP as i32) {
            assert!(!d.check(dedupe_key("work", Some(1), i, i)));
        }
        assert_eq!(d.len(), SERVE_DEDUPE_CAP);
        assert!(d.check(dedupe_key("work", Some(1), 0, 0)));
        assert!(!d.check(dedupe_key(
            "work",
            Some(1),
            SERVE_DEDUPE_CAP as i32,
            SERVE_DEDUPE_CAP as i32
        )));
        assert_eq!(d.len(), SERVE_DEDUPE_CAP);
    }

    #[test]
    fn pts_from_state_reads_all_box_variants() {
        use grammers_session::updates::{MessageBox, State};
        let s = State {
            date: 1,
            seq: 2,
            message_box: Some(MessageBox::Common { pts: 42 }),
        };
        assert_eq!(pts_from_state(&s), 42);
        let s = State {
            date: 1,
            seq: 2,
            message_box: Some(MessageBox::Secondary { qts: 43 }),
        };
        assert_eq!(pts_from_state(&s), 43);
        let s = State {
            date: 1,
            seq: 2,
            message_box: Some(MessageBox::Channel {
                channel_id: 9,
                pts: 44,
            }),
        };
        assert_eq!(pts_from_state(&s), 44);
        let s = State {
            date: 1,
            seq: 2,
            message_box: None,
        };
        assert_eq!(pts_from_state(&s), 0);
    }

    #[tokio::test]
    async fn serve_state_persists_and_resumes_offline() {
        let _guard = crate::config::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = std::env::temp_dir().join(format!(
            "telecli-serve-state-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("TELE_APP_DIR", &dir);
        std::fs::write(dir.join("config.toml"), "[accounts.serve_test]\n").unwrap();
        std::fs::create_dir_all(dir.join("sessions")).unwrap();
        let path = crate::session::session_path("serve_test");
        {
            let sess = grammers_session::storages::SqliteSession::open(&path)
                .await
                .unwrap();
            sess.set_update_state(grammers_session::types::UpdateState::All(
                grammers_session::types::UpdatesState {
                    pts: 77,
                    qts: 0,
                    date: 1000,
                    seq: 1,
                    channels: vec![],
                },
            ))
            .await
            .unwrap();
            let state = sess.updates_state().await.unwrap();
            let mbox = grammers_session::updates::MessageBoxes::load(state);
            assert!(!mbox.is_empty());
            assert_eq!(mbox.session_state().pts, 77);
        }
        {
            let sess2 = grammers_session::storages::SqliteSession::open(&path)
                .await
                .unwrap();
            let resumed = sess2.updates_state().await.unwrap();
            assert_eq!(resumed.pts, 77);
            let mbox2 = grammers_session::updates::MessageBoxes::load(resumed);
            assert_eq!(mbox2.session_state().pts, 77);
        }
        std::env::remove_var("TELE_APP_DIR");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn route_for(op: &str) -> OpRoute {
        find_route(op).unwrap_or_else(|| panic!("route missing for {op}"))
    }

    #[test]
    fn lane_and_timeout_table_is_locked() {
        let expected: &[(&str, Lane, Option<u64>)] = &[
            ("contact add", Lane::Mutate, Some(30)),
            ("contact block", Lane::Mutate, Some(30)),
            ("contact list", Lane::Read, Some(120)),
            ("contact remove", Lane::Mutate, Some(30)),
            ("contact unblock", Lane::Mutate, Some(30)),
            ("dialog archive", Lane::Mutate, Some(30)),
            ("dialog delete", Lane::Mutate, Some(30)),
            ("dialog draft", Lane::Mutate, Some(30)),
            ("dialog drafts", Lane::Read, Some(120)),
            ("dialog folder-create", Lane::Mutate, Some(30)),
            ("dialog folder-delete", Lane::Mutate, Some(30)),
            ("dialog folder-reorder", Lane::Mutate, Some(30)),
            ("dialog folders", Lane::Read, Some(120)),
            ("dialog list", Lane::Read, Some(120)),
            ("dialog pin", Lane::Mutate, Some(30)),
            ("msg click", Lane::Mutate, Some(30)),
            ("msg scheduled", Lane::Read, Some(120)),
            ("msg scheduled-delete", Lane::Mutate, Some(30)),
            ("msg scheduled-send", Lane::Mutate, Some(30)),
            ("msg delete", Lane::Mutate, Some(30)),
            ("msg download", Lane::Read, None),
            ("msg edit", Lane::Mutate, Some(30)),
            ("msg forward", Lane::Mutate, Some(30)),
            ("msg export", Lane::Read, None),
            ("msg get", Lane::Read, Some(120)),
            ("msg pin", Lane::Mutate, Some(30)),
            ("msg poll-close", Lane::Mutate, Some(30)),
            ("msg poll-results", Lane::Read, Some(30)),
            ("msg poll-unread", Lane::Read, Some(30)),
            ("msg poll-votes", Lane::Read, Some(30)),
            ("msg react", Lane::Mutate, Some(30)),
            ("msg read", Lane::Mutate, Some(30)),
            ("msg search", Lane::Read, Some(120)),
            ("msg send", Lane::Mutate, Some(30)),
            ("msg transcribe", Lane::Mutate, Some(30)),
            ("msg transcribe-rate", Lane::Mutate, Some(30)),
            ("msg translate", Lane::Read, Some(30)),
            ("msg typing", Lane::Mutate, Some(30)),
            ("msg vote", Lane::Mutate, Some(30)),
            ("privacy get", Lane::Read, Some(120)),
            ("privacy set", Lane::Mutate, Some(30)),
            ("profile emoji-status", Lane::Mutate, Some(30)),
            ("profile get", Lane::Read, Some(120)),
            ("profile photo", Lane::Mutate, Some(30)),
            ("profile photos", Lane::Read, Some(120)),
            ("profile set", Lane::Mutate, Some(30)),
            ("raw", Lane::Mutate, Some(120)),
            ("sticker install", Lane::Mutate, Some(30)),
            ("sticker list", Lane::Read, Some(120)),
            ("sticker remove", Lane::Mutate, Some(30)),
            ("sticker search", Lane::Read, Some(120)),
            ("sticker show", Lane::Read, Some(120)),
            ("story delete", Lane::Mutate, Some(30)),
            ("story edit", Lane::Mutate, Some(600)),
            ("story link", Lane::Read, Some(30)),
            ("story list", Lane::Read, Some(120)),
            ("story pin", Lane::Mutate, Some(30)),
            ("story reactions", Lane::Read, Some(120)),
            ("story read", Lane::Mutate, Some(30)),
            ("story send", Lane::Mutate, Some(600)),
            ("story unpin", Lane::Mutate, Some(30)),
            ("story viewers", Lane::Read, Some(120)),
            ("story views", Lane::Read, Some(30)),
            ("topic close", Lane::Mutate, Some(30)),
            ("topic create", Lane::Mutate, Some(30)),
            ("topic delete", Lane::Mutate, Some(30)),
            ("topic edit", Lane::Mutate, Some(30)),
            ("topic list", Lane::Read, Some(120)),
            ("topic pin", Lane::Mutate, Some(30)),
            ("topic reopen", Lane::Mutate, Some(30)),
            ("account sessions list", Lane::Read, Some(120)),
            ("account sessions web", Lane::Read, Some(120)),
            ("account status", Lane::Read, Some(120)),
            ("account ttl get", Lane::Read, Some(120)),
            ("account ttl set", Lane::Mutate, Some(30)),
            ("cache clear", Lane::Mutate, Some(30)),
            ("cache search", Lane::Read, Some(30)),
            ("cache stats", Lane::Read, Some(30)),
            ("cache sync", Lane::Mutate, Some(120)),
            ("chat admin", Lane::Mutate, Some(30)),
            ("chat admin-log", Lane::Read, Some(120)),
            ("chat create", Lane::Mutate, Some(30)),
            ("chat edit", Lane::Mutate, Some(30)),
            ("chat invite", Lane::Mutate, Some(30)),
            ("chat join", Lane::Mutate, Some(30)),
            ("chat kick", Lane::Mutate, Some(30)),
            ("chat leave", Lane::Mutate, Some(30)),
            ("chat link", Lane::Mutate, Some(30)),
            ("chat participants", Lane::Read, Some(120)),
            ("chat permissions", Lane::Read, Some(30)),
            ("chat requests", Lane::Mutate, Some(30)),
            ("chat settings", Lane::Mutate, Some(30)),
            ("chat stats", Lane::Read, Some(120)),
        ];
        assert_eq!(serve_op_routes().len(), expected.len());
        for (op, lane, secs) in expected {
            let route = route_for(op);
            assert_eq!(route.lane, *lane, "lane for {op}");
            assert_eq!(
                route.timeout,
                secs.map(Duration::from_secs),
                "timeout for {op}"
            );
        }
    }

    #[test]
    fn route_hints_table_is_locked() {
        let expected: &[(&str, bool, bool, bool)] = &[
            ("contact add", false, false, true),
            ("contact block", false, false, true),
            ("contact list", true, false, true),
            ("contact remove", false, true, true),
            ("contact unblock", false, false, true),
            ("dialog archive", false, true, true),
            ("dialog delete", false, true, true),
            ("dialog draft", false, false, true),
            ("dialog drafts", true, false, true),
            ("dialog folder-create", false, false, true),
            ("dialog folder-delete", false, true, true),
            ("dialog folder-reorder", false, true, true),
            ("dialog folders", true, false, true),
            ("dialog list", true, false, true),
            ("dialog pin", false, true, true),
            ("msg click", false, false, false),
            ("msg delete", false, true, true),
            ("msg download", true, false, false),
            ("msg edit", false, false, true),
            ("msg export", true, false, false),
            ("msg forward", false, false, false),
            ("msg get", true, false, true),
            ("msg pin", false, false, true),
            ("msg poll-close", false, false, true),
            ("msg poll-results", true, false, true),
            ("msg poll-unread", true, false, true),
            ("msg poll-votes", true, false, true),
            ("msg read", false, false, true),
            ("msg react", false, false, true),
            ("msg scheduled", true, false, true),
            ("msg scheduled-delete", false, false, true),
            ("msg scheduled-send", false, false, true),
            ("msg search", true, false, true),
            ("msg send", false, false, false),
            ("msg transcribe", false, false, true),
            ("msg transcribe-rate", false, false, true),
            ("msg translate", true, false, true),
            ("msg typing", false, false, true),
            ("msg vote", false, false, false),
            ("privacy get", true, false, true),
            ("privacy set", false, false, true),
            ("profile emoji-status", false, false, true),
            ("profile get", true, false, true),
            ("profile photo", false, false, true),
            ("profile photos", true, false, true),
            ("profile set", false, false, true),
            ("raw", false, true, false),
            ("sticker install", false, false, true),
            ("sticker list", true, false, true),
            ("sticker remove", false, true, true),
            ("sticker search", true, false, true),
            ("sticker show", true, false, true),
            ("story delete", false, true, true),
            ("story edit", false, false, true),
            ("story link", true, false, true),
            ("story list", true, false, true),
            ("story pin", false, false, true),
            ("story reactions", true, false, true),
            ("story read", false, false, true),
            ("story send", false, false, true),
            ("story unpin", false, false, true),
            ("story viewers", true, false, true),
            ("story views", true, false, true),
            ("topic close", false, false, true),
            ("topic create", false, false, true),
            ("topic delete", false, true, true),
            ("topic edit", false, false, true),
            ("topic list", true, false, true),
            ("topic pin", false, false, true),
            ("topic reopen", false, false, true),
            ("account sessions list", true, false, true),
            ("account sessions web", true, false, true),
            ("account status", true, false, true),
            ("account ttl get", true, false, true),
            ("account ttl set", false, false, true),
            ("cache clear", false, true, true),
            ("cache search", true, false, true),
            ("cache stats", true, false, true),
            ("cache sync", false, false, true),
            ("chat admin", false, false, true),
            ("chat admin-log", true, false, true),
            ("chat create", false, false, true),
            ("chat edit", false, false, true),
            ("chat invite", false, false, true),
            ("chat join", false, false, true),
            ("chat kick", false, true, true),
            ("chat leave", false, true, true),
            ("chat link", false, false, true),
            ("chat participants", true, false, true),
            ("chat permissions", true, false, true),
            ("chat requests", false, false, true),
            ("chat settings", false, false, true),
            ("chat stats", true, false, true),
        ];
        let mut destructive: Vec<&str> = Vec::new();
        let mut retry_unsafe: Vec<&str> = Vec::new();
        for (op, read_only, is_destructive, retry_safe) in expected {
            let route = route_for(op);
            assert_eq!(route.read_only, *read_only, "read_only for {op}");
            assert_eq!(route.destructive, *is_destructive, "destructive for {op}");
            assert_eq!(route.retry_safe, *retry_safe, "retry_safe for {op}");
            if *is_destructive {
                destructive.push(op);
            }
            if !*retry_safe {
                retry_unsafe.push(op);
            }
        }
        assert_eq!(
            destructive,
            vec![
                "contact remove",
                "dialog archive",
                "dialog delete",
                "dialog folder-delete",
                "dialog folder-reorder",
                "dialog pin",
                "msg delete",
                "raw",
                "sticker remove",
                "story delete",
                "topic delete",
                "cache clear",
                "chat kick",
                "chat leave"
            ]
        );
        assert_eq!(
            retry_unsafe,
            vec![
                "msg click",
                "msg download",
                "msg export",
                "msg forward",
                "msg send",
                "msg vote",
                "raw"
            ]
        );
    }

    #[test]
    fn every_route_carries_non_empty_summary() {
        for route in serve_op_routes() {
            assert!(!route.summary.is_empty(), "summary missing on {}", route.op);
            assert!(
                route.summary.chars().next().unwrap().is_ascii_lowercase(),
                "summary not lowercase sentence on {}: {}",
                route.op,
                route.summary
            );
        }
    }

    #[test]
    fn all_routes_have_unique_op_names_and_non_empty_summaries() {
        let routes = serve_op_routes();
        assert_eq!(
            routes.len(),
            93,
            "routed op count drifted; update docs/cli-contract.md and this lock"
        );
        let mut names: Vec<&str> = routes.iter().map(|r| r.op).collect();
        names.sort_unstable();
        let total = names.len();
        names.dedup();
        assert_eq!(names.len(), total, "duplicate op names in route table");
        for route in &routes {
            assert!(
                !route.summary.trim().is_empty(),
                "summary missing on {}",
                route.op
            );
        }
    }

    fn ops_list_rows() -> Vec<serde_json::Value> {
        ops_list_data()["ops"]
            .as_array()
            .cloned()
            .expect("ops array")
    }

    #[test]
    fn routed_op_count_matches_documented_matrix() {
        assert_eq!(
            serve_op_routes().len(),
            93,
            "docs/capabilities.md mcp row claims 93 routed ops"
        );
    }

    #[test]
    fn ops_list_covers_all_routes_plus_transport_inline_sorted() {
        let rows = ops_list_rows();
        let routed: Vec<String> = serve_op_routes().iter().map(|r| r.op.to_string()).collect();
        assert_eq!(rows.len(), routed.len() + INLINE_OPS.len());
        let names: Vec<String> = rows
            .iter()
            .map(|r| r["op"].as_str().unwrap().to_string())
            .collect();
        let mut sorted = names.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(names, sorted, "ops.list must be sorted and unique");
        for op in &routed {
            assert!(names.contains(op), "ops.list missing routed op {op}");
        }
        for (op, _, _, _, _) in INLINE_OPS {
            let name = op.to_string();
            assert!(names.contains(&name), "ops.list missing inline op {op}");
        }
    }

    #[test]
    fn ops_list_row_hints_match_routes_and_transport_group() {
        let by_op: std::collections::HashMap<String, serde_json::Value> = ops_list_rows()
            .into_iter()
            .map(|r| (r["op"].as_str().unwrap().to_string(), r))
            .collect();
        let spot = |op: &str, ro: bool, destr: bool, retry: bool, group: &str| {
            let row = &by_op[op];
            assert_eq!(row["read_only"], ro, "{op} read_only");
            assert_eq!(row["destructive"], destr, "{op} destructive");
            assert_eq!(row["retry_safe"], retry, "{op} retry_safe");
            assert_eq!(row["group"], group, "{op} group");
            assert!(!row["summary"].as_str().unwrap().is_empty(), "{op} summary");
        };
        spot("dialog delete", false, true, true, "dialog");
        spot("dialog archive", false, true, true, "dialog");
        spot("dialog folder-delete", false, true, true, "dialog");
        spot("dialog folder-reorder", false, true, true, "dialog");
        spot("dialog pin", false, true, true, "dialog");
        spot("dialog list", true, false, true, "dialog");
        spot("msg delete", false, true, true, "msg");
        spot("msg send", false, false, false, "msg");
        spot("raw", false, true, false, "raw");
        spot("contact remove", false, true, true, "contact");
        spot("topic delete", false, true, true, "topic");
        spot("story delete", false, true, true, "story");
        spot("sticker remove", false, true, true, "sticker");
        spot("ping", true, false, true, "transport");
        spot("stream.resync", true, false, true, "transport");
        spot("ops.list", true, false, true, "transport");
    }

    #[test]
    fn destructive_without_confirm_yields_confirm_required_with_dry_would() {
        let params = serde_json::json!({"chat": "@game", "all": true});
        let mut raw = params.clone();
        let err = apply_confirm_gate(
            "msg delete",
            true,
            route_for("msg delete").planner,
            &mut raw,
        )
        .unwrap_err();
        assert_eq!(err["type"], "ConfirmRequired");
        let msg = err["message"].as_str().unwrap();
        assert!(msg.contains("msg delete"), "{msg}");
        assert!(msg.contains("requires confirm:true"), "{msg}");
        let dry_via_planner = match plan_for(
            "msg delete",
            serde_json::json!({"chat": "@game", "all": true, "dry_run": true}),
        )
        .unwrap()
        {
            Plan::DryRun(data) => data,
            other => panic!("expected dry run plan, got {other:?}"),
        };
        assert_eq!(err["would"], dry_via_planner);
        assert!(
            err.get("would_error").is_none(),
            "a computed preview must not carry a planner error: {err}"
        );
        assert_eq!(
            err["would"]["would"],
            "delete all messages in chat @game for yourself (channels always delete for everyone)"
        );
    }

    #[test]
    fn destructive_with_confirm_executes_and_confirm_is_stripped() {
        let mut raw = serde_json::json!({"chat": "@game", "all": true, "confirm": true});
        apply_confirm_gate(
            "msg delete",
            true,
            route_for("msg delete").planner,
            &mut raw,
        )
        .unwrap_or_else(|e| panic!("gate should pass with confirm, got {e}"));
        assert!(raw.get("confirm").is_none(), "confirm leaked into params");
        match plan_for("msg delete", raw).unwrap() {
            Plan::Execute(_) => {}
            other => panic!("expected execute plan after confirm, got {other:?}"),
        }

        let mut raw = serde_json::json!({"chat": "@game", "all": true, "confirm": false});
        let gate = apply_confirm_gate(
            "msg delete",
            true,
            route_for("msg delete").planner,
            &mut raw,
        );
        assert!(gate.is_err(), "confirm:false must not satisfy the gate");
    }

    #[test]
    fn destructive_without_confirm_carries_the_planner_error_when_the_preview_fails() {
        let mut raw = serde_json::json!({"chat": "@game"});
        let err = apply_confirm_gate(
            "msg delete",
            true,
            route_for("msg delete").planner,
            &mut raw,
        )
        .unwrap_err();
        assert_eq!(err["type"], "ConfirmRequired");
        assert_eq!(
            err["would"],
            serde_json::json!({}),
            "the preview payload keeps its documented empty-object shape"
        );
        assert_eq!(err["would_error"]["type"], "UsageError");
        let message = err["would_error"]["message"].as_str().unwrap_or_default();
        assert!(
            message.contains("--ids required"),
            "the driver must learn why the preview is empty: {err}"
        );
    }

    #[test]
    fn destructive_dry_run_still_requires_confirm_first() {
        let mut raw = serde_json::json!({"chat": "@game", "all": true, "dry_run": true});
        let err = apply_confirm_gate(
            "msg delete",
            true,
            route_for("msg delete").planner,
            &mut raw,
        )
        .unwrap_err();
        assert_eq!(err["type"], "ConfirmRequired");

        let mut raw =
            serde_json::json!({"chat": "@game", "all": true, "dry_run": true, "confirm": true});
        apply_confirm_gate(
            "msg delete",
            true,
            route_for("msg delete").planner,
            &mut raw,
        )
        .unwrap();
        assert!(raw.get("confirm").is_none());
        match plan_for("msg delete", raw).unwrap() {
            Plan::DryRun(data) => assert_eq!(data["dry_run"], true),
            other => panic!("expected dry run plan, got {other:?}"),
        }
    }

    #[test]
    fn confirm_key_never_leaks_into_params_parsing() {
        let mut raw = serde_json::json!({"chat": "@x", "text": "hi", "confirm": true});
        apply_confirm_gate("msg send", false, route_for("msg send").planner, &mut raw).unwrap();
        assert!(raw.get("confirm").is_none());
        match plan_for("msg send", raw).unwrap() {
            Plan::Execute(_) => {}
            other => panic!("expected execute plan, got {other:?}"),
        }

        let mut raw = serde_json::json!({"chat": "@x", "id": 1, "text": "t", "confirm": true});
        apply_confirm_gate("msg edit", false, route_for("msg edit").planner, &mut raw).unwrap();
        assert!(raw.get("confirm").is_none());

        let unstripped = serde_json::json!({"chat": "@x", "text": "hi", "confirm": true});
        let err = plan_for("msg send", unstripped).unwrap_err();
        assert_eq!(err["type"], "ServeError");
        assert!(err["message"].as_str().unwrap().contains("unknown field"));
    }

    #[test]
    fn non_destructive_ops_pass_gate_unchanged_without_confirm() {
        let mut raw = serde_json::json!({"chat": "@game", "id": 5, "reaction": "+1"});
        let before = raw.clone();
        apply_confirm_gate("msg react", false, route_for("msg react").planner, &mut raw).unwrap();
        assert_eq!(raw, before);

        let mut raw = serde_json::json!({"chat": "@game"});
        let before = raw.clone();
        apply_confirm_gate(
            "dialog archive",
            false,
            route_for("dialog archive").planner,
            &mut raw,
        )
        .unwrap();
        assert_eq!(raw, before);
    }

    fn scripted_job(id: u64, delay_ms: u64, timeout: Option<Duration>) -> Job {
        let (tx, _) = tokio::sync::mpsc::channel::<serde_json::Value>(RESPONSE_CAPACITY);
        Job {
            id,
            op: "msg send",
            timeout,
            future: Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                Ok(serde_json::json!({ "id": id }))
            }),
            guard: JobCompletionGuard {
                id,
                op: "msg send",
                responses: tx,
                completed: false,
                executed: false,
                retry_unsafe: false,
                started: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
        }
    }

    async fn next_response(
        rx: &mut tokio::sync::mpsc::Receiver<serde_json::Value>,
    ) -> serde_json::Value {
        tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("response overdue")
            .expect("response channel closed")
    }

    #[tokio::test]
    async fn mutate_lane_preserves_submission_order_reads_run_concurrently() {
        let (mutation_tx, mutation_rx) = tokio::sync::mpsc::channel::<Job>(8);
        let (response_tx, mut response_rx) =
            tokio::sync::mpsc::channel::<serde_json::Value>(RESPONSE_CAPACITY);
        let (read_tx_a, read_rx_a) = tokio::sync::mpsc::channel::<Job>(8);
        let (read_tx_b, read_rx_b) = tokio::sync::mpsc::channel::<Job>(8);
        let workers = vec![
            tokio::spawn(job_worker(mutation_rx, response_tx.clone())),
            tokio::spawn(job_worker(read_rx_a, response_tx.clone())),
            tokio::spawn(job_worker(read_rx_b, response_tx.clone())),
        ];
        drop(response_tx);

        mutation_tx.send(scripted_job(1, 90, None)).await.unwrap();
        mutation_tx.send(scripted_job(2, 1, None)).await.unwrap();
        mutation_tx.send(scripted_job(3, 1, None)).await.unwrap();
        read_tx_a.send(scripted_job(4, 100, None)).await.unwrap();
        read_tx_b.send(scripted_job(5, 100, None)).await.unwrap();
        drop(mutation_tx);
        drop(read_tx_a);
        drop(read_tx_b);

        let started = std::time::Instant::now();
        let mut arrivals = Vec::new();
        for _ in 0..5 {
            let value = next_response(&mut response_rx).await;
            assert_eq!(value["ok"], true);
            arrivals.push(value["id"].as_u64().unwrap());
        }
        let elapsed = started.elapsed();

        for worker in workers {
            worker.await.unwrap();
        }
        assert!(response_rx.recv().await.is_none());

        let mutate_order: Vec<u64> = arrivals.iter().copied().filter(|id| *id <= 3).collect();
        assert_eq!(mutate_order, vec![1, 2, 3]);
        assert_eq!(arrivals.len(), 5);
        assert!(
            elapsed < Duration::from_millis(175),
            "reads did not overlap the mutation lane: {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn execute_job_enforces_timeout_with_correlated_envelope() {
        let slow = scripted_job(42, 60_000, Some(Duration::from_millis(20)));
        let (value, _guard) = execute_job(slow).await;
        assert_eq!(value["type"], "response");
        assert_eq!(value["id"], 42);
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"]["type"], "Timeout");
        assert_eq!(
            value["error"]["may_have_executed"],
            serde_json::Value::from(true),
            "timeout leaves the op's fate unknown; drivers must not blind-retry"
        );
        let message = value["error"]["message"].as_str().unwrap();
        assert!(message.contains("msg send"), "{message}");
        assert!(message.contains("20ms"), "{message}");
    }

    #[tokio::test]
    async fn execute_job_passes_core_outcomes_through_unbounded_reads() {
        let (tx1, _) = tokio::sync::mpsc::channel::<serde_json::Value>(RESPONSE_CAPACITY);
        let ok_job = Job {
            id: 7,
            op: "msg download",
            timeout: None,
            future: Box::pin(async { Ok(serde_json::json!({ "bytes": 11 })) }),
            guard: JobCompletionGuard {
                id: 7,
                op: "msg download",
                responses: tx1,
                completed: false,
                executed: false,
                retry_unsafe: false,
                started: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
        };
        let (value, _guard) = execute_job(ok_job).await;
        assert_eq!(value["ok"], true);
        assert_eq!(value["id"], 7);
        assert_eq!(value["data"]["bytes"], 11);

        let (tx2, _) = tokio::sync::mpsc::channel::<serde_json::Value>(RESPONSE_CAPACITY);
        let err_job = Job {
            id: 8,
            op: "msg download",
            timeout: None,
            future: Box::pin(async { Err(err_json("ServeError", "boom")) }),
            guard: JobCompletionGuard {
                id: 8,
                op: "msg download",
                responses: tx2,
                completed: false,
                executed: false,
                retry_unsafe: false,
                started: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
        };
        let (value, _guard) = execute_job(err_job).await;
        assert_eq!(value["ok"], false);
        assert_eq!(value["id"], 8);
        assert_eq!(value["error"]["type"], "ServeError");
    }

    #[test]
    fn every_destructive_op_runs_on_the_mutate_lane() {
        let offenders: Vec<&str> = serve_op_routes()
            .iter()
            .filter(|r| r.destructive && r.lane != Lane::Mutate)
            .map(|r| r.op)
            .collect();
        assert_eq!(
            offenders,
            Vec::<&str>::new(),
            "a destructive op must never ride the read lane (ordering is the only confirm-gate backstop)"
        );
    }

    #[test]
    fn every_destructive_op_has_a_confirm_would_payload() {
        for r in serve_op_routes().iter().filter(|r| r.destructive) {
            // First submission without confirm must hit the gate.
            let raw = serde_json::json!({"dry_run": true});
            let gate = apply_confirm_gate(r.op, r.destructive, r.planner, &mut raw.clone());
            assert!(
                gate.is_err(),
                "{}: destructive op without confirm must be gated",
                r.op
            );
            // With confirm, the gate passes and strips the confirm key before
            // the planner sees the params (would-payload shapes are covered by
            // per-op dry-run tests).
            let mut raw = serde_json::json!({"dry_run": true, "confirm": true});
            apply_confirm_gate(r.op, r.destructive, r.planner, &mut raw)
                .expect("confirm gate must pass with confirm:true");
            assert!(
                raw.get("confirm").is_none(),
                "{}: confirm key must be stripped before params parsing",
                r.op
            );
        }
    }

    #[test]
    fn serve_reconnect_attempts_match_documented_contract() {
        assert_eq!(
            SERVE_MAX_RECONNECT_ATTEMPTS, 5,
            "docs/cli-contract.md promises reconnects 'up to 5 consecutive attempts'"
        );
    }

    #[tokio::test]
    async fn handle_stream_failure_gives_up_after_five_consecutive_attempts() {
        let mut failures = 0u32;
        for attempt in 0..5u32 {
            let result = handle_stream_failure(
                "acct",
                TeleError::Other("boom".into()),
                &mut failures,
                StreamFailureCtx::before_connect(Some(std::time::Instant::now()), None),
                SERVE_MAX_RECONNECT_ATTEMPTS,
            )
            .await;
            assert!(
                result.is_ok(),
                "failure {} within the 5-attempt cap must reconnect",
                attempt + 1
            );
        }
        assert_eq!(failures, 5);
        let result = handle_stream_failure(
            "acct",
            TeleError::Other("boom".into()),
            &mut failures,
            StreamFailureCtx::before_connect(Some(std::time::Instant::now()), None),
            SERVE_MAX_RECONNECT_ATTEMPTS,
        )
        .await
        .expect_err("6th consecutive failure must give up");
        assert!(
            result.message().contains("giving up"),
            "give-up error must say so: {}",
            result.message()
        );
    }

    #[tokio::test]
    async fn try_send_with_retry_gives_up_after_deadline_when_receiver_never_drains() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<serde_json::Value>(1);
        tx.send(serde_json::json!({"filler": 0})).await.unwrap();
        let value = serde_json::json!({"type": "response", "id": 9});
        let sent = try_send_with_retry(&tx, value.clone(), RESPONSE_RETRY_SLEEP * 3).await;
        assert!(!sent, "saturated channel with no drain must give up");
        assert!(
            tx.try_send(serde_json::json!({"probe": 1})).is_err(),
            "channel must still be full"
        );
        let first = rx.recv().await.expect("original filler stays queued");
        assert_eq!(first["filler"], 0);
        assert!(rx.try_recv().is_err(), "gave-up value must not be enqueued");
    }

    #[tokio::test]
    async fn try_send_with_retry_sends_as_capacity_frees() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<serde_json::Value>(1);
        tx.send(serde_json::json!({"filler": 0})).await.unwrap();
        let drainer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            let first = rx.recv().await.expect("drained filler");
            let second = rx.recv().await.expect("retry value after slot freed");
            (first, second)
        });
        let value = serde_json::json!({"type": "response", "id": 8});
        let sent = try_send_with_retry(&tx, value, RESPONSE_RETRY_BUDGET).await;
        assert!(sent, "must send once a slot frees within the deadline");
        let (first, second) = drainer.await.unwrap();
        assert_eq!(first["filler"], 0);
        assert_eq!(second["id"], 8);
    }

    #[tokio::test]
    async fn try_send_with_retry_returns_false_immediately_when_channel_closed() {
        let (tx, rx) = tokio::sync::mpsc::channel::<serde_json::Value>(1);
        drop(rx);
        let started = std::time::Instant::now();
        let sent =
            try_send_with_retry(&tx, serde_json::json!({"x": 1}), Duration::from_secs(5)).await;
        assert!(!sent);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "closed channel must fail fast, not wait out the deadline"
        );
    }

    #[tokio::test]
    async fn read_lane_falls_back_to_sibling_before_reporting_queue_full() {
        let (read_a, mut rx_a) = tokio::sync::mpsc::channel::<Job>(READ_QUEUE_CAPACITY);
        let (read_b, mut rx_b) = tokio::sync::mpsc::channel::<Job>(READ_QUEUE_CAPACITY);
        let reads = vec![read_a, read_b];
        let mutations = tokio::sync::mpsc::channel::<Job>(4).0;
        let read_counter = std::sync::atomic::AtomicUsize::new(0);
        let pending: DispatcherPending = std::sync::Arc::new(std::sync::Mutex::new(HashMap::new()));
        for id in [0_u64, 1] {
            pending_lock(&pending).insert(
                id,
                PendingEntry {
                    op: "dialog list".to_string(),
                    state: PendingState::Claimed,
                },
            );
        }
        let queued = |id: u64| {
            try_send_to_lane(
                scripted_job(id, 0, None),
                Lane::Read,
                &mutations,
                &reads,
                &read_counter,
                &pending,
            )
        };
        assert!(matches!(queued(0), LaneSend::Queued));
        assert!(matches!(queued(1), LaneSend::Queued));
        for id in [0_u64, 1] {
            assert_eq!(
                pending_lock(&pending).get(&id).map(|entry| entry.state),
                Some(PendingState::Answered),
                "a queued job's guard owns its answer, so the lane hand-off must mark id {id} Answered before returning"
            );
        }
        assert!(
            rx_a.try_recv().is_ok() && rx_b.try_recv().is_ok(),
            "round robin must spread the first two jobs across both workers"
        );
        // Fill worker 0 to capacity directly; the counter now points at
        // worker 0, so the next dispatch deterministically hits a full lane.
        for i in 2..READ_QUEUE_CAPACITY {
            reads[0]
                .try_send(scripted_job(i as u64, 0, None))
                .expect("fill worker 0");
        }
        for i in 0..READ_QUEUE_CAPACITY {
            assert!(
                matches!(queued(1_000 + i as u64), LaneSend::Queued),
                "job {i} must fall back to the idle sibling before QueueFull"
            );
        }
        // Fill both workers to capacity directly; only then may QueueFull appear.
        while reads[0].try_send(scripted_job(8_000, 0, None)).is_ok() {}
        while reads[1].try_send(scripted_job(8_001, 0, None)).is_ok() {}
        assert!(matches!(queued(9_999), LaneSend::QueueFull(_)));
        let mut drained = 0;
        while rx_a.try_recv().is_ok() {
            drained += 1;
        }
        while rx_b.try_recv().is_ok() {
            drained += 1;
        }
        assert_eq!(
            drained,
            2 * READ_QUEUE_CAPACITY,
            "fallback must not drop jobs"
        );
    }

    struct BlockedSink {
        gate: std::sync::Arc<std::sync::Mutex<()>>,
        written: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    }
    impl Write for BlockedSink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let _guard = self.gate.lock().unwrap_or_else(|e| e.into_inner());
            self.written
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            let _guard = self.gate.lock().unwrap_or_else(|e| e.into_inner());
            Ok(())
        }
    }

    #[allow(clippy::type_complexity)]
    fn blocked_sink() -> (
        std::sync::Arc<std::sync::Mutex<()>>,
        std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
        BlockedSink,
    ) {
        let gate = std::sync::Arc::new(std::sync::Mutex::new(()));
        let written = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = BlockedSink {
            gate: std::sync::Arc::clone(&gate),
            written: std::sync::Arc::clone(&written),
        };
        (gate, written, sink)
    }

    const STALL_TEST_BUDGET: Duration = Duration::from_millis(300);

    /// Fill the writer's handoff channel until the stalled stdout forces a
    /// drop; returns the index of the first dropped row.
    async fn fill_until_first_drop(writer: &JsonlWriter) -> u32 {
        for i in 0..64u32 {
            if matches!(
                writer
                    .emit(&serde_json::json!({"n": i}))
                    .await
                    .expect("pre-stall emits must not error"),
                EmitOutcome::Dropped
            ) {
                return i;
            }
        }
        panic!("emit never dropped against a permanently stalled stdout");
    }

    #[tokio::test]
    async fn emit_returns_within_budget_and_counts_drop_when_writer_writeln_blocks() {
        let (gate, _written, sink) = blocked_sink();
        let _held = gate.lock().unwrap();
        let writer = spawn_writer(move || sink, 4, STALL_TEST_BUDGET);
        let first_drop = fill_until_first_drop(&writer).await;
        let started = std::time::Instant::now();
        let outcome = writer
            .emit(&serde_json::json!({"stalled": true}))
            .await
            .expect("a stalled stdout drops the row instead of erroring");
        let elapsed = started.elapsed();
        assert!(
            matches!(outcome, EmitOutcome::Dropped),
            "stalled emit must be a drop"
        );
        assert!(
            elapsed >= STALL_TEST_BUDGET.saturating_sub(Duration::from_millis(100)),
            "emit must actually wait out the budget before dropping, took {elapsed:?}"
        );
        assert!(
            elapsed <= STALL_TEST_BUDGET + Duration::from_millis(500),
            "emit must return within the write stall budget, took {elapsed:?}"
        );
        assert_eq!(
            writer.take_dropped(),
            2,
            "the drop after fill-until-drop {first_drop} must be counted"
        );
        drop(_held);
        let _ = writer
            .finish(tokio::time::Instant::now() + SERVE_FLUSH_BUDGET)
            .await;
    }

    #[tokio::test]
    async fn emit_after_a_stall_still_writes_its_own_line() {
        let (gate, written, sink) = blocked_sink();
        let _held = gate.lock().unwrap();
        let writer = spawn_writer(move || sink, 4, STALL_TEST_BUDGET);
        fill_until_first_drop(&writer).await;
        writer
            .emit(&serde_json::json!({"stalled": true}))
            .await
            .expect("stalled row drops");
        drop(_held);
        writer
            .emit(&serde_json::json!({"recovered": true}))
            .await
            .expect("a later emit after recovery still queues");
        let _ = writer
            .finish(tokio::time::Instant::now() + SERVE_FLUSH_BUDGET)
            .await;
        let out = String::from_utf8(written.lock().unwrap().clone()).unwrap();
        assert!(
            out.contains("recovered"),
            "recovered row must reach stdout: {out}"
        );
        assert!(
            !out.contains("stalled"),
            "the dropped row must never reach stdout: {out}"
        );
        assert!(
            out.lines().count() >= 2,
            "queued rows keep flowing after a drop: {out}"
        );
    }

    #[tokio::test]
    async fn read_lane_reports_queue_full_when_primary_full_and_sibling_closed() {
        let (primary, _primary_rx) = tokio::sync::mpsc::channel::<Job>(READ_QUEUE_CAPACITY);
        let (sibling, sibling_rx) = tokio::sync::mpsc::channel::<Job>(READ_QUEUE_CAPACITY);
        drop(sibling_rx);
        let reads = vec![primary, sibling];
        let mutations = tokio::sync::mpsc::channel::<Job>(4).0;
        let read_counter = std::sync::atomic::AtomicUsize::new(0);
        let pending: DispatcherPending = std::sync::Arc::new(std::sync::Mutex::new(HashMap::new()));
        while reads[0].try_send(scripted_job(1, 0, None)).is_ok() {}
        match try_send_to_lane(
            scripted_job(44, 0, None),
            Lane::Read,
            &mutations,
            &reads,
            &read_counter,
            &pending,
        ) {
            LaneSend::QueueFull(job) => {
                assert_eq!(job.id, 44, "the returned job must be the rejected one");
            }
            _ => panic!(
                "a full primary with a closed sibling must answer QueueFull (retryable), not Closed"
            ),
        }
    }

    #[tokio::test]
    async fn drain_aborted_inflight_job_sweeps_its_stream_down_envelope_to_the_writer() {
        let (_gate, written, sink) = blocked_sink();
        let writer = spawn_writer(move || sink, SERVE_OUTPUT_CAPACITY, STALL_TEST_BUDGET);
        let (mutation_tx, mutation_rx) = tokio::sync::mpsc::channel::<Job>(4);
        let (response_tx, mut response_rx) =
            tokio::sync::mpsc::channel::<serde_json::Value>(RESPONSE_CAPACITY);
        let worker = tokio::spawn(job_worker(mutation_rx, response_tx.clone()));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let job = Job {
            id: 31,
            op: "msg send",
            timeout: None,
            future: Box::pin(async move {
                let _ = started_tx.send(());
                std::future::pending::<Result<serde_json::Value, serde_json::Value>>().await
            }),
            guard: JobCompletionGuard {
                id: 31,
                op: "msg send",
                responses: response_tx.clone(),
                completed: false,
                executed: false,
                retry_unsafe: false,
                started: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
        };
        mutation_tx.send(job).await.unwrap();
        drop(mutation_tx);
        started_rx
            .await
            .expect("worker must start the pending job before the drain aborts it");
        drop(response_tx);
        let mut workers = vec![worker];
        drain_and_flush_until(
            &mut workers,
            &writer,
            &mut response_rx,
            tokio::time::Instant::now() + Duration::from_millis(600),
        )
        .await
        .expect("drain must finish inside its budget");
        assert!(workers.is_empty(), "drain must abort every worker");
        let _ = writer
            .finish(tokio::time::Instant::now() + SERVE_FLUSH_BUDGET)
            .await;
        let out = String::from_utf8(written.lock().unwrap().clone()).unwrap();
        let envelopes: Vec<serde_json::Value> = out
            .lines()
            .map(|line| serde_json::from_str(line).expect("writer emits json lines"))
            .collect();
        assert!(
            envelopes
                .iter()
                .any(|v| v["id"] == 31 && v["ok"] == false && v["error"]["type"] == "StreamDown"),
            "aborted in-flight job must answer StreamDown, got: {out}"
        );
    }

    #[tokio::test]
    async fn drain_deadline_bounds_a_stalled_writer_without_hanging() {
        let (gate, _written, sink) = blocked_sink();
        let _held = gate.lock().unwrap();
        let writer = spawn_writer(move || sink, 4, STALL_TEST_BUDGET);
        fill_until_first_drop(&writer).await;
        assert!(
            writer.take_dropped() >= 1,
            "the pre-drain fill must leave drops behind"
        );
        let (response_tx, mut response_rx) =
            tokio::sync::mpsc::channel::<serde_json::Value>(RESPONSE_CAPACITY);
        response_tx
            .send(serde_json::json!({"type": "response", "id": 5, "ok": true}))
            .await
            .unwrap();
        let mut workers = Vec::new();
        let budget = Duration::from_millis(300);
        let started = std::time::Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            drain_and_flush_until(
                &mut workers,
                &writer,
                &mut response_rx,
                tokio::time::Instant::now() + budget,
            ),
        )
        .await
        .expect("drain must not hang on a stalled writer");
        assert!(result.is_ok());
        assert!(
            started.elapsed() < budget + Duration::from_secs(1),
            "drain overran its budget: {:?}",
            started.elapsed()
        );
        assert!(
            writer.take_dropped() >= 1,
            "a response dropped at the drain deadline must be counted"
        );
        drop(_held);
        let _ = writer
            .finish(tokio::time::Instant::now() + SERVE_FLUSH_BUDGET)
            .await;
    }

    struct DiskFullSink;

    impl std::io::Write for DiskFullSink {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("disk full"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn finish_reports_a_writer_failure_so_eof_cannot_exit_zero() {
        let writer = spawn_writer(|| DiskFullSink, 4, STALL_TEST_BUDGET);
        writer
            .emit(&serde_json::json!({"type": "response", "id": 1}))
            .await
            .expect("the row queues before the writer thread fails");
        let err = writer
            .finish(tokio::time::Instant::now() + SERVE_FLUSH_BUDGET)
            .await
            .expect("a final-flush write failure must be reported");
        assert!(!err.is_broken_pipe(), "err: {err:?}");
        assert!(
            err.message().contains("disk full"),
            "error must carry the writer failure: {}",
            err.message()
        );
    }

    #[tokio::test]
    async fn dropping_the_writer_tears_down_a_stalled_sink_without_blocking() {
        let (gate, _written, sink) = blocked_sink();
        let _held = gate.lock().unwrap();
        let writer = spawn_writer(move || sink, 4, STALL_TEST_BUDGET);
        fill_until_first_drop(&writer).await;
        let started = std::time::Instant::now();
        drop(writer);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "drop must not join a stalled writer inline: {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn drop_reports_writer_diagnostics_so_teardown_without_finish_is_not_silent() {
        let writer = spawn_writer(|| DiskFullSink, 4, STALL_TEST_BUDGET);
        let error_slot = std::sync::Arc::clone(&writer.error);
        let dropped_slot = std::sync::Arc::clone(&writer.dropped);
        writer
            .emit(&serde_json::json!({"type": "response", "id": 1}))
            .await
            .expect("the row queues before the writer thread fails");
        writer.add_dropped(1);
        drop(writer);
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let error_taken = error_slot
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_none();
                let dropped_taken = *dropped_slot.lock().unwrap_or_else(|e| e.into_inner()) == 0;
                if error_taken && dropped_taken {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("drop must join the writer and report its diagnostics");
    }

    #[tokio::test]
    async fn eof_sweeps_the_queued_and_the_orphaned_claimed_id_after_a_real_dispatcher_wait() {
        let (_gate, written, sink) = blocked_sink();
        let writer = spawn_writer(move || sink, SERVE_OUTPUT_CAPACITY, STALL_TEST_BUDGET);
        let (dispatch_tx, mut dispatch_rx) =
            tokio::sync::mpsc::channel::<(u64, String, serde_json::Value)>(8);
        let pending: DispatcherPending = std::sync::Arc::new(std::sync::Mutex::new(HashMap::new()));
        let spawn_pending = std::sync::Arc::clone(&pending);
        let (busy_tx, busy_rx) = tokio::sync::oneshot::channel();
        let busy_tx = std::sync::Mutex::new(Some(busy_tx));
        let mut dispatcher = tokio::spawn(async move {
            while let Some((id, _op, _params)) = dispatch_rx.recv().await {
                mark_claimed(&spawn_pending, id);
                if id == 1 {
                    if let Some(tx) = busy_tx.lock().unwrap_or_else(|e| e.into_inner()).take() {
                        let _ = tx.send(());
                    }
                    std::future::pending::<()>().await;
                }
            }
        });
        pending_lock(&pending).insert(
            1,
            PendingEntry {
                op: "ping".to_string(),
                state: PendingState::Queued,
            },
        );
        dispatch_tx
            .send((1, "ping".to_string(), serde_json::json!({})))
            .await
            .unwrap();
        busy_rx
            .await
            .expect("dispatcher must claim the first request");
        pending_lock(&pending).insert(
            2,
            PendingEntry {
                op: "msg send".to_string(),
                state: PendingState::Queued,
            },
        );
        dispatch_tx
            .send((
                2,
                "msg send".to_string(),
                serde_json::json!({"chat": "@x", "text": "hi"}),
            ))
            .await
            .unwrap();
        drop(dispatch_tx);

        let started = std::time::Instant::now();
        let deadline = tokio::time::Instant::now() + SWEEP_RESERVE + Duration::from_millis(150);
        tokio::time::timeout(
            Duration::from_secs(5),
            shutdown_dispatcher(&mut dispatcher, &writer, &pending, deadline),
        )
        .await
        .expect("the EOF sweep must not hang on a blocked dispatcher");
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(140),
            "the dispatcher wait must actually run before the sweep, took {elapsed:?}"
        );
        let _ = writer
            .finish(tokio::time::Instant::now() + SERVE_FLUSH_BUDGET)
            .await;
        let out = String::from_utf8(written.lock().unwrap().clone()).unwrap();
        let envelopes: Vec<serde_json::Value> = out
            .lines()
            .map(|line| serde_json::from_str(line).expect("writer emits json lines"))
            .collect();
        for id in [1_u64, 2] {
            assert_eq!(
                envelopes
                    .iter()
                    .filter(|v| v["id"] == id && v["error"]["type"] == "StreamDown")
                    .count(),
                1,
                "request {id} must answer StreamDown exactly once at EOF, got: {out}"
            );
        }
    }

    #[tokio::test]
    async fn enqueue_dispatch_registers_before_handoff_and_clears_rejected_ids() {
        let pending: DispatcherPending = std::sync::Arc::new(std::sync::Mutex::new(HashMap::new()));
        let (dispatch_tx, mut dispatch_rx) =
            tokio::sync::mpsc::channel::<(u64, String, serde_json::Value)>(1);
        assert_eq!(
            enqueue_dispatch(&pending, &dispatch_tx, 1, "ping", serde_json::json!({})),
            DispatchEnqueue::Queued
        );
        assert_eq!(
            pending_lock(&pending).get(&1).map(|entry| entry.state),
            Some(PendingState::Queued),
            "a handed-off id must be registered before the dispatcher can claim it"
        );
        assert_eq!(
            enqueue_dispatch(&pending, &dispatch_tx, 2, "ping", serde_json::json!({})),
            DispatchEnqueue::Full
        );
        assert!(
            !pending_lock(&pending).contains_key(&2),
            "a rejected id must not be left for the EOF sweep"
        );
        let _ = dispatch_rx.recv().await;
        let (closed_tx, closed_rx) =
            tokio::sync::mpsc::channel::<(u64, String, serde_json::Value)>(1);
        drop(closed_rx);
        assert_eq!(
            enqueue_dispatch(&pending, &closed_tx, 3, "ping", serde_json::json!({})),
            DispatchEnqueue::Closed
        );
        assert!(
            !pending_lock(&pending).contains_key(&3),
            "a closed dispatch queue must not leave the id behind"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn phase_two_recomputes_the_emit_window_after_a_late_response() {
        let (gate, _written, sink) = blocked_sink();
        let _held = gate.lock().unwrap();
        let writer = spawn_writer(move || sink, 4, STALL_TEST_BUDGET);
        fill_until_first_drop(&writer).await;
        let (response_tx, mut response_rx) =
            tokio::sync::mpsc::channel::<serde_json::Value>(RESPONSE_CAPACITY);
        let sender = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            response_tx
                .send(serde_json::json!({"type": "response", "id": 7, "ok": true}))
                .await
                .expect("receiver stays open until the drain ends");
            std::future::pending::<()>().await;
        });
        let started = tokio::time::Instant::now();
        let deadline = started + Duration::from_millis(200);
        let mut workers = Vec::new();
        drain_and_flush_until(&mut workers, &writer, &mut response_rx, deadline)
            .await
            .expect("a stalled writer is a drop, not a drain error");
        let elapsed = started.elapsed();
        assert!(
            elapsed <= Duration::from_millis(260),
            "a response arriving with 50ms left must get a 50ms window, not the 200ms measured at loop entry: {elapsed:?}"
        );
        sender.abort();
        drop(_held);
        tokio::time::resume();
        let _ = writer
            .finish(tokio::time::Instant::now() + SERVE_FLUSH_BUDGET)
            .await;
    }

    #[tokio::test]
    async fn eof_deadline_bounds_dispatcher_wait_drain_and_finish_together() {
        let (gate, _written, sink) = blocked_sink();
        let _held = gate.lock().unwrap();
        let writer = spawn_writer(move || sink, 4, STALL_TEST_BUDGET);
        fill_until_first_drop(&writer).await;
        let (_dispatch_tx, mut dispatch_rx) =
            tokio::sync::mpsc::channel::<(u64, String, serde_json::Value)>(8);
        let pending: DispatcherPending = std::sync::Arc::new(std::sync::Mutex::new(HashMap::new()));
        let mut dispatcher =
            tokio::spawn(async move { while dispatch_rx.recv().await.is_some() {} });
        pending_lock(&pending).insert(
            1,
            PendingEntry {
                op: "ping".to_string(),
                state: PendingState::Queued,
            },
        );
        let (_response_tx, mut response_rx) =
            tokio::sync::mpsc::channel::<serde_json::Value>(RESPONSE_CAPACITY);
        let mut workers = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(700);
        let started = std::time::Instant::now();
        tokio::time::timeout(Duration::from_secs(5), async {
            shutdown_dispatcher(&mut dispatcher, &writer, &pending, deadline).await;
            drain_and_flush_until(&mut workers, &writer, &mut response_rx, deadline)
                .await
                .expect("drain tolerates a stalled writer");
            let _ = writer.finish(deadline).await;
        })
        .await
        .expect("dispatcher wait, drain and finish must share one deadline");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the EOF path must finish on its 700ms deadline, took {:?}",
            started.elapsed()
        );
        drop(_held);
    }

    #[tokio::test]
    async fn dispatch_ping_reply_survives_saturated_response_channel() {
        let pool = ServePool {
            shares: std::sync::RwLock::new(HashMap::new()),
            resync: HashMap::new(),
        };
        let mutations = tokio::sync::mpsc::channel::<Job>(4).0;
        let reads: Vec<tokio::sync::mpsc::Sender<Job>> = Vec::new();
        let read_counter = std::sync::atomic::AtomicUsize::new(0);
        let pending: DispatcherPending = std::sync::Arc::new(std::sync::Mutex::new(HashMap::new()));
        let (response_tx, mut response_rx) =
            tokio::sync::mpsc::channel::<serde_json::Value>(RESPONSE_CAPACITY);
        for i in 0..RESPONSE_CAPACITY {
            response_tx
                .send(serde_json::json!({"filler": i}))
                .await
                .unwrap();
        }
        let drainer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            while response_rx.try_recv().is_ok() {}
            response_rx.recv().await
        });
        let started = std::time::Instant::now();
        dispatch_action(
            &pool,
            &[],
            &mutations,
            &reads,
            &read_counter,
            &response_tx,
            &pending,
            9,
            "ping",
            serde_json::json!({}),
        )
        .await
        .expect("ping dispatch must succeed");
        let reply = tokio::time::timeout(Duration::from_secs(3), drainer)
            .await
            .expect("ping reply must land well within the retry budget")
            .expect("drainer task joined")
            .expect("ping reply present");
        assert!(started.elapsed() >= Duration::from_millis(25));
        assert_eq!(reply["id"], 9);
        assert_eq!(reply["data"]["pong"], true);
    }

    #[tokio::test]
    async fn eof_caps_the_dispatcher_wait_so_computed_worker_replies_still_reach_stdout() {
        let (_gate, written, sink) = blocked_sink();
        let writer = spawn_writer(move || sink, SERVE_OUTPUT_CAPACITY, STALL_TEST_BUDGET);
        let (dispatch_tx, mut dispatch_rx) =
            tokio::sync::mpsc::channel::<(u64, String, serde_json::Value)>(8);
        let mut dispatcher =
            tokio::spawn(async move { while dispatch_rx.recv().await.is_some() {} });
        let pending: DispatcherPending = std::sync::Arc::new(std::sync::Mutex::new(HashMap::new()));
        pending_lock(&pending).insert(
            30,
            PendingEntry {
                op: "msg send".to_string(),
                state: PendingState::Queued,
            },
        );

        let (response_tx, mut response_rx) =
            tokio::sync::mpsc::channel::<serde_json::Value>(RESPONSE_CAPACITY);
        for i in 0..RESPONSE_CAPACITY {
            response_tx
                .send(serde_json::json!({"type": "response", "id": 1000 + i, "ok": true}))
                .await
                .unwrap();
        }
        let (mutation_tx, mutation_rx) = tokio::sync::mpsc::channel::<Job>(4);
        let worker = tokio::spawn(job_worker(mutation_rx, response_tx.clone()));
        let (computed_tx, computed_rx) = tokio::sync::oneshot::channel();
        mutation_tx
            .send(Job {
                id: 900,
                op: "msg send",
                timeout: None,
                future: Box::pin(async move {
                    let _ = computed_tx.send(());
                    Ok(serde_json::json!({"sent": true}))
                }),
                guard: JobCompletionGuard {
                    id: 900,
                    op: "msg send",
                    responses: response_tx.clone(),
                    completed: false,
                    executed: false,
                    retry_unsafe: false,
                    started: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                },
            })
            .await
            .unwrap();
        drop(mutation_tx);
        drop(response_tx);
        computed_rx
            .await
            .expect("the worker must compute its reply before EOF");

        let expected_wait_cap = DISPATCH_WAIT_CAP;
        let deadline = tokio::time::Instant::now() + SERVE_FLUSH_BUDGET;
        let started = std::time::Instant::now();
        shutdown_dispatcher(&mut dispatcher, &writer, &pending, deadline).await;
        let wait = started.elapsed();
        assert!(
            wait < expected_wait_cap + Duration::from_millis(700),
            "the dispatcher wait must be capped at {expected_wait_cap:?}, took {wait:?}"
        );
        let mut workers = vec![worker];
        drain_and_flush_until(&mut workers, &writer, &mut response_rx, deadline)
            .await
            .expect("drain tolerates a healthy writer");
        assert!(
            started.elapsed() < SERVE_FLUSH_BUDGET,
            "EOF must exit inside the shared deadline, took {:?}",
            started.elapsed()
        );
        drop(dispatch_tx);
        let _ = writer
            .finish(tokio::time::Instant::now() + SERVE_FLUSH_BUDGET)
            .await;
        let out = String::from_utf8(written.lock().unwrap().clone()).unwrap();
        let envelopes: Vec<serde_json::Value> = out
            .lines()
            .map(|line| serde_json::from_str(line).expect("writer emits json lines"))
            .collect();
        assert_eq!(
            envelopes
                .iter()
                .filter(|v| v["id"] == 30 && v["error"]["type"] == "StreamDown")
                .count(),
            1,
            "the unclaimed id must be swept exactly once, got: {out}"
        );
        assert!(
            envelopes
                .iter()
                .any(|v| v["id"] == 900 && v["ok"] == true),
            "a reply computed by a worker blocked on the full response channel must reach stdout, got: {out}"
        );
        let filler_ok = envelopes
            .iter()
            .filter(|v| v["ok"] == true)
            .filter_map(|v| v["id"].as_u64())
            .filter(|id| (1000..1000 + RESPONSE_CAPACITY as u64).contains(id))
            .count();
        assert_eq!(
            filler_ok, RESPONSE_CAPACITY,
            "every already-computed reply must be flushed, got: {out}"
        );
    }

    async fn offline_shares(tag: &str) -> ServeShares {
        let dir = std::env::temp_dir().join(format!(
            "telecli-serve-{tag}-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let session = std::sync::Arc::new(
            grammers_client::session::storages::SqliteSession::open(dir.join("s.session"))
                .await
                .unwrap(),
        );
        let pool = grammers_client::SenderPool::with_configuration(
            std::sync::Arc::clone(&session),
            1,
            grammers_client::sender::ConnectionParams::default(),
        );
        let client = grammers_client::Client::with_configuration(
            pool.handle,
            grammers_client::client::ClientConfiguration::default(),
        );
        ServeShares {
            client,
            session,
            rate_limiter: crate::rate_limiter::RateLimiter::unlimited(),
            _session_lock: None,
            account: "test-acct".to_string(),
        }
    }

    #[tokio::test]
    async fn dispatch_action_marks_a_routed_job_answered_at_the_lane_handoff() {
        let pool = ServePool {
            shares: std::sync::RwLock::new(HashMap::new()),
            resync: HashMap::new(),
        };
        pool.publish("acct", offline_shares("handoff").await);
        let (mutations, mut mutation_rx) = tokio::sync::mpsc::channel::<Job>(4);
        let reads: Vec<tokio::sync::mpsc::Sender<Job>> = Vec::new();
        let read_counter = std::sync::atomic::AtomicUsize::new(0);
        let (response_tx, mut response_rx) =
            tokio::sync::mpsc::channel::<serde_json::Value>(RESPONSE_CAPACITY);
        let pending: DispatcherPending = std::sync::Arc::new(std::sync::Mutex::new(HashMap::new()));
        pending_lock(&pending).insert(
            7,
            PendingEntry {
                op: "msg send".to_string(),
                state: PendingState::Queued,
            },
        );
        dispatch_action(
            &pool,
            &["acct".to_string()],
            &mutations,
            &reads,
            &read_counter,
            &response_tx,
            &pending,
            7,
            "msg send",
            serde_json::json!({"chat": "@x", "text": "hi"}),
        )
        .await
        .expect("a routed op must queue into its lane");
        assert_eq!(
            pending_lock(&pending).get(&7).map(|entry| entry.state),
            Some(PendingState::Answered),
            "a queued job's guard owns its answer, so the hand-off must mark the id Answered"
        );
        let mut job = mutation_rx
            .recv()
            .await
            .expect("the routed job must be queued in the mutate lane");
        assert_eq!(job.id, 7);
        job.guard.completed = true;
        drop(job);
        assert!(
            response_rx.try_recv().is_err(),
            "the lane hand-off must not answer inline"
        );
    }

    #[tokio::test]
    async fn eof_sweep_skips_an_answered_dispatch_and_answers_an_unclaimed_id_once() {
        let (_gate, written, sink) = blocked_sink();
        let writer = spawn_writer(move || sink, SERVE_OUTPUT_CAPACITY, STALL_TEST_BUDGET);
        let pool = ServePool {
            shares: std::sync::RwLock::new(HashMap::new()),
            resync: HashMap::new(),
        };
        pool.publish("acct", offline_shares("sweep").await);
        let (mutations, _mutation_rx) = tokio::sync::mpsc::channel::<Job>(4);
        let reads: Vec<tokio::sync::mpsc::Sender<Job>> = Vec::new();
        let read_counter = std::sync::atomic::AtomicUsize::new(0);
        let (response_tx, _response_rx) =
            tokio::sync::mpsc::channel::<serde_json::Value>(RESPONSE_CAPACITY);
        let pending: DispatcherPending = std::sync::Arc::new(std::sync::Mutex::new(HashMap::new()));
        pending_lock(&pending).insert(
            8,
            PendingEntry {
                op: "msg send".to_string(),
                state: PendingState::Queued,
            },
        );
        dispatch_action(
            &pool,
            &["acct".to_string()],
            &mutations,
            &reads,
            &read_counter,
            &response_tx,
            &pending,
            8,
            "msg send",
            serde_json::json!({"chat": "@x", "text": "hi"}),
        )
        .await
        .expect("a routed op must queue into its lane");
        pending_lock(&pending).insert(
            9,
            PendingEntry {
                op: "dialog list".to_string(),
                state: PendingState::Queued,
            },
        );
        let (dispatch_tx, mut dispatch_rx) =
            tokio::sync::mpsc::channel::<(u64, String, serde_json::Value)>(4);
        let mut dispatcher =
            tokio::spawn(async move { while dispatch_rx.recv().await.is_some() {} });
        let deadline = tokio::time::Instant::now() + SWEEP_RESERVE;
        shutdown_dispatcher(&mut dispatcher, &writer, &pending, deadline).await;
        drop(dispatch_tx);
        let _ = writer
            .finish(tokio::time::Instant::now() + SERVE_FLUSH_BUDGET)
            .await;
        let out = String::from_utf8(written.lock().unwrap().clone()).unwrap();
        let envelopes: Vec<serde_json::Value> = out
            .lines()
            .map(|line| serde_json::from_str(line).expect("writer emits json lines"))
            .collect();
        assert!(
            !envelopes.iter().any(|v| v["id"] == 8),
            "an id answered by the lane hand-off must not be swept into a second answer, got: {out}"
        );
        assert_eq!(
            envelopes
                .iter()
                .filter(|v| v["id"] == 9 && v["error"]["type"] == "StreamDown")
                .count(),
            1,
            "the unclaimed id must still be answered exactly once, got: {out}"
        );
    }
}
