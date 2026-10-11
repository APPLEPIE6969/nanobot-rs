# Status and handoff

Read this first; `PLAN.md` has the full plan and `TRAPS.md` has the reasons behind
past decisions.

---

## Where the port stands

| Phase | State |
|---|---|
| A - types, config, bus | done |
| B - providers | done (code) |
| C - tools + agent loop | **done** |
| D - gateway + channels | runtime done; channels not started |
| E+ - API, service, MCP, cron, UI | not started |

**Next piece: a channel adapter.** The gateway runtime and the
`nanobot gateway` command are done and verified headless at **12.6 MB**, inside
the <40 MB idle budget. It accepts inbound from a bus, routes through
`AgentLoop`, publishes outbound, runs one turn per session concurrently across
sessions, drains in-flight turns on Ctrl-C, and persists tool traffic. What it
has no channel to attach, which is the remaining half of Phase D: implement
Telegram (or another channel) against the gateway's sink.

Phase D gate still open: pairing end to end, streaming renders, and a disabled
channel never starts. Telegram needs a credential that is not configured here.

Compaction is still absent. The loop degrades to a bounded 40-entry replay
window rather than breaking, so it does not block the gateway, but a long
session truncates rather than summarises.

---

## Verified

Commands actually run, and what they said.

```
cargo fmt --all --check                                    0
cargo clippy --workspace --all-targets -- -D warnings      0
cargo build --workspace                                    0
cargo test --workspace                                     464 passed
```

Live against NVIDIA NIM (`.env` credential):

```
agent -m "Reply with exactly: C-OK"                        C-OK
read_file on tool-probe.txt                                4711
two reads batched in one turn                              4711,2024
session recalled across two processes                      LOOP-OK
```

`nanobot gateway` starts headless with no TTY, holds **12.6 MB** (budget: under
40 MB idle), and stops on Ctrl-C after draining in-flight turns.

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
- **Any channel.** The gateway runtime is tested against synthetic inbound
  messages; nothing yet produces a real one. Phase D is half done for that
  reason.
- **Gateway RSS under load.** 12.6 MB is an idle reading with no traffic.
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