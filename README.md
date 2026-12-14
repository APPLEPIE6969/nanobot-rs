# nanobot-rs

[![CI](https://github.com/APPLEPIE6969/nanobot-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/APPLEPIE6969/nanobot-rs/actions/workflows/ci.yml)

A low-memory Rust port of **[HKUDS/nanobot](https://github.com/HKUDS/nanobot)** v0.3.5 —
a personal AI assistant you talk to over Telegram.

This exists because of [nanobot](https://github.com/HKUDS/nanobot). The design,
the tools, the config schema and the chat behaviour are all Xubin Ren's and the
nanobot contributors' work; this is a Rust implementation of it, not a different
idea. If you want to see where the behaviour comes from, read that first.

It is not a rewrite with different design goals. The point is **behavioural
compatibility**: the same tools, the same config schema, the same on-disk formats,
the same error strings, so a conversation that works upstream works here. Where
upstream's behaviour is deliberate, this follows it rather than improving on it —
and where this diverges, it says so and says why.

**This is an early port, not a finished one.** [`GAPS.md`](GAPS.md) is an honest
inventory of what is missing — roughly 5 of 28 tools, 1 of 17 channels, no skills,
no Dream/memory subsystem. Read it before relying on this for anything.

---

## Why Rust

The upstream Python process is tens of thousands of lines and a resident set to
match. This one holds **under 15 MB idle** (measured: ~13 MB) and ships as a
single binary with no language runtime to install.

```
nanobot gateway started (model apodex/apodex-1.1-mini:free)
```

The budget is enforced, not aspirational: transcripts are read backwards in chunks
and never held whole, a bounded replay window is built without loading the
conversation, and the compaction checkpoint is a sidecar rather than a rewrite of
history. That constraint shaped the design in ways [`TRAPS.md`](TRAPS.md) records
in detail.

---

## Install

Needs a Rust toolchain (2024 edition, 1.85+).

```bash
git clone https://github.com/APPLEPIE6969/nanobot-rs
cd nanobot-rust
cargo build --release
```

The binary lands at `target/release/nanobot`.

## Configure

Copy the example and fill in one provider key. `.env` is gitignored; the example is
not.

```bash
cp .env.example .env
```

```dotenv
OPENROUTER_API_KEY=sk-or-v1-...
NVIDIA_API_KEY=nvapi-...
TELEGRAM_BOT_TOKEN=...
TELEGRAM_ACCOUNT_ID=...      # allow-list; the bot ignores everyone else
DISCORD_BOT_TOKEN=...         # optional; Discord is off unless enabled
SLACK_BOT_TOKEN=...           # optional; Slack needs a bot *and* an app token
SLACK_APP_TOKEN=...
```

Then let it set itself up:

```bash
nanobot onboard
```

That writes the config, creates the workspace, and tells you what is still
missing. It **never handles a key** — the config gets a `${VAR}` reference and
the key stays in your environment. `nanobot onboard --wizard` asks which
provider and model to use if you want to choose.

Credentials are referenced from `config.json` as `${VAR}` and are never written
there. An unset or unresolvable reference is **rejected rather than sent to a
provider as a literal credential**, so a typo fails loudly instead of returning an
opaque 401.

> A variable already exported in the real environment always beats `.env`. That is
> intentional — it is how you do a one-off override — but it means a stale
> machine-level key silently wins over the file. See `TRAPS.md`.

Point it at a model:

```json
{
  "agents": { "defaults": { "model": "apodex/apodex-1.1-mini:free", "provider": "openrouter" } },
  "providers": {
    "openrouter": { "apiKey": "${OPENROUTER_API_KEY}", "apiBase": "https://openrouter.ai/api/v1" }
  },
  "channels": {
    "telegram": { "enabled": true },
    "discord": { "enabled": true, "token": "${DISCORD_BOT_TOKEN}" },
    "slack": {
      "enabled": true,
      "botToken": "${SLACK_BOT_TOKEN}",
      "appToken": "${SLACK_APP_TOKEN}",
      "groupPolicy": "mention"
    }
  }
}
```

The config is read from `~/.nanobot/config.json` (`%USERPROFILE%\.nanobot\` on
Windows), or from `-c <path>`.

### The parts you are likely to change

```json
{
  "tools": {
    "restrictToWorkspace": true,
    "web": {
      "enable": true,
      "search": { "provider": "wikipedia", "maxResults": 5 }
    }
  },
  "service": { "name": "nanobot" }
}
```

- **`tools.restrictToWorkspace`** — `true` confines the file tools to the
  workspace. The default is `false`, which is upstream's behaviour: the
  workspace is where relative paths resolve, and absolute paths are taken as
  written.
- **`tools.web.search.provider`** — `duckduckgo` (no key, but search engines
  answer with anti-bot challenges), `wikipedia` (no key, reliable),
  `brave`, `tavily` (both need `tools.web.search.apiKey`), or `searxng`
  (needs `tools.web.search.baseUrl`). `baseUrl` overrides the endpoint for
  every provider, so a compatible gateway or a proxy works too.
- **`service.name`** — the Windows service name, remembered so
  `nanobot service start` addresses the same service without a flag.
- **`tools.exec`** — the shell tool's settings. The command runs in the
  workspace, with a hard timeout and a bounded output, and it gets a
  *minimal* environment: `PATH`, the home directory, the temporary directory,
  and whatever `allowedEnvKeys` names. Your provider's key is not in it unless
  you say so. `denyPatterns` adds to the built-in deny list; `allowPatterns`
  wins over it.
- **`tools.mcpServers`** — MCP servers the agent may use. A `command` means
  stdio, a `url` means streamable HTTP:

  ```json
  {
    "tools": {
      "mcpServers": {
        "files": { "command": "npx", "args": ["-y", "@modelcontextprotocol/server-filesystem", "."] },
        "remote": { "url": "https://example.com/mcp", "headers": { "Authorization": "Bearer ..." } }
      }
    }
  }
  ```

  Each server's tools become tools the model may call, named
  `mcp_<server>_<tool>`. A server that cannot be reached is skipped and named
  in the log — it does not stop the agent from running.

## Run

```bash
nanobot                                          # an interactive conversation
nanobot agent -m "what's in this directory?"   # one turn, prints the reply
nanobot gateway                                # long-lived, listens on Telegram
nanobot gateway --background                   # the same, detached
nanobot stop                                   # stop the background gateway
nanobot restart                                # restart the background gateway
nanobot serve                                  # long-lived, OpenAI-compatible API
nanobot status                                 # provider, model and channel state
nanobot sessions                               # the conversations, most recent first
nanobot channels                               # which channels are live
nanobot logs                                   # the tail of the log files
```

`nanobot` with no arguments starts a conversation. The loop is built once and
reused, so the conversation carries across turns — and the session key is
fixed, so it carries across processes too: the next `nanobot` picks up where
this one stopped.

The gateway is headless — no TTY, safe under a service manager — and stops on
Ctrl-C after draining in-flight turns.

`--background` starts it detached instead, and `nanobot stop` and
`nanobot restart` manage it afterwards. The state file it writes records the
process's start time as well as its pid, because the operating system reuses
pids and a stale one would otherwise point at the wrong process.

### Triggers

A trigger is a named prompt you can run from any chat, so the thing you keep
typing is stored once instead of retyped every time:

```bash
nanobot trigger add standup "list yesterday's commits"
nanobot trigger list
```

In a chat, `/trigger standup` sends the stored prompt as an ordinary turn. The
CLI and a running gateway share one store, and the store reads the file on
every access — a trigger added from the command line works immediately.

### As an API

`nanobot serve` speaks the OpenAI API, so a client written against it works
unchanged — Open WebUI, LibreChat, an IDE extension:

```bash
curl http://127.0.0.1:8900/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -d '{"model":"...","messages":[{"role":"user","content":"hello"}]}'
```

It binds `127.0.0.1` by default. **A non-loopback bind requires `api.api_key`** —
the server refuses to start without one, because an unauthenticated API is an
open relay to a paid model. `session_id` isolates conversations, and `/health`
needs no credential so a load balancer can use it.

It takes uploads too, the way OpenAI's API does: an image or a file as a
`data:` URL in the JSON body, or as a `multipart/form-data` request. The file
is saved to the instance's media directory and its path is handed to the
agent, which can then read it. A *remote* image URL is refused — fetching one
would make this an open proxy into whatever the server can reach.

`POST /v1/responses` is there too, for clients written against the Responses
API rather than Chat Completions.

### The web interface

Open `http://127.0.0.1:8900/` and you get a browser window on the agent:
the conversations on disk, one conversation's messages, and a chat box whose
reply streams as it is written.

One HTML file, embedded in the binary. No build step, no framework, nothing
to keep in sync — and nothing to go missing after an upgrade.

### The heartbeat

Put periodic checks in `HEARTBEAT.md`, under `## Active Tasks`:

```markdown
# Heartbeat

## Active Tasks

- check whether the nightly build is green, and report only if it is not
```

The agent runs them on a timer and **speaks only when the result is worth
interrupting you for** — a second model call decides that, and it fails
closed, so a broken provider means silence rather than noise.

### As a Windows service

```powershell
nanobot service install     # run from an Administrator terminal
nanobot service start
nanobot service status
```

The gateway then starts at boot and restarts itself if it dies. The service
name is remembered in `service.name`, so `nanobot service start` addresses the
same service without a flag. `remove`, `stop` and `restart` are there too.

NSSM does the wrapping and is installed through `winget` if it is missing. The
config and workspace paths are baked into the service as absolute paths, because
a service runs under a different account from the person who installed it — and
`~` would resolve to that account's home directory instead of yours.

### Skills

Drop a directory into your workspace's `skills` folder:

```
~/.nanobot/workspace/skills/my-skill/SKILL.md
```

```markdown
---
name: my-skill
description: The house style for commit messages.
---

Write every commit message in the imperative mood, under 50 characters.
```

The agent sees the skill's name and description, and reads the full
instructions when it decides the skill applies. A message can name one
directly with `$my-skill`.

---

## Using it

Talk to it like a person. It streams replies as they are written and revises them
in place, so it feels like typing rather than waiting.

```
Commands:
/help       this list
/status     model, workspace and session state
/new        discard this session and start over
/history    recent turns in this session
/compact    fold this session into a summary
/pairing    list, approve, deny or revoke a pairing code
/cron       list the scheduled jobs
/dream      consolidate what happened into the long-term memory
/trigger    run a stored prompt by name
/stop       cancel the turn in progress
```

Anything that is not a command goes to the agent. An unrecognised slash-word falls
through to the model too, because `/usr/bin/env is on the path` is a legitimate
question and should not be unaskable.

### Context

Sessions live on disk as append-only JSONL and are replayed into each turn. Long
sessions **compact**: the agent folds the older stretch into a summary and keeps
the recent turns, so a conversation that has run for hours still fits. Compaction
is triggered by measuring the request it is about to send, not by counting
messages.

Bursts are coalesced. Send five messages at once and you get one reply that
addresses all of them, not five replies.

---

## What works

- **Providers** — OpenAI-compatible (OpenRouter, DeepSeek, Groq, Gemini-compat,
  Azure), native Anthropic Messages, OpenAI Responses, and Bedrock Converse with a
  hand-rolled SigV4 signer. Request bodies are checked for parity against captures
  from the Python implementation.
- **Telegram** — long polling, streaming partials, HTML markdown with native tables,
  forum topics, voice-message transcription, and pairing: an unknown sender
  gets a code, and an approved chat approves it with `/pairing approve <code>`.
- **Discord** — the Gateway for messages, the REST API for replies, a typing
  indicator, attachments, and the same pairing rules.
- **Slack** — Socket Mode, the group policy (`open`, `mention`, `allowlist`),
  and the same pairing rules.
- **An OpenAI-compatible API** — `POST /v1/chat/completions` and
  `POST /v1/responses` (both streaming and not), `GET /v1/models`,
  `GET /health`, bearer auth, `session_id` isolation, and uploads as base64
  `data:` URLs or `multipart/form-data`.
- **A web interface** — open `http://127.0.0.1:8900/` and talk to the agent
  in a browser. The conversations on disk, and a reply that streams.
- **Tools** — `read_file`, `list_dir`, `write_file`, `edit_file`, `exec`,
  `web_fetch`, `web_search`, with adjacent-call batching and schema
  validation matching upstream's `cast_params`.
- **MCP** — the agent can drive other people's tools. Point it at an MCP
  server over stdio or HTTP and the server's tools become tools the model may
  call. A server that is down is skipped, not fatal.
- **Subagents** — the agent can hand a task to a nested agent run and get the
  answer back, in the background or inline.
- **A security policy, not just a hope** — an SSRF guard that resolves a
  hostname and checks the addresses it resolves to, and a workspace-boundary
  policy for the file tools. `tools.restrictToWorkspace` confines the file
  tools to the workspace; leave it off and they are not confined, which is
  upstream's behaviour and what the key says.
- **Memory** — session transcripts, and compaction into checkpoints.
- **Long-term memory** — the agent learns what stays true and carries it into
  the next session. `/dream` consolidates what happened into it.
- **An interactive conversation** — `nanobot`, with no arguments, on the
  terminal. The history carries across turns and across processes.
- **Scheduled jobs** — the agent can schedule a reminder or a recurring task,
  in the chat that asked for it, and the reply lands back there.
- **Local triggers** — a named prompt you can run from any chat, so the thing
  you keep typing is stored once instead of retyped every time.
- **A heartbeat** — periodic checks that run on their own and speak only when
  they have something worth saying. The tasks live in `HEARTBEAT.md`.
- **Skills** — drop a `SKILL.md` into your workspace's `skills` directory and
  the agent can use it. No code change, no restart.
- **Windows service** — `nanobot service install` registers the gateway with the
  service control manager through NSSM, so it starts at boot and restarts itself
  when it dies.

## What does not

[`GAPS.md`](GAPS.md) has the full list with reasoning. The short version: most
of the tools, all channels but Telegram, Discord and Slack, the full WebUI, no
plugins.
---

## Licence and acknowledgements

MIT — see [`LICENSE`](LICENSE).

**nanobot** is the project this is a port of.
[HKUDS/nanobot](https://github.com/HKUDS/nanobot) v0.3.5, MIT,
© 2025-present Xubin Ren and the nanobot contributors. Everything about *what*
nanobot does — the tool set, the `Tool` contract and its JSON Schemas, the
configuration keys, the session and memory formats, the error text the model sees,
the command names — is theirs, read out of the Python source and reimplemented
here. Please support them: <https://github.com/HKUDS/nanobot>.

**open-vibe** made a Rust nanobot first.
[open-vibe/nanobot-rs](https://github.com/open-vibe/nanobot-rs), MIT,
© 2026 open-vibe contributors. It is the reference this workspace was set up
against, and the reason a Rust port was worth attempting. Thank you.

This is an independent implementation, not affiliated with or endorsed by either
project. Provenance — including what was measured about it and what that
measurement could not settle — is in [`NOTICE.md`](NOTICE.md).

[`CHANGELOG.md`](CHANGELOG.md) records what changed and why, newest first.