# CLI contract

This file defines the public interface for humans and agents. The `--json` shapes and exit codes documented here are commitments: new fields may appear, but a renamed key, a removed command, or a changed exit-code meaning requires a major version. Stderr carries freeform `[level] message` log lines only (see `docs/observability.md`); machine output goes to stdout only.

## Invocation

```
tele [GLOBAL] GROUP COMMAND [ARGS]

Globals (root callback, inherited):
  --account NAME     repeatable; NAME or all
  --tag TAG          repeatable; union with --account
  --parallel N       default config parallel_max (1 when unset); max 32 (values outside 1..=32 exit with usage error); caps concurrent account tasks, never intra-account work
  --json             machine output on stdout
  --jsonl            machine output: JSON lines (one-shot commands emit a single envelope line; only `tele listen` emits one record per event)
  --fields FIELDS    project machine-output rows to comma-separated dotted fields (requires --json/--jsonl; unknown fields are usage errors — on `tele listen` a path whose first segment is not a streamed-row field fails at once, while a known field that no row ever carried is reported once at stream end)
  --quiet / -q
  --verbose / -v     maps to log level
  --dry-run
  --config PATH
```

Per-account runtime budget (CLI fan-out): each account task gets a 300s deadline; on expiry the account's work is cancelled (dropped mid-await, never left running) and the row reports a `Timeout` failure (exit 3). `msg download`, `msg export`, `story send`, and `takeout export` are the documented no-budget lanes: they run to completion exactly like the serve lane table below, because a 5-minute kill mid-transfer contradicts "streams until completion".

An empty account selection (no `--account`, no `--tag`) is a usage error for mutating commands, `tele listen`, and takeout — they call `require_explicit_selection` and exit 1. Most read-only commands (`msg get`, `msg search`, `profile get`, `account status`, and the list/read-back commands under dialog/contact/chat/sticker/story, `privacy get`, and read-only `raw` methods) instead fan out across every session by default. Read-only commands that still demand a selection: `msg download`, `msg export` (exactly one account), `cache search`, `cache stats`, `chat permissions`, and `account ttl` (`--get` and `--set` alike). `msg vote` and `msg click` skip the guard under `--dry-run`: they preview offline with no selection, where `msg send --dry-run` still exits 1. `tele serve` with no selection serves every account, validated to 1..=32. Exceptions that never require a selection: `tele account list` and `tele account add`.

## Configuration precedence

Sources resolve in the order `argv > env > file > default`:

- `argv`: `--config PATH` selects the config file; `--parallel N` overrides `parallel_max`; `--account`/`--tag` select sessions; `-v`/`-q`/`--json` override logging and output selection.
- `env`: `TELE_APP_DIR` overrides the default app-data directory (outside per-user paths it additionally requires `--allow-insecure-app-dir`); `TELE_API_ID`/`TELE_API_HASH` override the `.env` file values; `TELE_PHONE` supplies the login phone when `--phone` is absent; `TELE_LOG` selects the log level when neither `-v` nor `-q` is given (`TELE_LOG=trace` additionally requires `--allow-trace` or `TELE_ALLOW_TRACE=1`). Empty or whitespace-only values are ignored (the next lower source wins).
- `file`: `config.toml` supplies `parallel_max` (clamped to 1..=32), accounts, tags, and proxy defaults; the app-data `.env` file supplies `TELE_API_ID`/`TELE_API_HASH` when the process environment does not.
- `default`: `parallel_max` 1, flood sleep threshold 60s, transport IO errors treated as a 1s flood wait, logging off (freeform `[info]`/`[warn]`/`[error]` lines still print subject to the `-q` floor).

Level flags resolve `-q` > `-v`/`-vv` > `TELE_LOG` > off: `-q` forces the error floor even when `TELE_LOG=debug` is set, and `-v` forces info even when `TELE_LOG` says otherwise.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | All selected accounts succeeded (or dry-run) |
| 1 | Usage / validation (bad flags, unknown account, bad JSON args) |
| 2 | Partial: some accounts succeeded, some failed - or an account operation partially completed (e.g. `msg delete` removed fewer than requested). The exception is `listen` with `--fields`: a projection failure invalidates every row shape, so a run that would otherwise exit 2 exits 1 instead |
| 3 | All selected accounts failed (Telegram / IO) |
| 4 | Auth required (not logged in, 2FA needed and not supplied) |
| 130 | Interrupted (SIGINT). On the streaming commands (`listen`, `serve`) the process first grants about 1 s for output rows already queued to reach stdout |
| 0 | Broken stdout pipe (head -cutoff convention) — maps to success |

Telegram errors never produce exit code 1. They produce 3, or 4 when login is required. When every selected account fails, precedence is: auth (4) outranks Telegram/IO (3), which outranks usage (1). Otherwise exit 1 normally means all failures were usage failures; the one exception is `listen --fields`, where a requested field that no streamed row ever carried (or a path outside the known row fields, which fails on the first row) turns an otherwise successful or partial run into a usage exit (1). When every selected account fails, the projection failure is just one of the failures, so the precedence above still applies.

## `--json` envelope (one-shot)

In `--json` mode stdout carries exactly one JSON object, UTF-8 encoded, not pretty-printed. Logs never appear on stdout.

```json
{
  "ok": true,
  "command": "msg send",
  "dry_run": false,
  "results": [
    {
      "account": "work",
      "ok": true,
      "data": {},
      "error": null
    }
  ]
}
```

When `ok` is false, `error` carries this shape:

```json
{
  "type": "InvocationError",
  "message": "A wait of 17 seconds is required",
  "seconds": 17
}
```

`seconds` appears on any RPC 420 error that carries a wait value (including `FLOOD_WAIT`, `SLOWMODE_WAIT`, `FLOOD_PREMIUM_WAIT_X`, etc.) and carries the wait length in seconds.

RPC-backed `InvocationError` objects also carry the raw Telegram RPC identity as additive keys:

```json
{
  "type": "InvocationError",
  "message": "rpc error 400: CHAT_INVALID",
  "code": 400,
  "name": "CHAT_INVALID"
}
```

`code` and `name` appear only when the failure maps to a Telegram RPC error. Match your script on these keys, not on `message` text.

Pre-flight failures happen before any account runs. They cover usage validation, config loading and parsing, and account selection. With `--json` or `--jsonl`, they still emit one envelope on stdout: `ok` is false, `results` is empty, and a top-level `error` object carries the same fields as `results[].error`. Clap parse errors (an unknown subcommand or a missing required flag) and the `--json`/`--jsonl` conflict emit the same envelope on stdout when either flag is present.

For one-shot commands, `--jsonl` behaves exactly like `--json`: one envelope line on stdout, which is valid JSONL. Only `tele listen` emits one record per event (see below). Envelope `error.message` strings contain no ANSI escapes.

```json
{
  "ok": false,
  "command": "account list",
  "dry_run": false,
  "results": [],
  "error": {
    "type": "ConfigError",
    "message": "failed to parse config.toml: ..."
  }
}
```

Rules:

- `data` grows additively per command. Document new keys in this file when you add them.
- `account list --json` also emits a top-level `accounts` array holding the same rows as `results[].data` (each `{"name","tags","session"}`). The array duplicates the data, so consumers should read `results`. `session` is `"present"` (a logged-in session), `"empty"` (a session file with no login), or `"unknown"` (the session file exists but could not be read; a stderr warning carries the cause).
- Telegram objects are serialized through an allowlist (`id`, `date`, `message`, `peer`, and more). Raw `api_hash`, session data, and auth keys never appear in output.
- With `--dry-run`: `ok` is true, `dry_run` is true, and no network call is made. Every dry-run `results[].data` carries additive `dry_run`, a human-readable `would` string describing the exact intended action (built from the command's argument values), and the command's own argument keys. `account add` and `tele listen` follow the same `would` convention where applicable.
- Message objects may carry `media_kind` (`photo`, `document`, `sticker`, `poll`, and more) and `media_label` (a filename, emoji, or poll question; null when the kind has none), alongside the legacy colon-joined `media` string.
- When the message carries poll or checklist media, the row also carries an additive `poll` or `todo` object (question/options/voters, or title/items/completion flags) next to the media keys; forwarded and album rows carry the same enrichment as read-path rows, so parsers never branch on operation type.
- `peer` and `sender` objects carry additive `username` (a string, or null when the peer has none); single-send and album rows are identity-resolved the same way.
- When present on the Telegram message, message objects may also carry `grouped_id`, `views`, `forwards`, `edit_date` (RFC 3339), `reply_to` (the replied-to message id), and `via_bot` (the inline bot user id). Absent keys are omitted, like the media block.
- `dialog list` rows also carry `pinned` (bool), `unread_mark` (bool), `unread_mentions`, `unread_reactions`, `last_message_date` (RFC 3339; null when the dialog has no last message), and additive `id_bot_api` (the Bot-API dialog id — `-100…` for channels/supergroups, the negated id for basic groups, the bare id for users; null only for the unresolved self sentinel).
- `dialog drafts` keys drafts by chat id: positive for users, negated for groups: `-chat_id` for basic groups and `-(1_000_000_000_000 + channel_id)` (the Bot-API `-100` form) for channels, exactly matching what numeric `--chat` targets accept.

## `chat permissions`

`tele chat permissions --account A --chat X --user U` reads back the rights a participant actually holds. For channels and supergroups it calls raw `channels.getParticipant` and emits the complete flag maps: admins carry `admin_rights` (all 12 write-side flags mirrored from `chat admin --rights` vocabulary), bans/restrictions carry `banned_rights` (all 22 flags plus `until_date` as RFC 3339), creators carry their `admin_rights`, and plain members carry `role: "member"`. Rows also carry additive `rank`, `can_edit`, `kicked_by`, and `promoted_by` when the server provides them. Basic groups only expose the participant role over MTProto; those rows carry `role` plus a `detail` note instead of flag maps. Human mode prints a two-column `field`/`value` table (role, rank, can_edit, promoted_by, kicked_by, then the names of the rights that are on for `admin_rights`/`banned_rights`, then `detail`); machine output is unchanged. Serve/MCP: `chat permissions` op (Read lane, 30s), `PermissionsParams` with `deny_unknown_fields`.

## `chat stats`

`tele chat stats --chat X` reads broadcast/supergroup statistics over raw `stats.GetBroadcastStats` / `stats.GetMegagroupStats`. Basic groups expose no stats API at this layer, so a basic-group target fails with a Usage error instead of a raw server error — after the command has connected, authorized, and resolved the peer (the `--dry-run` preview answers offline and never reaches that check). Serve/MCP: `chat stats` op (Read lane, 120s).

## `chat participants`, `chat kick`, and `chat admin`

- `chat participants --chat X` accepts the additive filters `--role admin|banned|kicked|recent` and `--search <q>` on channels and supergroups. They map onto the grammers `iter_participants` filter parameter: `ChannelParticipantsAdmins`, `ChannelParticipantsBanned{q}`, `ChannelParticipantsKicked{q}`, `ChannelParticipantsSearch{q}` for a bare search or `--role recent --search q`, and `ChannelParticipantsRecent` otherwise. An unknown role is a Usage error before connect. `--search` combined with `--role admin` is a Usage error (`ChannelParticipantsAdmins` carries no search parameter, so the query would be silently ignored). On basic groups the filters fail with a clear Usage error instead of being ignored.
- By default, `chat kick --chat X --user U` performs a plain friendly kick. With `--ban`, `--duration <secs|forever>`, or `--rights CSV`, the command builds `ChatBannedRights` through `set_banned_rights` instead (restrict or ban, with optional duration). Finite durations must fit Telegram's 32-bit `until_date` (the epoch-second horizon ends 2038-01-19; ~11 years from now); larger values are a Usage error — use `forever` for a permanent restriction. `--duration` requires `--ban` or `--rights`. `--rights` takes comma-separated `name:true|false` pairs where `true` means the user keeps the right; names: `view_messages,send_messages,send_media,
  send_stickers,send_gifs,send_games,send_inline,embed_links,send_polls,
  change_info,invite_users,pin_messages,manage_topics,send_photos,send_videos,
  send_roundvideos,send_audios,send_voices,send_docs,send_plain,edit_rank,
  send_reactions`. A whitespace-only `--rights` is a Usage error before connect (it would otherwise clear every right), a right named twice keeps its last value (matching what the wire honors), and `--ban` together with an explicit `view_messages:true` is a Usage error before connect because the two contradict. The ten granular names (`manage_topics` plus the media-kind splits, `edit_rank`, `send_reactions`) route through raw `channels.editBanned` and require a channel or supergroup — on basic groups they fail with a Usage error, where only `view_messages` bans are supported. The same runtime Usage error covers the builder-level names (`send_messages`, `send_media`, the media-kind toggles, `send_polls`, `change_info`, `invite_users`, `pin_messages`) on a basic group: grammers implements a basic-group restriction only as a kick, and would otherwise fail with an opaque `CHAT_INVALID` after connect. A timed `--duration` (numeric seconds) on a basic group is also a Usage error: grammers' `set_banned_rights` ignores `until_date` for basic groups (it sends `messages.DeleteChatUser`), so the duration is silently dropped while the success row would report an `until` that never applies; `--duration forever` is accepted because the removal is already permanent, and timed bans apply to channels and supergroups only. This check needs the resolved chat type, so it is a runtime Usage error rather than a pre-connect flag check. Success rows keep legacy `kicked: true` and additively carry `banned` (bool), `until` (epoch seconds, only when a numeric `--duration` was given), and `restricted` (denied right names, only when rights were revoked). A plain kick on a channel or supergroup additively carries `note`: grammers implements that kick as a short timed ban followed by a bare unban, which replaces the user's existing ban or restriction with the chat defaults, so a plain kick there lifts any restriction that was already in place (use `--ban` to deny `view_messages`). Dry-run rows echo `ban` plus `duration` and `rights` when present.
- `chat admin --rights CSV` additionally accepts `anonymous`, `other`, `manage_topics`, `post_stories`, `edit_stories`, `delete_stories`, `manage_direct_messages`, and `manage_ranks`; the presets cover them too (`admin` grants everything except `anonymous`; `moderator` and `editor` include `manage_topics`). The default promote (no `--rights`, no `--preset`) grants the full set, so it routes through raw `channels.EditAdmin` on channels and supergroups, as does any grant touching a raw-only right (`other`, `manage_topics`, the story rights, `manage_direct_messages`, `manage_ranks`). Only demotes and narrow builder-expressible grants stay on the friendly `set_admin_rights` chain. On a basic group the full-set promote takes that builder chain instead, because a basic group has no granular admins: `messages.EditChatAdmin{is_admin:true}` is exactly the full admin it can grant. `--title` (the admin rank) is validated offline: 1-16 UTF-16 units after trimming, and refused together with `--demote` because the rank applies to admins only; on a basic group a promote carrying `--title` is a runtime Usage error instead of silently dropping the rank, which only channels and supergroups store. A promote carrying `--preset` or `--rights` on a basic group is a runtime Usage error (basic groups only support full admin, so a subset there would silently promote to the full set; re-run without them, which does promote to full admin). Dry-run rows keep `chat`/`user`/`promote`/`demote`/`would` and additively echo `preset` (when given), `rights` (the trimmed CSV split into a list, when given), `title` (when given), and `granted` (the resolved list of right names the request would grant — e.g. `post`, `edit`, `delete`, `ban`, `invite`, `pin`, `add_admins`, `manage_call`, `change_info`, `anonymous`, `other`, `manage_topics`, the story rights, `manage_direct_messages`, `manage_ranks`). Serve/MCP lanes share the same builders, defaults, and dry-run payload.

## `chat settings`

- `tele chat settings --chat X` with no toggle flags reads the current values from raw `channels.GetFullChannel`. Rows carry `slow_mode` (seconds; `0` when off), `noforwards`, `signatures`, `join_request` (from the channel object in the response; may be null when the server omits it), `pre_history_hidden`, and `linked_chat_id` (null when unset). Human mode prints a two-column `setting`/`value` table (`null` renders as `unknown`, booleans as `on`/`off`); machine output is unchanged.
- Each toggle maps to a raw method: `--slow-mode <secs|off>` to `channels.toggleSlowMode` (`off` sends 0), `--signatures on|off` to `channels.toggleSignatures`, `--pre-history on|off` to `channels.togglePreHistoryHidden` (`on` hides pre-join history), and `--join-request on|off` to `channels.toggleJoinRequest` (`apply_to_invites` follows the requested state, so existing invite links require approval once you enable it).
- Success rows carry `"applied": [flag names]` in application order. Dry-run rows echo the requested toggles (`slow_mode`, `signatures`, `pre_history`, `join_request`, `noforwards`) alongside the `would` string; the serve/MCP dry-run preview carries the same `noforwards` field.
- `--noforwards on|off` applies via raw `messages.toggleNoForwards` in both lanes: the CLI toggle and the serve/MCP execute path apply it identically, and read-back reports the current value. On basic groups, the whole command fails with a clear message: these settings apply to channels and supergroups only. Values validate offline before connect: `slow_mode` must be exactly one of `0`, `10`, `30`, `60`, `300`, `900`, or `3600` seconds, or `off` (Telegram rejects any other value); the on/off toggles are strict `on|off`.

## `chat edit` and `chat link`

- `tele chat edit --chat X` requires at least one of `--title`, `--about`, `--photo`. The command trims the title and caps it at 128 UTF-16 units, and trims the about text and caps it at 255 UTF-16 units (`--about ""` clears the description). Success rows carry `"applied": [flag names]` in application order; dry-run rows echo the requested values.
- Titles go through raw `channels.editTitle`; basic groups use raw `messages.editChatTitle` with the bare chat id. About always uses raw `messages.editChatAbout`, which works for channels, supergroups, and basic groups (this TL layer has no `channels.editAbout`).
- `--photo <path>` reuses the msg upload path validation (sensitive basenames, the app-data dir, size caps), then uploads via `upload_file` and raw `channels.editPhoto` or `messages.editChatPhoto`. `--photo remove` reads the current photo from full chat info and clears it by sending an empty `InputChatPhoto` through the same raw `channels.editPhoto` / `messages.editChatPhoto` pair. A chat without a photo fails with a clear error.
- `tele chat link --chat X` with no `--to` prints the current discussion link. Rows carry `linked_chat_id` (null when unlinked) from raw `channels.getFullChannel`.
- `tele chat link --chat X --to CHANNEL` links via raw `channels.setDiscussionGroup`. One side must be a broadcast channel and the other a supergroup, in either order (the command classifies both peers). `--to remove` fails with an honest Usage error before connect: this API layer has no unlink method.

## `chat create` and `chat join`

- `tele chat create --title T [--kind group|supergroup|channel] [--description D] [--forum]` validates offline before connect: `--title` must be 1-128 UTF-16 units after trimming (the same cap `chat edit` enforces), `--forum` requires `--kind supergroup`, and `--description` is refused with `--kind group` because the basic-group create call has no description field (set it afterwards with `tele chat edit --about`). Dry-run rows echo `title`, `kind`, `forum`, and `description` (when given) alongside the `would` string.
- `tele chat join --chat TARGET` accepts a public target (`@username`, a `t.me/<name>` link, or a bare username) or a private invite link (`https://t.me/joinchat/<hash>`, `t.me/+<hash>`, a bare `<hash>`, or `+<hash>`); an invite link with an empty hash and any other string is a Usage error before connect. Other `tg://` forms are not join targets.

## `chat invite`

- The default mode invites a user: `chat invite --chat X --user U` keeps its legacy behavior and JSON shape (`channels.InviteToChannel`, or `messages.AddChatUser` for basic groups). Omitting `--user` exports a default invite link via raw `messages.exportChatInvite`.
- Export options: `--title`, `--expire <unix-ts|RFC3339|duration>` (durations: `90s/30m/24h/7d/2w`; the value must lie in the future and is stored as epoch seconds), `--usage-limit <n>` (above 0), and `--request-approval true|false`. Success rows carry `link,title,revoked,permanent,request_needed,start_date,expire_date,
  usage_limit,usage,requested,admin_id,date`.
- `--list [--revoked] [--importers LINK]` lists links exported by this account (`messages.getExportedChatInvites`, admin_id = self) or the joiners of LINK (`messages.getChatInviteImporters`; importer rows carry `id,name,date,requested,approved_by`). `SearchExportedChatInvites` does not exist in this TL layer; `getExportedChatInvites` covers that need.
- `--edit LINK` modifies one link via raw `messages.editExportedChatInvite` with any of the export options, plus `--revoke` to revoke. At least one change is required. TL flags the edit request omits are replaced server-side, so before the edit the command fetches the current link via raw `messages.getExportedChatInvite` and prefills every unspecified option (`--title`, `--expire`, `--usage-limit`, `--request-approval`) from it - a partial edit changes only what was passed, except that an already-expired `--expire` is not prefilled (under this replacement rule the edit then clears the expiry). The prefill is skipped when every editable option is set explicitly, and for a revoke-only edit (no editable option), where the request sends only `revoked`; by that same replacement rule a revoke-only edit does not preserve the link's other options. The fetch honors the per-account rate limiter, and a fetch error surfaces as-is rather than editing against stale state. A link that resolves to the public join-request entry (`ChatInvitePublicJoinRequests`) carries no editable options and is refused with a Usage error instead of being edited blind when the edit needs a prefill; a revoke-only or fully-specified edit is sent as-is. Because the merge is a read-modify-write, an admin change made between the fetch and the edit to an option this command omitted can be overwritten with the fetched value. `--dry-run` shows the requested options, not the prefetched merge. When Telegram replaces a permanent link, the response carries two rows (old + new).
- `--delete-revoked` purges every revoked link of this account via raw `messages.deleteRevokedExportedChatInvites`; the row reports `deleted_revoked`.
- Modes are mutually exclusive (`--user`, plain export with options, `--list`, `--edit`, `--delete-revoked`). `--revoke` requires `--edit`. `--revoked` and `--importers` require `--list`. Link options fail outside export and edit modes. All validation happens offline before any connection, except the public join-request refusal, which is a runtime Usage error after the prefill fetch. The raw registry entry `tele raw messages.ExportChatInvite` stays available.

## `chat admin-log`

- `chat admin-log --chat X [--limit N]` streams raw `channels.getAdminLog` pages. Rows keep legacy keys `id,date,action` and additively gain `actor` (an object with `id` and `name`; the name resolves from the response's attached users and falls back to the numeric id).
- Action payloads gained additive depth. `change_title`, `change_about`, and `change_username` carry the previous value under a `prev_*` key plus the new value. `toggle_ban` carries `ban`/`prev_ban` (`left`, denied right names, `until_date` epoch when timed, and `rank`). `toggle_admin` carries `admin`/`prev_admin` (granted right names, `anonymous`, and `rank`). `change_photo` carries `photo`/`prev_photo` (`id`, `date`, `sizes` or `empty`). `update_pinned` and `delete_message` carry the message `id`. `join_by_invite` and `join_by_request` carry `invite_link`. `edit_message` adds `prev_text`. Also shaped: slow-mode, pre-history, and noforwards toggles, default banned rights, linked chat, exported invite delete/revoke/edit, and edit_rank. Unknown actions stay `{"kind":"other"}`.
- Filters: `--admin <user>` maps to the `admins` parameter (resolved like other user targets; `me` works). `--search <q>` maps to the server-side `q` string. `--events <csv>` maps to `channel.AdminLogEventsFilter` flags. Valid flags: join,leave,invite,ban,unban,kick,unkick,promote,demote,info,settings,pinned,
  edit,delete,group_call,invites,send,forums,sub_extend,edit_rank (unknown names are a Usage error before connect). `--since/--until <ts|RFC3339>` filter client-side on event dates (the API exposes event-id bounds only); a `--since` after `--until` fails.
- The human table columns are `id,date,actor,action`, and the action column keeps the existing char-safe 60-char truncation. JSON stays additive: no legacy key changed shape or meaning.

## `dialog list`

`tele dialog list [--limit N] [--folder ID]` lists dialogs; `--folder` must be `0` (main) or `1` (archive) — any other value is a Usage error before connect. The listing always asks the server for the folder it needs (`messages.getDialogs` with `folder_id`), paging until `--limit` rows are collected: requesting folder 0 from the server matters because the server otherwise orders dialogs from every folder, so archived dialogs would consume page slots and a listing could come back empty while main-folder dialogs existed. Rows carry additive `id_bot_api` (the Bot-API dialog id; null for the unresolved self sentinel) beside the existing shape. `tele dialog drafts` accepts the same `--limit`/`--folder` arguments but refuses `--folder` with a Usage error before connecting.

## `dialog draft`, `dialog pin`, `dialog delete`

- `dialog draft --chat X --text T` saves a draft via raw `messages.saveDraft`; `--clear` removes it (an empty message). `--text` and `--clear` are mutually exclusive, and passing neither is a Usage error. Success rows carry `cleared` (bool) and echo `draft` (the saved text, or `""` after a clear).
- `dialog pin --chat X [--unpin]` toggles dialog pinning via raw `messages.toggleDialogPin`. Rows carry `pinned`, reflecting the requested state. Reordering pinned dialogs (`messages.reorderPinnedDialogs`) is deferred.
- `dialog delete` reports honest per-kind outcome keys additively alongside the legacy `deleted: true`. `left` is true for channels, supergroups, and basic groups (the dialog is left). `cleared` is true for private chats (the dialog entry is removed; history stays on both sides unless `--revoke`). `--revoke` routes user chats through raw `messages.deleteHistory` with `revoke: true`; for groups and channels it has no effect. `dialog delete --chat me` is refused with a Usage error unless `--include-self` is passed, because clearing Saved Messages deletes the whole self-chat history (serve/MCP: the `include_self` param); on execute the refusal comes after connect and peer resolution, while `--dry-run --chat me` now refuses offline with the same Usage error (the preview is computed from the target, so no `would` row is emitted without `--include-self`). Dry-run `would` is target-honest: a negative numeric `--chat` id (a group or channel) says it leaves the group/channel with its history untouched; any other target states both outcomes — "a private chat: clears its history[ for both sides]; a group or channel: leaves it, history untouched" — because the peer kind is not known before connecting.
- `dialog archive --chat X [--unarchive]`, `dialog pin --chat X [--unpin]`, `dialog folder-delete --id N`, and `dialog folder-reorder --order 2,3` are destructive over serve/MCP (they sit behind the `ConfirmRequired` gate like `dialog delete`); the CLI path is unchanged.
- `dialog folder-create --title X` validates the title offline: 1-12 UTF-16 units (Telegram counts UTF-16, so six astral emoji fill the cap). `dialog folder-delete --id N` refuses ids `0` and `1` (the system All and Archive folders) and any id `<= 1` offline. `dialog folder-reorder --order` refuses an empty list, duplicate ids, and ids `<= 1` offline; after connect it fetches the live folder list and refuses any `--order` that is not a permutation of the live custom folder ids (unknown or missing ids are named in the error) instead of sending the list verbatim. `folder-create` dry-run rows echo every argument key (`title`, the type flags, `emoticon`, `include_chat`, `exclude_chat`, `pin_chat`) alongside the `would` string.

## `account login`

- Code login takes the phone from `--phone` or, when that flag is absent, from the `TELE_PHONE` env var (trimmed; empty values are ignored). The argv-exposure warning fires only when `--phone` was used. Under `--no-input`, `--phone` on a prompting login flow (and `--change-phone` on phone change) is rejected outright with guidance toward `TELE_PHONE`; non-prompting staged steps (`--stage status` and friends) keep warn-only behavior.
- An invalid code triggers a re-prompt, up to 3 attempts on the same login token. Exhausting them exits with Usage and requires a fresh `tele account login`.
- A wrong 2FA password triggers a re-prompt, up to 3 attempts (the token refreshes via `account.GetPassword` between attempts). No new SMS or code is sent.
- `--qr-timeout-secs <n>` (default 300, must be above 0 and at most 86400) sets the overall QR-login deadline. Transient update-stream errors during QR polling are retried with backoff, up to 3 times, before the command fails. On timeout, the command fails with a clear error instead of polling forever.
- If the account was not authorized at entry and the login fails or is aborted, the command removes the session files it created (session, lock, and SQLite sidecars). `account list` therefore never shows a phantom entry. Pending staged-login and phone-change files are purged for the account name case-insensitively, so a differently-cased leftover on a case-sensitive filesystem cannot survive.

### Staged (non-interactive) login

`--stage` runs code login stepwise, one invocation per step, so no terminal needs to stay attached. Stages: `begin | code | status | cancel | resend | cancel-code`. `--stage` requires `--method code` (the default).

```bash
TELE_PHONE=+15551234567 tele account login --name N --method code --stage begin --json
tele account login --name N --stage code --json     # reads the code from stdin
tele account login --name N --stage code --code 12345 --json
```

- `begin` requires the phone (`--phone` or `TELE_PHONE`), asks Telegram to send the code, and stores a pending login. Its JSON row is `{"stage":"begin","pending":true}`. The success row for `code` is `{"stage":"code","authorized":true,"method":"code"}`.
- `code` redeems it. Without `--code` it reads the code from stdin, up to 3 attempts. `--code CODE` supplies it non-interactively for the first attempt and is refused unless `--stage code` is set and the value is digits only; a rejected `--code` falls back to the stdin prompt for the remaining attempts. Neither the value nor a rejected-code message is ever echoed.
- On an account with two-step verification the password is still read from stdin after the code is accepted (up to 3 attempts), so `--stage code --code` is not fully non-interactive there.
- Under `--no-input`, `--stage code` is rejected as prompting unless `--code` is given; with `--code` the guard steps aside, and a 2FA account then fails closed at the password read.
- `status` reports the pending login without contacting Telegram. `resend` asks for a fresh code and updates the pending hash. `cancel` discards the local pending state only; `cancel-code` also asks the server to invalidate the sent code.
- Invalid codes exhaust with a Usage error naming the account; an expired code discards the pending state with an Auth error. Both name the full `tele account login --name N …` command to run next.

Human mode (no `--json`) prints rich tables on stdout and uses the same exit codes.

## `account list`, `account remove`, `export-session`, `import-session`

- `account list` reports each account's `session` as `"present"` (a logged-in session), `"empty"` (a session file with no login), or `"unknown"` (the session file exists but could not be opened or read; the cause is logged as a stderr warning). `"unknown"` used to be reported as `"present"`. `account logout` refuses a `--name` that differs from an existing account only by letter case, for the same reason as `remove`.
- `account remove --name N --yes` deletes the account's session files and its `config.toml` entry. Without `--yes` it exits 1 with a Usage error naming what it would do (`--dry-run` previews the same text). Before touching anything it refuses an unknown name (no config entry and no session file — nothing to remove) and a name that differs from an existing account only by letter case, because the session files are keyed by name and a case-insensitive filesystem would otherwise resolve the removal to the other account. The config entry is removed first, so a config that cannot be read, locked, or written fails the command before any session file is destroyed. The JSON row keeps `removed`/`config` and additively carries `config_entry_removed` (bool; false when the account had a session file but no config entry). `--dry-run` is still exempt from the `--yes` requirement.
- `account export-session --name N [--out FILE] [--force]` copies the session to `FILE` (default `<app data>/sessions/<name>.session.export`). An existing destination is refused unless `--force` is passed; a symlink destination and a destination equal to the live session file are refused even with `--force`, and a destination inside the sessions directory must end in `.session.export`.
- `account import-session --file F [--as-name N] [--force]` installs a tele session file. The copy is probed read-only before it is renamed into place: a file that is a valid SQLite database but holds no Telegram authorization (no auth key and no logged-in self peer) is refused as `not a valid session file` and nothing is installed, so another application's `.db` cannot become a session. The imported account is registered in `config.toml` like `account add` and `account login` do (no-op when the entry already exists). `--from-telethon` (the Telethon converter) keeps its own validation path and the same config registration.
- Account names are `[A-Za-z0-9._-]` only, are not `all`/`.`/`..`/a Windows device name, and are capped at 100 bytes — the session, lock, journal, export, and tmp sidecar paths all embed the name, and longer names exceed Windows `MAX_PATH`. A `config.toml` whose `[accounts.*]` key fails that check is rejected at load with a `ConfigError` (exit 1) that lists the offending names only.

## `account sessions`

`tele account sessions [--web] [--dry-run]` lists device sessions, or web sessions with `--web`. With `--dry-run`, both list modes answer offline with a `would` preview (`"list device sessions"` / `"list web login sessions"`) — nothing connects and no rate-limit budget is consumed, and no login or authorization check runs, but credentials still load before the dry-run branch: a missing `TELE_API_ID`/`TELE_API_HASH` turns the preview into a `ConfigError` (exit 1) instead of a `would` row. Terminating modes (`--terminate HASH`, `--terminate-web HASH`, `--terminate-all-web`, `--change-flags …`) preview their own `would` strings the same way, without pre-validating the hash against live authorizations; execute validates the hash against the fetched list and refuses the current session's own hash. `--change-flags HASH` updates one web login session's settings and requires at least one companion flag: `--disable-encrypted <true|false>` or `--disable-call-requests <true|false>` (either companion without `--change-flags` is a Usage error). Serve/MCP: `account sessions list` and `account sessions web` ops (Read lane, 120s) with the same offline dry-run previews.

## `msg pin`, `msg read`, `msg download`

- `msg pin --show` emits `results[].data.pinned_message` (a message object or null). `msg pin --all` emits `{"unpinned_all": true}`. Both flags are mutually exclusive with each other and with `--id` and `--unpin`, in the CLI and in the serve/MCP lane alike. `--notify` is mutually exclusive with `--unpin`, `--show`, and `--all` in both lanes.
- `msg pin --notify` pins with a member notification (the default stays silent) through the raw `messages.updatePinnedMessage` path. Dry-run rows echo `notify` alongside `id`/`unpin`/`show`/`all`.
- `msg read --mentions` clears only the mention badge (`{"mentions_cleared": true}`) and is mutually exclusive with `--mark-unread`.
- `msg download --chunk-size-kb <4-512, multiple of 4>` streams the media through chunked `iter_download` into the same temp+commit flow. Without the flag, the default one-shot download behaves as before.
- `msg download --all` downloads every media message from the chat (mutually exclusive with `--id`), with `--since/--until <RFC3339|unix-ts|YYYY-MM-DD>` date bounds (date-only `--since` uses local midnight, date-only `--until` uses local end-of-day) and `--limit N` (default 1000) capping the messages processed per run — only messages that pass the resume/date filters count against the limit, and the row carries additive `"truncated": true` when the scan stopped early (the limit ran out, or a message older than `--since` ended the sweep). Progress checkpoints to a per-chat state file; the checkpoint's id window (`last_message_id`..`max_seen_id`) only grows over ids the run actually handled — date-filtered and over-limit messages never enter it — so a re-run skips exactly what the previous run downloaded and `--until`/`--since`/`--limit` cannot poison the window (messages that arrive after a sweep started are downloaded on the next resume instead of being skipped). `msg download --id N --album` also downloads every sibling sharing the anchor message's `grouped_id`.

## `msg search`

With `--global`, the search runs across all dialogs (`messages.searchGlobal`) instead of one chat. `--chat` becomes optional, dry-run `data.chat` is null, and `data.global` is true. Rows use the same message object shape.

Filters: `--from SENDER` (same target syntax as `--chat`) keeps only that sender's messages; `--kind photo|video|gif|document|url|audio|voice` maps to the `MessagesFilter` variant; `--since/--until <RFC3339|unix-ts|YYYY-MM-DD>` bound the date range (date-only `--since` uses local midnight, date-only `--until` uses local end-of-day; `--since` after `--until` is a Usage error). An empty `--query` fails with a Usage error before connect instead of triggering a full-history server scan. Per-chat search applies `--kind`, `--since`/`--until`, and `--from me` (the own-messages filter) server-side; every other `--from` value is filtered client-side. `--global` applies `kind` server-side and `from`/dates client-side. When a client-side filter is active (`--global` with `from`/`since`/`until`, or per-chat `--from` other than `me`), the scan is bounded at 10x `--limit` (floor 100) matched-or-scanned messages; if the bound is hit before `--limit` rows match, `results[].data` carries additive `scanned` (rows examined) and `truncated: true` instead of scanning the whole history. Every `msg search` payload carries additive `scanned` and `truncated` fields (both `0`/`false` when nothing is truncated). Message ids everywhere in search (and in `msg get --ids`, `msg edit`, `msg delete`, `msg forward`, `msg pin`, `msg download`, `msg react --id`, and the scheduled ops) must be positive; non-positive ids fail with a Usage error before connect.

## `msg poll-votes`

`tele msg poll-votes --chat X --id N [--option K] [--limit N] [--offset TOKEN]` lists a poll's voters over raw `messages.getPollVotes` (`--limit` 1..=100, default 20; `--option` is the 1-based answer index, and an out-of-range index is a Usage error). `--offset` takes the opaque paging token a previous call returned, and the row carries additive `next_offset` when the server reports another page. Serve/MCP: `msg poll-votes` op (read_only).

## `cache search`

`tele cache search [--query Q] [--chat-id N] [--limit N]` runs an FTS5 query against the account's local message cache with no network call. `--query` defaults to empty (recent cached messages), and `--chat-id N` restricts hits to one numeric chat id; Bot-API forms (`-100…` for channels/supergroups, `-…` for basic groups) are normalized to the bare store form first, so the same id works whether you read it from a Bot-API dialog id or from a row's `chat.id`. Serve/MCP: `cache search` op (read_only), whose `SearchParams` carries the same `query`/`chat_id`/`limit`.

## `cache stats`

`tele cache stats [--json]` reports local cache counts and byte usage. `oldest_date` and `newest_date` are Unix seconds (the oldest and newest cached message dates), or `null` when the cache is empty. On an empty cache these fields are `null` rather than the previous epoch `0` — consumers must handle the JSON null (deliberate type change at the empty-cache edge, not additive).

## `cache write behavior`

Cache writes (`cache sync`, serve/MCP cache writes) store one batch per transaction on a per-account connection cached by the process. Each row is an upsert on `(chat_id, id)` that rewrites the row only when one of its stored columns changed, so re-syncing an unchanged chat touches the table and the FTS index once per changed message instead of delete-plus-insert for every message. `synced` still counts every message in the batch, including the ones that were already stored unchanged. A write batch that fails or is dropped mid-batch (serve/MCP op timeout) rolls its transaction back as it is dropped, so the cached connection is not left inside a transaction. Reads and writes on that connection are ordered per account by an async read-write gate: a write waits for in-flight readers, a read waits for the write batch, and reads may run concurrently with each other. A read that runs during a write batch therefore waits for it to finish or roll back instead of observing uncommitted rows.

`cache search --query` accepts at most 64 KiB; a longer query is a usage error and never reaches the database. The cap applies to the CLI and to the serve/MCP `cache search` op alike, because it is enforced in the shared search core.

- Account names are validated before a cache path is built: only `[A-Za-z0-9._-]` (and not `all`, `.`, `..`, or a Windows device name) can address a cache file. A crafted `config.toml` account key cannot place `{name}.cache.db` outside the app-data `cache/` directory; an invalid name is a Usage error (exit 1) instead.
- Each connection sets `PRAGMA busy_timeout = 5000`, so a writer contending with another process (or a concurrent `VACUUM` on the same file) waits up to 5 seconds for the lock instead of failing immediately with `database is locked`. In `cache clear`, a `VACUUM` that still cannot take the lock is downgraded to a warning (the cache is already empty; only the disk-space reclaim is lost) — the command still reports `cleared: true` and exits 0 when the delete itself worked.
- A cold open creates the cache file only when it is missing and never truncates an existing one, so concurrent cold opens of the same account leave the first writer's database intact.

## `contact add`

`tele contact add --user U [--phone P --first F --last L]` adds U to the account's contact list. `--phone` must be a full international number (`+` prefix, at least 5 digits); anything else fails with a Usage error before connect.

`results[].data` carries additive `contact` (bool) and `mutual` (bool), reflecting the post-add state parsed from the RPC response. A response that echoes the user counts as success — first-time adds return the user with `contact: false` (a min-user response), which the command reports with a warning instead of a false failure; the account row only fails when the RPC response carries no user at all. When the target is a phone number (via `--phone` or a `+phone` user target), the add may route through `contacts.ImportContacts` and the row then carries additive `"via": "import"`; a privacy-restricted number that returns no user fails honestly, naming the supplied number instead of claiming it was not found. The command logs a warning when the add updates the display name of an existing contact.

## `contact remove`

`tele contact remove --user X` removes X from the account's contact list via raw `contacts.DeleteContacts`. Success rows carry `{"user", "removed": true}`. The target must be a user; chat and channel peers fail with a Usage error.

## `contact list`

Rows gain additive `"username"` (a string, empty when none). The human table appends a matching `username` column; existing column order is unchanged. `--redact-phones` replaces every `phone` value with `"[REDACTED]"` (machine and human output alike); the serve/MCP `contact list` op accepts the same `redact_phones` param.

## `msg forward`

`tele msg forward --from X --to Y --ids 1,2` re-sends the messages and notifies the destination by default; `--silent` forwards without a notification (serve/MCP: `ForwardParams.silent`, default `false`). Dry-run rows echo `silent` alongside `from`/`to`/`ids`.

## `msg send`

- `--file` is repeatable: one path sends a single media, and 2-10 paths send an album (`{"album": [message objects]}`). Albums do not support `--schedule` (including `--schedule online`) or `--thumbnail`.
- `--file -` streams the file from stdin via grammers' `upload_stream` instead of reading a path. It requires `--file-size <BYTES>` (the exact stdin byte count; the part uploader reads exactly that many bytes) and `--file-name <NAME>` (the name the recipient sees), cannot be combined with other `--file` paths or albums, and is capped at the same 2 GiB limit. `--file-size`/`--file-name` are rejected when no stdin upload is present. Stdin upload is CLI-only: the serve/MCP `msg send` op rejects `files: ["-"]` with a Usage error, in dry-run as well as execute, because over those transports stdin carries the protocol stream itself; the internal `stdin_upload_allowed` gate is neither serialized nor in the schema, so a driver cannot opt into a stdin upload on the wire.
- `--schedule online` schedules delivery for when the peer comes online (dry-run `data.schedule` is `0` for online).
- `--media-ttl <secs>` sets an auto-destruct timer on sent media. It applies to `--file` and `--url` sends; combined with a text-only send it is rejected with a Usage error instead of being silently ignored.
- `--thumbnail <path>` attaches a custom thumbnail to single-document uploads. It applies to `--file` sends only; combined with a text-only or `--url` send it is rejected with a Usage error instead of being silently ignored.
- `--url <url> --kind photo|document` uploads remote media by URL instead of a local file.
- `--copy-from <chat> --copy-id <id>` re-sends an existing message's media without the forward header. `--media-ttl` and `--thumbnail` are rejected with a Usage error here: copied media keeps its own TTL and cannot carry a new thumbnail.
- `--topic <id>` posts into a forum topic. It is mutually exclusive with `--reply`: both set the reply-to header, and replying to the topic root lands the message in that topic. `--reply` and `--topic` must be positive message ids; a non-positive value is a Usage error before connect. Reads scoped to a topic are available through `tele raw messages.Search` (`top_msg_id`), because grammers 0.10 exposes no topic filters on its history or search iterators.
- `--caption <text>` attaches a caption to uploaded file(s) and requires `--file`.
- `--format plain|markdown` (default `plain`) controls text formatting for outgoing text. Plain text sends are capped by Telegram at 4096 UTF-16 units (and captions at 1024); oversized text fails with the server's MESSAGE_TOO_LONG.
- `--split <UTF16_UNITS>` (1..=4096) breaks `--text` into sequential messages of at most that size instead of failing — chunking is UTF-16-aware and prefers a paragraph break in the last quarter of each chunk; link preview, `--silent`, and `--background` apply to every chunk, but `--reply`/`--topic`, `--schedule`, and `--effect` land on the first chunk only. `--split` is refused together with `--format markdown`: chunks are cut on a raw UTF-16 boundary and would split markup mid-token (send the chunks separately or use `--format plain`). Multi-chunk sends return `{"messages": [...], "split": N}` (single-chunk sends keep the plain message row); each chunk after the first consumes a rate-limiter slot. Mutually exclusive with `--file/--url/--copy-from/--poll`.
- `--silent` sends with notifications muted.
- `--noforwards` marks the sent message as protected (recipients cannot forward or save it). Text sends only: combined with `--file`, `--url`, or `--copy-from` it fails with a Usage error. The grammers send builder carries no noforwards field, so the send routes through raw `messages.SendMessage` with markdown parsing. Dry-run echoes `noforwards`.
- `--background` queues the send in the background instead of the foreground send queue (grammers builder `.background()`); rejected with albums. Dry-run echoes `background`.
- `--no-preview` disables the link preview (on by default).
- `--as voice|video-note` sends a single `--file` as a voice note (`documentAttributeAudio{voice:true}`) or round video note (`documentAttributeVideo{round_message:true}`); exactly one file, no caption/thumbnail/schedule.
- `--poll "Question" --option A --option B` (repeatable, 2-10 options) creates a poll via `InputMediaPoll`, mutually exclusive with `--file/--text/--url/--copy-from`. `--poll-mode quiz` marks it a quiz; `--poll-quiz-option N` (1-based) sets the correct answer. Dry-run `would` is `"create poll …"`.
- `--effect <ID>` attaches an animated message effect (see `tele raw messages.GetAvailableEffects`; text, single-file, and checklist sends only; Premium and 1-on-1 limits are server-enforced). With `--split`, the effect lands on the first chunk only.
- `--todo "Title" --todo-item ITEM` (repeatable, at least one) creates a checklist via `InputMediaTodo`, mutually exclusive with `--text/--file/--url/--copy-from/--poll`. `--todo-others-can-append` and `--todo-others-can-complete` let other members add or complete items. Dry-run `would` is `"create checklist …"`.

## `msg edit`

- `--file <path>` swaps the message media (mutually exclusive with `--text`); `--caption <text>` sets the caption on the replacement media (requires `--file`, must be non-empty).
- `--format plain|markdown` (default `plain`) applies to `--text` and `--caption` alike; an unknown value is a Usage error.
- `--no-preview` sets `no_webpage` on the edited message.
- Dry-run rows echo `file`/`caption`/`format` and `preview` (the inverse of `--no-preview`); `would` is `"edit media of message N"` in file mode.

## `msg get`

`tele msg get --chat X --id N` fetches one message; `--chat X` also accepts deep links carrying a message id: `t.me/<chat>/<id>`, `t.me/c/<internal>/<id>`, and the thread forms `t.me/<chat>/<thread>/<id>` / `t.me/c/<internal>/<thread>/<id>` (the path thread id is validated then discarded; a `?thread=` query is ignored). Only `msg get` consumes a link-carried message id; commands whose `--chat`/`--user` goes through the shared chat-target parser reject it with a Usage error naming the accepted consumers, while `profile` and `raw` peer fields accept a link as a peer and ignore the id. An explicit `--id` conflicts with a link-carried id before connect.

## Target syntax (`tg://` links and `me`)

The shared chat-target parser (every `--chat`/`--user` flag) and `profile`/`raw` peer fields accept two `tg://` forms: `tg://user?id=N` resolves to the numeric user id N, and `tg://resolve?domain=X` resolves to the username X (the scheme and parameter name are case-insensitive). Any other `tg://` string — unknown path, missing or non-numeric `id`, empty `domain`, a `tg://user` mention form — is refused offline with a Usage error instead of silently parsing as the username `tg:`. `me` is accepted case-insensitively in every target position (`Me`, `@ME`, `t.me/Me`), including privacy `--allow`/`--deny` lists and `listen --from`; it canonicalizes to `me` before resolution.

## `msg get --watch`

`tele msg get --chat X --id N --watch [--timeout-secs S] [--poll-interval S]` polls until the message changes and returns the newest row: an edit to the watched message, or a newer message landing in the chat while the poll runs. An edit wins over a newer message when both happen in the same tick. `--timeout-secs` (default 60, must be > 0) bounds the whole poll; on expiry the command exits 3 with a `Timeout`-class error. `--poll-interval` (default 2, must be >= 1) is the sleep between polls. The same `watch`/`timeout_secs`/`poll_interval` params are available over serve/MCP (`GetParams.watch`, `timeout_secs`, `poll_interval`).

## `msg get --replied`

`tele msg get --chat X --id N --replied` additionally fetches the message that N replies to via grammers' `get_reply_to_message` (resolves `InputReplyTo` including cross-chat discussion parents for channel-post comments) and embeds it as an additive `replied_to` object on the fetched row. Requires a single `--id` (or a deep-link message id in `--chat`); rejected for `--ids` batches. When the message has no reply parent, the row simply carries no `replied_to` key. Serve/MCP: `GetParams.replied` (default false).

## `msg get --ids`

`tele msg get --chat X --ids 10,20,30` batch-fetches messages by id (single-RPC batches of 100, additive `"missing_ids": [...]` row when some ids do not resolve). `--ids` is mutually exclusive with `--id/--last/--offset-id/--watch` and with a message id carried by `--chat`; ids must be positive. Available over serve/MCP via `GetParams.ids`.

## `msg export`

`tele msg export --account A --chat X [--format txt|jsonl] [--out FILE] [--limit N] [--offset-id M] [--since T] [--until T]` streams a chat history export through `iter_messages` and the shared row serializer. Default format is `jsonl` (one message JSON object per line); `txt` emits a human transcript (`#id [date] sender [media_kind]: text`). Rows carry an additive `link` field with the t.me permalink (`https://t.me/<username>/<id>` for public channels/supergroups, `https://t.me/c/<internal>/<id>` for private ones; absent for users and basic groups). Without `--out`, rows stream to stdout under the standard envelope (`data.messages`); with `--out FILE` the envelope instead carries `{chat, format, out, count, scanned, truncated}` and the file is created with private permissions (sensitive basenames refused). Export always requires an explicit single account (`--account`/`--tag`); `"truncated": true` means the limit was reached or the scan stopped early — more matching messages may exist. Without `--since`/`--until` the scan is server-capped at `limit + 1` messages; with date filters the scan stops after skipping `10×limit` (minimum 100) non-matching messages so a window that selects nothing cannot walk the entire history (the no-budget lane has no other deadline). Serve/MCP: `msg export` op (Read lane, no op timeout), `ExportParams` mirrors the flags with `deny_unknown_fields`.

## `msg scheduled`

`tele msg scheduled --account A --chat X [--limit N]` lists messages scheduled via `--schedule` (`messages.getScheduledHistory`). The payload carries `{chat, scheduled: [{id, date, message}]}`; `date` is an RFC 3339 string — the same machine date format as every other message row (`message_to_json`), not a Unix-epoch integer. Serve/MCP: `msg_scheduled` op (read_only), `ScheduledParams` mirrors the flags with `deny_unknown_fields`. An empty `--chat` fails with a Usage error before connect; `msg scheduled-delete` and `msg scheduled-send` share that validation.

## `msg delete`

`results[].data` carries `requested` (how many ids you asked to delete) and `deleted` (how many the server actually removed). When `deleted < requested` (already-deleted ids, other people's messages, or missing permission), the row also carries `"partial": true` and the process exits 2. `--self-only` deletes only for yourself (private chats and basic groups; rejected for channels) via `messages.deleteMessages { revoke: false }`. It is mutually exclusive with `--all` and with `--revoke`.

In private chats and basic groups the delete scope is explicit: without `--revoke` the deletion applies to your copy only (`revoke: false`), with `--revoke` it also removes the message for the other side (`revoke: true`). `--revoke` is mutually exclusive with `--self-only`. Channels ignore `--revoke` — channel deletes use `channels.deleteMessages`, which has no revoke variant, so a channel delete always removes the message for every member — and reject `--self-only` with a Usage error. The dry-run payload states the scope (`"revoke": true|false` and a `would` naming the scope for private chats and the always-for-everyone channel case, since the peer kind is not known before connecting), and `results[].data` carries the effective scope as `revoke` — true when the deletion also removed the message for other participants (channels always, private chats only with `--revoke`) — for both the by-id and the `--all` report. In human mode a line states what was deleted and on whose side.

## `msg click`

- `tele msg click --chat X --id N [--button TEXT | --button-index N | --button-contains SUBSTRING | --button-data DATA]` clicks an inline button on a bot message (`messages.getBotCallbackAnswer`). Callback buttons are the clickable kind. A `copy_text` button is answered locally with `{"clicked": true, "type": "copy_text", "copy_text": …}` (plus `button` and `position`) and never reaches `getBotCallbackAnswer`, and reply-keyboard buttons error with a `tele msg send --chat <chat> --text "…" ` hint.
- Selector precedence: `--button-index` > `--button-data` > `--button-contains` > `--button`. The four flags are mutually exclusive (clap `conflicts_with`).
- `--button-index N` is 1-based across all rows (row-major flatten). Example: a 2×2 inline keyboard has positions 1..4.
- `--button TEXT` is an exact match (case-sensitive, then case-insensitive fallback). On miss, the error keeps `no button named …` and appends `Did you mean #i "text"? Available: [#1 "…", #2 "…"]` with real 1-based texts.
- `--button-contains SUBSTRING` is a case-insensitive substring match against button `text`. It picks the first match; on ambiguous (≥2 hits) it exits 1 with `Did you mean #i "text" or #j "text"? Available: [#1 "…", #2 "…"]` (Persian+emoji resilient, substring is lowercased on both sides). On no match it suggests the available list like `--button`.
- `--button-data DATA` matches the decoded callback payload exactly (the bytes that travel to the bot, lossy-UTF-8 decoded). It picks the first button whose `callback_data` decodes to exactly `DATA`. Only callback buttons ever match: URL and other non-callback buttons are skipped, and a miss errors with `no button with callback data …` plus the same `Available: [#1 "…", …]` suggestion list.
- Dry-run (`--dry-run` or `"dry_run": true` via `msg click` serve/MCP `ClickParams`) validates the selector and reports `would: "click button … on message N"` without network. `ClickParams` carries `button_contains` and `button_data` alongside `button` and `button_index` (`deny_unknown_fields`, `additionalProperties: false`). `--password` is reserved for 2FA-protected buttons and is not supported at this layer.

### Bot QA recipe (Windows pwsh)

Copy-pasteable bot loop (`/start` → inspect buttons → click → watch edited message):

```pwsh
tele msg send --chat @BOT --text "/start" --json | python -m json.tool
tele msg get --chat @BOT --id 123 --json | python -m json.tool   # see reply_markup rows[][].type markers
tele msg click --chat @BOT --id 123 --button-index 1 --json
tele msg click --chat @BOT --id 123 --button-data "force_sub:refresh" --json   # match decoded callback data exactly
# watch edited bot message (progress bar):
tele msg get --chat @BOT --id 123 --watch --timeout-secs 60 --json
```

`jq` alternatives (same envelope):

```bash
tele msg get --chat @BOT --id 123 --json | jq .results[0].data.messages[0].text
tele msg get --chat @BOT --id 123 --json | jq '.results[0].data.messages[0].reply_markup.rows[][].text'
```

`reply_markup.rows` is an array of rows, and each row is an array of button objects: `.rows[0][0]` is the first button of the first row, and `.rows[][].text` flattens every button label. There is no `rows[].buttons` key.

Notes:

- stdout is UTF-8 JSON; on pwsh set `chcp 65001` or `$OutputEncoding=[Console]::OutputEncoding=[Text.UTF8Encoding]::new()` if Persian mangles; prefer `target\debug\tele.exe` over `cargo run --` for hot loops (0.5s compile tax).

## `profile get`

Phone numbers stay redacted (`"phone": null`) unless `--show-phone` is passed. `--redact-phones` forces redaction even alongside `--show-phone`; the serve/MCP `profile get` op accepts the same `redact_phones` param.

## `profile set --name`

`--name` carries the complete display name: the first space splits the first name from the last name, so `--name "John Smith"` sets both, and a single word clears the surname (`--name Johnny` on an account named "John Smith" leaves "Johnny"). There is no keep-surname switch — repeat the surname in `--name` to keep it, because the server merges an unset last name with the stored one. Each field caps at 64 UTF-16 units.

## `profile set --username`

- `--username <value|remove>` sets or clears the account username via raw `account.updateUsername`. Values accept `@name`, bare `name`, or a `t.me/…` or `telegram.me/…` link; the literal value `remove` (any case) clears the username. Client-side shape validation runs before connect: 5-32 chars, letters, digits, underscore, at least one letter, no leading digit, no trailing underscore.
- Success rows carry additive `"username"`: the applied name, or `"removed"` after a clear.
- Server RPC errors map to Usage: `USERNAME_NOT_ALLOWED`, `USERNAME_INVALID` / `USERNAME_BAD_SYNTAX`, and `USERNAME_OCCUPIED`.
- Dry-run rows echo the requested argument keys alongside the `would` string (`name`, `bio`, `photo`, `username`, `clear_username`; null when the flag was absent).

## `profile photo --remove`

This command removes the current profile photo. It reads the photo id from `users.getFullUser` (`full_user.profile_photo`) and calls raw `photos.deletePhotos`. It fails honestly when no photo is set. Setting a photo stays on `profile set --photo <path>`. Dry-run rows echo `remove` alongside the `would` string.

## `profile photos`

`tele profile photos [--user USER] [--limit N]` lists profile photo history (newest first) via grammers' `iter_profile_photos`: raw `photos.getUserPhotos` for users (incl. `me`), and a chat-photos message sweep for channels/supergroups. Each row carries `{id, date (RFC 3339, null for PhotoEmpty), size (bytes of the largest thumb, null when unavailable), sizes: [{type, size}], current: bool}` — `current` marks the first listed photo (the active one for users). Default `--limit 20` (1-100). Available over serve/MCP: `profile photos` op (Read lane, 120s), `PhotosParams` with `deny_unknown_fields`.

## `profile emoji-status`

`tele profile emoji-status [--emoji <document-id> | --remove]` sets or clears the emoji status via raw `account.updateEmojiStatus`. The TL request takes an `EmojiStatus`: `emojiStatus{document_id}` to set, `emojiStatusEmpty` to clear (this layer has no separate Input constructor). `--emoji` and `--remove` are mutually exclusive, and one of them is required. Success rows carry `{"emoji_status": <id>|null, "removed": bool}`. Dry-run rows echo `emoji` (null when clearing) and `remove` alongside the `would` string.

## `privacy set` keys and chat rules

- The key list grows additively and currently holds 14 keys: `status profile_photo phone_number calls
  forwards chat_invite added_by_phone voice_messages about phone_p2p
  birthday star_gifts_auto_save no_paid_messages saved_music` (mapped in both directions for get/set). An unknown key exits with a Usage error listing all valid keys.
- `--allow-chat <id,id>` and `--deny-chat <id,id>` add chat-participant rules (`InputPrivacyValueAllowChatParticipants` / `InputPrivacyValueDisallowChatParticipants`). Ids must be positive. Existing base chat rules are replaced only when matching chat flags are given, and preserved otherwise (the same semantics as user rules).
- By default `privacy set` merges into the fetched server rules. Naming a target that already sits on the opposite side of the existing rules (e.g. `--deny` a user who is in the current allow list) fails with a Usage error instead of shipping contradictory rules. `--replace` rebuilds the four user/chat lists from the flags alone — targets not re-named are revoked; broad categorical rules (contacts, close friends, premium, bots) are kept because no CLI flags express them. `--replace` also flips the dry-run `would` verb to "replace" and adds additive `"replace": true`.
- The same target on both sides fails with a Usage error before connect. Matching is normalized: case-insensitive, with leading `@` or `t.me` prefixes stripped, and numeric ids compared numerically across `--allow/--allow-chat` versus `--deny/--deny-chat`.

## Topic lifecycle commands

- `topic close`, `topic reopen`, `topic edit`, `topic delete`, and `topic pin` take `--chat <target> --topic <id>`. The id is the positive integer topic id shown by `tele topic list`. `--chat` validates like every other chat target (bad targets fail as Usage errors); `tele topic create` rejects an empty `--title` the same way. All five go through raw TL: close and reopen via `messages.EditForumTopic { closed: true/false }`, edit via `messages.EditForumTopic { title?, closed? }` (at least one of `--title` or `--closed <bool>` required), pin via `messages.updatePinnedForumTopic { pinned: true }`, and delete via `messages.deleteTopicHistory` (`top_msg_id` = topic id), which removes the whole topic history. `close`, `reopen`, and `delete` reject `--unpin` with a Usage error instead of silently ignoring it (`--unpin` belongs to `topic pin` only).
- `topic edit --emoji` is not offered; emoji icon changes stay deferred (M7).
- Success rows carry `{"chat", "topic", "ok": true}` plus additive `"title"` and `"closed"` on `edit`, reflecting exactly what was requested. Dry-run rows add `"would": "<action> topic <id> in chat <chat>"`.
- `topic list` rows gain additive `"closed"` and `"pinned"` booleans per topic; the human table appends matching columns (existing columns keep their order).
- `topic list` pagination cursors (`offset_date/offset_id/offset_topic` in `messages.getForumTopics`) advance on the date of the topic's top message (`messages.ForumTopics.messages` keyed by `forumTopic.top_message`), which this client assumes is the server's ordering key. The topic creation date is the fallback when the top message is absent from the page (deleted or empty topic); it is older than the normal cursor, so near that boundary the next page may repeat rows, and would skip if the server actually orders by creation date. The cursor wire format is unchanged.

## `tele listen` streaming

`tele listen` always streams JSON Lines on stdout, one event per line; `--json` is accepted as a no-op for symmetry. Stdout writes are backpressured: `listen` pauses on a slow reader for up to 30s, then drops the row and reports the loss in the `dropped` counter stamped on the next written row. `--fields` projects every emitted streaming row to the named dotted fields; without it rows stream whole. Projection follows the row's own vocabulary: a path whose first segment is not a field any streamed row can carry (the known set spans every event shape — `event`, `account`, `chat_id`, `id`, `date`, `out`, `peer`, `sender`, `text`, media keys, `reply_to`, `reply_markup`, `poll`, `todo`, `state`, `raw`, `service_action`, `user_id`, `action`, `status`, `reason`, `expected_pts`, `observed_pts`, `channel_id`, `ids`, `messages`, `message_id`, `data`, `data_b64`, `grouped_id`, `views`, `forwards`, `edit_date`, `via_bot`, `media`, `media_kind`, `media_label`, `dropped`, `dry_run`, `would`) fails immediately as a Usage error and stops the whole run; a known field that is merely absent on a row is skipped until it has been seen once, and is null-filled on later rows after that; a known field that no row ever carried is reported once when the stream ends (stderr line naming the path) and the run exits 1. `--dry-run --fields` validates the paths against that same known set, not the thin dry-run row, so requesting a live field previews without exiting 1 (typo'd paths still fail, and the preview null-fills every requested field). Unlike one-shot fan-out commands, `listen` applies `--parallel` only to connect/reconnect attempts: accounts stream concurrently once connected, so the cap serializes connection bursts (default 1) without ever starving an unbounded stream behind another account's.

Filter applicability per event family: `--from SENDER` applies to NewMessage/MessageEdited/MessageDeleted-adjacent rows that carry a sender, `--chat` applies wherever a chat id is present, and `--in/--out/--pattern` apply only to message rows. When `--in/--out/--pattern` are set, rows that structurally cannot match them (Raw, MessageDeleted, ChatAction, UserUpdate, CallbackQuery) are suppressed rather than bypassing the filter; `--from` and `--chat` still apply to ChatAction/UserUpdate/CallbackQuery rows. This keeps `--pattern ERROR` from drowning in typing-indicator rows while keeping `--from @bob` working on actions. `--from me` matches outgoing DMs: Telegram omits `from_id` on private-chat messages, so listen falls back to the peer itself for incoming messages and to the self sentinel for outgoing ones (`out: true`), and a `--from me` filter also matches the self sentinel; targets are matched case-insensitively, so `--from Me` behaves like `--from me`. On a `--from me` run, outgoing-DM rows whose self user is missing from the update bundle would serialize `"sender": {"id": null}`; when the self id is known (it was resolved for the filter) the row instead carries the real self id with additive `"is_self": true`. `me` is case-insensitive in every target position, not just this filter: `Me`, `@ME`, and `t.me/Me` all resolve to self. Finite streams: `--timeout-secs S` bounds the whole run, `--count N` exits after N emitted event rows (all accounts combined), and `--until <RFC3339|unix-ts|YYYY-MM-DD>` exits after the first event at/after that timestamp - each prints a stderr info line and exits 0. A future `--until` also ends the run at that wall-clock instant even when no event ever arrives; a past `--until` has no wall-clock bound and only filters event dates. `--count 0` exits 0 with zero rows before connecting, once an account is selected (and before `--fields` is applied; `--dry-run` still reports the would-be selection). A count stop ends every account task, not just the emitting one: the account that spends the last slot broadcasts the stop, which wakes parked accounts (an account that saw no events ends within ~500ms). An account that only observes an already-exhausted budget stops itself without broadcasting, because the spender's stalled write can hand the slot back. A row that never reaches stdout hands its slot back: a stalled-writer drop only skips that row and keeps streaming, while a `--fields` projection failure (a path outside the known row fields) or a terminal emit error also stops the account, and a terminal stdout failure broadcasts the stop so parked accounts wake. A `--fields` projection failure broadcasts as a Usage error for the whole run, which then exits 1 even when other accounts had already succeeded. `--until` compares against the event's own date: message rows carry an RFC3339 `date`, Raw and Gap rows carry `state.date` (epoch seconds). A past `--until` therefore replays the backlog dated before it and stops at the first event at/after it, instead of expiring before the first row. Rows that carry no date at all (ChatAction, UserUpdate, CallbackQuery, MessageDeleted) can never match a date filter and never stop the run - use `--timeout-secs` to bound those. A date stop ends every account task, not just the one that crossed the boundary. When the stream stops, pending album members are flushed as an `Album` row rather than dropped - including albums swept from the buffer in the same tick as the stop - unless a `--fields` projection failure ended the account, since the album row would fail the same projection. That flush bypasses the count budget, so already-buffered album rows flushed at a stop or on a reconnect can push the final row count past `--count N`; they are dropped only when their own date is at/after a `--until` boundary (which the date stop withholds) or when a stalled stdout rejects the row (recorded in `dropped` on the next written row). An `Album` row carries its first member's date, so an album whose members straddle the boundary is written as one unit rather than split.

```json
{"event":"NewMessage","account":"work","id":123,"chat_id":456,"text":"...","date":"2026-08-13T12:00:00+00:00"}
```

`Raw` rows (from `--events Raw`, or from `--raw`, which implies it) carry the raw update base64-encoded in a `raw` field plus a `state` object with `date`/`seq` and, depending on the message-box variant, `pts` (common and channel box), `qts` (secondary box), or `channel_id` plus `pts` (channel box):

```json
{"event":"Raw","account":"work","raw":"<base64 TL serialization>","state":{"date":123,"seq":456,"pts":42}}
```

The default event type is `NewMessage` only. `--events` is an allowlist that gates all rows, including `Raw`. An unknown event name exits 1 before connect.

Valid names: `NewMessage`, `MessageEdited`, `MessageDeleted`, `Raw`, `Album`,
`Gap`, `Service`, `ChatAction`, `UserUpdate`, `CallbackQuery`.

### `CallbackQuery` rows

With `--events CallbackQuery`, button presses by other users on this account's bot messages emit slim rows (parsed from grammers' raw `BotCallbackQuery`/`InlineBotCallbackQuery` wrapper; with `CallbackQuery` absent from the allowlist these updates fall through to `Raw`):

```json
{"event":"CallbackQuery","account":"work","user_id":123,"chat_id":123,"message_id":456,"data":"force_sub:refresh","data_b64":"Zm9yY2Vfc3ViOnJlZnJlc2g="}
```

Top-level `seq` is a serve-only concept; listen rows carry none.

`chat_id` appears only for chat-scoped callbacks (`BotCallbackQuery`); inline callbacks carry `user_id` only. `data` is the decoded callback payload (lossy UTF-8); `data_b64` is the exact bytes. Answering a callback query is not exposed at this layer.

### `Album` rows

With `--events Album`, consecutive `NewMessage` updates that share a non-null `grouped_id` and the same chat coalesce into a single `Album` row. Album members never also appear as individual `NewMessage` rows. Ungrouped messages behave as before: they are emitted only when `NewMessage` is also in the allowlist.

```json
{"event":"Album","account":"work","chat_id":456,"grouped_id":9001,"ids":[1,2],"date":"2026-08-13T12:00:00+00:00","messages":[{"id":1,"text":"a"},{"id":2,"text":"b"}]}
```

`messages` holds full message payloads with the same shape as the body of a `NewMessage` row. `ids` is a convenience list in member order, and `date` is the first member's date. The album flushes about 500 ms after the last member arrives, so a straggler cannot hang the stream. An `Album` row may therefore appear up to 500 ms after other events that arrived in between.

### `Gap` rows

With `--events Gap`, `listen` tracks update sequence numbers (`pts`) per message stream: one common box, plus one box per channel. When a delivered update reports a `pts` higher than the previously observed `pts` plus the update's own `pts_count` (the same continuity rule grammers applies to the message box), a synthetic `Gap` row precedes the next events. The trigger is exactly that delivered-pts jump: updates dropped by grammers' `update_queue_limit` overflow never reach the tracker, and a difference fetch that ends prematurely heals through grammers' own replay without surfacing a jump, so neither produces a `Gap` row. Treat `Gap` as a best-effort loss hint, not a reliable re-sync signal — use `stream.resync` (serve) or a restart for guaranteed catch-up.

```json
{"event":"Gap","account":"work","reason":"pts_jump","expected_pts":11,"observed_pts":15,"state":{"date":123,"seq":456,"pts":15}}
```

The `state` object has exactly the shape documented for `Raw` rows. Channel gaps add a top-level `channel_id`. Healed difference fetches (a backfill that replays every missed update) do not produce `Gap` rows, because no events were lost from the stream.

### Deletion matching under `--chat`

Channel deletions carry a channel id and match directly. DM and basic-group deletions (`UpdateDeleteMessages`) do not identify their chat. When `--chat` targets a user or basic group, `listen` matches them through a local id-to-peer map built from observed `NewMessage` and `MessageEdited` rows under the same filter. Consequences:

- A deletion matches only when the deleted message id was observed earlier in the same stream session. While `--chat` is active, deletions of never-seen ids are suppressed (without `--chat`, all deletion events pass through).
- The map is bounded at 10,000 entries (under 1 MB), and the oldest entries are evicted first, so very old message ids may stop matching after long sessions.

`tele listen --dry-run --json`/`--jsonl` emits one JSONL row per selected account describing the intended stream, following the `would` convention (`event` holds the configured event allowlist, comma-joined):

```json
{"event":"NewMessage","account":"work","dry_run":true,"would":"stream NewMessage updates from account work"}
```

Runtime semantics:

- Ctrl+C exits `130`. On the streaming commands the process first grants about 1 s for rows already queued in the writer to reach stdout before exiting, so an interrupt does not silently discard the last buffered events; the stream task is aborted with the process.
- On stream failure, `listen` reconnects with exponential backoff (1 s to 30 s, capped at 5 consecutive attempts). An auth failure fails fast instead of retrying. Only a delivered, non-empty update resets the failure streak - and so does the end of a connection that stayed up for at least 60 seconds, so a quiet but long-lived stream does not accumulate failures across occasional outages.
- The underlying update stream uses `catch_up: true`: after downtime, the backlog accumulated while offline is replayed before live events. Consumers that require live-only behavior must filter by `date`.

## `tele serve`

```
tele serve --account NAME [--account NAME ...] [--events NewMessage,MessageEdited] [--catch-up]
```

`tele serve` is a duplex control plane for embedding scripts. It runs as a child process that owns one or more account sessions (1–32) and speaks newline-delimited JSON over stdio. Stdout carries server frames (handshake, responses, events); stdin carries driver frames (hello, requests); stderr carries the usual freeform log lines. The driving script is the supervisor: it spawns, feeds, parses, and terminates the process.

Process model:

- One or more accounts: selection resolves to at least one and at most 32 sessions, otherwise the process exits 1 before anything connects. Each account session is locked exclusively (OS-level per-account lock); other tele processes cannot open the same sessions while serve runs.
- `--parallel N` caps concurrent connect/reconnect attempts (default `parallel_max`); once connected, accounts serve concurrently, so the cap never serializes steady-state traffic.
- Exclusive ownership: the standard OS-level per-account session lock applies. While `tele serve` holds the sessions, no other tele process can open them, and the reverse holds too ("session <name> is in use by another process").
- Frames are single-line JSON objects terminated by `\n`; writers must flush per line.
- EOF on stdin shuts down cleanly: queued jobs drain, pending responses are flushed to stdout, the client disconnects, and the exit code is 0. Shutdown has a single 10-second budget measured from EOF detection, shared by the dispatcher wait, the drain, the post-abort `StreamDown` sweep, and the final stdout flush (each phase gets whatever remains). A main loop already parked in a stdout write when stdin closes can delay EOF detection by up to the 30-second write-stall budget. Ids still queued or in flight when the budget expires answer with a `StreamDown` error envelope; under sustained stdout backpressure one may be dropped server-side (its correlation id then never appears). A final stdin line without its trailing newline is processed like any other frame (an oversized unterminated tail yields the same size error) — a cleanly terminated stream gains no extra frame. When the run ends for any reason, the runtime is torn down with a 2-second cap, so the process exits even while stdin stays open (tokio's stdin read is an uncancellable blocking task that would otherwise hold the exit forever).
- A fatal account error (auth failure, or 5 consecutive stream failures) exits the process with that error — after the same bounded flush as EOF: ids queued or in flight when the account died still get their `StreamDown` replies and whatever stdout already holds is flushed before the exit code is produced.
- `--events` allowlist: `NewMessage` and `MessageEdited` (default `NewMessage`). Any other name exits 1 before connect.
- The default mode is live-only (updates from now on; no replay, no history). `--catch-up` first replays what was missed since the persisted update state.
- Stream failures reconnect automatically with exponential backoff (1 s to 30 s, up to 5 consecutive attempts); auth failures fail fast (exit 4). Only a delivered, non-empty update resets the failure streak - and so does the end of a connection that stayed up for at least 60 seconds: a connect alone does not reset it, so a connect-then-drop loop still reaches the give-up limit, while a quiet but long-lived stream does not accumulate failures across occasional outages.
- `tele serve --dry-run` validates the selection offline and prints a `Serve` row following the `would` convention; nothing connects.

### Handshake

Immediately after connecting, before reading any input, the server emits its hello:

```json
{"type":"hello","protocol":1,"min_protocol":1,"max_protocol":1,"account":"work","identity":{"user_id":1234567,"username":"work","first_name":"Work","phone_masked":"+7***456"},"last_seq":null}
```

The driver answers with its own hello to complete negotiation:

```json
{"type":"hello","protocol":1}
```

- The driver's `protocol` must be an integer inside `[min_protocol, max_protocol]` (inclusive). A valid value makes the server re-emit its hello. A missing, non-integer, or out-of-range value yields a `VersionMismatch` error envelope with no `id` (the parse never produced a request), and the driver should stop.
- `identity` describes the logged-in account: bare `user_id`, `username`, `first_name`, and `phone_masked` (masked, or null when the account has no phone on file). Secrets never appear in hello or anywhere else on the wire.
- `last_seq` is the highest event `seq` assigned in this process so far (null before the first event).
- Sending another hello later re-emits the server hello with current identity and `last_seq` values.
- After an internal stream rebuild, the server does not re-handshake; it emits a `Reconnected` event row instead.

### Multi-account serve

`tele serve --account a --account b` (or `--account all`, up to 32 accounts) serves every selected account from one process and one stdio connection. All of the above protocol rules are unchanged; the additions are:

- The hello gains an additive `accounts` array: one entry per served account, `{"name":..., "identity":{...}}`, sorted by name. The legacy `account` and `identity` fields stay and describe the first account (sorted alphabetically).
- Every account has its own connection, session lock, rate limiter, and update stream. Each account reconnects independently; a rebuild of one account does not disturb the others. Event rows carry the `account` field of the emitting account. The mutate lane stays a single ordered queue across all accounts.
- Requests may target an account by adding a top-level `"account": "<name>"` key to the params object (stripped by the server before op parsing). With one account served, omitting it keeps working exactly as before. With multiple accounts, omitting `"account"` on a routed op returns a `ServeError` naming the served accounts; an unknown name returns a `ServeError` listing the valid names.
- `stream.resync` follows the same rule: `"account"` resyncs that account only; omitted with multiple accounts resyncs every account. The response is still `{"resync":"started"}` and the server emits a `Reconnected` row per rebuilt account afterward.
- A fatal account error (auth failure, or 5 consecutive stream failures) exits the process with that error, same as single-account mode (including the bounded `StreamDown` flush described above).

### Requests and correlation

```json
{"id":17,"op":"msg send","params":{"chat":"@team","text":"hi"}}
```

- `id` is a driver-chosen unsigned integer, echoed on every response for correlation. Ids must be unique per connection: a repeated id is rejected with a `ServeError` naming the duplicate (the reply still echoes the id), while out-of-order ids are fine — only reuse is forbidden.
- Stdin frames are capped at 1 MiB per line: an over-long line yields a `ServeError` size error with no `id` (the line never parsed into a request), and the connection stays up.
- `op` is either a `"<group> <action>"` pair from the table below or a dotted transport op (`ping`, `ops.list`, `stream.resync`). Names mirror the CLI command each op wraps: `"msg send"` runs the same core behind `tele msg send`, with the same implementation, validation rules, and chat-target syntax (`@user`, `t.me/…` links, numeric ids, `me`, `+phone`; the phone branch wins over the numeric parse).
- `params` mirrors the command's flags in snake_case without the dashes. It must be a JSON object; omitting it means `{}`. Params parse with `deny_unknown_fields`: a typo'd key produces a `ServeError` naming the field in `error.param`. Missing required fields and wrong-typed values carry `error.param` too when the offender can be identified.
- An unknown op yields `NotImplemented`; its message lists every supported op. Prefer `ops.list` over parsing that message.

### Responses

```json
{"type":"response","id":17,"ok":true,"data":{}}
{"type":"response","id":18,"ok":false,"error":{"type":"InvocationError","message":"rpc error 420: FLOOD_WAIT (value: 17)","code":420,"name":"FLOOD_WAIT","seconds":17}}
```

`ok:false` envelopes carry the same error objects as one-shot `--json`: `type`, `message`, plus the additive `seconds`, `code`, and `name` keys documented above. `id` is omitted when the failure cannot be attributed to a request, such as a malformed input line or an over-long stdin frame that exceeded the 1 MiB cap.

Error taxonomy on the serve wire:

| `error.type` | When | Extra keys |
|---|---|---|
| `ParseError` | Input line is not valid JSON / not an object | — |
| `ServeError` | Framing or params problem: bad `id`/`op`/`params` shape, duplicate request id, stdin frame over the 1 MiB cap, unknown field, wrong param type, non-empty params where none are allowed | `param` (offending field name, when identified) |
| `UsageError` | Command-level validation failed (identical rules and wording to the CLI flags) | — |
| `AuthError` | Session invalid or logged out; fatal to the connection | — |
| `InvocationError` | Telegram RPC or transport failure, or an item the command needed that Telegram did not return (no such message, no media on it) | `code`, `name` (RPC-backed); `seconds` (wait value for RPC 420: `FLOOD_WAIT`, `SLOWMODE_WAIT`, …) |
| `Timeout` | Op exceeded its lane timeout; message names the op and the limit | `may_have_executed` (bool; true when the op may have partially executed before the timeout) |
| `ConfirmRequired` | Destructive op submitted without `"confirm":true` | `would` (the dry-run preview payload) |
| `NotImplemented` | Unknown op | message lists all supported ops |
| `VersionMismatch` | hello protocol outside the negotiated range | — |
| `StreamDown` | Job abandoned because the worker lost its connection (guard dropped), the serve stream ended before the job ran, or EOF arrived with the id queued; the stream may be rebuilt. Carries additive `may_have_executed: true` when the op ran to completion and only its reply was lost, or when a retry-unsafe op (`msg send`, `msg forward`, `msg vote`, `msg click`, `raw`) was cancelled after its RPC was already polled — in both cases a blind retry can duplicate the effect | `may_have_executed` |
| `QueueFull` | The mutate or read lane queue is full (read lane capacity 64 per worker). The caller should retry after existing jobs drain, with a fresh request id (ids are never reusable) | — |

A connection accepts at most 100,000 unique request ids; once exhausted, reconnect to reset the id space (the driver need not persist ids across connections).

Rare kinds from the shared error model may also surface additively: `ConfigError`, `TaskPanicError`, `Error`. In one-shot `--json` mode, a SIGINT produces `Interrupted` with `message: "interrupted by SIGINT"`.

### Events

Between requests, the server polls the update stream and emits event rows on stdout. Rows reuse the `tele listen` serializers (poll and event output match): a `NewMessage` or `MessageEdited` row is the flattened message object, the same shape as a `msg get` row, with these top-level keys merged in:

```json
{"event":"NewMessage","account":"work","chat_id":456,"seq":12,"id":789,"date":"2026-08-24T10:00:00+00:00","text":"..."}
```

- `event` is one of the configured `--events` kinds. Updates outside the allowlist are consumed for state tracking but never emitted.
- `chat_id` appears when the update identifies its chat.
- `seq` is stamped on every emitted frame and counts monotonically from 1 for the lifetime of the `tele serve` process. It continues uninterrupted across internal reconnects and resyncs, and restarts at 1 only when the process restarts.
- Each successful internal stream rebuild emits a `Reconnected` row: `{"event":"Reconnected","account":"work","seq":N}`.
- Gap detection: track the last seen `seq`. A skipped number means stdout rows were lost — either the writer could not emit a row (transient stdout errors; the server retries once and then logs to stderr) or rows were lost downstream (likewise, a hello whose `last_seq` exceeds what you have read). Send `stream.resync` to force a rebuild with catch-up replay. Replays are deduplicated server-side through a bounded (chat, message-id, pts) key with a capacity of 10,000 (oldest evicted first), so replayed updates stay invisible unless they fall outside that window.

### Transport ops

Inline ops handled by the serve loop itself (no route entry):

| op | params | `data` | notes |
|---|---|---|---|
| `ping` | ignored | `{"pong":true}` | Liveness probe. |
| `ops.list` | must be empty | `{"ops":[…]}` | Self-description, sorted by `op`. |
| `stream.resync` | must be empty | `{"resync":"started"}` | Rebuilds the update stream with catch-up; the response is sent before the rebuild starts. |

`ping` and `stream.resync` respond immediately, and so does `ops.list`; none of the three occupies an op lane. Each `ops.list` entry has the schema
`{"op","summary","group","read_only","destructive","retry_safe"}` where
`group` is the leading word of a spaced op (`account`, `cache`, `chat`, `dialog`,
`msg`, `privacy`, `profile`, `raw`, `sticker`, `story`, `topic`,
`contact`) or `transport` for the three inline ops. The list covers all 93 routed ops plus the 3 inline ops, so it holds 96 entries. Recount with `rg -c 'serve_route!\(' src/` (or `Select-String -Path src\commands\*.rs,src\commands\*\*.rs -Pattern 'serve_route!\('`).

### Two-lane execution and timeouts

- Mutate lane: one worker; jobs run strictly in submission order (queue depth 64).
- Read lane: two workers; read jobs run concurrently, and their responses may interleave with each other and with mutate responses (64-deep queue per worker, 128 before QueueFull; try_send_to_lane falls back to the idle sibling before rejecting).
- Per-op timeouts are enforced per job. Expiry yields a `Timeout` error envelope correlated by request `id`:

| Class | Limit | Applies to |
|---|---|---|
| simple | 30s | mutating ops and short reads |
| paginated | 120s | list/search/get-style reads |
| story send | 600s | `story send` (media upload) |
| download | none | `msg download` and `msg export` stream until completion |
| raw | 120s | `raw` |

### Confirm gate

Destructive ops refuse to execute until the driver proves intent. Submitting one without `"confirm":true` returns a `ConfirmRequired` error whose `would` is the dry-run preview computed from the submitted params:

```json
{"type":"response","id":21,"ok":false,"error":{"type":"ConfirmRequired","message":"op msg delete is destructive and requires confirm:true","would":{"dry_run":true,"ids":[],"self_only":false,"would":"delete all messages in chat @game"}}}
```

- The destructive set today: `cache clear`, `chat kick`, `chat leave`, `contact remove`,
  `dialog archive`, `dialog delete`, `dialog pin`, `dialog folder-delete`, `dialog folder-reorder`,
  `msg delete`, `raw`, `sticker remove`, `story delete`, `topic delete` — the
  `raw` registry is gated as a whole because individual registry entries include mutating methods.
  The dialog set grew: `dialog archive`, `dialog pin`, `dialog folder-delete`, and
  `dialog folder-reorder` mutate the chat list or folder layout irreversibly, so they require
  confirm exactly like `dialog delete` (their `destructive` hint in `ops.list` and the MCP
  descriptor's `destructiveHint` follow).
- Resubmit the same params plus `"confirm":true` to proceed. `"confirm":false` does not unlock the gate.
- The gate applies even to `"dry_run":true` submissions of destructive ops.
- Once accepted, the `confirm` key is stripped before params parsing (it never trips `deny_unknown_fields`). Non-destructive ops strip a stray `confirm` the same way; sending `confirm` inside `params` without passing the gate is an unknown-field `ServeError`.

### Dry-run

Any routed op accepts `"dry_run":true` in its params. The request is validated and answered inline (no lane, no timeout) with the same payload shape as the CLI's `--dry-run`: `dry_run:true`, a human-readable `would` describing the exact intended action, and the operation's own argument keys. No network call is made.

### Backpressure

Intake is bounded end to end: a 64-line stdin queue, a 64-deep dispatcher channel, a 64-deep mutate queue, and two 64-deep read queues (128 read jobs queued before `QueueFull`; an idle sibling is tried before rejecting). A full dispatcher channel answers the request with a retryable `ServeError` ("dispatcher queue full; driver is outpacing the op lanes"); use a fresh request id on retry. A slow consumer stalls the pipeline instead of growing memory without bound. Read stdout continuously.

The account-to-main event hop is bounded too (256 slots) and its wait is capped at 30 seconds: grammers hands the client an *unbounded* update channel, so an account task that parked on the send forever would let that channel grow without limit. When the wait expires the event is dropped, a stderr line counts the drops, and the count rides along with the next event as a `Gap` row (`"reason":"consumer_stalled"`, `"dropped":N`) so the driver sees the gap on the wire instead of a silent hole.

### Op table (93 routes)

Lane `mutate` is the ordered lane; `read` is the concurrent lane. The hints column lists only non-default flags: `read_only` performs no state change, `destructive` sits behind the confirm gate, and `retry_unsafe` means a blind retry can duplicate an effect. An absent hint means mutating, non-destructive, or retry-safe respectively. Recount the routes with `rg -c 'serve_route!\(' src/`.

`contact` group:

| op | summary | lane | timeout | hints |
|---|---|---|---|---|
| `contact add` | add a contact by phone number | mutate | 30s | |
| `contact block` | block a user | mutate | 30s | |
| `contact list` | list contacts | read | 120s | read_only |
| `contact remove` | remove a contact | mutate | 30s | destructive |
| `contact unblock` | unblock a user | mutate | 30s | |

`dialog` group:

| op | summary | lane | timeout | hints |
|---|---|---|---|---|
| `dialog archive` | archive or unarchive a dialog | mutate | 30s | destructive |
| `dialog delete` | remove a dialog from the chat list | mutate | 30s | destructive |
| `dialog draft` | save or clear a chat draft | mutate | 30s | |
| `dialog drafts` | list chats holding unsent drafts | read | 120s | read_only |
| `dialog folder-create` | create a chat folder with type flags | mutate | 30s | |
| `dialog folder-delete` | delete a chat folder by id | mutate | 30s | destructive |
| `dialog folder-reorder` | reorder chat folders by id list | mutate | 30s | destructive |
| `dialog folders` | list chat folders (dialog filters) | read | 120s | read_only |
| `dialog list` | list recent dialogs | read | 120s | read_only |
| `dialog pin` | pin or unpin a dialog in the chat list | mutate | 30s | destructive |

`cache` group:

| op | summary | lane | timeout | hints |
|---|---|---|---|---|
| `cache sync` | sync recent messages from a chat into the local cache | mutate | 120s | |
| `cache search` | search the local message cache offline | read | 30s | read_only |
| `cache stats` | show local cache statistics | read | 30s | read_only |
| `cache clear` | clear the local message cache | mutate | 30s | destructive |

`msg` group:

| op | summary | lane | timeout | hints |
|---|---|---|---|---|
| `msg click` | click an inline button on a bot message | mutate | 30s | retry_unsafe |
| `msg delete` | delete a message or all my messages in a chat | mutate | 30s | destructive |
| `msg download` | download message media to disk | read | none | read_only retry_unsafe |
| `msg edit` | edit the text or media of an outgoing message | mutate | 30s | |
| `msg export` | export chat history to JSONL or TXT | read | none | read_only retry_unsafe |
| `msg forward` | forward messages between chats | mutate | 30s | retry_unsafe |
| `msg get` | fetch messages from a chat by recency or id | read | 120s | read_only |
| `msg pin` | pin or unpin a message in a chat | mutate | 30s | |
| `msg poll-close` | close a poll so no more votes are accepted | mutate | 30s | |
| `msg poll-results` | fetch fresh poll results for a message | read | 30s | read_only |
| `msg poll-unread` | list messages with unread poll votes | read | 30s | read_only |
| `msg poll-votes` | list voters for a poll option | read | 30s | read_only |
| `msg react` | add or remove a reaction on a message | mutate | 30s | |
| `msg read` | mark a chat read up to a message | mutate | 30s | |
| `msg scheduled` | list scheduled messages for a chat | read | 120s | read_only |
| `msg scheduled-delete` | delete scheduled messages by id | mutate | 30s | |
| `msg scheduled-send` | send scheduled messages now by id | mutate | 30s | |
| `msg search` | search messages in a chat or globally | read | 120s | read_only |
| `msg send` | send a text message to a chat | mutate | 30s | retry_unsafe |
| `msg transcribe` | transcribe a voice or video-note message | mutate | 30s | |
| `msg transcribe-rate` | rate a transcription | mutate | 30s | |
| `msg translate` | translate message text or free text | read | 30s | read_only |
| `msg typing` | send a chat action such as typing | mutate | 30s | |
| `msg vote` | vote in a poll attached to a message | mutate | 30s | retry_unsafe |

`privacy` group:

| op | summary | lane | timeout | hints |
|---|---|---|---|---|
| `privacy get` | show one privacy setting | read | 120s | read_only |
| `privacy set` | set one privacy setting | mutate | 30s | |

`profile` group:

| op | summary | lane | timeout | hints |
|---|---|---|---|---|
| `profile emoji-status` | set or clear my emoji status | mutate | 30s | |
| `profile get` | show my profile | read | 120s | read_only |
| `profile photo` | set or clear my profile photo | mutate | 30s | |
| `profile photos` | list profile photo history (id/date/sizes) | read | 120s | read_only |
| `profile set` | update my name or bio | mutate | 30s | |

`raw` group:

| op | summary | lane | timeout | hints |
|---|---|---|---|---|
| `raw` | invoke one raw TL method by name | mutate | 120s | destructive retry_unsafe |

`sticker` group:

| op | summary | lane | timeout | hints |
|---|---|---|---|---|
| `sticker install` | install a sticker set | mutate | 30s | |
| `sticker list` | list installed sticker sets | read | 120s | read_only |
| `sticker remove` | uninstall a sticker set | mutate | 30s | destructive |
| `sticker search` | search sticker sets by keyword | read | 120s | read_only |
| `sticker show` | list stickers in an installed set | read | 120s | read_only |

`story` group:

| op | summary | lane | timeout | hints |
|---|---|---|---|---|
| `story delete` | delete one of my stories | mutate | 30s | destructive |
| `story edit` | edit one of my stories | mutate | 600s | |
| `story link` | export a deep link for a story | read | 30s | read_only |
| `story list` | list stories for peers | read | 120s | read_only |
| `story pin` | pin one of my stories | mutate | 30s | |
| `story reactions` | list reactions on a story | read | 120s | read_only |
| `story read` | mark a peer's stories as read | mutate | 30s | |
| `story send` | post a new story | mutate | 600s | |
| `story unpin` | unpin one of my stories | mutate | 30s | |
| `story viewers` | list viewers of a story | read | 120s | read_only |
| `story views` | fetch story view counts | read | 30s | read_only |

`topic` group:

| op | summary | lane | timeout | hints |
|---|---|---|---|---|
| `topic close` | close a forum topic | mutate | 30s | |
| `topic create` | create a forum topic in a channel | mutate | 30s | |
| `topic delete` | delete a forum topic | mutate | 30s | destructive |
| `topic edit` | rename or re-icon a forum topic | mutate | 30s | |
| `topic list` | list forum topics in a channel | read | 120s | read_only |
| `topic pin` | pin or unpin a forum topic | mutate | 30s | |
| `topic reopen` | reopen a closed forum topic | mutate | 30s | |

`account` group:

| op | summary | lane | timeout | hints |
|---|---|---|---|---|
| `account sessions list` | list active device sessions | read | 120s | read_only |
| `account sessions web` | list active web login sessions | read | 120s | read_only |
| `account status` | probe authorization and account-level API health | read | 120s | read_only |
| `account ttl get` | show the inactive-account self-destruct TTL | read | 120s | read_only |
| `account ttl set` | set the inactive-account self-destruct TTL | mutate | 30s | |

`chat` group:

| op | summary | lane | timeout | hints |
|---|---|---|---|---|
| `chat admin` | promote or demote a chat admin | mutate | 30s | |
| `chat admin-log` | list recent chat admin log events | read | 120s | read_only |
| `chat create` | create a group, supergroup, or channel | mutate | 30s | |
| `chat edit` | edit chat title, about, or photo | mutate | 30s | |
| `chat invite` | invite users or manage invite links | mutate | 30s | |
| `chat join` | join a chat by target or invite link | mutate | 30s | |
| `chat kick` | kick, ban, or restrict a chat participant | mutate | 30s | destructive |
| `chat leave` | leave a chat or channel | mutate | 30s | destructive |
| `chat link` | show or set the discussion link of a channel | mutate | 30s | |
| `chat participants` | list chat participants | read | 120s | read_only |
| `chat permissions` | show a participant's actual rights (read-back) | read | 30s | read_only |
| `chat requests` | list or act on pending join requests | mutate | 30s | |
| `chat settings` | update or read channel settings | mutate | 30s | |
| `chat stats` | show broadcast or megagroup stats | read | 120s | read_only |

### Serve stability

Serve frames follow the same rule as everything in this file: additive changes only. New ops appear in `ops.list` before scripts rely on them; new hint or row fields are additive. Existing `op` names, envelope shapes, and error `type` strings do not change meaning within a negotiated protocol range. Discover ops dynamically via `ops.list` instead of hardcoding the table above.

## `tele mcp`

```
tele mcp --account NAME [--read-only] [--groups g1,g2]
```

`tele mcp` is an MCP stdio server for LLM agents. It exposes every routed `tele serve` op as an MCP tool, so an agent drives one Telegram account through the same planner/runner core as the CLI, without shelling out or parsing CLI tables. It is implemented on rmcp 3.1 (the official Rust SDK) and speaks JSON-RPC 2.0 over stdio per the Model Context Protocol. An MCP client spawns the process (client config snippets below); you do not run it interactively.

### MCP resources

`tele mcp` also advertises the MCP `resources` capability with three read-only context resources: `tele://skill` (the SKILL.md agent guide embedded in the binary, `text/markdown`, same bytes as `tele skill print`), `tele://profile` (the bound account's profile as JSON, same shape as `profile get`), and `tele://dialogs` (the first 100 dialogs as JSON, same shape as `dialog list --limit 100`). `resources/list` and `resources/read` work in both full and `--read-only` modes; `profile` and `dialogs` reads hit the network exactly like the equivalent tools. `--groups` scopes resources the same way it scopes tools: `tele://profile` requires group `profile`, `tele://dialogs` requires group `dialog`, and `tele://skill` stays public; out-of-scope reads fail with MCP error `-32602` naming the `--groups` gate, and `resources/list` hides them. Unknown URIs fail with MCP error `-32602` listing the available set.

Process model:

- Exactly one account: `--account NAME` is fixed for the server's lifetime, and every tool runs as that account. The standard OS-level session lock applies: while `tele mcp` holds the session, no other tele process can open it, and the reverse holds too ("session <name> is in use by another process").
- Logs stay on stderr; stdout is transport only. Startup emits
  `mcp: serving N tools (full|read-only) over stdio for account NAME`.
- `--read-only` omits every mutating tool from `tools/list`; only the 35 read-only tools of the table below are discoverable.
- `--groups msg,dialog` keeps only tools whose op group matches (comma-delimited, case-insensitive). Combined with `--read-only`, the two filters AND together. Both flags are discovery filters: a hidden tool is also rejected at `tools/call` with an `invalid_params` error, so treat them as a firm security gate, not just curation.
- EOF on stdin shuts down cleanly: the Telegram client disconnects and the exit code is 0.

### Transport and lifecycle

The rmcp stdio transport uses the legacy initialize handshake:

- The server declares protocol version `2025-11-25` and negotiates down to
  `2025-06-18` if the client offers it. The base spec revision 2026-07-28
  removed `initialize`, but no shipped client requires it yet, so tele pins
  the legacy handshake for maximum compatibility.
- Lifecycle: `initialize`, then `notifications/initialized`, then any number of
  `tools/list`, `tools/call`, and `ping`.
- Server capabilities advertise tools only; there is no `listChanged` yet.
- The `initialize` result carries `serverInfo` (`name: "tele"`, crate version) plus an instructions string naming the bound account, the universal `dry_run:true` convention, and the ConfirmRequired / `arguments.confirm=true` flow (plus a note that mutating tools are hidden when started with `--read-only`). Surface this string to the model.

### Tool naming

Op names map to tool names deterministically: spaces become underscores.

- `msg send` becomes `msg_send`, `account sessions list` becomes
  `account_sessions_list`, and `chat admin-log` becomes `chat_admin-log`.
- Every name matches `^[A-Za-z0-9_-]{1,128}$`.
- Names are unique across the table; `tools/list` returns them sorted
  alphabetically.

### Tool descriptor

Each entry in `tools/list` carries:

| field | value |
|---|---|
| `name` | mapped tool name |
| `description` | op summary; destructive ops append: "Destructive: the first call rejects with ConfirmRequired; resend with arguments.confirm=true to run it." |
| `inputSchema` | JSON Schema draft 2020-12 object: `type: object`, `additionalProperties: false`, properties derived from each op's Params structs via schemars (doc comments become property descriptions) |
| `annotations` | `readOnlyHint` = route read_only flag; `destructiveHint` = route destructive flag; `idempotentHint` = true when read-only, else the route retry_safe flag |

No separate `title` field is emitted; clients fall back to `name`. Annotations are hints for clients, not enforcement. The confirm gate below enforces.

### Safety model

- Dry-run everywhere: every tool accepts `"dry_run": true` and answers offline with the CLI-shaped would payload (`dry_run:true`, a human-readable `would`, and the operation's own argument keys). No network call is made.
- Confirm gate: destructive tools reject the first call with an `isError:true` result whose text contains the `ConfirmRequired` envelope including the computed `would` preview. Resend the same arguments plus `"confirm": true` to run (`"confirm": false` does not unlock). The destructive set today is 14 tools: `cache_clear`, `chat_kick`, `chat_leave`, `contact_remove`,
  `dialog_archive`, `dialog_delete`, `dialog_folder-delete`, `dialog_folder-reorder`,
  `dialog_pin`, `msg_delete`, `raw`, `sticker_remove`, `story_delete`,
  and `topic_delete`. All of them carry `destructiveHint: true`.
- `--read-only`: mutating tools are absent from `tools/list`.
- `--groups`: least-privilege curation before the first request (for example,
  `--groups msg,dialog` exposes only messaging and dialog tools).
- `raw` additionally requires `allow_raw:true` in its arguments (the tool-schema
  twin of the CLI `--allow-raw` flag), including for `"dry_run":true` previews.

### Error taxonomy

Only one failure class is protocol-level; everything else arrives in-band so the model can self-correct:

| failure | wire shape |
|---|---|
| unknown tool name | JSON-RPC error `-32602` invalid_params: `unknown tool X; use tools/list to see the N available tele tools` (where N is the visible count under the current `--read-only`/`--groups` gate) |
| everything else | normal response whose text carries a tele envelope; `isError: true` marks failure, `isError` absent/false on success |

Envelope `type` strings inside `isError:true` text reuse the serve taxonomy:

| envelope `type` | when | extra keys |
|---|---|---|
| `ConfirmRequired` | destructive tool called without `"confirm":true` | `would` (the dry-run preview payload) |
| `ServeError` | params failed deserialization/validation (`deny_unknown_fields`: typo'd, missing, wrong-typed keys) | `param` (offending field when identified) |
| `UsageError` | command-level validation failed (identical rules and wording to the CLI flags) | — |
| `AuthError` | session invalid or logged out; restart the server after re-login | — |
| `InvocationError` | Telegram RPC or transport failure, or an item the command needed that Telegram did not return (no such message, no media on it) | `code`, `name`; `seconds` on RPC 420 waits (`FLOOD_WAIT`, `SLOWMODE_WAIT`, …) |
| `ConfigError`, `TaskPanicError`, `Error` | rare kinds from the shared error model | — |

Self-correction loop: fix params per `ServeError.param`, add
`"confirm":true` after `ConfirmRequired`, wait out `seconds` on an
`InvocationError` with `name: FLOOD_WAIT`, or switch to `"dry_run":true`
to preview anything first. MCP applies the same lane timeouts as the serve wire (30s simple, 120s paginated/raw, 600s story send, no limit on download). rmcp answers JSON-RPC requests concurrently, so read-only tools may overlap; mutating tools are serialized and run one at a time in arrival order, exactly like the serve wire's single mutate lane. That ordering is load-bearing for read-modify-write ops (for example `privacy set`, which fetches, merges, and writes the rule set).

### Not exposed over MCP

`tele serve`'s three inline transport ops are serve-loop concepts, not MCP tools: `ping` (MCP has its own protocol-level ping), `ops.list` (replaced by `tools/list`), and `stream.resync` (no event streaming over MCP yet). They appear in neither the tool table nor `tools/list`.

### Tool table (93)

Same hints notation as the serve table: listed values mark non-defaults, and an absent hints cell means mutating, non-destructive, or retry-safe. All 93 tools are discoverable in full mode; the 35 rows carrying `read_only` survive `--read-only`.

`account` group (5):

| tool | summary | hints |
|---|---|---|
| `account_sessions_list` | list active device sessions | read_only |
| `account_sessions_web` | list active web login sessions | read_only |
| `account_status` | probe authorization and account-level API health | read_only |
| `account_ttl_get` | show the inactive-account self-destruct TTL | read_only |
| `account_ttl_set` | set the inactive-account self-destruct TTL | |

`chat` group (14):

| tool | summary | hints |
|---|---|---|
| `chat_admin` | promote or demote a chat admin | |
| `chat_admin-log` | list recent chat admin log events | read_only |
| `chat_create` | create a group, supergroup, or channel | |
| `chat_edit` | edit chat title, about, or photo | |
| `chat_invite` | invite users or manage invite links | |
| `chat_join` | join a chat by target or invite link | |
| `chat_kick` | kick, ban, or restrict a chat participant | destructive |
| `chat_leave` | leave a chat or channel | destructive |
| `chat_link` | show or set the discussion link of a channel | |
| `chat_participants` | list chat participants | read_only |
| `chat_permissions` | show a participant's actual rights (read-back) | read_only |
| `chat_requests` | list or act on pending join requests | |
| `chat_settings` | update or read channel settings | |
| `chat_stats` | show broadcast or megagroup stats | read_only |

`contact` group (5):

| tool | summary | hints |
|---|---|---|
| `contact_add` | add a contact by phone number | |
| `contact_block` | block a user | |
| `contact_list` | list contacts | read_only |
| `contact_remove` | remove a contact | destructive |
| `contact_unblock` | unblock a user | |

`cache` group (4):

| tool | summary | hints |
|---|---|---|
| `cache_clear` | clear the local message cache | destructive |
| `cache_search` | search the local message cache offline | read_only |
| `cache_stats` | show local cache statistics | read_only |
| `cache_sync` | sync recent messages from a chat into the local cache | |

`dialog` group (10):

| tool | summary | hints |
|---|---|---|
| `dialog_archive` | archive or unarchive a dialog | destructive |
| `dialog_delete` | remove a dialog from the chat list | destructive |
| `dialog_draft` | save or clear a chat draft | |
| `dialog_drafts` | list chats holding unsent drafts | read_only |
| `dialog_folder-create` | create a chat folder with type flags | |
| `dialog_folder-delete` | delete a chat folder by id | destructive |
| `dialog_folder-reorder` | reorder chat folders by id list | destructive |
| `dialog_folders` | list chat folders (dialog filters) | read_only |
| `dialog_list` | list recent dialogs | read_only |
| `dialog_pin` | pin or unpin a dialog in the chat list | destructive |

`msg` group (24):

| tool | summary | hints |
|---|---|---|
| `msg_click` | click an inline button on a bot message | retry_unsafe |
| `msg_delete` | delete a message or all my messages in a chat | destructive |
| `msg_download` | download message media to disk | read_only retry_unsafe |
| `msg_edit` | edit the text or media of an outgoing message | |
| `msg_export` | export chat history to JSONL or TXT | read_only retry_unsafe |
| `msg_forward` | forward messages between chats | retry_unsafe |
| `msg_get` | fetch messages from a chat by recency or id | read_only |
| `msg_pin` | pin or unpin a message in a chat | |
| `msg_poll-close` | close a poll so no more votes are accepted | |
| `msg_poll-results` | fetch fresh poll results for a message | read_only |
| `msg_poll-unread` | list messages with unread poll votes | read_only |
| `msg_poll-votes` | list voters for a poll option | read_only |
| `msg_react` | add or remove a reaction on a message | |
| `msg_read` | mark a chat read up to a message | |
| `msg_scheduled` | list scheduled messages for a chat | read_only |
| `msg_scheduled-delete` | delete scheduled messages by id | |
| `msg_scheduled-send` | send scheduled messages now by id | |
| `msg_search` | search messages in a chat or globally | read_only |
| `msg_send` | send a text message to a chat | retry_unsafe |
| `msg_transcribe` | transcribe a voice or video-note message | |
| `msg_transcribe-rate` | rate a transcription | |
| `msg_translate` | translate message text or free text | read_only |
| `msg_typing` | send a chat action such as typing | |
| `msg_vote` | vote in a poll attached to a message | retry_unsafe |

`privacy` group (2):

| tool | summary | hints |
|---|---|---|
| `privacy_get` | show one privacy setting | read_only |
| `privacy_set` | set one privacy setting | |

`profile` group (5):

| tool | summary | hints |
|---|---|---|
| `profile_emoji-status` | set or clear my emoji status | |
| `profile_get` | show my profile | read_only |
| `profile_photo` | set or clear my profile photo | |
| `profile_photos` | list profile photo history (id/date/sizes) | read_only |
| `profile_set` | update my name or bio | |

`raw` group (1):

| tool | summary | hints |
|---|---|---|
| `raw` | invoke one raw TL method by name | destructive retry_unsafe |

`sticker` group (5):

| tool | summary | hints |
|---|---|---|
| `sticker_install` | install a sticker set | |
| `sticker_list` | list installed sticker sets | read_only |
| `sticker_remove` | uninstall a sticker set | destructive |
| `sticker_search` | search sticker sets by keyword | read_only |
| `sticker_show` | list stickers in an installed set | read_only |

`story` group (11):

| tool | summary | hints |
|---|---|---|
| `story_delete` | delete one of my stories | destructive |
| `story_edit` | edit one of my stories | |
| `story_link` | export a deep link for a story | read_only |
| `story_list` | list stories for peers | read_only |
| `story_pin` | pin one of my stories | |
| `story_reactions` | list reactions on a story | read_only |
| `story_read` | mark a peer's stories as read | |
| `story_send` | post a new story | |
| `story_unpin` | unpin one of my stories | |
| `story_viewers` | list viewers of a story | read_only |
| `story_views` | fetch story view counts | read_only |

`topic` group (7):

| tool | summary | hints |
|---|---|---|
| `topic_close` | close a forum topic | |
| `topic_create` | create a forum topic in a channel | |
| `topic_delete` | delete a forum topic | destructive |
| `topic_edit` | rename or re-icon a forum topic | |
| `topic_list` | list forum topics in a channel | read_only |
| `topic_pin` | pin or unpin a forum topic | |
| `topic_reopen` | reopen a closed forum topic | |

### Backpressure

Partly applicable: rmcp answers requests concurrently, so read-only calls may overlap freely. Mutating calls are serialized behind a single gate, so at most one mutating tool runs at a time; there is no queue bound, so a client that fires many mutating calls in a row will see them run one after another rather than being rejected (contrast `tele serve`'s bounded intake, which drops with a `QueueFull` error).

### Client configuration

Claude Desktop reads `%APPDATA%\Claude\claude_desktop_config.json`:

```json
{
  "mcpServers": {
    "tele": {
      "command": "tele",
      "args": ["mcp", "--account", "work"]
    }
  }
}
```

Claude Code reads project `.mcp.json` (same `mcpServers` shape as above), or you can run:

```
claude mcp add --transport stdio tele -- tele mcp --account work
```

Cursor reads `.cursor/mcp.json` in the project root:

```json
{
  "mcpServers": {
    "tele": {
      "command": "tele",
      "args": ["mcp", "--account", "work", "--read-only"]
    }
  }
}
```

Adjust `--account`, `--groups`, and the binary path for your setup. Absolute binary paths are safer in client configs.

### MCP stability

Tool names, the descriptor fields above, and the `-32602` unknown-tool shape are stable. New tools appear additively in `tools/list`; new inputSchema properties are additive; existing property types do not change meaning. Discover tools via `tools/list` instead of hardcoding the table above.

## `tele takeout`

```
tele takeout start [--contacts] [--messages] [--photos]
tele takeout export [--message-limit <1-1000000>] [--redact-phones]
tele takeout finish [--abandon]
```

All three subcommands require explicit account selection. Per-account export artifacts live under `<app data>/export/<account>/`: `contacts.json`, `messages.jsonl`, `dialogs.json`, and the state file `takeout.json`. `--redact-phones` replaces every `phone` value in `contacts.json` with `"[REDACTED]"`.

`--photos` asks the server to include files in the takeout session, but the export writes `contacts.json`, `dialogs.json` and `messages.jsonl` only — media files are not downloaded, and the command warns about it on stderr. Use `tele msg download` for media.

`takeout start` requires at least one scope flag (`--contacts`, `--messages`, or `--photos`); with no flag it exits 1 with a Usage error before connect.

**Progress (human TTY mode):** without `--json`/`--jsonl` and with stderr attached to a terminal, export reports each dialogs page (`dialogs page 2: +100 dialogs`) and each history page (`dialog 3/57 Alice msgs=120`, style `dialog i/N <name> msgs=<n>`) on stderr through the standard log line channel. Stdout stays empty until the final envelope. Machine mode emits no progress lines, and neither does a non-terminal stderr (piped or redirected CI logs stay silent); `-q` silences progress through the usual `[error]`-only floor.

**Cursor resume:** `takeout.json` carries per-dialog checkpoints
(`{"takeout_id":1,"checkpoints":{"-1001234":4567,"42":-1}}`). A checkpoint value is the oldest message id written for that dialog; `-1` marks a completed dialog. On a re-run, `export` appends to `messages.jsonl` instead of truncating: completed dialogs are skipped, partially exported dialogs continue from their checkpoint cursor, and pages are flushed and synced to disk before their checkpoint is saved. A crash between a page write and a checkpoint save can duplicate at most one page of one dialog on resume; it never loses data (the export-failure guidance above says the same). Checkpoints assume the same `--message-limit`; delete the export dir to redo an export with different settings. The failure message for partial exports points at this automatic resume; when the server-side takeout session has expired (`TAKEOUT_INVALID`/`TAKEOUT_REQUIRED`), it instead says resume cannot work and points at `tele takeout finish --abandon` followed by `tele takeout start`. A failed export keeps its typed error variant in the machine envelope — an RPC failure stays an `InvocationError` carrying `code`, `name`, and (on 420 waits) `seconds`, an auth failure stays an `AuthError` with exit 4 — and the guidance is appended to the row's `error.message` instead of replacing the variant.

**State file:** `takeout.json` is written atomically (temp file + rename), so a crash mid-write cannot leave a half-written state. A state file that exists but cannot be read or parsed (including a missing/ non-integer `takeout_id`) refuses `start`, `export`, and `finish` with a Usage error that explains the state is unrecoverable and names the file to delete by hand; `start` does not delete the partial export or the corrupt file itself, so nothing is destroyed before you can inspect it.

**Deleted messages:** rows the server returns as `MessageEmpty` (deleted messages) are skipped and counted; the export summary carries additive `skipped_deleted` and a stderr warning names the count. A dialog whose peer is missing from the response pages is skipped with a stderr warning instead of failing the whole export, and dialog pagination now detects a stalled cursor (the server re-serving the same page) and fails with a resume hint instead of looping forever.

**Finish:** the default `finish` ends the session as successful (`success:true`). `finish --abandon` sends `success:false`, so the server treats the session as abandoned. Both clear the local state file afterwards and echo the server boolean in `"finished"`.

## `tele raw`

```
tele raw TL_NAME --args JSON --allow-raw
```

`TL_NAME` is a registry name from `src/commands/raw.rs`. Rust TL types are static, so the registry is a typed match: each supported method has a handler arm and a documented `--args` shape. Every invocation requires the `--allow-raw` ack (raw runs at full account power), including `--dry-run` previews; without it the command exits 1 before validation. An unregistered name exits 1 with the message
`raw method not in registry: <name>; add an arm in src/commands/raw.rs (registered: [...])` (the trailing list shows every valid name).
`--args` is a JSON object of constructor kwargs. The result lands in `results[].data`. Mutating raw calls still require `--account` and honor `--dry-run` (dry-run does not invoke).

Registry names (25):

- Read-only, no args: `messages.GetAllDrafts`, `account.GetAuthorizations`,
  `messages.GetDialogUnreadMarks`, `messages.GetAvailableEffects`.
- Peer-targeted read-only (`--args` key `chat`, same target syntax as `--chat`;
  `channels.GetFullChannel` and the stats methods use key `channel`):
  `channels.GetFullChannel`, `users.GetUsers` (`id`: array of targets),
  `messages.GetHistory`, `messages.GetScheduledHistory`,
  `messages.Search` (`q` required; `filter` one of `empty|photos|video|gif|documents|urls|audio|voice`;
  optional `from_id`, `top_msg_id`),
  `messages.GetMessagesViews` (`id`: array of message ids, `increment`: bool),
  `messages.ReadReactions`, `messages.ReadMentions` (optional `top_msg_id`),
  `stats.GetBroadcastStats`, `stats.GetMegagroupStats`.
- Other read-only: `contacts.Search` (`q` required, optional `limit`),
  `messages.TranslateText` (`to_lang`, `text`),
  `messages.TranscribeAudio` (`chat`, `msg_id`),
  `messages.ComposeMessageWithAI` (`text`).
- Mutating (explicit `--account` required, honors `--dry-run`):
  `account.UpdateProfile`, `account.SetAuthorizationTTL`
  (`authorization_ttl_days`: integer), `contacts.DeleteByPhones`
  (`phones`: array of phone numbers), `messages.ExportChatInvite`,
  `messages.AppendTodoList` (`chat`, `msg_id`, `list`),
  `messages.SendScheduledMessages` (`chat`, `id`),
  `messages.ToggleTodoCompleted` (`chat`, `msg_id`, `completed`, `incompleted`).

Shaping notes: history/search/scheduled results carry
`count`/`messages[]`/`chats`/`users`; `NotModified` adds `"not_modified": true`.
Read-reactions/read-mentions return `{pts, pts_count, offset}`;
`GetAuthorizations` returns `{authorization_ttl_days, authorizations[]}` rows with
no secrets; boolean results return `{"ok": true|false}`. Numeric `--args` fields
(`int`/`long`) may be omitted and default to `0` at dispatch (limit defaults to
10); omitted non-numeric required fields fail validation before connect. Recount the registry with:
`$s = Get-Content src/commands/raw.rs -Raw; $i = $s.IndexOf('pub const REGISTERED'); $j = $s.IndexOf('];', $i); ([regex]::Matches($s.Substring($i, $j - $i), '"[^"]+"')).Count`

## `tele completions`

```
tele completions bash|zsh|fish|powershell|man
```

Prints a shell completion script for the `tele` binary to stdout and exits 0. `man` prints a roff man page for `tele` instead of a shell script. No account selection or network is involved.

With `--json`/`--jsonl`, stdout carries the standard one-shot envelope instead of the raw script: one `local`-account row whose `data` holds `{"shell": "<bash|zsh|fish|powershell|man>", "script": "<script text>"}`. A `--dry-run` machine row adds `dry_run: true` and `would: "generate <shell> completions"` alongside the same keys.

## `tele skill`

```
tele skill            # identical to: tele skill print
tele skill print
tele skill install [--dir PATH] [--force]
```

`tele skill` (and `tele skill print`) writes the embedded agent skill — an `SKILL.md` following the [Agent Skills](https://agentskills.io) spec (YAML frontmatter `name`/`description`/`license`/`compatibility`, markdown body) — to stdout and exits 0. The body carries the usage rules for driving tele: JSON-only parsing, exit codes, account/chat targeting, the command groups, the output envelope, and recipes. No account selection or network is involved. Stdout carries the skill bytes exactly (no added trailing newline); stderr stays empty on success. A broken stdout pipe maps to exit 0.

With `--json`/`--jsonl`, stdout carries the standard one-shot envelope instead of the raw markdown: one `local`-account row whose `data` holds `{"skill": "<SKILL.md text>"}`. A `--dry-run` machine row adds `dry_run: true` and `would: "print agent skill to stdout"` alongside the same keys.

`tele skill install` writes the same `SKILL.md` to `tele/SKILL.md` under each detected agent skill directory (any of `$HOME/.claude/skills`, `$HOME/.config/opencode/skills`, `$HOME/.cursor/skills` that exists). With `--dir PATH` it writes to `PATH/tele/SKILL.md` instead and skips detection. Existing files are refused without `--force` as a Usage error (exit 1; correctable with `--force`). Progress lines go to stderr; exit is 0 on success, non-zero when nothing was written and no `--dir` was given. With `--dry-run`, nothing is written: human mode logs `would install skill to <path>` per target on stderr, and machine mode emits the one-shot envelope with one `local`-account row carrying `{"dry_run": true, "force": <bool>, "targets": ["<path>", ...], "would": "install skill to <path>, ..."}`. Machine mode without `--dry-run` emits the envelope with `{"installed": ["<path>", ...], "force": <bool>}`.

`tele sticker list [--limit N]` dry-run rows echo `limit` alongside the `would` string.

## Stability

- New commands and new optional JSON keys are MINOR releases.
- A changed exit-code meaning, a renamed JSON key, or a removed command is MAJOR.
- Posture acks are the sanctioned exception: a new required ack flag (`--allow-raw`, `--allow-insecure-app-dir`, `--allow-trace`, phone-on-argv rejection under `--no-input`) may turn a previously-accepted invocation into exit 1 with guidance, without a MAJOR bump. Machine shapes stay additive regardless — only the acceptance gate changes.
- One sanctioned machine-shape exception: `cache stats` `oldest_date`/`newest_date` are `null` instead of epoch `0` on an empty cache. The keys remain, and the change is recorded in `CHANGELOG.md`; consumers must treat those fields as nullable.
- Consumers read `CHANGELOG.md`; git log is not the changelog.
