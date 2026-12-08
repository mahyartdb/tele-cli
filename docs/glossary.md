# Glossary

The vocabulary of `tele`. Each term says what it *is* and which words not to
use for it. Where a wire key uses one spelling for two concepts, the entry
records that as a fact; it does not propose a change.

## Identity

**Account**:
The local name (`work`, `home`) for one Telegram login in this install. It is the value of `--account` and the key under `accounts` in `config.toml`.
_Avoid_: user, profile, phone, login (as a noun for the account)

**Session**:
The saved login state for one **Account**, kept on disk under the account's name. An **Account** can exist without a **Session** (never logged in) and a **Session** can exist without an **Account** entry (orphan).
_Avoid_: account file, token

**Self**:
The Telegram **User** a **Session** is logged in as. The target word `me` means this.
_Avoid_: my account, myself

**Tag**:
A label on an **Account** in `config.toml`. `--tag` selects every account carrying it.
_Avoid_: group, role

## Peers

**Peer**:
Anything that can be addressed as a chat on Telegram: a **User**, **Basic group**, **Supergroup**, or **Broadcast channel**. A peer is identified by its kind and its bare id.
_Avoid_: chat (as the general word), contact

**User**:
One Telegram account: a person, a bot, or **Self**. A User is *not* an **Account**; "account" in this project always means the local name.
_Avoid_: account, contact (a User is only a contact after `contact add`)

**Basic group**:
The legacy small group chat. On the wire its `kind` is `group` in every command.
_Avoid_: small group, chat

**Supergroup**:
The large group chat. It is a channel-class chat, not a basic group, and supports admin ranks, topics, and restrictions that a **Basic group** cannot.
_Avoid_: megagroup (TL name), channel

**Broadcast channel**:
The one-way channel-class chat that posts to subscribers.
_Avoid_: channel (unqualified), supergroup

**Channel**:
Ambiguous in Telegram: the TL layer calls both **Supergroup** and **Broadcast channel** a "channel". In this project say *Broadcast channel* or *Supergroup*, never a bare *channel*, except when quoting a wire value.

**Chat**:
Any **Peer** that is not a **User**: **Basic group**, **Supergroup**, or **Broadcast channel**. The `--chat` flag is wider: it accepts any **Peer**, including a **User**. `ensure_chat_peer` rejects a User at run time where a command needs a real chat.
_Avoid_: group (as the general word), room

**Dialog**:
One entry in the account's chat list: a **Peer** plus this account's state for it (unread count, pinned, archived, draft).
_Avoid_: chat, conversation

**Access hash**:
The per-session secret needed to address a **Peer**. It is cached in the **Peer cache** and goes stale when the cache is out of date.
_Avoid_: token, key

**Peer cache**:
The part of a **Session** that remembers resolved **Peers** and their **Access hashes**.
_Avoid_: entity cache, contact list

## Wire spellings for peer kind (fact, not a proposal)

Three keys carry a peer-kind string. They do not agree.

| Key | Where | Values | Supergroup is… |
|---|---|---|---|
| `kind` on `peer` / `sender` objects | `msg get`, `msg search`, `msg send`, listen and serve event rows | `user`, `group`, `channel` | `group` |
| `kind` | `dialog drafts` rows | `user`, `group`, `channel` | `channel` |
| `chat_kind` | `chat invite --check` rows (the `invite` object) | `group`, `supergroup`, `channel`, `forbidden`, `unknown` | `supergroup` |
| `kind` | `chat create` rows and its `--kind` flag | `group`, `supergroup`, `channel` | `supergroup` |

So a **Supergroup** reads as `group`, `channel`, or `supergroup` depending on the command. Scripts must branch per command. These spellings are part of the public contract and change only additively.

## Targeting

**Target**:
The string given to `--chat`, `--user`, or `--from`. Forms: `@username`, a bare username, a `t.me/…` link, a `tg://` link, a bare numeric id, a **Bot-API dialog id**, a `+phone`, or `me`.
_Avoid_: address, handle, peer id (a Target is the spelling; a Peer is the thing)

**Deep link**:
A **Target** that also names a message: `t.me/<name>/<id>`. Only `msg get` accepts one; every other command refuses it with a usage error.
_Avoid_: message link, permalink (a permalink is *produced*; a deep link is *consumed*)

**Bot-API dialog id**:
The signed integer form of a peer id that the Bot API made standard: `-100…` for a **Supergroup** or **Broadcast channel**, the negated id for a **Basic group**, the bare positive id for a **User**. `tele` accepts it as a **Target** and emits it as `id_bot_api`.
_Avoid_: chat id (unqualified), marked id

**Username**:
The public `@name` of a **Peer**. Resolving one needs the network; a numeric id may resolve from the **Peer cache** alone.
_Avoid_: handle, nick

## Running commands

**Envelope**:
The single JSON object a one-shot command prints in `--json` mode: `ok`, `command`, `dry_run`, `results`, and on failure `error`.
_Avoid_: response, payload

**Outcome**:
One entry in an **Envelope**'s `results`: what happened for one **Account**. It carries `account`, `ok`, and either `data` or `error`.
_Avoid_: result row (say Outcome), entry

**Fan-out**:
Running one command once per selected **Account**. Accounts run in order by default; `--parallel N` runs up to N at once.
_Avoid_: broadcast, multi-account

**Selection**:
The set of **Accounts** a command runs against, built from `--account` and `--tag`. With neither, most read-only commands select every **Session**.
_Avoid_: scope, targets

**Dry run**:
A run with `--dry-run`: arguments are validated and the intended action is printed, with no network call.
_Avoid_: preview mode, simulate

**Would**:
The human-readable string inside a dry-run **Outcome** that states the exact intended action.
_Avoid_: plan, description

**Partial**:
One **Account**'s operation completed for fewer items than were requested. The **Outcome**'s `data` carries `"partial": true` and the process exits 2. It is distinct from "some accounts failed", which also exits 2.
_Avoid_: incomplete, truncated (truncated is a `msg search` field with its own meaning)

**Invocation error**:
The wire name (`"type": "InvocationError"`) for three internal kinds that share one shape: a Telegram RPC failure, a transport failure, and an item the command needed that Telegram did not return (a missing message, media that is not there). Scripts match the additive `code`/`name` keys, never the message text.
_Avoid_: reading `error.message` to classify an error

**Flood wait**:
Telegram's rate penalty for one **Account**: an RPC error with code 420 and a wait in seconds. The **Envelope**'s `error.seconds` carries it.
_Avoid_: rate limit error, ban

**Slow mode**:
A per-chat cooldown between one **User**'s sends. It surfaces like a **Flood wait** (code 420, `SLOWMODE_WAIT`) but is a chat setting, not an account penalty.
_Avoid_: flood, cooldown timer

**Lane**:
The time-budget class of a command. *Budgeted* lanes get 300 seconds per **Account**; *unbudgeted* lanes (`msg download`, `msg export`, `story send`, `takeout export`) run to completion.
_Avoid_: mode, profile

**Takeout**:
Telegram's server-side bulk-export **Session**, started with `takeout start` and finished with `takeout finish`. A takeout is not an **Account** **Session**.
_Avoid_: export session, backup

## Streaming

**Event**:
One JSONL row emitted by `tele listen` or `tele serve`. Its `event` key names the kind (`NewMessage`, `MessageEdited`, …).
_Avoid_: message (a message is one kind of event's content), update

**Op**:
One request and its response on `tele serve` or MCP, named `"<group> <action>"` such as `msg send`. An op runs the same core as the CLI command of the same name.
_Avoid_: command (a command is the CLI spelling), route

**Gap**:
An **Event** kind reporting that updates were missed and the stream is resynchronising.
_Avoid_: resync (a resync is the *response* to a gap), skip
