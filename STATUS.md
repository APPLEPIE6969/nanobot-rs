# Status and handoff

Current state as of `bcb7642`. Read this first; `PLAN.md` has the full plan and
`TRAPS.md` has the reasons behind past decisions.

---

## Where the port stands

| Phase | State |
|---|---|
| A - types, config, bus | done |
| B - providers | done (code) |
| C - tools + agent loop | **done** |
| D - gateway + channels | **next** |
| E+ - API, service, MCP, cron, UI | not started |

**Next piece: the gateway.** `AgentLoop` is in place and the CLI runs through
it, so a turn can now start from an inbound message and produce an outbound
reply with history. What is missing is the composition root: accept inbound
from a channel, drive `AgentLoop`, publish outbound.

Phase D gate: headless `nanobot gateway` reaches Telegram; pairing works end to
end; streaming renders; a disabled channel never starts. Telegram needs a
credential that is not configured here, so the first milestone will be a
gateway that runs headless and routes a synthetic inbound message.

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
cargo test --workspace                                     448 passed
```

Live against NVIDIA NIM (`.env` credential):

```
agent -m "Reply with exactly: C-OK"                        C-OK
read_file on tool-probe.txt                                4711
two reads batched in one turn                              4711,2024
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