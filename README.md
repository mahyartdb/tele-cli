# Tele

<p align="center">
  <img src="docs/demo/banner.svg" alt="Tele-Cli" width="600">
</p>

<p align="center">
  Telegram automation from your terminal. Multi-account. Parallel. Scriptable. No bot tokens.
</p>

<p align="center">
  <a href="https://github.com/mahyartdb/tele-cli/releases"><img src="https://img.shields.io/github/v/release/mahyartdb/tele-cli" alt="Release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-green.svg" alt="License"></a>
  <a href="https://github.com/mahyartdb/tele-cli/actions"><img src="https://img.shields.io/github/actions/workflow/status/mahyartdb/tele-cli/ci.yml?branch=main" alt="CI"></a>
  <img src="https://img.shields.io/badge/rust-1.89+-orange" alt="Rust">
</p>

---

## Install

**npm** (all platforms; the matching binary installs automatically):

```bash
npm install -g @qmahyar/telecli
```

**Binary:** download from [Releases](https://github.com/mahyartdb/tele-cli/releases) — 13 targets including a static `linux-arm64-musl` build for Termux/Android.

**From source** (Rust 1.89+):

```bash
git clone https://github.com/mahyartdb/tele-cli.git
cd tele-cli
cargo build --release
```

**Shell completions:**

```bash
tele completions bash >> ~/.bashrc
tele completions zsh  >> ~/.zshrc
tele completions fish > ~/.config/fish/completions/tele.fish
# PowerShell: tele completions powershell | Out-String | Invoke-Expression
# Man page:   tele completions man > /usr/local/share/man/man1/tele.1
```

## Quick start

**1. Get API credentials.** Create an app at [my.telegram.org](https://my.telegram.org) and save your `api_id` and `api_hash` to the config directory (`~/.config/tele` on Linux/macOS, `%APPDATA%\tele` on Windows).

Linux/macOS:

```bash
mkdir -p ~/.config/tele
printf 'TELE_API_ID=1234567\nTELE_API_HASH=YOUR_API_HASH_HERE\n' > ~/.config/tele/.env
chmod 600 ~/.config/tele/.env
```

Windows (PowerShell):

```powershell
New-Item -ItemType Directory -Force "$env:APPDATA\tele" | Out-Null
Set-Content "$env:APPDATA\tele\.env" "TELE_API_ID=1234567`nTELE_API_HASH=YOUR_API_HASH_HERE"
```

`tele` tightens `.env` to owner-only on every credentials load, and never commit the file. Use your real values from [my.telegram.org](https://my.telegram.org); the placeholders above are not valid. On any platform, `tele wizard` asks for the values and writes the file for you.

**2. Add and log in an account.** `account login` prompts for the login code, or use `--method qr`:

Linux/macOS:

```bash
tele account add --name work
TELE_PHONE=+15551234567 tele account login --name work --method code
```

Windows (PowerShell):

```powershell
tele account add --name work
$env:TELE_PHONE="+15551234567"; tele account login --name work --method code
```

No terminal (script, agent, CI)? Request the code, then redeem it in a second step:

```bash
tele account login --name work --method code --stage begin
tele account login --name work --stage code --code 12345
```

Pass the phone number through `TELE_PHONE` (login prompts for the code, not the number — there is no phone prompt): `--phone` works but lands in shell history and process listings, so scripts must prefer the environment variable.

**3. Use it.**

```bash
tele msg send --account NAME --chat me --text "hello from tele"   # send yourself a message
tele dialog list                                                   # recent chats
tele msg send --account NAME --chat me --text "test" --dry-run     # preview, no network
```

`NAME` is the account you logged in (`tele account list`). Every mutating command needs `--account NAME` or `--tag TAG`, so a script can never send from the wrong account; read-only commands run on every session when omitted.

Full walkthrough in [docs/getting-started.md](docs/getting-started.md). Usage recipes in [docs/examples.md](docs/examples.md).

---

**Tele** drives real Telegram user accounts from the command line. Built on [grammers](https://docs.rs/grammers-client) (MTProto). No bot tokens.

## What you get

- **20 command groups**: account, msg, chat, dialog, topic, contact, profile, privacy, story, sticker, takeout, cache, listen, serve, mcp, raw, doctor, wizard, skill, completions. Run `tele --help` for every command and flag.
- **Multi-account**: named sessions, tags, parallel fan-out (`--parallel 1-32`) with per-account rate limiting and FloodWait handling.
- **Machine output**: every command supports `--json` and `--jsonl` with a stable envelope. `tele listen` streams events as JSONL.
- **MCP server**: `tele mcp` exposes 93 tools for Claude, Cursor, and any MCP client.
- **Duplex server**: `tele serve` runs a JSONL request/response protocol over stdin/stdout for embedding.
- **Agent skill**: `tele skill` prints a complete SKILL.md for driving tele from any coding agent.
- **Dry-run everywhere**: `--dry-run` validates and prints the exact intended action without any network call.
- **Raw TL access**: `tele raw` invokes 25 typed Telegram API methods through an allowlist. Every call needs the `--allow-raw` ack.

## Multi-account

Accounts live in `config.toml` with tags. Target one account, a tag group, or all of them, and fan out in parallel:

```bash
tele msg send --account work --chat me --text "from work"
tele msg send --tag bulk --chat @channel --text "broadcast" --parallel 8
```

```toml
# ~/.config/tele/config.toml
[accounts.work]
tags = ["bulk"]

[accounts.work.proxy]
type = "socks5"
host = "127.0.0.1"
port = 1080
```

## Machine output

Every command emits one JSON envelope with per-account results:

```json
{
  "ok": true,
  "command": "msg send",
  "results": [
    { "account": "work", "ok": true, "data": { "id": 42 }, "error": null }
  ]
}
```

Exit codes: `0` success, `1` usage error, `2` partial failure, `3` all failed, `4` auth required, `130` interrupted.

Most commands accept `--chat` as `@username`, a `t.me/` link, a numeric ID, `me`, or `+phone`.

The full JSON shapes, MCP tool table, and protocol rules are the public contract in [docs/cli-contract.md](docs/cli-contract.md). Contract changes are additive; anything else is a bug.

## For agents

Tele ships its own skill. An agent loads it into context in one command:

```bash
tele skill
```

To make it discoverable across sessions, install it into the detected agent skill directories (Claude Code, OpenCode, Cursor — or any dir with `--dir`):

```bash
tele skill install
```

The skill follows the [Agent Skills](https://agentskills.io) spec: it carries the non-negotiable usage rules (parse `--json` only, exit-code meanings, dry-run before destructive commands), the command map, the output envelope, and recipes. For deeper integration, `tele mcp` exposes the same operations as MCP tools. The project conventions for agents working *on* tele are in [AGENTS.md](AGENTS.md).

## MCP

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

Add `--read-only` to hide destructive tools, or `--groups msg,dialog` to filter tool groups.

## Security

- Sessions live under the OS app data directory, are permission-restricted, and hold an OS-level exclusive lock per account.
- API keys and 2FA passwords never reach logs or JSON output. Phone numbers are redacted by default where they appear (`profile get --show-phone` opts in; `contact list` and `takeout export` print them unless `--redact-phones`). Never paste raw output into tickets or logs without checking.
- `tele raw` has full account power. Treat it like your Telegram client. Every invocation requires the `--allow-raw` ack (`allow_raw:true` over serve/MCP), including `--dry-run` previews.

See [docs/security.md](docs/security.md) for the threat model.

## Repository layout

```
src/           Rust source: kernel (config, session, client, executor, output) + commands/
tests/         contract.rs (CLI surface), selection.rs (account selection)
tl/api.tl      Vendored Telegram TL schema, checked for drift against grammers
npm/           npm package: JS launcher + package.json (binaries are bundled at publish time)
docs/          Documentation, ADRs, and specs
.github/       CI, release, and issue/PR templates
```

## Documentation

| Document | Purpose |
|---|---|
| [Getting started](docs/getting-started.md) | Setup walkthrough and troubleshooting |
| [Examples](docs/examples.md) | Recipes for common tasks |
| [CLI contract](docs/cli-contract.md) | Machine API reference: JSON shapes, exit codes, MCP tools |
| [Architecture](docs/architecture.md) | Codebase structure and data flow |
| [Security](docs/security.md) | Threat model and trust boundaries |
| [Capabilities](docs/capabilities.md) | Feature matrix with Telegram API mapping |
| [Contributing](CONTRIBUTING.md) | Adding commands, conventions, testing |
| [Observability](docs/observability.md) | Logging and output streams |
| [Release](docs/release.md) | Build targets and publishing |
| [Decisions](docs/decisions/) | Architecture decision records |
| [All docs](docs/README.md) | Full documentation index |
| [Changelog](CHANGELOG.md) | What's new in each release |
| [Documentation site](https://mahyartdb.github.io/tele-cli/) | The above, as a website: landing page plus every doc rendered |

## License

[MIT](LICENSE). Built by [QMahyar](https://github.com/mahyartdb). Powered by [grammers](https://github.com/LonamiWebs/grammers).
