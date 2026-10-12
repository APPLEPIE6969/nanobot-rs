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

**Message coalescing works.** A burst no longer gets one reply per message:
messages wait out a 400 ms window and the ones that land together are merged into
one request. Commands are never merged in -- `/new` between two questions runs as
its own turn -- and merging never crosses sessions.

Verified by a test that drives the real `Gateway::run` over the real bus with 18
messages and asserts one reply containing all of them, plus unit tests on the
merge itself. **Not verified against Telegram with a real burst**, since sending
Telegram messages needs the user's client; the gateway was confirmed healthy and
connected instead.

Next: Phase D's remaining items — pairing end to end, and `/start` handling,
which Telegram sends automatically and the model currently sees as a bare
`/start`.

Phase D gate still open: pairing end to end, and `/start` handling — Telegram
clients send it automatically and the model currently sees a bare `/start`.

**Slash commands work: `/help`, `/status`, `/new`, `/history`, `/compact`,
`/stop`.** Handled in the agent loop, so every channel gets them; `/stop` is the
exception and is intercepted by the gateway, because a running turn marks its
session busy and a `/stop` through the normal path would be delivered only once
it had nothing left to cancel. Unknown slash-words fall through to the model.

All verified live except `/stop`, which needs a turn in flight to be meaningful
and is covered by a gateway test asserting the task is actually aborted and never
delivers a reply afterwards.

**Compaction works, both halves.** `Compactor` folds a transcript into a
checkpoint; `AgentLoop` triggers it on request pressure, measuring the request it
is about to send rather than counting turns. Verified live against a 41-entry
session: `compacted before send folded=40 summarised=true`, model-written summary,
oldest content still reachable.

The checkpoint is a **sidecar**, not a flagged entry in the transcript. That is
forced by append-only: a checkpoint written now lands at the end of the file, so
"entries after the checkpoint" is empty. The sidecar records the transcript line
index it reaches, and the raw transcript is never rewritten -- a bad summary can
be discarded and rebuilt.

Known limits: compaction advances the checkpoint only as far as its material
budget allowed, so a very large fold takes several passes; and the 60k-char
trigger is a char proxy for tokens, not a token count.

---

## Verified

Commands actually run, and what they said.

```
cargo fmt --all --check                                    0
cargo clippy --workspace --all-targets -- -D warnings      0
cargo build --workspace                                    0
cargo test --workspace                                     552 passed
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

compacted before send folded=40 summarised=true                model-written summary
oldest content after compaction                               still reachable
```

Live slash commands, release binary:

```
/help        command list, printed by the loop and not the model
/status      model, workspace, 58 stored turns, summary covers 36
/new         "Session reset. Nothing carried over."
/new (again) "Nothing to reset - this session was already empty."
/history     last turns, truncated at 200 chars with an ellipsis
/compact     "Nothing to compact yet" on a short session; the transcript was
             untouched and the memory survived
```

`nanobot gateway` starts headless with no TTY, holds **12.8 MB** (budget: under
40 MB idle), and stops on Ctrl-C after draining in-flight turns. Re-measured
after coalescing was added.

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


```
===== /help =====        command list, printed by the loop, not the model
===== /status =====      model, workspace, 58 stored turns, summary covers 36
===== /new =====         Session reset. Nothing carried over.
===== /new (again) ===== Nothing to reset - this session was already empty.
===== /history =====     last turns, truncated at 200 chars with an ellipsis
===== /compact =====     "Nothing to compact yet" on a short session; the
                        transcript was untouched and the memory survived
```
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