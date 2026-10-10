# Status and handoff

Current state as of `bcb7642`. Read this first; `PLAN.md` has the full plan and
`TRAPS.md` has the reasons behind past decisions.

---

## Where the port stands

| Phase | State |
|---|---|
| A - types, config, bus | done |
| B - providers | done (code) |
| C - tools + agent loop | **in progress** |
| D - gateway + channels | not started |
| E+ - API, service, MCP, cron, UI | not started |

**Phase C next piece: `AgentLoop`.** Everything it depends on now exists — the
bus contracts, session-key derivation, `SessionStore`, the runner, a real tool
registry. What is missing is the layer that connects them.

A turn from a channel needs to: resolve the session key → load a replay window →
run → append the transcript → publish an outbound message.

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

- Does `AgentLoop` publish to the bus itself, or return a result the caller
  publishes? Recommend returning a result: it decouples the loop from the bus
  sink and makes the loop testable without a transport. Internal structure is
  ours to choose, so this does not need to be decided carefully — pick the
  testable one.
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