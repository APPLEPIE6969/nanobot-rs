# Status and handoff

Read this first. `PLAN.md` has the plan, `GAPS.md` has the gap analysis
against upstream, and `TRAPS.md` has the reasons behind past decisions.

---

## Where the port stands

| Phase | State |
|---|---|
| A - types, config, bus | done |
| B - providers | done (code) |
| C - tools + agent loop | **done** |
| D - gateway + channels | Telegram works end to end; pairing absent |
| E+ - API, service, MCP, cron, UI | not started |

**The system prompt is built and live.** `prompts.rs` builds it per turn from the
tool registry rather than a hardcoded list, and `AgentLoop` prepends it. Verified
live: the agent reports its platform and workspace correctly, so identity is
reaching the model rather than sitting in a file. Platform detection is a real
runtime query via `os_info`, matching upstream's `platform.system()` instead of
the compile-time `std::env::consts::OS`.

**Next piece: a minimal slash-command set** (`/help`, `/status`, `/new`, `/stop`,
`/history`). `/stop` has no mechanism yet -- the gateway cannot cancel an
in-flight turn. Then compaction -- both the `/compact` command and the agent
self-compacting when the request it is about to send does not fit. `GAPS.md` has
the revised priority, the full inventory, and the design notes for compaction.
The `since_compaction` replay bug those notes flagged is now fixed, so compaction
can be built on it directly.

**Message coalescing:** a burst of messages currently gets one reply each -- 18
messages produced 18 replies in about a second. A run of messages for one session
should produce a single answer.

Phase D gate still open: pairing end to end, and `/start` handling — Telegram
clients send it automatically and the model currently sees a bare `/start`.

**Compaction is still absent** -- there is no consolidator, no `/compact`, and no
request-pressure trigger. What exists is the replay window it will sit on, and
that window had a bug worth clearing first: it excluded the compaction summary
from replay, and lost it entirely once the summary aged out of the window. Both
are fixed and both now have tests that fail against the old code. Until the
consolidator lands, the loop still degrades to a bounded 40-entry window rather
than summarising.

---

## Verified

Commands actually run, and what they said.

```
cargo fmt --all --check                                    0
cargo clippy --workspace --all-targets -- -D warnings      0
cargo build --workspace                                    0
cargo test --workspace                                     529 passed
```

Live against NVIDIA NIM (`.env` credential):

```
agent -m "Reply with exactly: C-OK"                        C-OK
read_file on tool-probe.txt                                4711
two reads batched in one turn                              4711,2024
session recalled across two processes                      LOOP-OK
```

Live against OpenRouter, free model `apodex/apodex-1.1-mini:free`:

```
raw HTTPS to /chat/completions                             HTTP 200
agent -m "Reply with exactly: OK"                          OK
agent -m "State your platform and workspace"               windows, C:\Users\jimjo\.nanobot/workspace
```

That last one is the system-prompt check. The platform is runtime-detected, so
it is evidence the prompt is reaching the model rather than sitting in a file.

It only worked after clearing a stale `OPENROUTER_API_KEY` from the machine
environment. That variable outranks `.env` by design, so the binary sent the old
key and got an opaque 401 while the same key from the file worked over raw
HTTPS. See `TRAPS.md`.

`nanobot gateway` starts headless with no TTY, holds **12.7 MB** (budget: under
40 MB idle), and stops on Ctrl-C after draining in-flight turns.

Live against Telegram (bot `@nanobot_rust_bot`, allow-listed to one account):

```
getMe                                                       ok
18 queued messages                                          all received
telegram -> bus -> loop -> provider -> telegram            reply delivered
streaming partials                                          render and revise in place
markdown (HTML mode)                                        bold, headings, code, links
```

Streaming is confirmed: the reply appears early and revises in place, as one
message, with no duplicates. Partials throttle at 700 ms and a run with no
traffic produces no warnings.

Live against OpenRouter, model `apodex/apodex-1.1-mini:free` (free tier):

```
agent -m "Reply with exactly: OR-OK"                       OR-OK
```

SigV4 against `botocore.auth.SigV4Auth`: **42/42** cases match.
AWS event-stream frames from botocore: **11/11** decode.
Python schema goldens: **53/53** (25 cast cases, 28 validation cases).

## Not verified

Stated plainly so it is not mistaken for done:

- **Anthropic, OpenAI, Azure, Bedrock against their real APIs.** No credentials.
  Bedrock streaming has passed against botocore goldens only.
- **RSS.** `agent -m` exits before the sampler can read `WorkingSet64`. Binary is
  3.9 MB, but binary size is not RSS and no RSS figure should be quoted.
- **Compaction**, in any form. Not implemented.
- **Native table rendering.** `sendRichMessage` is implemented and the method is
  confirmed to exist against the live API (`400 chat not found`, versus `404 Not
  Found` for a deliberate typo). No answer containing a table has been sent yet,
  so native rendering is unconfirmed on screen. The sendMessage fallback is
  untested because it has not been triggered.
- **Gateway RSS under load.** 12.7 MB is an idle reading with no traffic.
- **Session survives restart.** Verified live: `agent -m` persists a transcript and a
  later, separate process recalls from it. The replay window is bounded at 40
  entries; nothing compacts yet, so a long session truncates rather than
  summarises. A failed turn leaves an orphan user entry with no assistant reply.
- Upstream reports 46 registry entries against our 45; the three backends we have
  no adapter for (`openai_codex`, `xai_grok`, `github_copilot`) are the likely
  explanation. Unresolved, not a known defect.

## Blocked

- Anthropic and AWS credentials. Without them those adapters stay unverified.
- Upstream compaction is a checkpoint/commit/replay protocol being actively
  refactored, with open bug reports. Re-deriving it means porting against a moving
  target; worth its own focused session.

---

## Open questions

- Defer `openai_codex` / `xai_grok` / `github_copilot` past Milestone 1? Recommend
  yes; the primary surface is the gateway, not OAuth device login. This belongs in
  `PLAN.md` §15, where it is still open.

---

## Housekeeping

Every commit that changes what the plan or the state describes updates these
files in the same commit:

| File | Holds |
|---|---|
| `PLAN.md` | the plan, phase gates, open questions |
| `STATUS.md` | this file - where things stand right now |
| `TRAPS.md` | bugs found and why the obvious fix is wrong |
| `CHANGELOG.md` | what changed, per commit |
| `GAPS.md` | what is still missing against upstream |