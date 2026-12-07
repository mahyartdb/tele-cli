use grammers_client::tl;
use std::collections::HashMap;

use crate::client::{self, ClientGuard};
use crate::commands::credentials::creds_api_id;
use crate::entities;
use crate::error::tele_invocation;
use crate::error::{TeleError, TeleResult};
use crate::executor::{run_fanout, GlobalFlags};
use crate::output;

use super::*;
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ParticipantRole {
    Admin,
    Banned,
    Kicked,
    Recent,
}

pub(crate) fn parse_participant_role(role: Option<&str>) -> TeleResult<Option<ParticipantRole>> {
    match role {
        None => Ok(None),
        Some("admin") => Ok(Some(ParticipantRole::Admin)),
        Some("banned") => Ok(Some(ParticipantRole::Banned)),
        Some("kicked") => Ok(Some(ParticipantRole::Kicked)),
        Some("recent") => Ok(Some(ParticipantRole::Recent)),
        Some(other) => Err(TeleError::Usage(format!(
            "unknown role '{other}': use admin, banned, kicked, or recent"
        ))),
    }
}

pub(crate) fn participant_filter(
    role: Option<ParticipantRole>,
    search: Option<&str>,
) -> tl::enums::ChannelParticipantsFilter {
    use tl::enums::ChannelParticipantsFilter as F;
    use tl::types::{
        ChannelParticipantsBanned, ChannelParticipantsKicked, ChannelParticipantsSearch,
    };
    let q = search.unwrap_or_default().to_string();
    match role {
        Some(ParticipantRole::Admin) => F::ChannelParticipantsAdmins,
        Some(ParticipantRole::Banned) => {
            F::ChannelParticipantsBanned(ChannelParticipantsBanned { q })
        }
        Some(ParticipantRole::Kicked) => {
            F::ChannelParticipantsKicked(ChannelParticipantsKicked { q })
        }
        Some(ParticipantRole::Recent) | None => match search {
            Some(s) if !s.is_empty() => {
                F::ChannelParticipantsSearch(ChannelParticipantsSearch { q: s.to_string() })
            }
            _ => F::ChannelParticipantsRecent,
        },
    }
}

pub(crate) fn validate_role_search_combo(
    role: Option<ParticipantRole>,
    search: Option<&str>,
) -> TeleResult<()> {
    let has_search = search.is_some_and(|s| !s.trim().is_empty());
    if role == Some(ParticipantRole::Admin) && has_search {
        return Err(TeleError::Usage(
            "--search does not combine with --role admin: the Telegram admin filter has no search parameter".to_string(),
        ));
    }
    Ok(())
}

pub(crate) async fn participants(args: ParticipantsArgs, flags: &GlobalFlags) -> TeleResult<i32> {
    crate::chat_target::ChatTarget::parse_flag(&args.chat, "chat")?;
    crate::commands::validate_limit(args.limit, 10_000, "limit")?;
    let role = parse_participant_role(args.role.as_deref())?;
    let search = args
        .search
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    validate_role_search_combo(role, search.as_deref())?;
    let config_path = flags.config_path.clone();
    let dry_run = flags.dry_run;
    let json = flags.json;
    let jsonl = flags.jsonl;
    let limit = args.limit;
    let multi = crate::executor::select_accounts(flags)?.len() > 1;
    let envelope = run_fanout(flags, move |name| {
        let config_path = config_path.clone();
        let target = args.chat.clone();
        let search = search.clone();
        Box::pin(async move {
            if dry_run {
                return Ok(serde_json::json!({
                    "dry_run": true,
                    "chat": target,
                    "would": format!("list participants of chat {target}")
                }));
            }
            let guard = ClientGuard::connect(&name, creds_api_id()?, config_path.as_deref()).await?;
            client::authorize(&guard.client).await?;
            guard.rate_limiter.acquire().await;
            let chat = entities::resolve_peer(&guard.client, guard.session.as_ref(), &target)
                .await?;
            ensure_chat_peer(&chat, "participants")?;
            let chat_ref = entities::peer_ref(&chat).await.map_err(tele_invocation)?;
            let mut rows = Vec::new();
            if matches!(&chat, grammers_client::peer::Peer::Group(_))
                && !entities::is_channel(&chat)
            {
                if role.is_some() || search.is_some() {
                    return Err(TeleError::Usage(
                        "--role/--search filters require a channel or supergroup; basic groups list all members".to_string(),
                    ));
                }
                let chat_id = chat
                    .id()
                    .bare_id()
                    .ok_or_else(|| TeleError::Usage("peer id missing".to_string()))?;
                let full = guard
                    .client
                    .invoke(&tl::functions::messages::GetFullChat { chat_id })
                    .await
                    .map_err(tele_invocation)?;
                let tl::enums::messages::ChatFull::Full(full) = full;
                let users: HashMap<i64, tl::enums::User> =
                    full.users.into_iter().map(|u| (u.id(), u)).collect();
                let participants = match full.full_chat {
                    tl::enums::ChatFull::Full(f) => match f.participants {
                        tl::enums::ChatParticipants::Participants(p) => p.participants,
                        tl::enums::ChatParticipants::Forbidden(_) => {
                            return Err(TeleError::Other(
                                "participants unavailable for this chat".to_string(),
                            ));
                        }
                    },
                    tl::enums::ChatFull::ChannelFull(_) => {
                        return Err(TeleError::Other(
                            "participants unavailable for this chat".to_string(),
                        ));
                    }
                };
                let (mut basic_rows, missing) = participant_rows(&guard.client, &users, &participants);
                basic_rows.truncate(limit as usize);
                if missing > 0 {
                    output::log_line(
                        "warn",
                        &format!("{missing} participant(s) missing user data were skipped"),
                    );
                }
                rows = basic_rows;
            } else {
                let mut count = 0u32;
                let mut iter = guard
                    .client
                    .iter_participants(chat_ref)
                    .filter(participant_filter(role, search.as_deref()));
                while count < limit {
                    // One token per PAGE, not per participant: grammers
                    // fetches participants 100 at a time, so spending a
                    // token per row made a 500-member group cost 500
                    // tokens (minutes of limiter wait) for five round trips.
                    guard.rate_limiter.acquire_for_items(count as usize).await;
                    match iter.next().await.map_err(tele_invocation)? {
                        Some(p) => {
                            let peer = grammers_client::peer::Peer::User(p.user);
                            let mut row = crate::serialize::peer_key(&peer);
                            if let Some(obj) = row.as_object_mut() {
                                obj.insert("role".into(), serde_json::json!(role_name(&p.role)));
                            }
                            rows.push(row);
                            count += 1;
                        }
                        None => break}
                }
            }
            if !output::machine_mode(json, jsonl) {
                let table_rows: Vec<Vec<String>> = rows
                    .iter()
                    .map(|r| vec![
                        r["id"].to_string(),
                        r["username"].as_str().unwrap_or_default().to_string(),
                        r["name"].as_str().unwrap_or_default().to_string(),
                        r["role"].as_str().unwrap_or_default().to_string(),
                    ])
                    .collect();
                output::print_account_table(&name, multi, &["id", "username", "name", "role"], &table_rows)?;
            }
            Ok(serde_json::json!({"participants": rows}))
        })
    })
    .await?;
    crate::executor::finish(flags, &envelope)
}

pub(crate) const BANNED_RIGHT_NAMES: &[&str] = &[
    "view_messages",
    "send_messages",
    "send_media",
    "send_stickers",
    "send_gifs",
    "send_games",
    "send_inline",
    "embed_links",
    "send_polls",
    "change_info",
    "invite_users",
    "pin_messages",
    "manage_topics",
    "send_photos",
    "send_videos",
    "send_roundvideos",
    "send_audios",
    "send_voices",
    "send_docs",
    "send_plain",
    "edit_rank",
    "send_reactions",
];

pub(crate) const BANNED_BUILDER_RIGHT_NAMES: &[&str] = &[
    "view_messages",
    "send_messages",
    "send_media",
    "send_stickers",
    "send_gifs",
    "send_games",
    "send_inline",
    "embed_links",
    "send_polls",
    "change_info",
    "invite_users",
    "pin_messages",
];

pub(crate) fn needs_raw_ban(rights_entries: &[(String, bool)]) -> bool {
    rights_entries
        .iter()
        .any(|(right, _)| !BANNED_BUILDER_RIGHT_NAMES.contains(&right.as_str()))
}

pub(crate) fn reject_restriction_on_basic(
    peer: &grammers_client::peer::Peer,
    rights_entries: &[(String, bool)],
) -> TeleResult<()> {
    let is_basic =
        matches!(peer, grammers_client::peer::Peer::Group(_)) && !entities::is_channel(peer);
    let unsupported = rights_entries
        .iter()
        .any(|(right, _)| right != "view_messages");
    if is_basic && unsupported {
        return Err(TeleError::Usage(
            "restrictions other than view_messages require a channel or supergroup; basic groups support view_messages bans only".to_string(),
        ));
    }
    Ok(())
}

pub(crate) fn build_raw_banned_rights(
    ban: bool,
    rights_entries: &[(String, bool)],
    until_date: Option<i32>,
) -> tl::types::ChatBannedRights {
    let mut denied = std::collections::HashSet::new();
    if ban_defaults_view_messages(ban, rights_entries) {
        denied.insert("view_messages".to_string());
    }
    for (right, allowed) in rights_entries {
        if !allowed {
            denied.insert(right.clone());
        } else {
            denied.remove(right);
        }
    }
    let has = |name: &str| denied.contains(name);
    tl::types::ChatBannedRights {
        view_messages: has("view_messages"),
        send_messages: has("send_messages"),
        send_media: has("send_media"),
        send_stickers: has("send_stickers"),
        send_gifs: has("send_gifs"),
        send_games: has("send_games"),
        send_inline: has("send_inline"),
        embed_links: has("embed_links"),
        send_polls: has("send_polls"),
        change_info: has("change_info"),
        invite_users: has("invite_users"),
        pin_messages: has("pin_messages"),
        manage_topics: has("manage_topics"),
        send_photos: has("send_photos"),
        send_videos: has("send_videos"),
        send_roundvideos: has("send_roundvideos"),
        send_audios: has("send_audios"),
        send_voices: has("send_voices"),
        send_docs: has("send_docs"),
        send_plain: has("send_plain"),
        edit_rank: has("edit_rank"),
        send_reactions: has("send_reactions"),
        until_date: until_date.unwrap_or(0),
    }
}

/// grammers' `.duration()` re-reads the clock and adds unchecked i32, so an
/// exactly-cap duration accepted at parse time can overflow a second later.
/// Compute the clamped absolute date once instead and use `.until()`.
pub(crate) fn ban_until_date(secs: u32) -> i32 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    (now as i64 + i64::from(secs)).min(i64::from(i32::MAX)) as i32
}

pub(crate) fn ban_duration_cap() -> i64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    (i64::from(i32::MAX) - now as i64).max(0)
}

pub(crate) fn parse_ban_duration(duration: Option<&str>) -> TeleResult<Option<u32>> {
    match duration {
        None | Some("forever") => Ok(None),
        Some(raw) => {
            let secs: u64 = raw.parse().map_err(|_| {
                TeleError::Usage(format!(
                    "invalid --duration '{raw}': use seconds or 'forever'"
                ))
            })?;
            if secs == 0 {
                return Err(TeleError::Usage(
                    "--duration must be greater than 0 or 'forever'".to_string(),
                ));
            }
            // The cap rejection names no digits on purpose: TeleError::message()
            // scrubs 7-15 digit runs, so a "{secs}/{cap}" message reaches the
            // user as "[REDACTED] ... [REDACTED]".
            const CAP_MESSAGE: &str = "--duration exceeds the 32-bit until_date limit (2038/01/19); use a shorter duration or 'forever'";
            if secs > u32::MAX as u64 {
                return Err(TeleError::Usage(CAP_MESSAGE.to_string()));
            }
            let secs = secs as u32;
            let cap = ban_duration_cap();
            if i64::from(secs) > cap {
                return Err(TeleError::Usage(CAP_MESSAGE.to_string()));
            }
            Ok(Some(secs))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KickPlan {
    pub(crate) until_secs: Option<u32>,
    pub(crate) rights_entries: Vec<(String, bool)>,
}

// Anchor the absolute date at the RPC, not at validation: connect plus two
// peer resolutions can outlast a short ban, and a stale date bans for less.
pub(crate) fn kick_until_date(plan: &KickPlan) -> Option<i32> {
    plan.until_secs.map(ban_until_date)
}

pub(crate) fn kick_dry_run_payload(would: &str, plan: &KickPlan) -> serde_json::Value {
    let mut data = serde_json::json!({ "would": would });
    if let Some(secs) = plan.until_secs {
        data["duration"] = serde_json::json!(secs);
    }
    if !plan.rights_entries.is_empty() {
        data["rights"] = serde_json::json!(plan.rights_entries);
    }
    data
}

pub(crate) fn parse_banned_rights_csv(csv: &str) -> TeleResult<Vec<(String, bool)>> {
    let mut out: Vec<(String, bool)> = Vec::new();
    for part in csv.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let Some((name, value)) = part.split_once(':') else {
            return Err(TeleError::Usage(format!(
                "invalid rights entry '{part}': use name:true or name:false"
            )));
        };
        let name = name.trim();
        if !BANNED_RIGHT_NAMES.contains(&name) {
            return Err(TeleError::Usage(format!(
                "unknown right '{name}': use {}",
                BANNED_RIGHT_NAMES.join(",")
            )));
        }
        let allowed = match value.trim() {
            "true" => true,
            "false" => false,
            other => {
                return Err(TeleError::Usage(format!(
                    "invalid value '{other}' for right '{name}': use true or false"
                )))
            }
        };
        match out.iter_mut().find(|(right, _)| right.as_str() == name) {
            Some(entry) => entry.1 = allowed,
            None => out.push((name.to_string(), allowed)),
        }
    }
    Ok(out)
}

pub(crate) fn ban_defaults_view_messages(ban: bool, rights_entries: &[(String, bool)]) -> bool {
    ban && !rights_entries
        .iter()
        .any(|(right, _)| right == "view_messages")
}

pub(crate) fn reject_duration_on_basic(
    peer: &grammers_client::peer::Peer,
    until_secs: Option<u32>,
) -> TeleResult<()> {
    if until_secs.is_some()
        && matches!(peer, grammers_client::peer::Peer::Group(_))
        && !entities::is_channel(peer)
    {
        return Err(TeleError::Usage(
            "--duration is not supported on basic groups: Telegram timed bans apply to channels and supergroups only".to_string(),
        ));
    }
    Ok(())
}

pub(crate) fn reject_admin_subset_on_basic(
    peer: &grammers_client::peer::Peer,
    promote_with_subset: bool,
) -> TeleResult<()> {
    if promote_with_subset
        && matches!(peer, grammers_client::peer::Peer::Group(_))
        && !entities::is_channel(peer)
    {
        return Err(TeleError::Usage(
            "--rights/--preset are not supported on basic groups: basic groups only support full admin, so re-run without them".to_string(),
        ));
    }
    Ok(())
}

pub(crate) fn validate_kick(args: &KickArgs) -> TeleResult<KickPlan> {
    crate::chat_target::ChatTarget::parse_flag(&args.chat, "chat")?;
    crate::chat_target::ChatTarget::parse_flag(&args.user, "user")?;
    let rights_entries = match &args.rights {
        Some(csv) => {
            let entries = parse_banned_rights_csv(csv)?;
            if entries.is_empty() {
                return Err(TeleError::Usage(
                    "--rights must name at least one right:true|false pair".to_string(),
                ));
            }
            entries
        }
        None => Vec::new(),
    };
    if args.duration.is_some() && !args.ban && rights_entries.is_empty() {
        return Err(TeleError::Usage(
            "--duration requires --ban or --rights".to_string(),
        ));
    }
    let until_secs = parse_ban_duration(args.duration.as_deref())?;
    let allows_view_messages = rights_entries
        .iter()
        .any(|(right, allowed)| right == "view_messages" && *allowed);
    if args.ban && allows_view_messages {
        return Err(TeleError::Usage(
            "--ban conflicts with view_messages:true: --ban denies view_messages, so drop the explicit view_messages entry or pass view_messages:false".to_string(),
        ));
    }
    Ok(KickPlan {
        until_secs,
        rights_entries,
    })
}

pub(crate) async fn kick(args: KickArgs, flags: &GlobalFlags) -> TeleResult<i32> {
    let plan = validate_kick(&args)?;
    crate::executor::require_explicit_selection("chat kick", flags)?;
    let config_path = flags.config_path.clone();
    let dry_run = flags.dry_run;
    let ban = args.ban;
    let envelope = run_fanout(flags, move |name| {
        let config_path = config_path.clone();
        let target = args.chat.clone();
        let user = args.user.clone();
        let plan = plan.clone();
        Box::pin(async move {
            if dry_run {
                let would = format!("kick user {user} from chat {target}");
                let mut data = kick_dry_run_payload(&would, &plan);
                data["dry_run"] = serde_json::json!(true);
                data["chat"] = serde_json::json!(target);
                data["user"] = serde_json::json!(user);
                data["ban"] = serde_json::json!(ban);
                return Ok(data);
            }
            let until_secs = plan.until_secs;
            let guard =
                ClientGuard::connect(&name, creds_api_id()?, config_path.as_deref()).await?;
            client::authorize(&guard.client).await?;
            guard.rate_limiter.acquire().await;
            let chat =
                entities::resolve_peer(&guard.client, guard.session.as_ref(), &target).await?;
            ensure_chat_peer(&chat, "kick")?;
            let user_peer =
                entities::resolve_peer(&guard.client, guard.session.as_ref(), &user).await?;
            let chat_ref = entities::peer_ref(&chat).await.map_err(tele_invocation)?;
            let user_ref = entities::peer_ref(&user_peer)
                .await
                .map_err(tele_invocation)?;
            if !ban && plan.rights_entries.is_empty() && until_secs.is_none() {
                // On a channel or supergroup grammers' kick is two RPCs: a
                // 60 s timed ban, then a bare unban that replaces the
                // participant's other restrictions with the chat defaults.
                let is_channel = entities::is_channel(&chat);
                if is_channel {
                    guard.rate_limiter.acquire().await;
                }
                guard
                    .client
                    .kick_participant(chat_ref, user_ref)
                    .await
                    .map_err(tele_invocation)?;
                let mut data = serde_json::json!({"chat": target, "user": user, "kicked": true});
                if is_channel {
                    data["note"] = serde_json::json!("kick lifts any existing ban or restriction on this user; use --ban to deny view_messages");
                }
                return Ok(data);
            }
            reject_duration_on_basic(&chat, until_secs)?;
            reject_restriction_on_basic(&chat, &plan.rights_entries)?;
            let until_date = kick_until_date(&plan);
            if needs_raw_ban(&plan.rights_entries) {
                let rights = build_raw_banned_rights(ban, &plan.rights_entries, until_date);
                guard
                    .client
                    .invoke(&tl::functions::channels::EditBanned {
                        channel: entities::input_channel(&chat)
                            .await
                            .map_err(tele_invocation)?,
                        participant: entities::input_peer(&user_peer)
                            .await
                            .map_err(tele_invocation)?,
                        banned_rights: tl::enums::ChatBannedRights::Rights(rights),
                    })
                    .await
                    .map_err(tele_invocation)?;
                return Ok(ban_result(
                    &target,
                    &user,
                    ban,
                    until_date,
                    &plan.rights_entries,
                ));
            }
            let mut call = guard.client.set_banned_rights(chat_ref, user_ref);
            for (right, allowed) in &plan.rights_entries {
                call = match right.as_str() {
                    "view_messages" => call.view_messages(*allowed),
                    "send_messages" => call.send_messages(*allowed),
                    "send_media" => call.send_media(*allowed),
                    "send_stickers" => call.send_stickers(*allowed),
                    "send_gifs" => call.send_gifs(*allowed),
                    "send_games" => call.send_games(*allowed),
                    "send_inline" => call.send_inline(*allowed),
                    "embed_links" => call.embed_link_previews(*allowed),
                    "send_polls" => call.send_polls(*allowed),
                    "change_info" => call.change_info(*allowed),
                    "invite_users" => call.invite_users(*allowed),
                    "pin_messages" => call.pin_messages(*allowed),
                    _ => call,
                };
            }
            // --ban forces view_messages=false only when the --rights CSV
            // does not set view_messages explicitly (an explicit view_messages
            // value must win over the --ban default).
            if ban_defaults_view_messages(ban, &plan.rights_entries) {
                call = call.view_messages(false);
            }
            if let Some(date) = until_date {
                call = call.until(date);
            }
            call.await.map_err(tele_invocation)?;
            Ok(ban_result(
                &target,
                &user,
                ban,
                until_date,
                &plan.rights_entries,
            ))
        })
    })
    .await?;
    crate::executor::finish(flags, &envelope)
}

pub(crate) fn ban_result(
    chat: &str,
    user: &str,
    ban: bool,
    until_date: Option<i32>,
    rights_entries: &[(String, bool)],
) -> serde_json::Value {
    let mut data = serde_json::json!({
        "chat": chat,
        "user": user,
        "kicked": true,
        "banned": ban});
    if let Some(date) = until_date {
        data["until"] = serde_json::json!(date);
    }
    if !rights_entries.is_empty() {
        let denied: Vec<&str> = rights_entries
            .iter()
            .filter(|(_, allowed)| !allowed)
            .map(|(right, _)| right.as_str())
            .collect();
        data["restricted"] = serde_json::json!(denied);
    }
    data
}

pub(crate) const ADMIN_RANK_MAX_UTF16: usize = 16;

pub(crate) fn validate_admin(args: &AdminArgs) -> TeleResult<()> {
    crate::chat_target::ChatTarget::parse_flag(&args.chat, "chat")?;
    crate::chat_target::ChatTarget::parse_flag(&args.user, "user")?;
    if args.promote && args.demote {
        return Err(TeleError::Usage(
            "--promote and --demote are mutually exclusive".to_string(),
        ));
    }
    if !args.promote && !args.demote {
        return Err(TeleError::Usage(
            "--promote or --demote required".to_string(),
        ));
    }
    if args.preset.is_some() && args.rights.is_some() {
        return Err(TeleError::Usage(
            "--preset and --rights are mutually exclusive".to_string(),
        ));
    }
    if args.demote && (args.preset.is_some() || args.rights.is_some()) {
        // Demotion revokes all rights; preset/rights would be silently
        // discarded by resolve_admin_rights, so reject the misleading combo.
        return Err(TeleError::Usage(
            "--demote revokes all admin rights and takes no --preset/--rights".to_string(),
        ));
    }
    if args.demote && args.title.is_some() {
        return Err(TeleError::Usage(
            "--demote takes no --title: the rank applies to admins only".to_string(),
        ));
    }
    if let Some(title) = &args.title {
        let units = title.trim().encode_utf16().count();
        if units == 0 || units > ADMIN_RANK_MAX_UTF16 {
            return Err(TeleError::Usage(format!(
                "--title must be 1-{ADMIN_RANK_MAX_UTF16} UTF-16 units (Telegram's admin rank cap)"
            )));
        }
    }
    if let Some(preset) = &args.preset {
        if preset != "moderator" && preset != "editor" && preset != "admin" {
            return Err(TeleError::Usage(format!(
                "unknown preset '{}': use moderator, editor, or admin",
                preset
            )));
        }
    }
    if let Some(rights) = &args.rights {
        // An empty --rights would promote with an all-false rights map —
        // a silent no-op promotion; require at least one right.
        let has_any = rights.split(',').any(|part| !part.trim().is_empty());
        if !has_any {
            return Err(TeleError::Usage(
                "--rights must name at least one right; for a demotion use --demote".to_string(),
            ));
        }
    }
    Ok(())
}

pub(crate) fn admin_dry_run_payload(
    would: &str,
    args: &AdminArgs,
    rights: &AdminRights,
) -> serde_json::Value {
    let mut data = serde_json::json!({ "would": would });
    if let Some(preset) = &args.preset {
        data["preset"] = serde_json::json!(preset);
    }
    if let Some(rights_csv) = &args.rights {
        data["rights"] = serde_json::json!(rights_csv
            .split(',')
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .collect::<Vec<_>>());
    }
    if let Some(title) = &args.title {
        data["title"] = serde_json::json!(title.trim());
    }
    if !args.demote {
        data["granted"] = serde_json::json!(granted_right_names(rights));
    }
    data
}

pub(crate) fn granted_right_names(rights: &AdminRights) -> Vec<&'static str> {
    let mut names = Vec::new();
    let mut push = |on: bool, name: &'static str| {
        if on {
            names.push(name);
        }
    };
    push(rights.change_info, "change_info");
    push(rights.post_messages, "post");
    push(rights.edit_messages, "edit");
    push(rights.delete_messages, "delete");
    push(rights.ban_users, "ban");
    push(rights.invite_users, "invite");
    push(rights.pin_messages, "pin");
    push(rights.add_admins, "add_admins");
    push(rights.manage_call, "manage_call");
    push(rights.anonymous, "anonymous");
    push(rights.other, "other");
    push(rights.manage_topics, "manage_topics");
    push(rights.post_stories, "post_stories");
    push(rights.edit_stories, "edit_stories");
    push(rights.delete_stories, "delete_stories");
    push(rights.manage_direct_messages, "manage_direct_messages");
    push(rights.manage_ranks, "manage_ranks");
    names
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AdminRights {
    pub(crate) change_info: bool,
    pub(crate) post_messages: bool,
    pub(crate) edit_messages: bool,
    pub(crate) delete_messages: bool,
    pub(crate) ban_users: bool,
    pub(crate) invite_users: bool,
    pub(crate) pin_messages: bool,
    pub(crate) add_admins: bool,
    pub(crate) manage_call: bool,
    pub(crate) anonymous: bool,
    pub(crate) other: bool,
    pub(crate) manage_topics: bool,
    pub(crate) post_stories: bool,
    pub(crate) edit_stories: bool,
    pub(crate) delete_stories: bool,
    pub(crate) manage_direct_messages: bool,
    pub(crate) manage_ranks: bool,
}

impl AdminRights {
    pub(crate) fn none() -> Self {
        Self {
            change_info: false,
            post_messages: false,
            edit_messages: false,
            delete_messages: false,
            ban_users: false,
            invite_users: false,
            pin_messages: false,
            add_admins: false,
            manage_call: false,
            anonymous: false,
            other: false,
            manage_topics: false,
            post_stories: false,
            edit_stories: false,
            delete_stories: false,
            manage_direct_messages: false,
            manage_ranks: false,
        }
    }

    pub(crate) fn all() -> Self {
        Self::none().with_all_set()
    }

    pub(crate) fn with_all_set(mut self) -> Self {
        self.change_info = true;
        self.post_messages = true;
        self.edit_messages = true;
        self.delete_messages = true;
        self.ban_users = true;
        self.invite_users = true;
        self.pin_messages = true;
        self.add_admins = true;
        self.manage_call = true;
        self.other = true;
        self.manage_topics = true;
        self.post_stories = true;
        self.edit_stories = true;
        self.delete_stories = true;
        self.manage_direct_messages = true;
        self.manage_ranks = true;
        self
    }

    pub(crate) fn moderator() -> Self {
        Self {
            delete_messages: true,
            ban_users: true,
            invite_users: true,
            pin_messages: true,
            manage_topics: true,
            ..Self::none()
        }
    }

    pub(crate) fn editor() -> Self {
        Self {
            change_info: true,
            post_messages: true,
            edit_messages: true,
            delete_messages: true,
            invite_users: true,
            pin_messages: true,
            manage_topics: true,
            ..Self::none()
        }
    }

    pub(crate) fn from_string(s: &str) -> TeleResult<Self> {
        let mut rights = Self::none();
        for part in s.split(',') {
            let part = part.trim();
            match part {
                "change_info" => rights.change_info = true,
                "post" => rights.post_messages = true,
                "edit" => rights.edit_messages = true,
                "delete" => rights.delete_messages = true,
                "ban" => rights.ban_users = true,
                "invite" => rights.invite_users = true,
                "pin" => rights.pin_messages = true,
                "add_admins" => rights.add_admins = true,
                "manage_call" => rights.manage_call = true,
                "anonymous" => rights.anonymous = true,
                "other" => rights.other = true,
                "manage_topics" => rights.manage_topics = true,
                "post_stories" => rights.post_stories = true,
                "edit_stories" => rights.edit_stories = true,
                "delete_stories" => rights.delete_stories = true,
                "manage_direct_messages" => rights.manage_direct_messages = true,
                "manage_ranks" => rights.manage_ranks = true,
                "" => {}
                _ => {
                    return Err(TeleError::Usage(format!(
                        "unknown right '{}': use change_info,post,edit,delete,ban,invite,pin,add_admins,manage_call,anonymous,other,manage_topics,post_stories,edit_stories,delete_stories,manage_direct_messages,manage_ranks",
                        part
                    )))
                }
            }
        }
        Ok(rights)
    }

    pub(crate) fn to_raw(self) -> tl::enums::ChatAdminRights {
        tl::enums::ChatAdminRights::Rights(tl::types::ChatAdminRights {
            change_info: self.change_info,
            post_messages: self.post_messages,
            edit_messages: self.edit_messages,
            delete_messages: self.delete_messages,
            ban_users: self.ban_users,
            invite_users: self.invite_users,
            pin_messages: self.pin_messages,
            add_admins: self.add_admins,
            manage_call: self.manage_call,
            anonymous: self.anonymous,
            other: self.other,
            manage_topics: self.manage_topics,
            post_stories: self.post_stories,
            edit_stories: self.edit_stories,
            delete_stories: self.delete_stories,
            manage_direct_messages: self.manage_direct_messages,
            manage_ranks: self.manage_ranks,
        })
    }

    pub(crate) fn needs_raw_edit_admin(self) -> bool {
        self.other
            || self.manage_topics
            || self.post_stories
            || self.edit_stories
            || self.delete_stories
            || self.manage_direct_messages
            || self.manage_ranks
    }

    pub(crate) fn is_full_set(self) -> bool {
        self == Self::all()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AdminRoute {
    Builder,
    Raw,
    RefuseBasicGroup,
}

pub(crate) fn admin_route(rights: &AdminRights, basic_group: bool) -> AdminRoute {
    if rights.needs_raw_edit_admin() && !(basic_group && rights.is_full_set()) {
        if basic_group {
            return AdminRoute::RefuseBasicGroup;
        }
        return AdminRoute::Raw;
    }
    AdminRoute::Builder
}

pub(crate) fn reject_admin_title_on_basic(basic_group: bool, has_title: bool) -> TeleResult<()> {
    if basic_group && has_title {
        return Err(TeleError::Usage(
            "--title is not supported on basic groups: Telegram admin ranks apply to channels and supergroups only".to_string(),
        ));
    }
    Ok(())
}

pub(crate) fn resolve_admin_rights(args: &AdminArgs) -> TeleResult<AdminRights> {
    if args.demote {
        return Ok(AdminRights::none());
    }
    if let Some(preset) = &args.preset {
        return Ok(match preset.as_str() {
            "moderator" => AdminRights::moderator(),
            "editor" => AdminRights::editor(),
            "admin" => AdminRights::all(),
            other => {
                return Err(TeleError::Usage(format!(
                    "unknown admin preset '{other}': use moderator, editor, or admin"
                )))
            }
        });
    }
    if let Some(rights_str) = &args.rights {
        return AdminRights::from_string(rights_str);
    }
    Ok(AdminRights::all())
}

pub(crate) async fn admin(args: AdminArgs, flags: &GlobalFlags) -> TeleResult<i32> {
    validate_admin(&args)?;
    crate::executor::require_explicit_selection("chat admin", flags)?;
    let config_path = flags.config_path.clone();
    let dry_run = flags.dry_run;
    let promote = args.promote;
    let demote = args.demote;
    let rights = resolve_admin_rights(&args)?;
    let envelope = run_fanout(flags, move |name| {
        let config_path = config_path.clone();
        let target = args.chat.clone();
        let user = args.user.clone();
        let title = args.title.clone();
        let subset_promote = args.promote && (args.preset.is_some() || args.rights.is_some());
        let mut dry_run_data = admin_dry_run_payload(
            &format!("change admin status of user {user} in chat {target}"),
            &args,
            &rights,
        );
        dry_run_data["dry_run"] = serde_json::json!(true);
        dry_run_data["chat"] = serde_json::json!(target);
        dry_run_data["user"] = serde_json::json!(user);
        dry_run_data["promote"] = serde_json::json!(promote);
        dry_run_data["demote"] = serde_json::json!(demote);
        Box::pin(async move {
            if dry_run {
                return Ok(dry_run_data);
            }
            let guard =
                ClientGuard::connect(&name, creds_api_id()?, config_path.as_deref()).await?;
            client::authorize(&guard.client).await?;
            guard.rate_limiter.acquire().await;
            let chat =
                entities::resolve_peer(&guard.client, guard.session.as_ref(), &target).await?;
            ensure_chat_peer(&chat, "chat")?;
            let user_peer =
                entities::resolve_peer(&guard.client, guard.session.as_ref(), &user).await?;
            let basic_group = matches!(&chat, grammers_client::peer::Peer::Group(_))
                && !entities::is_channel(&chat);
            reject_admin_title_on_basic(basic_group, title.is_some())?;
            match admin_route(&rights, basic_group) {
                AdminRoute::RefuseBasicGroup => {
                    return Err(TeleError::Usage(
                        "admin rights other, manage_topics, post_stories, edit_stories, delete_stories, manage_direct_messages, and manage_ranks require a channel or supergroup".to_string(),
                    ));
                }
                AdminRoute::Raw => {
                    guard
                        .client
                        .invoke(&tl::functions::channels::EditAdmin {
                            channel: entities::input_channel(&chat)
                                .await
                                .map_err(tele_invocation)?,
                            user_id: entities::input_user(&user_peer)
                                .await
                                .map_err(tele_invocation)?,
                            admin_rights: rights.to_raw(),
                            rank: title,
                        })
                        .await
                        .map_err(tele_invocation)?;
                    return Ok(serde_json::json!({
                        "chat": target,
                        "user": user,
                        "promote": promote,
                        "demote": demote}));
                }
                AdminRoute::Builder => {}
            }
            let chat_ref = entities::peer_ref(&chat).await.map_err(tele_invocation)?;
            let user_ref = entities::peer_ref(&user_peer)
                .await
                .map_err(tele_invocation)?;
            reject_admin_subset_on_basic(&chat, subset_promote)?;
            let mut builder = guard.client.set_admin_rights(chat_ref, user_ref);
            builder = builder
                .change_info(rights.change_info)
                .post_messages(rights.post_messages)
                .edit_messages(rights.edit_messages)
                .delete_messages(rights.delete_messages)
                .ban_users(rights.ban_users)
                .invite_users(rights.invite_users)
                .pin_messages(rights.pin_messages)
                .add_admins(rights.add_admins)
                .manage_call(rights.manage_call)
                .anonymous(rights.anonymous);
            if let Some(t) = &title {
                builder = builder.rank(t.clone());
            }
            builder.await.map_err(tele_invocation)?;
            Ok(serde_json::json!({
                "chat": target,
                "user": user,
                "promote": promote,
                "demote": demote}))
        })
    })
    .await?;
    crate::executor::finish(flags, &envelope)
}

pub(crate) fn role_name(role: &grammers_client::peer::Role) -> &'static str {
    match role {
        grammers_client::peer::Role::Creator(_) => "creator",
        grammers_client::peer::Role::Admin(_) => "admin",
        grammers_client::peer::Role::Banned(_) => "banned",
        grammers_client::peer::Role::User(_) => "member",
        grammers_client::peer::Role::Left(_) => "left",
        _ => "unknown",
    }
}

pub(crate) fn participant_rows(
    client: &grammers_client::Client,
    users: &HashMap<i64, tl::enums::User>,
    participants: &[tl::enums::ChatParticipant],
) -> (Vec<serde_json::Value>, usize) {
    let mut rows = Vec::new();
    let mut missing = 0usize;
    for participant in participants {
        let role = match participant {
            tl::enums::ChatParticipant::Creator(_) => "creator",
            tl::enums::ChatParticipant::Admin(_) => "admin",
            tl::enums::ChatParticipant::Participant(_) => "member",
        };
        match users.get(&participant.user_id()) {
            Some(user) => {
                let peer = grammers_client::peer::Peer::User(
                    grammers_client::peer::User::from_raw(client, user.clone()),
                );
                let mut row = crate::serialize::peer_key(&peer);
                if let Some(obj) = row.as_object_mut() {
                    obj.insert("role".into(), serde_json::json!(role));
                }
                rows.push(row);
            }
            None => missing += 1,
        }
    }
    (rows, missing)
}

pub(crate) fn admin_rights_row(raw: &tl::types::ChatAdminRights) -> serde_json::Value {
    serde_json::json!({
        "change_info": raw.change_info,
        "post_messages": raw.post_messages,
        "edit_messages": raw.edit_messages,
        "delete_messages": raw.delete_messages,
        "ban_users": raw.ban_users,
        "invite_users": raw.invite_users,
        "pin_messages": raw.pin_messages,
        "add_admins": raw.add_admins,
        "manage_call": raw.manage_call,
        "anonymous": raw.anonymous,
        "other": raw.other,
        "manage_topics": raw.manage_topics,
    })
}

pub(crate) fn banned_rights_row(raw: &tl::types::ChatBannedRights) -> serde_json::Value {
    let until = chrono::DateTime::from_timestamp(raw.until_date as i64, 0)
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_else(|| "1970-01-01T00:00:00+00:00".to_string());
    serde_json::json!({
        "view_messages": raw.view_messages,
        "send_messages": raw.send_messages,
        "send_media": raw.send_media,
        "send_stickers": raw.send_stickers,
        "send_gifs": raw.send_gifs,
        "send_games": raw.send_games,
        "send_inline": raw.send_inline,
        "embed_links": raw.embed_links,
        "send_polls": raw.send_polls,
        "change_info": raw.change_info,
        "invite_users": raw.invite_users,
        "pin_messages": raw.pin_messages,
        "manage_topics": raw.manage_topics,
        "send_photos": raw.send_photos,
        "send_videos": raw.send_videos,
        "send_roundvideos": raw.send_roundvideos,
        "send_audios": raw.send_audios,
        "send_voices": raw.send_voices,
        "send_docs": raw.send_docs,
        "send_plain": raw.send_plain,
        "edit_rank": raw.edit_rank,
        "send_reactions": raw.send_reactions,
        "until_date": until,
    })
}

pub(crate) fn validate_permissions(args: &PermissionsArgs) -> TeleResult<()> {
    crate::chat_target::ChatTarget::parse_flag(&args.chat, "chat")?;
    crate::chat_target::ChatTarget::parse_flag(&args.user, "user")?;
    Ok(())
}

pub(crate) fn permissions_serve_dry_run(args: &PermissionsArgs) -> TeleResult<serde_json::Value> {
    Ok(serde_json::json!({
        "dry_run": true,
        "chat": args.chat,
        "user": args.user,
        "would": format!("read back rights of {} in chat {}", args.user, args.chat)
    }))
}

pub(crate) async fn permissions_core(
    shares: &crate::client::ServeShares,
    params: PermissionsParams,
) -> TeleResult<serde_json::Value> {
    shares.rate_limiter.acquire().await;
    let chat =
        entities::resolve_peer(&shares.client, shares.session.as_ref(), &params.chat).await?;
    ensure_chat_peer(&chat, "permissions")?;
    let user_peer =
        entities::resolve_peer(&shares.client, shares.session.as_ref(), &params.user).await?;
    let mut row = serde_json::json!({
        "chat": params.chat,
        "user": params.user,
    });
    if entities::is_channel(&chat) {
        let chat_ref = entities::peer_ref(&chat).await.map_err(tele_invocation)?;
        let participant = entities::input_peer(&user_peer)
            .await
            .map_err(tele_invocation)?;
        let result: tl::enums::channels::ChannelParticipant = shares
            .client
            .invoke(&tl::functions::channels::GetParticipant {
                channel: chat_ref.into(),
                participant,
            })
            .await
            .map_err(tele_invocation)?;
        let tl::enums::channels::ChannelParticipant::Participant(full) = result;
        match full.participant {
            tl::enums::ChannelParticipant::Admin(p) => {
                let tl::enums::ChatAdminRights::Rights(rights) = &p.admin_rights;
                row["role"] = serde_json::json!("admin");
                row["admin_rights"] = admin_rights_row(rights);
                row["rank"] = p.rank.clone().into();
                row["can_edit"] = serde_json::json!(p.can_edit);
                row["promoted_by"] = serde_json::json!(p.promoted_by);
            }
            tl::enums::ChannelParticipant::Banned(p) => {
                let tl::enums::ChatBannedRights::Rights(rights) = &p.banned_rights;
                row["role"] = serde_json::json!("banned");
                row["banned_rights"] = banned_rights_row(rights);
                row["kicked_by"] = serde_json::json!(p.kicked_by);
            }
            tl::enums::ChannelParticipant::Creator(p) => {
                row["role"] = serde_json::json!("creator");
                row["admin_rights"] = match p.admin_rights {
                    tl::enums::ChatAdminRights::Rights(ref r) => admin_rights_row(r),
                };
                row["rank"] = p.rank.clone().into();
            }
            _ => {
                row["role"] = serde_json::json!("member");
            }
        }
    } else {
        // Basic groups: Telegram only exposes the participant role there.
        let chat_ref = entities::peer_ref(&chat).await.map_err(tele_invocation)?;
        let user_ref = entities::peer_ref(&user_peer)
            .await
            .map_err(tele_invocation)?;
        let perms = shares
            .client
            .get_permissions(chat_ref, user_ref)
            .await
            .map_err(tele_invocation)?;
        row["role"] = serde_json::json!(if perms.is_creator() {
            "creator"
        } else if perms.is_admin() {
            "admin"
        } else if perms.is_banned() {
            "banned"
        } else if perms.has_left() {
            "left"
        } else {
            "member"
        });
        row["detail"] = serde_json::json!("basic groups expose the role only; full rights read-back requires a channel or supergroup");
    }
    Ok(row)
}

pub(crate) async fn permissions(args: PermissionsArgs, flags: &GlobalFlags) -> TeleResult<i32> {
    validate_permissions(&args)?;
    crate::executor::require_explicit_selection("chat permissions", flags)?;
    let config_path = flags.config_path.clone();
    let dry_run = flags.dry_run;
    let json = flags.json;
    let jsonl = flags.jsonl;
    let multi = crate::executor::select_accounts(flags)?.len() > 1;
    let envelope = crate::executor::run_fanout(flags, move |name| {
        let config_path = config_path.clone();
        let args = args.clone();
        Box::pin(async move {
            if dry_run {
                return permissions_serve_dry_run(&args);
            }
            let guard = crate::client::ClientGuard::connect(
                &name,
                crate::commands::credentials::creds_api_id()?,
                config_path.as_deref(),
            )
            .await?;
            crate::client::authorize(&guard.client).await?;
            let row = permissions_core(&guard.shares(), PermissionsParams::from(&args)).await?;
            if !output::machine_mode(json, jsonl) {
                output::print_account_table(
                    &name,
                    multi,
                    &["field", "value"],
                    &permissions_table_rows(&row),
                )?;
            }
            Ok(row)
        })
    })
    .await?;
    crate::executor::finish(flags, &envelope)
}

pub(crate) fn permissions_table_rows(row: &serde_json::Value) -> Vec<Vec<String>> {
    let cell = |v: &serde_json::Value| match v {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let mut rows = Vec::new();
    for key in ["role", "rank", "can_edit", "promoted_by", "kicked_by"] {
        if let Some(v) = row.get(key) {
            rows.push(vec![key.to_string(), cell(v)]);
        }
    }
    for key in ["admin_rights", "banned_rights"] {
        let Some(obj) = row.get(key).and_then(|v| v.as_object()) else {
            continue;
        };
        let on: Vec<&str> = obj
            .iter()
            .filter(|(_, v)| v.as_bool() == Some(true))
            .map(|(k, _)| k.as_str())
            .collect();
        rows.push(vec![
            key.to_string(),
            if on.is_empty() {
                "none".into()
            } else {
                on.join(",")
            },
        ]);
    }
    if let Some(detail) = row["detail"].as_str() {
        rows.push(vec!["detail".to_string(), detail.to_string()]);
    }
    rows
}
