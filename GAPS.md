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

## Reading order for the next session

1. `STATUS.md` — current state and what is verified.
2. This file — the remaining surface.
3. `TRAPS.md` — the bugs that cost time, and why the obvious fix is wrong.
4. `PLAN.md` — phase gates and constraints.