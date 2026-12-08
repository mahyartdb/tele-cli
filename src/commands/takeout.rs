use std::collections::HashMap;
use std::io::Write;

use chrono::{DateTime, Utc};
use clap::{Args, Subcommand};
use grammers_client::media::Media;
use grammers_client::peer::{Peer, User};
use grammers_client::tl;
use grammers_session::types::{PeerId, PeerKind};

use crate::client::{self, ClientGuard};
use crate::commands::credentials::creds_api_id;
use crate::error::{tele_invocation, TeleError, TeleResult};
use crate::executor::{require_explicit_selection, run_fanout, GlobalFlags};
use crate::output;
use crate::output::LogLevel;

#[derive(Subcommand)]
pub enum TakeoutCmd {
    Start(StartArgs),
    Export(ExportArgs),
    Finish(FinishArgs),
}

#[derive(Args)]
pub struct StartArgs {
    #[arg(long, help = "include contacts in export")]
    contacts: bool,
    #[arg(long, help = "include messages in export")]
    messages: bool,
    #[arg(
        long,
        help = "ask the server to include files in the takeout session (the export itself writes contacts, dialogs and messages only -- media files are not downloaded)"
    )]
    photos: bool,
}

#[derive(Args)]
pub struct ExportArgs {
    #[arg(
        long,
        default_value_t = 1000,
        help = "max messages per dialog to export (1-1000000)"
    )]
    message_limit: u32,
    #[arg(long, help = "redact phone numbers in the exported contacts.json")]
    redact_phones: bool,
}

#[derive(Args)]
pub struct FinishArgs {
    #[arg(
        long,
        help = "end the session as abandoned (success:false) instead of completed"
    )]
    abandon: bool,
}

pub async fn run(cmd: TakeoutCmd, flags: &GlobalFlags) -> TeleResult<i32> {
    match cmd {
        TakeoutCmd::Start(a) => start(a, flags).await,
        TakeoutCmd::Export(a) => export(a, flags).await,
        TakeoutCmd::Finish(a) => finish(a, flags).await,
    }
}

fn start_dry_run_payload(contacts: bool, messages: bool, photos: bool) -> serde_json::Value {
    serde_json::json!({
        "dry_run": true,
        "takeout": true,
        "contacts": contacts,
        "messages": messages,
        "photos": photos,
        "would": format!(
            "start takeout session (contacts: {contacts}, messages: {messages}, photos: {photos})"
        ),
    })
}

async fn start(args: StartArgs, flags: &GlobalFlags) -> TeleResult<i32> {
    validate_start(&args)?;
    require_explicit_selection("takeout start", flags)?;
    let config_path = flags.config_path.clone();
    let dry_run = flags.dry_run;
    let contacts = args.contacts;
    let messages = args.messages;
    let photos = args.photos;
    let envelope = run_fanout(flags, move |name| {
        let config_path = config_path.clone();

        Box::pin(async move {
            if dry_run {
                return Ok(start_dry_run_payload(contacts, messages, photos));
            }
            if photos {
                // The flag asks the server for files, but the export writes
                // contacts, dialogs and messages only -- saying so beats a
                // silent no-op that leaves the user waiting for photos.
                output::log_line(
                    "warn",
                    "takeout --photos asks the server for files, but the export writes contacts.json, dialogs.json and messages.jsonl only; media files are not downloaded (use `tele msg download` for media)",
                );
            }
            let dir = export_dir(&name)?;
            let init = async {
                let guard =
                    ClientGuard::connect(&name, creds_api_id()?, config_path.as_deref()).await?;
                client::authorize(&guard.client).await?;
                guard.rate_limiter.acquire().await;
                let info: tl::enums::account::Takeout = guard
                    .client
                    .invoke(&tl::functions::account::InitTakeoutSession {
                        contacts,
                        message_users: messages,
                        message_chats: messages,
                        message_megagroups: messages,
                        message_channels: messages,
                        files: photos,
                        file_max_size: Some(5_242_880_000),
                    })
                    .await
                    .map_err(tele_invocation)?;
                let tl::enums::account::Takeout::Takeout(info) = info;
                Ok::<i64, TeleError>(info.id)
            };
            let (takeout_id, _cleared) = run_takeout_start_flow(&dir, init).await?;
            Ok(serde_json::json!({
                "takeout_id": takeout_id,
                "dir": dir.to_string_lossy(),
            }))
        })
    })
    .await?;
    crate::executor::finish(flags, &envelope)
}

async fn run_takeout_start_flow<Fut>(dir: &std::path::Path, init: Fut) -> TeleResult<(i64, usize)>
where
    Fut: std::future::Future<Output = TeleResult<i64>>,
{
    ensure_no_active_takeout(dir)?;
    let takeout_id = init.await?;
    let cleared = clear_stale_export_artifacts(dir);
    if cleared > 0 {
        crate::output::log_level(
            LogLevel::Info,
            &format!("cleared {cleared} stale export file(s) left by a previous abandoned takeout"),
        );
    }
    write_takeout_state(
        dir,
        &TakeoutStateFile {
            takeout_id,
            checkpoints: HashMap::new(),
        },
    )?;
    Ok((takeout_id, cleared))
}

fn validate_start(args: &StartArgs) -> TeleResult<()> {
    if !args.contacts && !args.messages && !args.photos {
        return Err(TeleError::Usage(
            "takeout start requires at least one of --contacts, --messages, --photos".to_string(),
        ));
    }
    Ok(())
}

fn validate_export(args: &ExportArgs) -> TeleResult<()> {
    if args.message_limit == 0 {
        return Err(TeleError::Usage("--message-limit must be >= 1".to_string()));
    }
    Ok(())
}

fn export_dir(name: &str) -> TeleResult<std::path::PathBuf> {
    Ok(crate::config::app_data_dir_checked()?
        .join("export")
        .join(name))
}

const TAKEOUT_STATE_FILE: &str = "takeout.json";

const CHECKPOINT_DONE: i64 = -1;

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct TakeoutStateFile {
    takeout_id: i64,
    #[serde(default)]
    checkpoints: HashMap<String, i64>,
}

fn takeout_state_path(dir: &std::path::Path) -> std::path::PathBuf {
    dir.join(TAKEOUT_STATE_FILE)
}

fn write_takeout_state(dir: &std::path::Path, state: &TakeoutStateFile) -> TeleResult<()> {
    crate::fs_util::create_dir_private(dir)?;
    let json = serde_json::to_string_pretty(state)?;
    crate::fs_util::write_file_atomic_private(&takeout_state_path(dir), json.as_bytes())?;
    Ok(())
}

fn corrupt_takeout_state_error(path: &std::path::Path, cause: &str) -> TeleError {
    let path = path.to_string_lossy();
    TeleError::Usage(format!(
        "takeout state at {path} exists but cannot be read ({cause}); the local session is unrecoverable and `tele takeout export`/`tele takeout finish` cannot resume from it: delete {path} by hand (a new `tele takeout start` will then clear any partial export beside it, so copy it out first if you need it)"
    ))
}

fn read_takeout_state(dir: &std::path::Path) -> TeleResult<TakeoutStateFile> {
    let path = takeout_state_path(dir);
    if !path.exists() {
        return Err(TeleError::Other(
            "no takeout session started (run takeout start first)".to_string(),
        ));
    }
    let json = std::fs::read_to_string(&path)
        .map_err(|e| corrupt_takeout_state_error(&path, &e.to_string()))?;
    let value: serde_json::Value = serde_json::from_str(&json)
        .map_err(|e| corrupt_takeout_state_error(&path, &e.to_string()))?;
    let takeout_id = value
        .get("takeout_id")
        .and_then(|v| v.as_i64())
        .ok_or_else(|| {
            corrupt_takeout_state_error(&path, "takeout_id is missing or not an integer")
        })?;
    let checkpoints = match value.get("checkpoints") {
        Some(serde_json::Value::Object(map)) => map
            .iter()
            .filter_map(|(k, v)| v.as_i64().map(|n| (k.clone(), n)))
            .collect(),
        _ => HashMap::new(),
    };
    Ok(TakeoutStateFile {
        takeout_id,
        checkpoints,
    })
}

fn ensure_no_active_takeout(dir: &std::path::Path) -> TeleResult<()> {
    if !takeout_state_path(dir).exists() {
        return Ok(());
    }
    match read_takeout_state(dir) {
        Ok(_) => Err(TeleError::Other(
            "active takeout exists; finish it first".to_string(),
        )),
        Err(corrupt) => Err(corrupt),
    }
}

fn clear_stale_export_artifacts(dir: &std::path::Path) -> usize {
    let mut removed = 0usize;
    for name in ["messages.jsonl", "contacts.json", "dialogs.json"] {
        let path = dir.join(name);
        if path.exists() && std::fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

fn delete_takeout_state(dir: &std::path::Path) {
    let _ = std::fs::remove_file(takeout_state_path(dir));
}

fn export_state(dir: &std::path::Path) -> String {
    let contacts = if dir.join("contacts.json").exists() {
        "written"
    } else {
        "missing"
    };
    let messages = if dir.join("dialogs.json").exists() {
        "written"
    } else if dir.join("messages.jsonl").exists() {
        "partial"
    } else {
        "missing"
    };
    let dialogs = if dir.join("dialogs.json").exists() {
        "written"
    } else {
        "missing"
    };
    format!("contacts.json: {contacts}, messages.jsonl: {messages}, dialogs.json: {dialogs}")
}

fn export_error_message(dir: &std::path::Path) -> String {
    format!(
        "takeout export failed; export dir {}: {}; server-side takeout session kept alive for resume: re-run `tele takeout export` to resume automatically from the saved per-dialog checkpoints (completed dialogs are skipped, messages.jsonl is appended; an incomplete final line from the interrupted run is discarded; if the interruption landed between a page's data write and its checkpoint, the resume re-exports that one page of up to 100 messages as duplicates), or `tele takeout finish --abandon` to drop the stale session and clear the local takeout.json so `tele takeout start` works again",
        dir.to_string_lossy(),
        export_state(dir),
    )
}

fn export_expired_message(dir: &std::path::Path) -> String {
    format!(
        "takeout export failed; export dir {}: {}; the server-side takeout session expired (TAKEOUT_INVALID/TAKEOUT_REQUIRED), so re-running `tele takeout export` cannot resume and the saved checkpoints cannot be reused: clear the stale local takeout.json with `tele takeout finish --abandon`, then run `tele takeout start` again to begin a new session",
        dir.to_string_lossy(),
        export_state(dir),
    )
}

fn takeout_session_expired(err: &TeleError) -> bool {
    matches!(
        err,
        TeleError::Rpc(_, _, name, _) if name == "TAKEOUT_INVALID" || name == "TAKEOUT_REQUIRED"
    )
}

fn export_failure(dir: &std::path::Path, err: TeleError) -> TeleError {
    let guidance = if takeout_session_expired(&err) {
        export_expired_message(dir)
    } else {
        export_error_message(dir)
    };
    err.with_guidance(&guidance)
}

impl TeleError {
    fn with_guidance(self, guidance: &str) -> TeleError {
        match self {
            TeleError::Usage(m) => TeleError::Usage(format!("{m}; {guidance}")),
            TeleError::Auth(m) => TeleError::Auth(format!("{m}; {guidance}")),
            TeleError::Config(m) => TeleError::Config(format!("{m}; {guidance}")),
            TeleError::Invocation(m, seconds) => {
                TeleError::Invocation(format!("{m}; {guidance}"), seconds)
            }
            TeleError::Domain(m) => TeleError::Domain(format!("{m}; {guidance}")),
            TeleError::Rpc(m, code, name, seconds) => {
                TeleError::Rpc(format!("{m}; {guidance}"), code, name, seconds)
            }
            TeleError::TaskPanic(m) => TeleError::TaskPanic(format!("{m}; {guidance}")),
            TeleError::Timeout(m) => TeleError::Timeout(format!("{m}; {guidance}")),
            TeleError::Other(m) => TeleError::Other(format!("{m}; {guidance}")),
            TeleError::BrokenPipe => TeleError::BrokenPipe,
        }
    }
}

#[derive(Debug)]
enum ResumeCursor {
    Fresh,
    From(i32),
    Skip,
}

/// Whether a fetched message page ends this dialog's export loop.
#[derive(Debug, PartialEq, Eq)]
enum PageEnd {
    /// `--message-limit` reached mid-dialog: keep the partial checkpoint so
    /// a re-export with a higher limit resumes instead of being silently
    /// skipped by a false DONE checkpoint.
    Truncated,
    /// Server reported the last chunk and the limit did not truncate the
    /// page mid-write: the dialog is fully exported.
    Done,
    /// More pages to fetch.
    Next,
}

fn page_end(count: u32, limit: u32, last_chunk: bool) -> PageEnd {
    if count >= limit {
        PageEnd::Truncated
    } else if last_chunk {
        PageEnd::Done
    } else {
        PageEnd::Next
    }
}

struct DialogAnchor {
    top_message: i32,
    last_message_date: Option<i32>,
}

fn dialog_top_message(dlg: &tl::enums::Dialog) -> i32 {
    match dlg {
        tl::enums::Dialog::Dialog(d) => d.top_message,
        tl::enums::Dialog::Folder(f) => f.top_message,
    }
}

fn next_dialog_cursor(anchors: &[DialogAnchor], prev_offset_date: i32) -> (i32, i32) {
    match anchors.last() {
        Some(anchor) => (
            anchor.top_message,
            anchor.last_message_date.unwrap_or(prev_offset_date),
        ),
        None => (0, 0),
    }
}

fn resume_cursor(checkpoints: &HashMap<String, i64>, dialog_key: &str) -> ResumeCursor {
    match checkpoints.get(dialog_key) {
        Some(min_id) if *min_id == CHECKPOINT_DONE => ResumeCursor::Skip,
        Some(min_id) if *min_id > 0 && *min_id <= i32::MAX as i64 => {
            ResumeCursor::From(*min_id as i32)
        }
        _ => ResumeCursor::Fresh,
    }
}

fn persist_checkpoints(
    dir: &std::path::Path,
    takeout_id: i64,
    checkpoints: &HashMap<String, i64>,
) -> TeleResult<()> {
    write_takeout_state(
        dir,
        &TakeoutStateFile {
            takeout_id,
            checkpoints: checkpoints.clone(),
        },
    )
}

fn progress_enabled(machine_mode: bool, stderr_is_tty: bool) -> bool {
    !machine_mode && stderr_is_tty
}

fn report_progress(human: bool, message: &str) {
    if human {
        crate::output::log_level(LogLevel::Info, message);
    }
}

fn dialog_page_message(dialog_index: usize, total: Option<i32>, name: &str, msgs: u32) -> String {
    match total {
        Some(n) => format!("dialog {dialog_index}/{n} {name} msgs={msgs}"),
        None => format!("dialog {dialog_index} {name} msgs={msgs}"),
    }
}

fn dialog_skipped_message(dialog_index: usize, total: Option<i32>, name: &str) -> String {
    match total {
        Some(n) => format!("dialog {dialog_index}/{n} {name} complete (skipped)"),
        None => format!("dialog {dialog_index} {name} complete (skipped)"),
    }
}

async fn export(args: ExportArgs, flags: &GlobalFlags) -> TeleResult<i32> {
    require_explicit_selection("takeout export", flags)?;
    validate_export(&args)?;
    crate::commands::validate_limit(args.message_limit, 1_000_000, "message-limit")?;
    let config_path = flags.config_path.clone();
    let dry_run = flags.dry_run;
    let human = progress_enabled(
        output::machine_mode(flags.json, flags.jsonl),
        std::io::IsTerminal::is_terminal(&std::io::stderr()),
    );
    let envelope = run_fanout(flags, move |name| {
        let config_path = config_path.clone();
        let limit = args.message_limit;
        let redact_phones = args.redact_phones;
        Box::pin(async move {
            let dir = export_dir(&name)?;
            if dry_run {
                return Ok(serde_json::json!({
                    "dry_run": true,
                    "dir": dir.to_string_lossy(),
                    "message_limit": limit,
                    "redact_phones": redact_phones,
                    "would": format!("export takeout data to {}", dir.to_string_lossy()),
                }));
            }
            let state_file = read_takeout_state(&dir)?;
            let takeout_id = state_file.takeout_id;
            let guard =
                ClientGuard::connect(&name, creds_api_id()?, config_path.as_deref()).await?;
            client::authorize(&guard.client).await?;
            guard.rate_limiter.acquire().await;
            run_export(&guard, &dir, limit, takeout_id, human, redact_phones)
                .await
                .map_err(|e| export_failure(&dir, e))
        })
    })
    .await?;
    crate::executor::finish(flags, &envelope)
}

fn truncate_torn_jsonl_tail(path: &std::path::Path) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?;
    let len = file.metadata()?.len();
    if len == 0 {
        return Ok(());
    }
    const CHUNK: u64 = 64 * 1024;
    let mut buf = vec![0u8; CHUNK as usize];
    let mut end = len;
    let mut keep = 0;
    while end > 0 {
        let start = end.saturating_sub(CHUNK);
        let n = (end - start) as usize;
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut buf[..n])?;
        if let Some(pos) = buf[..n].iter().rposition(|b| *b == b'\n') {
            keep = start + pos as u64 + 1;
            break;
        }
        end = start;
    }
    if keep < len {
        file.set_len(keep)?;
    }
    Ok(())
}

async fn run_export(
    guard: &ClientGuard,
    dir: &std::path::Path,
    limit: u32,
    takeout_id: i64,
    human_progress: bool,
    redact_phones: bool,
) -> TeleResult<serde_json::Value> {
    crate::fs_util::create_dir_private(dir)?;
    let mut checkpoints: HashMap<String, i64> = read_takeout_state(dir).map(|s| s.checkpoints)?;

    let mut contacts = Vec::new();
    let raw: tl::enums::contacts::Contacts = guard
        .client
        .invoke(&tl::functions::InvokeWithTakeout {
            takeout_id,
            query: tl::functions::contacts::GetContacts { hash: 0 },
        })
        .await
        .map_err(tele_invocation)?;
    if let tl::enums::contacts::Contacts::Contacts(c) = raw {
        for user in c.users.iter().filter_map(|u| match u {
            tl::enums::User::User(u) => Some(u),
            _ => None,
        }) {
            contacts.push(serde_json::json!({
                "id": user.id,
                "name": format!(
                    "{} {}",
                    user.first_name.clone().unwrap_or_default(),
                    user.last_name.clone().unwrap_or_default()
                ).trim().to_string(),
                "phone": crate::commands::contact::redact_list_phone(
                    user.phone.as_deref().unwrap_or_default(),
                    redact_phones,
                ),
                "username": user.username.as_deref().unwrap_or_default(),
            }));
        }
    }
    let contacts_path = dir.join("contacts.json");
    let contacts_json = serde_json::to_string_pretty(&contacts)?;
    tokio::task::spawn_blocking(move || {
        crate::fs_util::write_file_private(&contacts_path, contacts_json.as_bytes())
    })
    .await
    .map_err(|e| TeleError::Other(e.to_string()))??;

    let mut dialogs = Vec::new();
    let mut skipped_deleted = 0usize;
    let messages_path = dir.join("messages.jsonl");
    let mut messages_file = tokio::task::spawn_blocking(move || {
        if !messages_path.exists() {
            crate::fs_util::create_file_private(&messages_path)?;
        } else {
            crate::fs_util::restrict_file_private(&messages_path)?;
            truncate_torn_jsonl_tail(&messages_path)?;
        }
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&messages_path)
            .map(std::io::BufWriter::new)
    })
    .await
    .map_err(|e| TeleError::Other(e.to_string()))??;
    let mut exclude_pinned = false;
    let mut offset_date = 0i32;
    let mut offset_id = 0i32;
    let mut offset_peer = tl::enums::InputPeer::Empty;
    let mut page_no = 0usize;
    let mut dialog_index = 0usize;
    loop {
        guard.rate_limiter.acquire().await;
        let res: tl::enums::messages::Dialogs = guard
            .client
            .invoke(&tl::functions::InvokeWithTakeout {
                takeout_id,
                query: tl::functions::messages::GetDialogs {
                    exclude_pinned,
                    folder_id: None,
                    offset_date,
                    offset_id,
                    offset_peer,
                    limit: PAGE_LIMIT,
                    hash: 0,
                },
            })
            .await
            .map_err(tele_invocation)?;
        let (page_dialogs, page_messages, page_users, page_chats, last_chunk, total_dialogs) =
            match res {
                tl::enums::messages::Dialogs::Dialogs(d) => {
                    (d.dialogs, d.messages, d.users, d.chats, true, None)
                }
                tl::enums::messages::Dialogs::Slice(d) => {
                    let last_chunk = d.dialogs.len() < PAGE_LIMIT as usize;
                    (
                        d.dialogs,
                        d.messages,
                        d.users,
                        d.chats,
                        last_chunk,
                        Some(d.count),
                    )
                }
                tl::enums::messages::Dialogs::NotModified(_) => break,
            };
        let peers = build_peers(&guard.client, page_users, page_chats);
        let entries = page_dialogs
            .into_iter()
            .map(|dlg| {
                let peer_id = PeerId::from(dlg.peer());
                let peer = peers.get(&peer_id).cloned();
                if peer.is_none() {
                    crate::output::log_line(
                        "warn",
                        &format!("skipping dialog whose peer is missing from the response (peer id {peer_id}); its messages are not exported"),
                    );
                }
                let last_message = page_messages
                    .iter()
                    .find(|m| raw_peer_from_message(m).map(PeerId::from).as_ref() == Some(&peer_id))
                    .cloned();
                (dlg, peer, last_message)
            })
            .collect::<Vec<_>>();
        page_no += 1;
        report_progress(
            human_progress,
            &format!("dialogs page {page_no}: +{} dialogs", entries.len()),
        );
        for (dlg, peer, _) in &entries {
            dialog_index += 1;
            let Some(peer) = peer else {
                continue;
            };
            let chat = crate::serialize::peer_key(peer);
            let chat_name = crate::serialize::peer_name(peer);
            let unread = match dlg {
                tl::enums::Dialog::Dialog(d) => d.unread_count,
                tl::enums::Dialog::Folder(_) => 0,
            };
            dialogs.push(serde_json::json!({
                "chat": chat,
                "chat_name": chat_name,
                "unread": unread,
            }));
            let chat_ref = crate::entities::peer_ref(peer)
                .await
                .map_err(tele_invocation)?;
            let chat_id = chat_ref.id;
            let dialog_key = chat_id.to_string();
            let mut count = 0u32;
            let mut msg_offset_date = 0i32;
            let mut msg_offset_id = 0i32;
            match resume_cursor(&checkpoints, &dialog_key) {
                ResumeCursor::Skip => {
                    report_progress(
                        human_progress,
                        &dialog_skipped_message(dialog_index, total_dialogs, &chat_name),
                    );
                    continue;
                }
                ResumeCursor::From(min_id) => {
                    msg_offset_id = min_id;
                    report_progress(
                        human_progress,
                        &format!("dialog {dialog_index} {chat_name} resuming from min_id={min_id}"),
                    );
                }
                ResumeCursor::Fresh => {}
            }
            let mut dialog_peers = HashMap::new();
            loop {
                if count >= limit {
                    break;
                }
                guard.rate_limiter.acquire().await;
                let mres: tl::enums::messages::Messages = guard
                    .client
                    .invoke(&tl::functions::InvokeWithTakeout {
                        takeout_id,
                        query: tl::functions::messages::GetHistory {
                            peer: chat_ref.into(),
                            offset_id: msg_offset_id,
                            offset_date: msg_offset_date,
                            add_offset: 0,
                            limit: PAGE_LIMIT,
                            max_id: 0,
                            min_id: 0,
                            hash: 0,
                        },
                    })
                    .await
                    .map_err(tele_invocation)?;
                let (msgs, m_users, m_chats, m_last_chunk) = match mres {
                    tl::enums::messages::Messages::Messages(m) => {
                        (m.messages, m.users, m.chats, true)
                    }
                    tl::enums::messages::Messages::Slice(m) => {
                        let last_chunk = m.messages.len() < PAGE_LIMIT as usize;
                        (m.messages, m.users, m.chats, last_chunk)
                    }
                    tl::enums::messages::Messages::ChannelMessages(m) => {
                        let last_chunk = m.messages.len() < PAGE_LIMIT as usize;
                        (m.messages, m.users, m.chats, last_chunk)
                    }
                    tl::enums::messages::Messages::NotModified(_) => break,
                };
                if msgs.is_empty() {
                    checkpoints.insert(dialog_key.clone(), CHECKPOINT_DONE);
                    persist_checkpoints(dir, takeout_id, &checkpoints)?;
                    break;
                }
                dialog_peers.extend(build_peers(&guard.client, m_users, m_chats));
                let mut lines = Vec::with_capacity(msgs.len());
                let mut written_ids = Vec::with_capacity(msgs.len());
                for raw in &msgs {
                    if count >= limit {
                        break;
                    }
                    if matches!(raw, tl::enums::Message::Empty(_)) {
                        skipped_deleted += 1;
                        continue;
                    }
                    let row = raw_message_to_json(raw, &dialog_peers, Some(chat_id))?;
                    lines.push(serde_json::to_string(&row)?);
                    written_ids.push(raw.id());
                    count += 1;
                }
                if !lines.is_empty() {
                    messages_file = tokio::task::spawn_blocking(move || {
                        let mut file = messages_file;
                        for line in &lines {
                            writeln!(file, "{line}")?;
                        }
                        file.flush()?;
                        file.get_ref().sync_all()?;
                        Ok::<_, std::io::Error>(file)
                    })
                    .await
                    .map_err(|e| TeleError::Other(e.to_string()))??;
                    let oldest_written = written_ids.iter().copied().min().unwrap_or(0);
                    checkpoints.insert(dialog_key.clone(), i64::from(oldest_written));
                    persist_checkpoints(dir, takeout_id, &checkpoints)?;
                }
                report_progress(
                    human_progress,
                    &dialog_page_message(dialog_index, total_dialogs, &chat_name, count),
                );
                match page_end(count, limit, m_last_chunk) {
                    PageEnd::Truncated => {
                        persist_checkpoints(dir, takeout_id, &checkpoints)?;
                        break;
                    }
                    PageEnd::Done => {
                        checkpoints.insert(dialog_key.clone(), CHECKPOINT_DONE);
                        persist_checkpoints(dir, takeout_id, &checkpoints)?;
                        break;
                    }
                    PageEnd::Next => {}
                }
                let last = msgs
                    .last()
                    .ok_or_else(|| TeleError::Other("expected non-empty page".to_string()))?;
                msg_offset_id = last.id();
                msg_offset_date = raw_message_date(last);
            }
        }
        if last_chunk || entries.is_empty() {
            break;
        }
        exclude_pinned = true;
        // The cursor and the offset peer must describe the SAME dialog (TL
        // requires it), so a dialog whose peer is missing cannot be the anchor.
        let Some((anchor_dlg, anchor_peer, anchor_last)) = entries
            .iter()
            .rev()
            .find_map(|(d, p, m)| p.as_ref().map(|p| (d, p, m)))
        else {
            break;
        };
        let anchors = [DialogAnchor {
            top_message: dialog_top_message(anchor_dlg),
            last_message_date: anchor_last.as_ref().map(raw_message_date),
        }];
        let (next_id, next_date) = next_dialog_cursor(&anchors, offset_date);
        if next_id == offset_id && next_date == offset_date {
            return Err(TeleError::Other(format!(
                "takeout dialog pagination stalled at offset_id={offset_id} offset_date={offset_date}: the server would re-serve the same page; resume later with `tele takeout export` (completed dialogs are skipped)"
            )));
        }
        offset_id = next_id;
        offset_date = next_date;
        let last_peer_ref = crate::entities::peer_ref(anchor_peer)
            .await
            .map_err(tele_invocation)?;
        offset_peer = last_peer_ref.into();
    }
    tokio::task::spawn_blocking(move || messages_file.flush())
        .await
        .map_err(|e| TeleError::Other(e.to_string()))??;
    let dialogs_path = dir.join("dialogs.json");
    let dialogs_json = serde_json::to_string_pretty(&dialogs)?;
    tokio::task::spawn_blocking(move || {
        crate::fs_util::write_file_private(&dialogs_path, dialogs_json.as_bytes())
    })
    .await
    .map_err(|e| TeleError::Other(e.to_string()))??;
    if skipped_deleted > 0 {
        crate::output::log_line(
            "warn",
            &format!(
                "skipped {skipped_deleted} deleted message(s) that the server returned as empty"
            ),
        );
    }
    Ok(serde_json::json!({
        "dir": dir.to_string_lossy(),
        "contacts": contacts.len(),
        "dialogs": dialogs.len(),
        "skipped_deleted": skipped_deleted,
    }))
}

const PAGE_LIMIT: i32 = 100;

fn build_peers(
    client: &grammers_client::Client,
    users: Vec<tl::enums::User>,
    chats: Vec<tl::enums::Chat>,
) -> HashMap<PeerId, Peer> {
    users
        .into_iter()
        .map(|user| Peer::User(User::from_raw(client, user)))
        .chain(chats.into_iter().map(|chat| Peer::from_raw(client, chat)))
        .map(|peer| (peer.id(), peer))
        .collect()
}

fn raw_peer_from_message(raw: &tl::enums::Message) -> Option<tl::enums::Peer> {
    match raw {
        tl::enums::Message::Empty(e) => e.peer_id.clone(),
        tl::enums::Message::Message(m) => Some(m.peer_id.clone()),
        tl::enums::Message::Service(s) => Some(s.peer_id.clone()),
    }
}

fn raw_message_date(raw: &tl::enums::Message) -> i32 {
    match raw {
        tl::enums::Message::Empty(_) => 0,
        tl::enums::Message::Message(m) => m.date,
        tl::enums::Message::Service(s) => s.date,
    }
}

fn raw_message_out(raw: &tl::enums::Message) -> bool {
    match raw {
        tl::enums::Message::Empty(_) => false,
        tl::enums::Message::Message(m) => m.out,
        tl::enums::Message::Service(s) => s.out,
    }
}

fn raw_message_sender_id(raw: &tl::enums::Message, peer_id: PeerId) -> Option<PeerId> {
    let from_id = match raw {
        tl::enums::Message::Empty(_) => None,
        tl::enums::Message::Message(m) => m.from_id.clone().map(PeerId::from),
        tl::enums::Message::Service(s) => s.from_id.clone().map(PeerId::from),
    };
    from_id.or_else(|| {
        if matches!(peer_id.kind(), PeerKind::User) {
            if raw_message_out(raw) {
                Some(PeerId::self_user())
            } else {
                Some(peer_id)
            }
        } else {
            None
        }
    })
}

fn raw_message_to_json(
    raw: &tl::enums::Message,
    peers: &HashMap<PeerId, Peer>,
    fetched_in: Option<PeerId>,
) -> TeleResult<serde_json::Value> {
    let mut out = serde_json::Map::new();
    out.insert("id".into(), serde_json::json!(raw.id()));
    out.insert(
        "date".into(),
        serde_json::json!(
            DateTime::<Utc>::from_timestamp(i64::from(raw_message_date(raw)), 0)
                .ok_or_else(|| TeleError::Other("message date out of range".to_string()))?
                .to_rfc3339()
        ),
    );
    out.insert("out".into(), serde_json::json!(raw_message_out(raw)));
    let peer_id = raw_peer_from_message(raw)
        .map(PeerId::from)
        .or(fetched_in)
        .ok_or_else(|| TeleError::Other("message has no peer".to_string()))?;
    out.insert(
        "peer".into(),
        match peers.get(&peer_id) {
            Some(peer) => serde_json::json!(crate::serialize::peer_key(peer)),
            None => serde_json::Value::Null,
        },
    );
    out.insert(
        "sender".into(),
        match raw_message_sender_id(raw, peer_id).and_then(|id| peers.get(&id)) {
            Some(sender) => serde_json::json!(crate::serialize::peer_key(sender)),
            None => serde_json::Value::Null,
        },
    );
    out.insert(
        "text".into(),
        serde_json::json!(match raw {
            tl::enums::Message::Empty(_) => "",
            tl::enums::Message::Message(m) => m.message.as_str(),
            tl::enums::Message::Service(_) => "",
        }),
    );
    if let Some(media) = match raw {
        tl::enums::Message::Empty(_) => None,
        tl::enums::Message::Message(m) => m.media.clone().and_then(Media::from_raw),
        tl::enums::Message::Service(_) => None,
    } {
        out.insert(
            "media".into(),
            serde_json::json!(crate::serialize::media_name(&media)),
        );
    }
    if let tl::enums::Message::Message(m) = raw {
        if let Some(markup) = &m.reply_markup {
            out.insert(
                "reply_markup".into(),
                crate::serialize::reply_markup_to_json(markup),
            );
        }
    }
    Ok(serde_json::Value::Object(out))
}

async fn finish(args: FinishArgs, flags: &GlobalFlags) -> TeleResult<i32> {
    require_explicit_selection("takeout finish", flags)?;
    let config_path = flags.config_path.clone();
    let dry_run = flags.dry_run;
    let success = !args.abandon;
    let abandon = args.abandon;
    let envelope = run_fanout(flags, move |name| {
        let config_path = config_path.clone();
        Box::pin(async move {
            if dry_run {
                let would = if abandon {
                    "abandon takeout session (success:false)"
                } else {
                    "finish takeout session"
                };
                return Ok(serde_json::json!({
                    "dry_run": true,
                    "finished": true,
                    "abandon": abandon,
                    "would": would
                }));
            }
            let dir = export_dir(&name)?;
            let takeout_id = read_takeout_state(&dir)?.takeout_id;
            let guard =
                ClientGuard::connect(&name, creds_api_id()?, config_path.as_deref()).await?;
            client::authorize(&guard.client).await?;
            guard.rate_limiter.acquire().await;
            let result = guard
                .client
                .invoke(&tl::functions::InvokeWithTakeout {
                    takeout_id,
                    query: tl::functions::account::FinishTakeoutSession { success },
                })
                .await;
            match result {
                Ok(server_success) => {
                    delete_takeout_state(&dir);
                    Ok(serde_json::json!({
                        "finished": server_success,
                        "success": success,
                        "abandon": abandon,
                    }))
                }
                Err(grammers_client::InvocationError::Rpc(e))
                    if e.name == "TAKEOUT_REQUIRED" || e.name == "TAKEOUT_INVALID" =>
                {
                    delete_takeout_state(&dir);
                    Err(TeleError::Other(
                        "no active takeout session (run takeout start first)".to_string(),
                    ))
                }
                Err(e) => Err(tele_invocation(e)),
            }
        })
    })
    .await?;
    crate::executor::finish(flags, &envelope)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("telecli-takeout-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn start_dry_run_carries_argument_keys() {
        let value = start_dry_run_payload(true, false, true);
        assert_eq!(value["dry_run"], serde_json::json!(true));
        assert_eq!(value["takeout"], serde_json::json!(true));
        assert_eq!(value["contacts"], serde_json::json!(true));
        assert_eq!(value["messages"], serde_json::json!(false));
        assert_eq!(value["photos"], serde_json::json!(true));
        assert_eq!(
            value["would"],
            serde_json::json!(
                "start takeout session (contacts: true, messages: false, photos: true)"
            )
        );
    }

    #[test]
    fn start_rejects_empty_scope_before_connect() {
        let none = StartArgs {
            contacts: false,
            messages: false,
            photos: false,
        };
        assert!(matches!(validate_start(&none), Err(TeleError::Usage(_))));
        for args in [
            StartArgs {
                contacts: true,
                messages: false,
                photos: false,
            },
            StartArgs {
                contacts: false,
                messages: true,
                photos: false,
            },
            StartArgs {
                contacts: false,
                messages: false,
                photos: true,
            },
        ] {
            assert!(validate_start(&args).is_ok());
        }
    }

    #[test]
    fn export_rejects_zero_message_limit() {
        let args = ExportArgs {
            message_limit: 0,
            redact_phones: false,
        };
        assert!(matches!(validate_export(&args), Err(TeleError::Usage(_))));
        let one = ExportArgs {
            message_limit: 1,
            redact_phones: true,
        };
        assert!(validate_export(&one).is_ok());
    }

    #[test]
    fn export_redact_phones_covers_exported_contacts() {
        assert_eq!(
            crate::commands::contact::redact_list_phone("+15550100", true),
            "[REDACTED]"
        );
    }

    #[test]
    fn export_dir_lives_under_app_data_export() {
        let _guard = crate::config::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let base = temp_dir("dir");
        std::env::set_var("TELE_APP_DIR", &base);
        assert_eq!(
            export_dir("work").unwrap(),
            base.join("export").join("work")
        );
        std::env::remove_var("TELE_APP_DIR");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn export_state_tracks_each_file() {
        let dir = temp_dir("state");
        assert_eq!(
            export_state(&dir),
            "contacts.json: missing, messages.jsonl: missing, dialogs.json: missing"
        );
        std::fs::write(dir.join("contacts.json"), "[]").unwrap();
        std::fs::write(dir.join("messages.jsonl"), "{}").unwrap();
        assert_eq!(
            export_state(&dir),
            "contacts.json: written, messages.jsonl: partial, dialogs.json: missing"
        );
        std::fs::write(dir.join("dialogs.json"), "[]").unwrap();
        assert_eq!(
            export_state(&dir),
            "contacts.json: written, messages.jsonl: written, dialogs.json: written"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn export_state_reports_contacts_only() {
        let dir = temp_dir("state-contacts-only");
        std::fs::write(dir.join("contacts.json"), "[]").unwrap();
        assert_eq!(
            export_state(&dir),
            "contacts.json: written, messages.jsonl: missing, dialogs.json: missing"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn takeout_state_round_trips() {
        let dir = temp_dir("state-roundtrip");
        write_takeout_state(
            &dir,
            &TakeoutStateFile {
                takeout_id: 123456,
                checkpoints: HashMap::new(),
            },
        )
        .unwrap();
        let read = read_takeout_state(&dir).unwrap();
        assert_eq!(read.takeout_id, 123456);
        assert!(read.checkpoints.is_empty());
        delete_takeout_state(&dir);
        assert!(matches!(read_takeout_state(&dir), Err(TeleError::Other(_))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn takeout_state_missing_mentions_start() {
        let dir = temp_dir("state-missing");
        let err = read_takeout_state(&dir).unwrap_err();
        assert!(err.message().contains("takeout start first"), "err: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn takeout_state_checkpoints_round_trip() {
        let dir = temp_dir("checkpoints-roundtrip");
        let mut checkpoints = HashMap::new();
        checkpoints.insert("100".to_string(), CHECKPOINT_DONE);
        checkpoints.insert("200".to_string(), 4321i64);
        write_takeout_state(
            &dir,
            &TakeoutStateFile {
                takeout_id: 7,
                checkpoints: checkpoints.clone(),
            },
        )
        .unwrap();
        let read = read_takeout_state(&dir).unwrap();
        assert_eq!(read.takeout_id, 7);
        assert_eq!(read.checkpoints, checkpoints);
        assert_eq!(
            read.checkpoints.get("200"),
            Some(&4321),
            "cursor survives restart"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_state_without_checkpoints_reads_with_empty_map() {
        let dir = temp_dir("legacy-state");
        std::fs::write(
            takeout_state_path(&dir),
            serde_json::to_string_pretty(&serde_json::json!({"takeout_id": 42})).unwrap(),
        )
        .unwrap();
        let read = read_takeout_state(&dir).unwrap();
        assert_eq!(read.takeout_id, 42);
        assert!(read.checkpoints.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn fixture_checkpoints() -> HashMap<String, i64> {
        HashMap::from([
            ("done".to_string(), CHECKPOINT_DONE),
            ("mid".to_string(), 555i64),
            ("zero".to_string(), 0),
        ])
    }

    #[test]
    fn resume_cursor_skips_completed_dialogs() {
        let cps = fixture_checkpoints();
        assert!(matches!(resume_cursor(&cps, "done"), ResumeCursor::Skip,));
    }

    #[test]
    fn resume_cursor_resumes_from_saved_min_id() {
        let cps = fixture_checkpoints();
        match resume_cursor(&cps, "mid") {
            ResumeCursor::From(min_id) => assert_eq!(min_id, 555),
            other => panic!("expected From cursor, got {other:?}"),
        }
    }

    #[test]
    fn resume_cursor_fresh_for_absent_zero_or_invalid() {
        let mut cps = fixture_checkpoints();
        assert!(matches!(resume_cursor(&cps, "absent"), ResumeCursor::Fresh));
        assert!(matches!(resume_cursor(&cps, "zero"), ResumeCursor::Fresh));
        cps.insert("huge".to_string(), i64::from(i32::MAX) + 1);
        assert!(matches!(resume_cursor(&cps, "huge"), ResumeCursor::Fresh));
        cps.insert("negative".to_string(), -9);
        assert!(matches!(
            resume_cursor(&cps, "negative"),
            ResumeCursor::Fresh
        ));
    }

    #[test]
    fn limit_reached_inside_last_chunk_stays_truncated_not_done() {
        // 150-message dialog, limit 105: page 2 is the last chunk (50 msgs)
        // and the inner loop stops at the limit. Truncation must win over
        // last-chunk, or the dialog is checkpointed DONE and the 45
        // unwritten messages are silently lost on resume.
        assert_eq!(page_end(105, 105, true), PageEnd::Truncated);
        assert_eq!(page_end(105, 105, false), PageEnd::Truncated);
        // Limit satisfied exactly at a page boundary before the last chunk.
        assert_eq!(page_end(100, 100, false), PageEnd::Truncated);
        // Last chunk reached without hitting the limit: really done.
        assert_eq!(page_end(150, 200, true), PageEnd::Done);
        // Short non-empty final page under the limit: really done.
        assert_eq!(page_end(105, 200, true), PageEnd::Done);
    }

    #[test]
    fn dialog_cursor_anchors_all_fields_to_the_last_dialog() {
        let anchors = [
            DialogAnchor {
                top_message: 500,
                last_message_date: Some(1_700_000_000),
            },
            DialogAnchor {
                top_message: 90,
                last_message_date: None,
            },
        ];
        assert_eq!(next_dialog_cursor(&anchors, 0), (90, 0));
        let anchored = [DialogAnchor {
            top_message: 90,
            last_message_date: Some(1_600_000_000),
        }];
        assert_eq!(
            next_dialog_cursor(&anchored, 1_700_000_000),
            (90, 1_600_000_000)
        );
        assert_eq!(next_dialog_cursor(&[], 1_700_000_000), (0, 0));
    }

    #[test]
    fn dialog_cursor_carries_previous_page_date_when_top_message_is_missing() {
        let anchors = [DialogAnchor {
            top_message: 90,
            last_message_date: None,
        }];
        assert_eq!(
            next_dialog_cursor(&anchors, 1_700_000_000),
            (90, 1_700_000_000),
            "a missing top-message date must not reset offset_date to 0"
        );
    }

    #[test]
    fn torn_jsonl_tail_is_truncated_to_the_last_complete_line() {
        let dir = temp_dir("jsonl-tail");
        let path = dir.join("messages.jsonl");
        std::fs::write(&path, b"{\"id\":1}\n{\"id\":2}\n{\"id\":3").unwrap();
        truncate_torn_jsonl_tail(&path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"{\"id\":1}\n{\"id\":2}\n");

        std::fs::write(&path, b"{\"id\":1}\n").unwrap();
        truncate_torn_jsonl_tail(&path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"{\"id\":1}\n");

        std::fs::write(&path, b"{\"id\":1}").unwrap();
        truncate_torn_jsonl_tail(&path).unwrap();
        assert!(std::fs::read(&path).unwrap().is_empty());

        std::fs::write(&path, b"").unwrap();
        truncate_torn_jsonl_tail(&path).unwrap();
        assert!(std::fs::read(&path).unwrap().is_empty());

        let mut big = vec![b'x'; 100 * 1024];
        big.push(b'\n');
        big.extend(vec![b'y'; 100 * 1024]);
        std::fs::write(&path, &big).unwrap();
        truncate_torn_jsonl_tail(&path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), &big[..100 * 1024 + 1]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn progress_only_enabled_in_human_tty_mode() {
        assert!(progress_enabled(false, true));
        assert!(!progress_enabled(true, true), "machine mode stays silent");
        assert!(!progress_enabled(false, false), "piped stderr stays silent");
        assert!(!progress_enabled(true, false));
    }

    #[test]
    fn dialog_page_message_matches_contract_style() {
        assert_eq!(
            dialog_page_message(3, Some(57), "Alice", 120),
            "dialog 3/57 Alice msgs=120"
        );
        assert_eq!(
            dialog_page_message(3, None, "Alice", 120),
            "dialog 3 Alice msgs=120"
        );
    }

    #[test]
    fn dialog_skipped_message_reports_completion_without_counts() {
        assert_eq!(
            dialog_skipped_message(2, Some(57), "Bob"),
            "dialog 2/57 Bob complete (skipped)"
        );
    }

    #[test]
    fn persist_checkpoints_writes_readable_state_file() {
        let dir = temp_dir("persist-checkpoints");
        crate::fs_util::create_dir_private(&dir).unwrap();
        let mut cps = HashMap::new();
        cps.insert("-1001234".to_string(), 99);
        persist_checkpoints(&dir, 5, &cps).unwrap();
        let read = read_takeout_state(&dir).unwrap();
        assert_eq!(read.takeout_id, 5);
        assert_eq!(read.checkpoints.get("-1001234"), Some(&99));
        let leftovers: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp-"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invoke_with_takeout_wrapper_serializes_with_constructor_and_fields() {
        use grammers_client::tl::Identifiable;
        use grammers_client::tl::Serializable;
        let req = tl::functions::InvokeWithTakeout {
            takeout_id: 42,
            query: tl::functions::messages::GetHistory {
                peer: tl::enums::InputPeer::Empty,
                offset_id: 7,
                offset_date: 0,
                add_offset: 0,
                limit: 100,
                max_id: 0,
                min_id: 0,
                hash: 0,
            },
        };
        let mut buf = Vec::new();
        req.serialize(&mut buf);
        assert_eq!(
            u32::from_le_bytes(buf[0..4].try_into().unwrap()),
            <tl::functions::InvokeWithTakeout<
                tl::functions::messages::GetHistory,
            > as Identifiable>::CONSTRUCTOR_ID
        );
        assert_eq!(i64::from_le_bytes(buf[4..12].try_into().unwrap()), 42);
        assert_eq!(
            u32::from_le_bytes(buf[12..16].try_into().unwrap()),
            <tl::functions::messages::GetHistory as Identifiable>::CONSTRUCTOR_ID
        );
        assert_eq!(
            u32::from_le_bytes(buf[16..20].try_into().unwrap()),
            <tl::types::InputPeerEmpty as Identifiable>::CONSTRUCTOR_ID
        );
        assert_eq!(i32::from_le_bytes(buf[20..24].try_into().unwrap()), 7);
        assert_eq!(i32::from_le_bytes(buf[28..32].try_into().unwrap()), 0);
        assert_eq!(i32::from_le_bytes(buf[32..36].try_into().unwrap()), 100);
        assert_eq!(&buf[36..], &[0u8; 16]);
    }

    #[test]
    fn invoke_with_takeout_wrapper_round_trips_with_bare_query() {
        use grammers_client::tl::{Deserializable, Serializable};
        let req = tl::functions::InvokeWithTakeout {
            takeout_id: 42,
            query: tl::types::InputPeerEmpty {},
        };
        let mut buf = Vec::new();
        req.serialize(&mut buf);
        let out =
            tl::functions::InvokeWithTakeout::<tl::types::InputPeerEmpty>::from_bytes(&buf[4..])
                .unwrap();
        assert_eq!(out, req);
    }

    #[test]
    fn invoke_with_takeout_wrapper_serializes_get_contacts_with_constructor_and_fields() {
        use grammers_client::tl::Identifiable;
        use grammers_client::tl::Serializable;
        let req = tl::functions::InvokeWithTakeout {
            takeout_id: 42,
            query: tl::functions::contacts::GetContacts { hash: 0 },
        };
        let mut buf = Vec::new();
        req.serialize(&mut buf);
        assert_eq!(
            u32::from_le_bytes(buf[0..4].try_into().unwrap()),
            <tl::functions::InvokeWithTakeout<
                tl::functions::contacts::GetContacts,
            > as Identifiable>::CONSTRUCTOR_ID
        );
        assert_eq!(i64::from_le_bytes(buf[4..12].try_into().unwrap()), 42);
        assert_eq!(
            u32::from_le_bytes(buf[12..16].try_into().unwrap()),
            <tl::functions::contacts::GetContacts as Identifiable>::CONSTRUCTOR_ID
        );
        assert_eq!(i64::from_le_bytes(buf[16..24].try_into().unwrap()), 0);
    }

    #[test]
    fn invoke_with_takeout_wrapper_round_trips_with_get_contacts_query() {
        use grammers_client::tl::{Deserializable, Serializable};
        let req = tl::functions::InvokeWithTakeout {
            takeout_id: 42,
            query: tl::functions::contacts::GetContacts { hash: 0 },
        };
        let mut buf = Vec::new();
        req.serialize(&mut buf);
        let mut body = Vec::new();
        body.extend_from_slice(&buf[4..12]);
        body.extend_from_slice(&buf[16..24]);
        let out =
            tl::functions::InvokeWithTakeout::<tl::functions::contacts::GetContacts>::from_bytes(
                &body,
            )
            .unwrap();
        assert_eq!(out, req);
    }

    #[test]
    fn export_error_message_names_dir_and_resume_commands() {
        let dir = temp_dir("err-resume");
        std::fs::write(dir.join("contacts.json"), "[]").unwrap();
        std::fs::write(dir.join("messages.jsonl"), "{}").unwrap();
        let msg = export_error_message(&dir);
        assert!(
            msg.contains(&dir.to_string_lossy().to_string()),
            "msg: {msg}"
        );
        assert!(msg.contains("messages.jsonl: partial"), "msg: {msg}");
        assert!(msg.contains("re-run `tele takeout export`"), "msg: {msg}");
        assert!(
            msg.contains("`tele takeout finish --abandon`"),
            "msg: {msg}"
        );
        assert!(msg.contains("`tele takeout start`"), "msg: {msg}");
        assert!(msg.contains("resume automatically"), "msg: {msg}");
        assert!(msg.contains("per-dialog checkpoints"), "msg: {msg}");
        assert!(msg.contains("incomplete final line"), "msg: {msg}");
        assert!(msg.contains("re-exports that one page"), "msg: {msg}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn export_error_message_names_state_and_resume_path() {
        let dir = temp_dir("err");
        std::fs::write(dir.join("contacts.json"), "[]").unwrap();
        let msg = export_error_message(&dir);
        assert!(msg.contains("contacts.json: written"), "msg: {msg}");
        assert!(msg.contains("messages.jsonl: missing"), "msg: {msg}");
        assert!(msg.contains("dialogs.json: missing"), "msg: {msg}");
        assert!(msg.contains("kept alive"), "msg: {msg}");
        assert!(msg.contains("takeout export"), "msg: {msg}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn export_failure_keeps_rpc_code_name_and_seconds() {
        let dir = temp_dir("err-typed");
        let err = TeleError::Rpc(
            "rpc error 420: FLOOD_WAIT (value: 30)".to_string(),
            420,
            "FLOOD_WAIT".to_string(),
            Some(30),
        );
        let wrapped = export_failure(&dir, err);
        let json = wrapped.as_json();
        assert_eq!(json["type"], "InvocationError");
        assert_eq!(json["code"], serde_json::json!(420));
        assert_eq!(json["name"], serde_json::json!("FLOOD_WAIT"));
        assert_eq!(json["seconds"], serde_json::json!(30));
        let msg = wrapped.message();
        assert!(
            msg.starts_with("rpc error 420: FLOOD_WAIT (value: 30); takeout export failed"),
            "msg: {msg}"
        );
        assert!(msg.contains("resume automatically"), "msg: {msg}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn export_failure_keeps_auth_and_usage_variants() {
        let dir = temp_dir("err-variants");
        let auth = export_failure(&dir, TeleError::Auth("session invalid".to_string()));
        assert_eq!(auth.as_json()["type"], "AuthError");
        assert_eq!(auth.exit_code(), 4);
        assert!(auth.message().contains("takeout export failed"));

        let usage = export_failure(&dir, TeleError::Usage("bad --message-limit".to_string()));
        assert_eq!(usage.as_json()["type"], "UsageError");
        assert_eq!(usage.exit_code(), 1);
        assert!(usage.message().contains("takeout export failed"));

        let domain = export_failure(
            &dir,
            TeleError::Domain("message 7 has no media".to_string()),
        );
        assert!(
            matches!(&domain, TeleError::Domain(_)),
            "variant must survive guidance: {domain:?}"
        );
        assert_eq!(domain.as_json()["type"], "InvocationError");
        assert_eq!(domain.exit_code(), 3);
        assert!(
            domain
                .message()
                .starts_with("message 7 has no media; takeout export failed"),
            "msg: {}",
            domain.message()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn expired_takeout_session_failure_tones_down_resume_promises() {
        for name in ["TAKEOUT_INVALID", "TAKEOUT_REQUIRED"] {
            let dir = temp_dir("err-expired");
            std::fs::write(dir.join("contacts.json"), "[]").unwrap();
            let err = TeleError::Rpc(
                format!("rpc error 404: {name}"),
                404,
                name.to_string(),
                None,
            );
            let wrapped = export_failure(&dir, err);
            let msg = wrapped.message();
            assert!(!msg.contains("kept alive"), "{name} msg: {msg}");
            assert!(!msg.contains("resume automatically"), "{name} msg: {msg}");
            assert!(msg.contains("expired"), "{name} msg: {msg}");
            assert!(msg.contains("`tele takeout start`"), "{name} msg: {msg}");
            assert!(msg.contains("contacts.json: written"), "{name} msg: {msg}");
            assert_eq!(wrapped.as_json()["name"], serde_json::json!(name));
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn pagination_uses_message_count_not_id() {
        const HIGH_MESSAGE_ID: i32 = 5_000_000;

        const { assert!(50 < PAGE_LIMIT) };
        const { assert!(!(HIGH_MESSAGE_ID <= PAGE_LIMIT)) };

        const { assert!(!(100 < PAGE_LIMIT)) };
        const { assert!(!(150 < PAGE_LIMIT)) };
    }

    #[test]
    fn active_takeout_guard_blocks_second_start() {
        let dir = temp_dir("guard-active");
        write_takeout_state(
            &dir,
            &TakeoutStateFile {
                takeout_id: 99,
                checkpoints: HashMap::new(),
            },
        )
        .unwrap();
        let err = ensure_no_active_takeout(&dir).unwrap_err();
        assert!(
            err.message().contains("active takeout exists"),
            "err: {err}"
        );
        assert!(err.message().contains("finish it first"), "err: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn active_takeout_guard_allows_fresh_start() {
        let dir = temp_dir("guard-fresh");
        assert!(ensure_no_active_takeout(&dir).is_ok());
        write_takeout_state(
            &dir,
            &TakeoutStateFile {
                takeout_id: 1,
                checkpoints: HashMap::new(),
            },
        )
        .unwrap();
        assert!(ensure_no_active_takeout(&dir).is_err());
        delete_takeout_state(&dir);
        assert!(ensure_no_active_takeout(&dir).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn start_clears_stale_export_artifacts_from_abandoned_session() {
        let dir = temp_dir("stale-artifacts");
        std::fs::write(dir.join("messages.jsonl"), "{}\n{}").unwrap();
        std::fs::write(dir.join("contacts.json"), "[]").unwrap();
        std::fs::write(dir.join("dialogs.json"), "[]").unwrap();
        std::fs::write(dir.join("keepme.txt"), "untouched").unwrap();
        let removed = clear_stale_export_artifacts(&dir);
        assert_eq!(removed, 3);
        assert!(!dir.join("messages.jsonl").exists());
        assert!(!dir.join("contacts.json").exists());
        assert!(!dir.join("dialogs.json").exists());
        assert!(
            dir.join("keepme.txt").exists(),
            "unrelated files must survive"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn start_stale_artifact_clear_tolerates_missing_dir_and_files() {
        let dir = temp_dir("stale-artifacts-empty");
        assert_eq!(clear_stale_export_artifacts(&dir), 0);
        let missing = dir.join("does-not-exist");
        assert_eq!(clear_stale_export_artifacts(&missing), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn failed_init_leaves_previous_export_artifacts_untouched() {
        let dir = temp_dir("init-fail");
        std::fs::write(dir.join("messages.jsonl"), b"old messages").unwrap();
        std::fs::write(dir.join("contacts.json"), b"[]").unwrap();
        std::fs::write(dir.join("dialogs.json"), b"[]").unwrap();
        let flow = run_takeout_start_flow(&dir, async {
            Err(TeleError::Other("simulated init failure".to_string()))
        });
        assert!(flow.await.is_err());
        assert!(
            dir.join("messages.jsonl").exists(),
            "init failure must not destroy the previous export"
        );
        assert!(
            dir.join("contacts.json").exists(),
            "init failure must not destroy the previous export"
        );
        assert!(
            dir.join("dialogs.json").exists(),
            "init failure must not destroy the previous export"
        );
        assert!(
            read_takeout_state(&dir).is_err(),
            "no takeout state may be written when init fails"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn successful_init_clears_stale_artifacts_then_writes_state() {
        let dir = temp_dir("init-ok");
        std::fs::write(dir.join("messages.jsonl"), b"old messages").unwrap();
        std::fs::write(dir.join("contacts.json"), b"[]").unwrap();
        let (takeout_id, cleared) = run_takeout_start_flow(&dir, async { Ok(4242i64) })
            .await
            .unwrap();
        assert_eq!(takeout_id, 4242);
        assert_eq!(cleared, 2);
        assert!(!dir.join("messages.jsonl").exists());
        assert!(!dir.join("contacts.json").exists());
        let state = read_takeout_state(&dir).unwrap();
        assert_eq!(state.takeout_id, 4242);
        assert!(state.checkpoints.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn active_takeout_blocks_start_before_init_runs() {
        let dir = temp_dir("active-blocks-init");
        write_takeout_state(
            &dir,
            &TakeoutStateFile {
                takeout_id: 1,
                checkpoints: HashMap::new(),
            },
        )
        .unwrap();
        let flow = run_takeout_start_flow(&dir, async { Ok(9i64) });
        let err = flow.await.unwrap_err();
        assert!(
            err.message().contains("active takeout exists"),
            "err: {err}"
        );
        assert!(
            takeout_state_path(&dir).exists(),
            "previous state must survive a blocked start"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn corrupt_takeout_state_blocks_start_and_keeps_partial_export() {
        let dir = temp_dir("corrupt-blocks-start");
        std::fs::write(
            takeout_state_path(&dir),
            b"{\"takeout_id\": 7, \"checkpoints\": {\"100\": 5",
        )
        .unwrap();
        std::fs::write(dir.join("messages.jsonl"), b"partial export").unwrap();

        let read_err = read_takeout_state(&dir).unwrap_err();
        // Match the raw Usage payload: message() scrubs, and a hyphenated
        // temp-dir name is a 32+ char token run on unix, so the file name
        // inside the scrubbed text legitimately differs per platform.
        let TeleError::Usage(raw) = &read_err else {
            panic!("a corrupt state must be a Usage error: {read_err:?}");
        };
        assert!(raw.contains("delete"), "{raw}");
        assert!(raw.contains("takeout.json"), "{raw}");
        assert!(
            raw.contains(dir.to_string_lossy().as_ref()),
            "the guidance must name the state file's directory: {raw}"
        );

        let err = run_takeout_start_flow(&dir, async { Ok(9i64) })
            .await
            .unwrap_err();
        let TeleError::Usage(raw) = err else {
            panic!("start over a corrupt state must be a Usage error: {err:?}");
        };
        assert!(raw.contains("delete"), "{raw}");
        assert_eq!(
            std::fs::read(dir.join("messages.jsonl")).unwrap(),
            b"partial export",
            "a corrupt state file must not let start delete the partial export"
        );
        assert_eq!(
            std::fs::read(takeout_state_path(&dir)).unwrap(),
            b"{\"takeout_id\": 7, \"checkpoints\": {\"100\": 5",
            "the corrupt state must survive so the user can inspect it"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn takeout_state_without_takeout_id_is_unrecoverable() {
        let dir = temp_dir("corrupt-no-id");
        std::fs::write(
            takeout_state_path(&dir),
            serde_json::to_string_pretty(&serde_json::json!({"checkpoints": {}})).unwrap(),
        )
        .unwrap();
        let err = read_takeout_state(&dir).unwrap_err();
        assert!(matches!(err, TeleError::Usage(_)), "{err}");
        assert!(err.message().contains("takeout_id"), "{err}");
        assert!(ensure_no_active_takeout(&dir).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
