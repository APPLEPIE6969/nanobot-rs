# Gap analysis vs upstream `HKUDS/nanobot` v0.3.5

Derived from reading the upstream package layout and file sizes, not from
guessing. Recorded `2026-10-11`, against commit `18408f1`.

This is the honest picture of what this port is and is not. It exists so the
next session does not have to rediscover the shape of the remaining work, and
so nobody reads "Phase C done" as "the port is nearly finished".

## Scale

Upstream is roughly **45,000 lines of Python** across 22 subpackages. This port
is roughly **5,400 lines of Rust** across 6 crates. The ratio is not a quality
judgement — Rust is denser and we have not ported the WebUI — but it does mean
the port is early. Phases A–C and most of D represent a small fraction of
upstream's total surface.

| Upstream subpackage | Lines | Status here |
|---|---|---|
| `webui/` | 18,448 | not started |
| `utils/` | 3,703 | partial (`path`, basic logging) |
| `channels/` | 2,530 + 17 implementations | Telegram only |
| `agent/tools/` | ~11,000 | 5 tools of ~28 |
| `command/` | 1,126 | not started |
| `onboard` (cli) | 1,768 | not started |
| `cron/` | 1,204 | not started |
| `triggers/` | 852 | not started |
| `security/` | 748 | not started |
| `api/` | 490 | not started |
| `skills/`, `templates/` | — | not started |
| `pairing/` | 309 | not started |
| `llm_usage/` | 621 | partial (types only, no store) |
| `sdk/` | 573 | not started |
| `audio/` | 263 | not started |
| `web/` | — | not started |

## Tools: 5 of ~28

**Implemented:** `read_file`, `list_dir`, `write_file`, `edit_file`, plus the
`Tool` trait, registry and batch executor.

**Missing, largest first** (upstream line counts as a size signal):

| Tool | Lines | Notes |
|---|---|---|
| `web.py` | 1,216 | search + fetch. Also drives SSRF checks upstream. |
| `mcp.py` | 1,497 | MCP client. Plan says `rmcp` 3.5.x. |
| `shell.py` | 1,059 | needs Windows job-object handling upstream. |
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
| `spawn.py` | 94 | subagent spawn |

Upstream also has `mcp_oauth.py` at **762 lines** — OAuth for MCP servers is a
substantial subsystem, not a config flag.

## Channels: 1 of 17

Implemented: **Telegram**. Upstream ships dingtalk, discord, email, feishu
(23 files), matrix, mattermost, mochat, msteams, napcat, qq, signal, slack,
weixin, wecom, whatsapp, websocket (14 files).

Feishu and websocket are the two largest. The channel reference is
`open-vibe/nanobot-rs`, which already has 9 working implementations.

## CLI: 3 of ~15

Implemented: `agent`, `gateway`, `status`.

Missing: `serve`, `webui`, `trigger`, `sessions`, `channels`, `plugins`,
`provider` (OAuth), `remote`, `onboard` (1,768 lines upstream — wizard,
`--refresh`), `logs`, `restart`, `stop`, `--background`, `sessions
restore-workspace`.

## Not started at all

- **Compaction** — the single most impactful missing piece. `SessionStore` is
  shaped for it (`since_compaction`, the `compacted` flag) but the
  checkpoint/commit/replay protocol is absent.
- **Message coalescing** — a burst of N messages yields N replies.
- **Pairing** — `pairing/store.py` plus per-channel pairing flows.
- **Security policy** — `security/` has `workspace_access.py`,
  `workspace_policy.py` and `network.py` (748 lines). This is SSRF and
  workspace-boundary enforcement. **We enforce workspace containment in
  `resolve_in`, but there is no policy layer above it.**
- **Skills and templates** — entirely absent.
- **Cron and triggers** — 2,056 lines combined.
- **OpenAI-compatible API server** — `api/`.
- **Windows service wrapper (NSSM)** — planned for Phase E, not started.
- **Audio transcription** — 263 lines.
- **Subagents** — `spawn.py`, `subagent_channel_display.py`.

## Slash commands: 0 of 15

**None are implemented.** A `/command` sent to the bot today is treated as
ordinary user text and handed to the model, which will cheerfully answer it as a
question. That is a visible failure: a user who knows nanobot types `/new` and
gets prose back.

Upstream registers these in `nanobot/command/builtin.py`:

| Command | Purpose |
|---|---|
| `/help` | List available slash commands |
| `/new` | Stop active task and start a fresh session |
| `/stop` | Cancel active tasks and subagents for the session |
| `/restart` | Restart the process |
| `/status` | Status message for the session |
| `/model` | Show or switch model presets |
| `/compact` | Compact the current session without resetting it |
| `/history` | Last N messages of the session (default 10, max 50) |
| `/goal` | Mark this turn as an explicit sustained-goal request |
| `/dream` | Manually trigger a Dream consolidation run |
| `/skill` | List enabled skills (name and description) |
| `/trigger` | Create a local trigger bound to the session |
| `/pairing` | List, approve, deny or revoke pairing requests |
| `/dream_prompt` | Show or set workspace Dream memory instructions |
| `/evaluator_prompt` | Show or set the heartbeat evaluator prompt |
| `/dream_log` | Show what the last Dream changed |
| `/dream_restore` | Restore memory files from a previous Dream commit |
| `/user_shell` | Run a trusted local `!command` through the exec policy |
| `/__shell` | internal |

Notes that matter for design:

- `/compact` needs the compaction engine, which is itself missing. `/dream*`
  needs the Dream/memory subsystem. `/skill` needs skills. `/pairing` needs
  pairing. Each command is blocked on a subsystem, not on its own parsing.
- `builtin_command_starts_agent_turn(text)` exists upstream to distinguish
  commands that *should* start a model turn from ones that only reply locally.
  That distinction is worth porting with the router.
- `/stop` requires cancelling an in-flight turn. `Gateway` currently drops a
  queued message for a busy session but cannot cancel one already running, so
  this command has no mechanism behind it yet.

Cheapest useful subset, roughly in dependency order: `/help`, `/status`,
`/new`, `/stop`, `/history`. Five of these need little beyond what exists.

## System prompt: none at all

**We send no system prompt.** `AgentLoop` builds messages from the session
transcript plus the user's text, and nothing more. There is no identity, no
description of the workspace, no instruction about tool use.

This is the single most visible difference in behaviour, and it explains why the
bot answers "hi" with a generic greeting rather than acting like an agent. It
also means the port cannot yet reproduce upstream's behaviour on any prompt
where the system prompt matters — which is most of them.

Upstream builds prompts in `nanobot/utils/prompt_templates.py` and
`workspace_prompts.py`. Neither exists here. This is not a detail to bolt on at
the end: it changes every response, and it is the thing a user would notice
most.

## Skills: not started

Upstream's model is a `SKILL.md` file per skill — YAML frontmatter delimited by
`---`, then markdown that "teaches the agent how to use" something.
`nanobot/agent/skills.py` (322 lines) parses and validates it; the WebUI has a
skills API (210 lines) and a marketplace (836 lines); a `skill-creator` skill
ships scripts to scaffold and package new ones.

Nothing equivalent exists here. `/skill` is blocked on this.

Worth deciding early: skills are prompt content, so they depend on the system
prompt work above. Building skills before prompts would mean building them
twice.

## Dream and memory: not started

Upstream has `Dream` — scheduled consolidation into long-term memory files,
with git-backed history (`/dream_log`, `/dream_restore`,
`utils/gitstore.py`). `llm_usage/` (621 lines) tracks token spend separately.

Compaction (in-window, bounded replay) and Dream (across-sessions, durable
memory) are related but distinct, and this port has neither.

---## Where we deliberately differ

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
- **No `nanobot-sessions`/subagent crates yet.** Upstream's tool list implies
  spawned subagents; ours has no equivalent.

## Blocking items

- **Anthropic and AWS credentials are absent.** Those adapters have never been
  verified against a real service. Bedrock streaming passes against botocore
  goldens only.
- **RSS is measured only at idle** (12.7–12.8 MB). The <40 MB idle and
  <120 MB active budgets have never been measured under load.
- **Streaming has been confirmed visually but not under load** — one message at a
  time, 700 ms throttle unmeasured against Telegram's per-chat edit limit.
- **`nanobot-tools` is one crate** holding tools, the agent loop, the gateway
  and the Telegram channel. Upstream separates these. Worth splitting before
  the crate grows further.

## Compaction: `/compact`, and the agent compacting itself

Not started. This is the durability ceiling and the thing a long session hits
first, so it is worth being precise about the two distinct capabilities.

### 1. `/compact` — the user asks

In upstream's command table, and blocked on the engine below. Intended to
compact the current session *without resetting the conversation*, which is the
difference from `/new`.

### 2. Self-compaction — the agent asks

The more interesting half, and the one implied by "compact by yourself".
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

---## Revised priority

The gap analysis changed the order. The original plan treated compaction as the
most impactful missing piece; that is still true for durability, but two things
outrank it for *observable* behaviour:

1. **System prompt.** Nothing is sent, so the agent has no identity. Every
   response is affected, and it is the first thing a user would notice.
2. **A minimal slash-command set** (`/help`, `/status`, `/new`, `/stop`,
   `/history`). Without it a user who knows nanobot types `/new` and gets prose.
3. **Compaction** - both halves: the `/compact` command, and the agent
   self-compacting when the request it is about to send does not fit. The
   durability ceiling, and the thing a long session hits first. Note the
   replay bug recorded below before writing any of it.
4. **Message coalescing**, which is small and already understood.
5. Skills, pairing, cron, triggers, security policy, the API server.

Skills deliberately sit below the system prompt: they are prompt content, and
building them first means building them twice.

---## Reading order for the next session

1. `STATUS.md` — current state and what is verified.
2. This file — the remaining surface.
3. `TRAPS.md` — the bugs that cost time, and why the obvious fix is wrong.
4. `PLAN.md` — phase gates and constraints.