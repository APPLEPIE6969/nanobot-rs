# Gap analysis vs upstream `HKUDS/nanobot` v0.3.5

Derived from reading the upstream package layout and file sizes, not from
guessing. First recorded `11-10-2026` against commit `18408f1`; updated
`14-12-2026` against `20c4684`.

This is the honest picture of what this port is and is not. It exists so the
next session does not have to rediscover the shape of the remaining work, and
so nobody reads "Phase D done" as "the port is nearly finished".

## Scale

Upstream is roughly **45,000 lines of Python** across 22 subpackages. This port
is roughly **16,000 lines of Rust** across 18 crates. The ratio is not a
quality judgement — Rust is denser — but it does mean the port is partial.
Phases A–D are done, E–J are mostly done, and K has not started.

| Upstream subpackage | Lines | Status here |
|---|---|---|
| `webui/` | 18,448 | mostly done: one page, no topics or pane layouts |
| `utils/` | 3,703 | partial (`path`, basic logging) |
| `channels/` | 2,530 + 17 implementations | Telegram, Discord and Slack |
| `agent/tools/` | ~11,000 | 9 tools of ~28, plus MCP's |
| `command/` | 1,126 | 8 of 19 commands |
| `onboard` (cli) | 1,768 | done |
| `cron/` | 1,204 | done |
| `triggers/` | 852 | done |
| `security/` | 748 | mostly done: the SSRF guard and the workspace policy |
| `api/` | 490 | done: chat, responses, uploads, the web interface |
| `skills/`, `templates/` | — | mostly done: 7 built-ins, no marketplace |
| `pairing/` | 309 | done |
| `llm_usage/` | 621 | partial (types only, no store) |
| `sdk/` | 573 | not started |
| `audio/` | 263 | done |
| `web/` | — | not started |

## Tools: 9 of ~28

**Implemented:** `read_file`, `list_dir`, `write_file`, `edit_file`, `exec`,
plus `web_fetch` and `web_search`, and the `Tool` trait, registry and batch
executor.

**The shell tool is done, with a deliberate divergence.** The command runs in
the workspace, with a hard timeout and a bounded output, and it gets a
*minimal* environment: the provider's credentials are not in it. Not done: the
persistent exec sessions, and the system sandbox.

**The web tools are done, with a deliberate divergence.** `web_fetch` extracts
text locally rather than forwarding the URL to the Jina Reader, because
forwarding discloses it to a third party. `web_search` supports DuckDuckGo
(keyless, unreliable — search engines answer with anti-bot challenges),
Wikipedia (keyless, reliable), Brave, Tavily and SearXNG.

The security layer under them is a new `nanobot-security` crate: an SSRF
guard that checks resolved addresses, and a workspace-boundary policy. What
is still missing is the part upstream puts *above* that: a per-turn workspace
scope that the WebUI can switch, and a system sandbox. `nanobot-security`'s
`WorkspaceScope` is the shape for it and the resolver is not written.

**Missing, largest first** (upstream line counts as a size signal):

| Tool | Lines | Notes |
|---|---|---|
| `web.py` | 1,216 | **done**: `web_fetch` + `web_search`. Local extraction, not the Jina Reader. |
| `mcp.py` | 1,497 | **done**: an `nanobot-mcp` crate on the official Rust SDK (`rmcp` 3.13), with stdio and streamable-HTTP transports. Each server's tools become tools the model may call. Not done: the OAuth flow, and the resources and prompts wrappers. |
| `shell.py` | 1,059 | **mostly done**: an `exec` tool with the workspace as the working directory, a hard timeout, a bounded output, upstream's deny list, and a *minimal* environment — the provider's credentials are not in it. Not done: the persistent exec sessions, and the system sandbox (bwrap, seatbelt). |
| `search.py` | 845 | |
| `exec_session.py` | 675 | |
| `self.py` | 570 | runtime self-inspection |
| `sandbox.py` | 288 | |
| `cron.py` | 263 | |
| `long_task.py` | 335 | |
| `image_generation.py` | 303 | |
| `session_messages.py` | 320 | |
| `runtime_control.py` | 240 | cancel/pause a running turn |
| `message.py` | 236 | |
| `apply_patch.py` | 221 | |
| `sessions.py` | 205 | |
| `file_state.py` | 140 | |
| `cli_apps.py` | 140 | |
| `spawn.py` | 94 | **done**: an `nanobot-subagent` crate with a `spawn` tool. Background or inline, a concurrency limit, and a subagent cannot spawn a subagent. |
| `subagent_channel_display.py` | 57 | |

Upstream also has `mcp_oauth.py` at **762 lines** — OAuth for MCP servers is a
substantial subsystem, not a config flag.

## Channels: 3 of 17

Implemented: **Telegram**, **Discord** and **Slack**. Telegram is live-verified;
Discord and Slack are code-complete but have not been run against their live
services — no bot tokens are configured here. Upstream ships dingtalk, discord,
email, feishu (23 files), matrix, mattermost, mochat, msteams, napcat, qq,
signal, slack, weixin, wecom, whatsapp, websocket (14 files).

Feishu and websocket are the two largest. The channel reference is
`open-vibe/nanobot-rs`, which already has 9 working implementations.

## CLI: 12 of ~15

Implemented: `agent`, `gateway`, `serve`, `service`, `onboard`, `status`,
`sessions`, `channels`, `logs`, `trigger`, `stop`, `restart`, and
`gateway --background`. The bare `nanobot` starts an interactive
conversation.

Missing: `webui`, `sessions restore-workspace`, `plugins`, `provider` (OAuth),
`remote`.

## Not started at all

- ~~**WebUI**~~ — **mostly done**: a single page served by the API server at
  `/`. The conversations on disk, one conversation's messages, and a chat box
  whose reply streams. One HTML file, embedded in the binary, no build step.
  Not done: upstream's topics, temporary chats, four-conversation groups and
  pane layouts, reasoning and tool-call inspection, inline diffs, the
  per-round context indicator, the workspace access modes, the model
  switcher, Settings, Apps, Skills, Tasks, Calendar, and LAN gating.

- ~~**Compaction**~~ — **done**, both halves. The checkpoint is a sidecar rather
  than an in-band flag, because append-only cannot hold a mid-file checkpoint.
- ~~**Message coalescing**~~ — **done**. A burst yields one reply.
- ~~**Pairing**~~ — **done**: a `nanobot-pairing` crate holds the store, the
  Telegram channel issues a code to an unknown sender's direct message, and
  `/pairing approve <code>` adds them. An empty allow-list now means nobody
  rather than everyone, which is upstream's rule and closes a real exposure.
  Not done: the WebUI pairing screen (there is no WebUI yet).
- ~~**Security policy**~~ — **mostly done**, in a new `nanobot-security` crate:
  the SSRF guard (`network.py`) and the workspace-boundary policy
  (`workspace_policy.py`) are ported, with upstream's error strings. What is
  not done is `workspace_access.py`'s per-turn scope: the WebUI cannot switch
  the project directory or the access mode mid-session, and there is no system
  sandbox (bwrap, seatbelt) under the application-level guards. `nanobot-security`'s
  `WorkspaceScope` is the shape for it and the resolver is not written.
- ~~**Cron and triggers**~~ — **done**: a `nanobot-cron` crate holds the
  store, the schedules (`at`, `every`, `cron` with a timezone) and the runner,
  in upstream's `jobs.json` format. The agent schedules jobs through the
  `cron` tool, and `/cron` lists them. The **heartbeat** is done too: the tasks
  live in `HEARTBEAT.md`, and a notification gate decides whether the result
  is worth delivering. The **local triggers** are done: a named prompt bound to
  a chat, stored beside the config, invoked with `/trigger <name>` or from the
  `nanobot trigger` command.
- ~~**Skills and templates**~~ — **mostly done**: a `nanobot-skills` crate
  discovers `SKILL.md` files from the workspace's `skills` directory, parses
  the frontmatter, and makes them available through the prompt's summary and a
  `skill` tool. A message can name a skill with `$skill-name`. Seven built-in
  skills ship with the binary. Not done: the skills marketplace, and
  plugin-provided skills.
- ~~**Dream and memory**~~ — **mostly done**: a `nanobot-memory` crate holds
  `MEMORY.md`, the append-only `history.jsonl`, and the consolidation cursor.
  `/dream` rewrites the memory from the events since the last consolidation,
  and snapshots the old one first so a bad rewrite can be undone. Not done:
  the git-backed version history upstream has (the snapshots are files here),
  and the scheduled dream job.
- ~~**OpenAI-compatible API server**~~ — **done** for `serve`: `POST /v1/chat/completions` (streaming and not), `POST /v1/responses` (streaming and not), `GET /v1/models`, `GET /health`, bearer auth, `session_id` isolation, and uploads (base64 `data:` URLs and `multipart/form-data`).
- ~~**Windows service wrapper (NSSM)**~~ — **done**: `nanobot service install |
  remove | start | stop | restart | status`. The NSSM invocation follows
  open-vibe's, which is credited in `NOTICE.md`. The config and workspace are
  baked into the service's arguments as absolute paths, because a service runs
  under a different account and `~` would resolve elsewhere. Not verified
  against a live service registration: the machine this was built on refuses
  the UAC prompt, so the elevated path is exercised by unit tests only.
- ~~**Audio transcription**~~ — **done**: a `Transcription` trait and an
  OpenAI-compatible implementation, wired into the Telegram channel so a voice
  note is transcribed before the agent sees it. The service is optional, and a
  message that cannot be transcribed still arrives with a note saying so. Not
  verified against a live service — no credential with an audio endpoint is
  configured here.
- ~~**Subagents**~~ — **done**: an `nanobot-subagent` crate with a `spawn`
  tool. Background or inline, a concurrency limit, and a subagent cannot
  spawn a subagent. Not done: the per-channel display of a running
  subagent.

## Slash commands: 8 of 19

**The cheapest subset is done and verified live**: `/help`, `/status`, `/new`,
`/stop`, `/history`, `/compact`, `/pairing` and `/cron`. `/start` is an alias of
`/help`, `/reset` of `/new`, and `/cancel` of `/stop`, matching Telegram clients
that send `/start` automatically.

**Also done**, and verified live: `/dream` (a consolidation run) and
`/trigger` (run a stored prompt by name).

A `/command` that is not in that set is still handed to the model, which will
answer it as a question. That is deliberate rather than a gap: `/usr/bin/env is on
the path` is a legitimate question, and rejecting every unrecognised slash-word
would make ordinary conversation worse. The failure mode is a user expecting a
command and getting prose, which is the same as before for the commands that are
genuinely missing.

Upstream registers these in `nanobot/command/builtin.py`:

| Command | Purpose |
|---|---|
| `/help` | List available slash commands — **done** |
| `/new` | Stop active task and start a fresh session — **done** |
| `/stop` | Cancel active tasks and subagents for the session — **done** |
| `/restart` | Restart the process |
| `/status` | Status message for the session — **done** |
| `/model` | Show or switch model presets |
| `/compact` | Compact the current session without resetting it — **done** |
| `/history` | Last N messages of the session (default 10, max 50) — **done** |
| `/goal` | Mark this turn as an explicit sustained-goal request |
| `/dream` | Manually trigger a Dream consolidation run — **done** |
| `/skill` | List enabled skills (name and description) |
| `/trigger` | Run a stored prompt by name — **done** |
| `/pairing` | List, approve, deny or revoke pairing requests — **done** |
| `/dream_prompt` | Show or set workspace Dream memory instructions |
| `/evaluator_prompt` | Show or set the heartbeat evaluator prompt |
| `/dream_log` | Show what the last Dream changed |
| `/dream_restore` | Restore memory files from a previous Dream commit |
| `/user_shell` | Run a trusted local `!command` through the exec policy |
| `/__shell` | internal |

Notes that matter for design:

- `/model` is the cheapest of the remainder: it only reports state, and switching
  would mean rebuilding the provider behind the loop. `/restart` needs process
  supervision. The `/dream*` and `/skill` families need a subsystem that is
  partly there — the memory and the skills loader exist — but the commands that
  *set* them do not.
- `builtin_command_starts_agent_turn(text)` exists upstream to distinguish
  commands that *should* start a model turn from ones that only reply locally.
  That distinction is worth porting with the router; today every command replies
  locally.
- **`/stop` needed a structural change, not just a handler.** A running turn
  marks its session busy, so a `/stop` sent through the normal path is held as
  pending and delivered precisely when it is no longer needed, having cancelled
  nothing. The gateway has to intercept it before the busy check and abort the
  task by handle, which is why `running` is a map of `AbortHandle` rather than a
  set. Subagent cancellation, the other half of upstream's `/stop`, has no
  counterpart here at all.
- Commands are answered in `AgentLoop` and deliberately not persisted to the
  transcript: replaying `/new` from history would tell the model the user reset a
  session they never did, and would re-run `/compact` on every later turn.

## System prompt: built, and narrower than upstream's

**Done.** `prompts.rs` builds the system prompt per turn and `AgentLoop`
prepends it. The tool list is generated from the registry rather than
hardcoded, and the platform is detected at runtime via `os_info` to match
upstream's `platform.system()` rather than the compile-time
`std::env::consts::OS`. Verified live: the agent reports its platform and
workspace correctly, so identity is reaching the model rather than sitting in a
file.

It is narrower than upstream's, which layers workspace prompts, persona files and
per-channel formatting on top. The bones -- identity, workspace, tools, channel
format, external-content framing -- are present; the layered templates are not.

Upstream builds prompts in `nanobot/utils/prompt_templates.py` and
`workspace_prompts.py`. Neither exists here. This is not a detail to bolt on at
the end: it changes every response, and it is the thing a user would notice
most.

## Skills: mostly done

Upstream's model is a `SKILL.md` file per skill — YAML frontmatter delimited by
`---`, then markdown that "teaches the agent how to use" something.
`nanobot/agent/skills.py` (322 lines) parses and validates it; the WebUI has a
skills API (210 lines) and a marketplace (836 lines); a `skill-creator` skill
ships scripts to scaffold and package new ones.

**Done here:** a `nanobot-skills` crate that discovers `SKILL.md` files from
the workspace's `skills` directory, parses the frontmatter, and makes them
available through the prompt's summary and a `skill` tool. The disclosure is
*progressive*: the prompt carries the name, description and path, and the
agent reads the body with the tool when it decides a skill applies. A message
can name a skill with `$skill-name`. Seven built-in skills ship in the binary.

Not done: the `/skill` command, the WebUI's skills API, and the marketplace.

## Dream and memory: mostly done

Upstream has `Dream` — scheduled consolidation into long-term memory files,
with git-backed history (`/dream_log`, `/dream_restore`,
`utils/gitstore.py`). `llm_usage/` (621 lines) tracks token spend separately.

**Done here:** a `nanobot-memory` crate with `MEMORY.md`, an append-only
`history.jsonl`, and a consolidation cursor. `/dream` rewrites the memory from
the events since the last consolidation — a rewrite, not an append — and
snapshots the old one first, so a bad rewrite can be undone. Not done: the
git-backed version history (the snapshots are files here), the scheduled dream
job, and the `/dream_log` and `/dream_restore` commands.

Compaction (in-window, bounded replay) and Dream (across-sessions, durable
memory) are related but distinct, and this port has both.

---

## Where we deliberately differ

- **`AgentLoop` returns its reply** rather than publishing to the bus. Upstream
  publishes. Returning keeps the loop constructible without a transport, which
  is what makes its routing testable at all. Internal structure, so this is
  ours to choose.
- **HTML parse mode, not MarkdownV2, for Telegram.** Matches upstream. HTML
  reserves three characters against MarkdownV2's eighteen.
- **Rich messages only for tables.** Upstream sends *all* markdown as rich and
  latches off on capability errors. We gate on tables to preserve streaming.
  `editMessageText` may accept `rich_message`, and `sendRichMessageDraft`
  exists for rich streaming — neither is used here.
- **The shell gets a minimal environment.** Upstream passes the environment
  through, with an `allowedEnvKeys` opt-in. Here the environment is *replaced*:
  the provider's credentials are not in it unless they are named. The cost is
  that a command needing a credential has to be told which one it may see.
- **rmcp's own `reqwest` feature is off.** rmcp depends on `reqwest` 0.13 and
  this workspace is on 0.12; enabling it would mean two TLS root stores, about
  six megabytes resident. The HTTP transport is driven by our client instead.

## Blocking items

- **Anthropic and AWS credentials are absent.** Those adapters have never been
  verified against a real service. Bedrock streaming passes against botocore
  goldens only.
- **Discord and Slack bot tokens are absent.** Both channels are code-complete
  and their startup path is verified, but neither has run against its live
  service.
- **RSS is measured only at idle** (14.0 MB with three channels configured).
  The <40 MB idle and <120 MB active budgets have never been measured under
  load.
- **Streaming has been confirmed visually but not under load** — one message at a
  time, 700 ms throttle unmeasured against Telegram's per-chat edit limit.
- **`nanobot-tools` is one crate** holding tools, the agent loop, the gateway
  and the Telegram channel. Upstream separates these. Worth splitting before
  the crate grows further.

## Compaction: `/compact`, and the agent compacting itself

Built and verified live. This was the durability ceiling and the thing a long session hits
first, so it is worth being precise about the two distinct capabilities.

### 1. `/compact` — the user asks

Implemented in compaction.rs and wired to `/compact`. Intended to
compact the current session *without resetting the conversation*, which is the
difference from `/new`.

### 2. Self-compaction — the agent asks

Implemented: `AgentLoop` measures the request about to be sent and compacts when
it exceeds `COMPACT_TRIGGER_CHARS`, rebuilding the messages from `replay` so the
fold actually shrinks the request.

Upstream's `AgentRunner` owns request-pressure compaction: it **checks the
exact model-facing request before each provider call** and invokes the memory
consolidator when the request is too large. No user command, no waiting for a
session to grow past a line count — the trigger is the request that would
actually fail.

This is the right trigger and the reason to build it that way. A char-count or
message-count heuristic guesses; measuring the actual request is what tells you
the context no longer fits. Upstream also **fails rather than sending an
oversized request** if the rebuilt context still does not fit, which is the
behaviour to copy: a clear failure beats a silent truncation.

`/compact` stays useful alongside it — it forces compaction early, before
pressure, which the automatic path would otherwise never do.

### Design notes for whoever builds this

Recorded from reading the surrounding code, because these are easy to get
subtly wrong:

- **The summary must be replayed.** ~~`SessionStore::since_compaction` returns
  entries *after* the last checkpoint and excludes the checkpoint itself.~~
  **Fixed** -- replay is now `[checkpoint summary] + [entries after it]`, and the
  checkpoint is located anywhere in the transcript rather than only inside the
  window. There were two failure modes, not one: excluding the summary outright,
  and losing it entirely once it aged out of the replay window. The second is the
  one that matters, since it triggers exactly on the long sessions compaction
  exists to serve. The summary now occupies one slot in the window rather than
  exceeding `max_messages`.
  - Worth knowing: the test that covered this asserted the broken behaviour, so
    it passed while the function was wrong. See `TRAPS.md`.
- **The summary replaces the prefix; it does not append to it.** Everything at
  or before the checkpoint was folded in, so replaying any of it duplicates
  context the model was already given.
- **Summarisation is itself a model call** and can fail. It needs a fallback to
  a bounded raw checkpoint — upstream keeps both the previous checkpoint and
  representative new content when the summary cannot be generated, rather than
  discarding history.
- **Upstream makes summaries cumulative** — each checkpoint is built from the
  previous checkpoint plus everything new since, not from the raw history. A
  summary of a summary drifts; carrying the previous checkpoint forward is what
  keeps the important parts from evaporating.
- **A summary that comes back empty still advances the checkpoint.** The
  sentinel is not shown to the user. Worth copying: a failed compaction must
  still make progress, or the context is stuck.
- **Tool traffic counts.** Compaction must fold in tool calls and results, not
  just user/assistant turns, or the model loses the evidence behind its
  conclusions.

---

## Revised priority

The gap analysis changed the order. The original plan treated compaction as the
most impactful missing piece; that is still true for durability, but two things
outrank it for *observable* behaviour:

1. ~~**System prompt.**~~ -- **done**, live verified.
2. ~~**A minimal slash-command set**~~ -- **done**: `/help`, `/status`, `/new`,
   `/stop`, `/history`, `/compact`, all live verified. `/stop` needed a
   structural change rather than a handler -- a running turn marks its session
   busy, so the gateway has to intercept it before the busy check and abort the
   task by handle.
3. ~~**Compaction**~~ -- **done**, both halves. The checkpoint is a sidecar rather
   than an in-band flag, because append-only cannot hold a mid-file checkpoint.
4. ~~**Message coalescing**~~ -- **done**. A 400 ms window, merged per session,
   never across a command or a chat boundary.
5. Skills, cron, triggers, Dream, subagents, MCP, the WebUI and the TUI.
   Pairing, the security policy and the API server are done.
6. **Line coverage to 100%.** Currently 92.1% line / 92.5% region, down from
   96.2% before this session's new crates. The gap is almost entirely code
   that needs a live network or a live provider: the DuckDuckGo scrape, the
   search-provider request paths, and the DNS branches of the SSRF guard. The
   parts that can be tested without a network have been — the web tools run
   against a local HTTP server, and the search providers' responses are parsed
   and formatted. Deferred rather than forced, because a test that asserts
   nothing is worse than an uncovered line. The structural hold-outs are
   `tracing` field expressions (not evaluated without a subscriber), assert-
   message arguments (only evaluated on failure), and environment reads
   (writing the environment is `unsafe` in Rust 2024 and deadlocks a parallel
   runner). Everything else is ordinary work.

Skills deliberately sit below the system prompt: they are prompt content, and
building them first means building them twice.

---

## Reading order for the next session

1. This file — the remaining surface, and the closest thing to a completeness
   statement. `TRAPS.md` is the second half: the bugs that cost time, and why the
   obvious fix was wrong.

`STATUS.md` and `PLAN.md` carry the same information more precisely — what is
verified right now, and the phase gates — but they are working documents kept out
of this repository.
