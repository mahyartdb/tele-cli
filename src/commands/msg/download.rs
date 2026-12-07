use crate::client::ClientGuard;
use crate::commands::credentials::creds_api_id;
use crate::entities;
use crate::error::{tele_invocation, TeleError, TeleResult};
use crate::executor::{require_explicit_selection, run_fanout, GlobalFlags};

use super::params::{DownloadArgs, DownloadParams};

pub(crate) fn parse_download_date(
    flag: &str,
    value: &str,
) -> TeleResult<chrono::DateTime<chrono::Utc>> {
    if let Ok(dt) = crate::commands::parse_unixtime(value) {
        return Ok(dt);
    }
    let d = chrono::NaiveDate::parse_from_str(value.trim(), "%Y-%m-%d")
        .ok()
        .ok_or_else(|| {
            TeleError::Usage(format!(
                "invalid {flag} {value:?}: use RFC 3339, a Unix timestamp, or YYYY-MM-DD"
            ))
        })?;
    let end_of_day = flag.trim_start_matches('-').eq_ignore_ascii_case("until");
    let naive = if end_of_day {
        d.and_hms_opt(23, 59, 59)
    } else {
        d.and_hms_opt(0, 0, 0)
    }
    .ok_or_else(|| TeleError::Usage(format!("invalid {flag} {value:?}")))?;
    use chrono::TimeZone;
    Ok(chrono::Local
        .from_local_datetime(&naive)
        .earliest()
        .map(|dt| dt.with_timezone(&chrono::Utc))
        .unwrap_or_else(|| naive.and_utc()))
}

pub(crate) fn validate_download(args: &DownloadArgs) -> TeleResult<()> {
    crate::chat_target::ChatTarget::parse_flag(args.chat.as_str(), "chat")?;
    super::validate::validate_download_dir(&args.dir)?;
    if let Some(kb) = args.chunk_size_kb {
        validate_chunk_size_kb(kb)?;
    }
    if args.all && args.id.is_some() {
        return Err(TeleError::Usage(
            "--all and --id are mutually exclusive".to_string(),
        ));
    }
    if args.album && args.id.is_none() {
        return Err(TeleError::Usage("--album requires --id".to_string()));
    }
    if !args.all && (args.since.is_some() || args.until.is_some()) {
        return Err(TeleError::Usage(
            "--since/--until require --all".to_string(),
        ));
    }
    if !args.all && args.id.is_none() {
        return Err(TeleError::Usage(
            "--id required unless --all is used".to_string(),
        ));
    }
    if let Some(id) = args.id {
        if id <= 0 {
            return Err(TeleError::Usage(
                "--id must be a positive message ID".to_string(),
            ));
        }
    }
    let since = match &args.since {
        Some(v) => Some(parse_download_date("--since", v)?),
        None => None,
    };
    let until = match &args.until {
        Some(v) => Some(parse_download_date("--until", v)?),
        None => None,
    };
    if let (Some(s), Some(u)) = (since, until) {
        if s > u {
            return Err(TeleError::Usage(
                "--since must not be after --until".to_string(),
            ));
        }
    }
    if let Some(limit) = args.limit {
        let max = u32::try_from(limit)
            .map_err(|_| TeleError::Usage(format!("--limit too large: {limit}")))?;
        crate::commands::validate_limit(max, 1_000_000, "limit")?;
    }
    Ok(())
}

pub(crate) fn download_serve_dry_run(args: &DownloadArgs) -> TeleResult<serde_json::Value> {
    let would = if args.all {
        "download all media messages in chat history".to_string()
    } else if args.album {
        format!(
            "download album containing message {}",
            args.id.unwrap_or_default()
        )
    } else {
        format!("download message {}", args.id.unwrap_or_default())
    };
    Ok(serde_json::json!({
        "dry_run": true,
        "chat": args.chat.as_str(),
        "id": args.id,
        "dir": args.dir,
        "force": args.force,
        "chunk_size_kb": args.chunk_size_kb,
        "all": args.all,
        "album": args.album,
        "since": args.since,
        "until": args.until,
        "limit": args.limit,
        "would": would
    }))
}

pub(crate) async fn download(args: DownloadArgs, flags: &GlobalFlags) -> TeleResult<i32> {
    validate_download(&args)?;
    require_explicit_selection("msg download", flags)?;
    let config_path = flags.config_path.clone();
    let dry_run = flags.dry_run;
    let envelope = run_fanout(flags, move |name| {
        let config_path = config_path.clone();
        let args = args.clone();
        Box::pin(async move {
            if dry_run {
                return download_serve_dry_run(&args);
            }
            let guard =
                ClientGuard::connect(&name, creds_api_id()?, config_path.as_deref()).await?;
            crate::client::authorize(&guard.client).await?;
            download_core(&guard.shares(), DownloadParams::from(&args)).await
        })
    })
    .await?;
    crate::executor::finish(flags, &envelope)
}

pub(crate) async fn download_core(
    shares: &crate::client::ServeShares,
    params: DownloadParams,
) -> TeleResult<serde_json::Value> {
    validate_download(&DownloadArgs::from(&params))?;
    if params.all {
        return download_bulk_core(shares, params).await;
    }
    shares.rate_limiter.acquire().await;
    let id = params
        .id
        .ok_or_else(|| TeleError::Usage("--id required unless --all is used".to_string()))?;
    let out_dir = params.dir.clone();
    let chunk_size_kb = params.chunk_size_kb;
    let chat =
        entities::resolve_peer(&shares.client, shares.session.as_ref(), &params.chat).await?;
    let chat_ref = entities::peer_ref(&chat).await.map_err(tele_invocation)?;
    let found = shares
        .client
        .get_messages_by_id(chat_ref, &[id])
        .await
        .map_err(tele_invocation)?;
    let msg = found
        .into_iter()
        .flatten()
        .next()
        .ok_or_else(|| TeleError::Invocation(format!("message {id} not found"), None))?;
    let name = download_name(&msg);
    super::validate::validate_download_dir(&out_dir)?;
    if params.album {
        let grouped_id = msg.grouped_id().ok_or_else(|| {
            TeleError::Invocation(format!("message {id} is not part of an album"), None)
        })?;
        ensure_download_dir(&out_dir).await?;
        return download_album_core(shares, chat_ref, id, grouped_id, &params).await;
    }
    ensure_download_dir(&out_dir).await?;
    let path = std::path::Path::new(&out_dir).join(name);
    if !params.force {
        refuse_existing_download_target(&path)?;
    }
    tokio::task::spawn_blocking({
        let path = path.clone();
        move || sweep_stale_download_temps(&path)
    })
    .await
    .map_err(|e| TeleError::Other(e.to_string()))?;
    if msg.media().is_none() {
        return Err(TeleError::Invocation(
            "message has no media".to_string(),
            None,
        ));
    }
    let temp = download_temp_path(&path);
    stream_media_to_file(shares, &msg, &temp, chunk_size_kb).await?;
    tokio::task::spawn_blocking({
        let temp = temp.clone();
        let path = path.clone();
        move || commit_download(&temp, &path)
    })
    .await
    .map_err(|e| TeleError::Other(format!("download commit task failed: {e}")))??;
    let bytes = tokio::task::spawn_blocking({
        let path = path.clone();
        move || std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0)
    })
    .await
    .map_err(|e| TeleError::Other(e.to_string()))?;
    Ok(serde_json::json!({"path": path.to_string_lossy(), "bytes": bytes}))
}

async fn ensure_download_dir(out_dir: &str) -> TeleResult<()> {
    tokio::task::spawn_blocking({
        let out_dir = out_dir.to_string();
        move || std::fs::create_dir_all(&out_dir)
    })
    .await
    .map_err(|e| TeleError::Other(e.to_string()))?
    .map_err(|e| TeleError::Other(e.to_string()))
}

async fn stream_media_to_file(
    shares: &crate::client::ServeShares,
    msg: &grammers_client::message::Message,
    temp: &std::path::Path,
    chunk_size_kb: Option<usize>,
) -> TeleResult<()> {
    match chunk_size_kb {
        Some(kb) => {
            let media = msg
                .media()
                .ok_or_else(|| TeleError::Invocation("message has no media".to_string(), None))?;
            let file = tokio::task::spawn_blocking({
                let temp = temp.to_path_buf();
                move || create_download_temp(&temp)
            })
            .await
            .map_err(|e| TeleError::Other(e.to_string()))??;
            let mut iter = shares
                .client
                .iter_download(&media)
                .chunk_size((kb * 1024) as i32);
            let mut file = tokio::fs::File::from_std(file);
            use tokio::io::AsyncWriteExt;
            loop {
                match iter.next().await {
                    Ok(Some(bytes)) => {
                        file.write_all(&bytes).await.map_err(|err| {
                            let _ = std::fs::remove_file(temp);
                            TeleError::Other(err.to_string())
                        })?;
                    }
                    Ok(None) => break,
                    Err(e) => {
                        let _ = std::fs::remove_file(temp);
                        return Err(tele_invocation(e));
                    }
                }
            }
            file.sync_all()
                .await
                .map_err(|e| TeleError::Other(e.to_string()))?;
        }
        None => {
            let dir = download_temp_dir(temp);
            tokio::task::spawn_blocking({
                let dir = dir.clone();
                move || crate::fs_util::create_dir_private(&dir)
            })
            .await
            .map_err(|e| TeleError::Other(e.to_string()))??;
            if !std::fs::metadata(&dir).map(|m| m.is_dir()).unwrap_or(false) {
                return Err(TeleError::Other(format!(
                    "download temp dir is not a directory: {}",
                    dir.display()
                )));
            }
            let inner = dir.join("payload");
            let ok = match msg.download_media(&inner).await {
                Ok(ok) => ok,
                Err(e) => {
                    let _ = std::fs::remove_dir_all(&dir);
                    return Err(tele_invocation(e));
                }
            };
            if !ok {
                let _ = std::fs::remove_dir_all(&dir);
                return Err(TeleError::Invocation(
                    "message has no media".to_string(),
                    None,
                ));
            }
            let moved = std::fs::rename(&inner, temp);
            let _ = std::fs::remove_dir_all(&dir);
            moved.map_err(|e| {
                TeleError::Other(format!(
                    "cannot move download temp into place at {}: {e}",
                    temp.display()
                ))
            })?;
        }
    }
    Ok(())
}

fn download_temp_dir(temp: &std::path::Path) -> std::path::PathBuf {
    let name = temp.file_name().unwrap_or_default().to_string_lossy();
    temp.parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .join(format!("{name}.dir"))
}

struct BulkDownloaded {
    id: i32,
    path: std::path::PathBuf,
    bytes: u64,
}

async fn bulk_download_one(
    shares: &crate::client::ServeShares,
    msg: &grammers_client::message::Message,
    out_dir: &std::path::Path,
    chunk_size_kb: Option<usize>,
    force: bool,
) -> TeleResult<Option<BulkDownloaded>> {
    if msg.media().is_none() {
        return Ok(None);
    }
    let path = out_dir.join(bulk_media_name(&download_name(msg), msg.id()));
    if !force && tokio::fs::metadata(&path).await.is_ok() {
        return Ok(None);
    }
    let temp = download_temp_path(&path);
    stream_media_to_file(shares, msg, &temp, chunk_size_kb).await?;
    tokio::task::spawn_blocking({
        let temp = temp.clone();
        let path = path.clone();
        move || commit_download(&temp, &path)
    })
    .await
    .map_err(|e| TeleError::Other(format!("download commit task failed: {e}")))??;
    let bytes = tokio::task::spawn_blocking({
        let path = path.clone();
        move || std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0)
    })
    .await
    .map_err(|e| TeleError::Other(e.to_string()))?;
    Ok(Some(BulkDownloaded {
        id: msg.id(),
        path,
        bytes,
    }))
}

pub(crate) fn bulk_media_name(base: &str, id: i32) -> String {
    match base.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => format!("{stem}-{id}.{ext}"),
        _ => format!("{base}-{id}"),
    }
}

pub(crate) fn checkpoint_path(out_dir: &std::path::Path, chat_id: i64) -> std::path::PathBuf {
    out_dir.join(format!(".telecli-download-{chat_id}.json"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ResumePoint {
    pub last_message_id: i32,
    pub max_seen_id: i32,
}

pub(crate) fn resume_should_skip(msg_id: i32, point: &ResumePoint) -> bool {
    msg_id >= point.last_message_id && msg_id <= point.max_seen_id
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScanDecision {
    Download,
    Skip,
    Stop,
}

pub(crate) fn bulk_scan_decision(
    date_ts: i64,
    until_ts: Option<i64>,
    since_ts: Option<i64>,
    limit_reached: bool,
) -> ScanDecision {
    if until_ts.is_some_and(|u| date_ts > u) {
        return ScanDecision::Skip;
    }
    if since_ts.is_some_and(|s| date_ts < s) {
        return ScanDecision::Stop;
    }
    if limit_reached {
        ScanDecision::Stop
    } else {
        ScanDecision::Download
    }
}

pub(crate) async fn load_checkpoint(path: &std::path::Path) -> Option<ResumePoint> {
    let raw = tokio::fs::read_to_string(path).await.ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let id = value.get("last_message_id")?.as_i64()?;
    let id = i32::try_from(id).ok()?;
    let max_seen = value
        .get("max_seen_id")
        .and_then(|v| v.as_i64())
        .and_then(|v| i32::try_from(v).ok())
        .unwrap_or(id);
    Some(ResumePoint {
        last_message_id: id,
        max_seen_id: max_seen.max(id),
    })
}

pub(crate) async fn save_checkpoint(
    path: &std::path::Path,
    chat_id: i64,
    last_message_id: i32,
    max_seen_id: i32,
) {
    let payload = serde_json::json!({
        "chat_id": chat_id,
        "last_message_id": last_message_id,
        "max_seen_id": max_seen_id.max(last_message_id),
    })
    .to_string();
    let path = path.to_path_buf();
    let _ = tokio::task::spawn_blocking(move || write_checkpoint(&path, &payload)).await;
}

fn write_checkpoint(path: &std::path::Path, payload: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)?
    };
    #[cfg(not(unix))]
    let mut file = crate::fs_util::create_file_private(path)?;
    file.set_len(0)?;
    file.write_all(payload.as_bytes())
}

pub(crate) async fn download_bulk_core(
    shares: &crate::client::ServeShares,
    params: DownloadParams,
) -> TeleResult<serde_json::Value> {
    shares.rate_limiter.acquire().await;
    let out_dir = std::path::PathBuf::from(&params.dir);
    super::validate::validate_download_dir(&params.dir)?;
    ensure_download_dir(&params.dir).await?;
    let chat =
        entities::resolve_peer(&shares.client, shares.session.as_ref(), &params.chat).await?;
    let chat_ref = entities::peer_ref(&chat).await.map_err(tele_invocation)?;
    let chat_id = chat.id().bare_id().unwrap_or_default();
    let since = match &params.since {
        Some(v) => Some(parse_download_date("--since", v)?),
        None => None,
    };
    let until = match &params.until {
        Some(v) => Some(parse_download_date("--until", v)?),
        None => None,
    };
    let scan_limit = params.limit.unwrap_or(1000);
    let state_path = checkpoint_path(&out_dir, chat_id);
    let resume = load_checkpoint(&state_path).await;
    let resumed_from = resume.map(|r| r.last_message_id);
    let mut iter = shares.client.iter_messages(chat_ref);
    let mut files: Vec<serde_json::Value> = Vec::new();
    let mut skipped_existing = 0usize;
    let mut scanned = 0usize;
    let mut processed = 0usize;
    let mut served = 0usize;
    let mut truncated = false;
    let mut max_seen = None::<i32>;
    let mut floor = resume.map(|r| r.last_message_id);
    while let Some(msg) = iter.next().await.map_err(tele_invocation)? {
        scanned += 1;
        if let Some(point) = resume {
            if resume_should_skip(msg.id(), &point) {
                continue;
            }
        }
        match bulk_scan_decision(
            msg.date().timestamp(),
            until.map(|u| u.timestamp()),
            since.map(|s| s.timestamp()),
            processed >= scan_limit,
        ) {
            ScanDecision::Skip => continue,
            ScanDecision::Stop => {
                truncated = true;
                break;
            }
            ScanDecision::Download => {}
        }
        if max_seen.is_none_or(|m| msg.id() > m) {
            max_seen = Some(msg.id());
        }
        processed += 1;
        served += 1;
        shares.rate_limiter.acquire_for_items(served).await;
        match bulk_download_one(shares, &msg, &out_dir, params.chunk_size_kb, params.force).await? {
            Some(entry) => {
                let id = msg.id();
                floor = Some(match floor {
                    Some(f) => f.min(id),
                    None => id,
                });
                save_checkpoint(
                    &state_path,
                    chat_id,
                    floor.unwrap_or(id),
                    max_seen.unwrap_or(id),
                )
                .await;
                files.push(serde_json::json!({
                    "id": entry.id,
                    "path": entry.path.to_string_lossy(),
                    "bytes": entry.bytes,
                }));
            }
            None => {
                if msg.media().is_some() {
                    skipped_existing += 1;
                }
            }
        }
    }
    Ok(serde_json::json!({
        "all": true,
        "chat": params.chat,
        "scanned": scanned,
        "downloaded": files.len(),
        "skipped_existing": skipped_existing,
        "resumed_from": resumed_from,
        "truncated": truncated,
        "checkpoint": state_path.to_string_lossy(),
        "files": files,
    }))
}

async fn download_album_core(
    shares: &crate::client::ServeShares,
    chat_ref: grammers_session::types::PeerRef,
    anchor: i32,
    grouped_id: i64,
    params: &DownloadParams,
) -> TeleResult<serde_json::Value> {
    let out_dir = std::path::PathBuf::from(&params.dir);
    let mut iter = shares
        .client
        .iter_messages(chat_ref)
        .offset_id(anchor.saturating_add(10))
        .limit(20);
    let mut files: Vec<serde_json::Value> = Vec::new();
    let mut skipped_existing = 0usize;
    let mut served = 0usize;
    while let Some(msg) = iter.next().await.map_err(tele_invocation)? {
        if msg.grouped_id() != Some(grouped_id) {
            continue;
        }
        served += 1;
        shares.rate_limiter.acquire_for_items(served).await;
        match bulk_download_one(shares, &msg, &out_dir, params.chunk_size_kb, params.force).await? {
            Some(entry) => files.push(serde_json::json!({
                "id": entry.id,
                "path": entry.path.to_string_lossy(),
                "bytes": entry.bytes,
            })),
            None => skipped_existing += 1,
        }
    }
    Ok(serde_json::json!({
        "album": true,
        "grouped_id": grouped_id,
        "anchor": anchor,
        "downloaded": files.len(),
        "skipped_existing": skipped_existing,
        "files": files,
    }))
}

pub(crate) fn validate_chunk_size_kb(kb: usize) -> TeleResult<()> {
    if !(4..=512).contains(&kb) || !kb.is_multiple_of(4) {
        return Err(TeleError::Usage(
            "--chunk-size-kb must be 4-512 and a multiple of 4".to_string(),
        ));
    }
    Ok(())
}

pub(crate) fn download_name(msg: &grammers_client::message::Message) -> String {
    use grammers_client::media::Media;
    let name = match msg.media() {
        Some(Media::Document(d)) => d.name().map(str::to_string).unwrap_or_default(),
        Some(Media::Photo(_)) => "photo.jpg".to_string(),
        Some(Media::Sticker(_)) => "sticker.webp".to_string(),
        Some(_) => "media.bin".to_string(),
        None => "media.bin".to_string(),
    };
    sanitize_download_name(&name)
}

pub(crate) fn sanitize_download_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let mut out = String::with_capacity(base.len());
    for c in base.chars() {
        out.push(if super::validate::is_windows_invalid_filename_char(c) {
            '_'
        } else {
            c
        });
    }
    let trimmed = out.trim_end_matches([' ', '.']);
    if trimmed.is_empty() {
        "document.bin".to_string()
    } else if trimmed.starts_with('.')
        || trimmed.eq_ignore_ascii_case("authorized_keys")
        || super::validate::is_sensitive_basename(&trimmed.to_lowercase())
    {
        format!("_{trimmed}")
    } else if super::validate::validate_filename(trimmed).is_err() {
        let stem = trimmed.split('.').next().unwrap_or(trimmed);
        let lower_stem = stem.to_ascii_lowercase();
        let is_reserved = matches!(lower_stem.as_str(), "con" | "prn" | "aux" | "nul")
            || (lower_stem.len() == 4
                && (lower_stem.starts_with("com") || lower_stem.starts_with("lpt"))
                && lower_stem
                    .as_bytes()
                    .get(3)
                    .is_some_and(|b| (b'1'..=b'9').contains(b)));
        if is_reserved {
            format!("_{trimmed}")
        } else {
            trimmed.to_string()
        }
    } else {
        trimmed.to_string()
    }
}

pub(crate) fn download_temp_path(final_path: &std::path::Path) -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static CTR: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let ctr = CTR.fetch_add(1, Ordering::SeqCst);
    let name = final_path.file_name().unwrap_or_default().to_string_lossy();
    final_path
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .join(format!(".{name}.part-{}-{nanos}-{ctr}", std::process::id()))
}

pub(crate) fn sweep_stale_download_temps(final_path: &std::path::Path) {
    let Some(parent) = final_path.parent() else {
        return;
    };
    let Some(fname) = final_path.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let prefix = format!(".{fname}.part-");
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with(&prefix) {
            continue;
        }
        let pid_portion = name
            .strip_prefix(&prefix)
            .and_then(|rest| rest.split('-').next())
            .and_then(|p| p.parse::<u32>().ok());
        if pid_portion == Some(std::process::id()) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let Ok(mtime) = meta.modified() else {
            continue;
        };
        let Ok(age) = now.duration_since(mtime) else {
            continue;
        };
        if age.as_secs() > 86_400 {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

pub(crate) fn refuse_existing_download_target(path: &std::path::Path) -> TeleResult<()> {
    if path.exists() {
        return Err(TeleError::Usage(format!(
            "download target exists: {}",
            path.display()
        )));
    }
    Ok(())
}

pub(crate) fn create_download_temp(temp: &std::path::Path) -> TeleResult<std::fs::File> {
    // create_file_private is not used here: on an AlreadyExists path it
    // reopens the existing file, and a download temp must never be shared.
    #[cfg(unix)]
    let open = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(temp)
    };
    #[cfg(windows)]
    let open = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temp)
        .and_then(|file| {
            crate::fs_util::restrict_file_private(temp)?;
            Ok(file)
        });
    #[cfg(not(any(unix, windows)))]
    let open = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temp);
    open.map_err(|e| TeleError::Other(format!("cannot create temp file {}: {e}", temp.display())))
}

pub(crate) fn commit_download(
    temp: &std::path::Path,
    final_path: &std::path::Path,
) -> TeleResult<()> {
    match std::fs::rename(temp, final_path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(temp);
            Err(TeleError::Other(format!(
                "cannot move download into place at {}: {e}",
                final_path.display()
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_base(tag: &str) -> std::path::PathBuf {
        let base = std::env::temp_dir().join(format!("telecli-dl-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    #[test]
    fn sanitize_download_name_breaks_dotfiles_and_sensitive_names() {
        assert_eq!(sanitize_download_name(".bashrc"), "_.bashrc");
        assert_eq!(sanitize_download_name(".env"), "_.env");
        assert_eq!(sanitize_download_name("id_rsa"), "_id_rsa");
        assert_eq!(
            sanitize_download_name("authorized_keys"),
            "_authorized_keys"
        );
        assert_eq!(
            sanitize_download_name("AUTHORIZED_KEYS"),
            "_AUTHORIZED_KEYS"
        );
        assert_eq!(sanitize_download_name("report.pdf"), "report.pdf");
    }

    #[test]
    fn create_download_temp_returns_a_writable_handle() {
        use std::io::Write;
        let base = temp_base("handle");
        let temp = base.join(".x.part-1");
        let mut file = create_download_temp(&temp).unwrap();
        file.write_all(b"payload").unwrap();
        file.sync_all().unwrap();
        drop(file);
        assert_eq!(std::fs::read(&temp).unwrap(), b"payload");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&temp).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "downloaded media is private to the user");
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn save_checkpoint_refuses_a_symlink_target() {
        use std::os::unix::fs::symlink;
        let base = temp_base("checkpoint-link");
        let victim = base.join("victim.txt");
        std::fs::write(&victim, b"keep").unwrap();
        let link = base.join(".telecli-download-1.json");
        symlink(&victim, &link).unwrap();
        save_checkpoint(&link, 1, 5, 5).await;
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep");
        let _ = std::fs::remove_dir_all(&base);
    }
}
