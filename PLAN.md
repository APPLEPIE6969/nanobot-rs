# nanobot-rs — Implementation Plan

A headless-first, self-hosted personal AI agent runtime in Rust, behaviorally equivalent to [HKUDS/nanobot](https://github.com/HKUDS/nanobot) v0.3.5, running as a long-running background process that reaches Telegram and 9 other chat platforms.

- **Status:** Phases A-C done. Phase D: Telegram working end to end; pairing and message coalescing outstanding (see §0).
- **Spec source:** HKUDS/nanobot v0.3.5 (MIT, Python ≥3.11) — behavioral contract
- **Channel source:** [open-vibe/nanobot-rs](https://github.com/open-vibe/nanobot-rs) (MIT) — 9 working channel implementations + NSSM service
- **License:** MIT, with `NOTICE.md` crediting both upstream projects

---

## 0. Progress

Recorded as of `bf5c424`. Counts are from `cargo test --workspace`.

| Phase | State | Evidence |
|---|---|---|
| A - types, config, bus | done | config round-trips camelCase; `status` matches Python; provider precedence unit-tested |
| B - providers | done (code) | request bodies match the Python capture for every implemented adapter; SigV4 `42/42` vs botocore; event-stream frames `11/11` |
| C - tools + agent | in progress | see below |

Phase C so far:

- **Done** — `cast_params` and `validate_json_schema_value` ported and golden-tested
  (53 Python-generated cases); `Tool` trait, `ToolRegistry`, adjacent-only batch
  partitioning, stable result ordering; runner iteration loop with a reportable
  exhausted-budget path; `read_file`/`list_dir`/`write_file`/`edit_file`; append-only
  `SessionStore`.
- **Verified live against NIM** — `agent -m` answers a turn; a multi-round tool turn
  returns `4711` from a real `read_file`; two independent reads batched in one turn
  return `4711,2024`.
- **Done** — `AgentLoop`, and the CLI now runs through it rather than duplicating
  the orchestration. Verified live across two processes.
- **Done** - the gateway composition root, the `nanobot gateway` command, and the
  Telegram channel. Verified live end to end: a Telegram message reaches the
  agent and the reply comes back. Headless at 12.7 MB idle, streams partials as
  in-place edits (confirmed rendering on screen, one message, no duplicates).
- **Done** - Telegram reply rendering: HTML parse mode rather than MarkdownV2,
  because HTML reserves three characters against MarkdownV2's eighteen and one
  miss rejects the whole reply; replies containing a GFM table go out via
  `sendRichMessage` so Telegram renders them natively, with raw markdown passed
  through unconverted.
- **Not started** - compaction (both the `/compact` command and the agent self-compacting
  on request pressure; `GAPS.md` records the design notes, including a replay bug
  in `SessionStore::since_compaction` that would drop the summary), hooks,
  injections, stream recovery,
  malformed-tool-call retry, MCP, pairing, and coalescing a burst of messages
  into one reply.
- **Not verified** — Anthropic, OpenAI, Azure and Bedrock against their real APIs.
  Bedrock streaming is checked against botocore goldens only; no AWS credential is
  configured. RSS is unmeasured for `agent -m`, which exits before the sampler can
  read `WorkingSet64` - the measurement failure documented in `CLAUDE.md`, not a
  small process.

Two findings worth carrying forward:

1. **Upstream reports 46 registry entries against our 45.** Backends are
   `openai_compat` 38, `anthropic` 3, and one each of `azure_openai`, `bedrock`,
   `openai_codex`, `xai_grok`, `github_copilot`. We implement the first three
   families. Resolving the count is part of open question 5 below.
2. **Upstream compaction is not a settled design.** It is a checkpoint/commit/replay
   protocol spanning `session/manager.py`, `recovery.py` and `turn_continuation.py`,
   and it is being actively refactored upstream with open bug reports (a compaction
   deadlock where the summarisation call itself exceeds the budget, and a hidden
   checkpoint marker delivered to users on Feishu). Porting it means re-deriving
   against a moving target. `SessionStore::since_compaction` is shaped for it but the
   protocol is not implemented.

---

## 1. Goal

Build `nanobot-rs`: a headless-first personal AI agent runtime in Rust. It runs as a long-lived background process, connects to chat platforms (Telegram primary), exposes an OpenAI-compatible API, and supports tools, MCP, long-term memory, scheduled automation, and multi-agent subagents.

**Primary surface:** `nanobot gateway` — headless, no TTY required. Secondary: one-shot CLI, OpenAI-compatible HTTP API, optional TUI, optional WebUI.

**Target directory:** `D:\nanobot-rust`

---

## 2. Constraints

### 2.1 The low-memory constraint (primary)

**This port exists because the Python original costs too much RAM to leave running.** Memory footprint is a primary design constraint, not a nice-to-have. A headless agent gateway is expected to sit idle for days between messages; if it holds hundreds of MB doing nothing, it has failed at its job. This is the reason for a Rust port at all, and it outranks developer convenience throughout this plan.

Budgets:

| Process | Idle RSS | Active peak |
|---|---|---|
| `nanobot gateway` (1 channel, no tools running) | < 40 MB | < 120 MB |
| `nanobot gateway` + 3 MCP servers + 3 channels | < 90 MB | < 200 MB |
| `nanobot agent -m "..."` one-shot | < 30 MB | < 100 MB |
| `nanobot serve` (OpenAI API) | < 40 MB | < 120 MB |

Idle figures matter most: that is the steady state between messages.

Consequences that shape the architecture below:

1. **Conversation state lives on disk, not in memory.** Sessions are JSONL; `SessionManager` holds only an index plus the active session's tail. Upstream `agent/session/manager.py` is 77 KB precisely because it keeps sessions in memory, which is the model we are leaving behind.
2. **Every buffer is bounded, and the bound is commented.** `maxToolResultChars` 16 000, `maxToolIterations` 200, `DEFAULT_QUEUE_CAPACITY` 64 per session, bounded broadcast lag. A `String` grown directly from a model response is a defect even when it appears to work.
3. **No unbounded collections in long-lived structures.** Session maps, cron stores, pairing stores, and rate-limit windows are bounded or reaped. `InboundSink::enqueue` already drops closed session queues rather than accumulating them; later subsystems follow that pattern.
4. **Heavy subsystems load lazily.** Documents, images, MCP connections, skills, and memory files load when used and are released after. No process-wide cache of parsed document content.
5. **Heavyweight dependencies are feature-gated.** A default build must not link channels the user disabled. This is an RSS and binary-size lever, not only a compile-time one.
6. **One shared `reqwest::Client` per process.** Each client carries its own connection pool and TLS state, so constructing one per request is both slow and a quiet leak under sustained load.
7. **Measurement is part of acceptance.** Every phase that adds a subsystem records actual RSS in its completion message. Exceeding a budget is fixed before the next phase starts, not deferred.

Measurement on Windows:

```powershell
$proc = Start-Process -PassThru target\debug\nanobot.exe -ArgumentList "gateway"
Start-Sleep -Seconds 5
$proc.Refresh()
"{0:N1} MB" -f ($proc.WorkingSet64 / 1MB)
Stop-Process $proc
```

Build-time footprint of the toolchain itself is not part of this budget; only the running binary counts.

### 2.2 Other constraints

| Constraint | Consequence |
|---|---|
| Headless-first | Gateway is the composition root. No core module may require a TTY. TUI/WebUI are optional clients. |
| Model contract fidelity | Tool names, JSON Schemas, slash-command semantics, config keys, on-disk formats, and error strings are observable contracts. Match Python exactly. |
| Internal freedom | Crate structure, module layout, and idioms are ours. |
| Windows-first dev, cross-platform | Must build and pass CI on Windows, Linux, macOS. |
| Feature-gate heavy deps | Feishu/DingTalk/QQ/WhatsApp must not slow, break, or bloat the default build. |

---

## 3. Upstream analysis

HKUDS/nanobot v0.3.5 (MIT, Python ≥3.11, ~46k LOC excl. WebUI/TUI). Launched 2026-02-02. Architecture: `Channel → MessageBus → AgentLoop (channel-facing turn) → AgentRunner (model/tool loop) → Provider/Tools`.

The `AgentLoop`/`AgentRunner` split is the single most valuable boundary and must be preserved. `agent/loop.py` is a 114 KB monolith — **we do not port it.** We re-derive from documented responsibilities.

### 3.1 Complete feature inventory

**Runtime** — `AgentLoop` (session select, workspace scope, context build, hooks, progress, outbound); `AgentRunner` (provider call, streaming, reasoning, tool exec, feed-back, iteration caps); `ContextBuilder` + context governance; `MessageBus` (inbound/outbound/runtime events, notification delivery); hooks (file-edit activity); turn delivery; process runtime; runtime context.

**Providers (45 named + arbitrary custom)** — `custom`, `anthropic`, `openai`, `openrouter`, `azure_openai`, `bedrock`, `deepseek`, `gemini`, `moonshot`, `groq`, `mistral`, `minimax`, `minimax_anthropic`, `kimi_coding`, `zhipu`, `dashscope`, `modelscope`, `qianfan`, `nvidia`, `huggingface`, `vllm`, `ollama`, `lm_studio`, `atomic_chat`, `ovms`, `siliconflow`, `volcengine`(+`_coding_plan`), `byteplus`(+`_coding_plan`), `novita`, `edenai`, `aihubmix`, `orcarouter`, `skywork`, `stepfun`, `xiaomi_mimo`, `longcat`, `ant_ling`, `assemblyai`, `opencode_zen`, `opencode_go`, `openai_codex` (OAuth), `xai_grok` (OAuth), `github_copilot` (OAuth).

Plus: 6-stage model→provider auto-match; model presets; inline/string fallback models; `chat_completions` + `responses` + Anthropic Messages surfaces; OAuth flows; `extraHeaders`/`extraBody`/`extraQuery`/`proxy`/`thinkingStyle`/`reasoningEffort`; `providerRetryMode`; local-provider auto-routing; per-session model switching; image generation; transcription.

**Channels (17 upstream; we take 10)** — websocket, telegram, discord, slack, email, feishu, dingtalk, whatsapp, qq, mochat. Framework: `Channel` trait, manager (discovery/lifecycle/retry/backoff), contracts, registry, validation, manifest, notification routes.

**Tools** — discovery via module scan + entry points; `rg` replaces `grep`/`find_files`. Families: filesystem (read/write/edit/list_dir), apply_patch, shell + sandbox + persistent exec sessions, web search/fetch, content search, MCP (tools/resources/prompts), cron, subagents, self-inspection, messaging, session read/write, image generation, CLI apps, runtime control, long tasks.

**Memory & context** — session JSONL; `memory/MEMORY.md`; `memory/history.jsonl` with cursor; Dream (scheduled consolidation, model override, incomplete-run detection); auto-compaction; idle compaction; bootstrap identity (`SOUL.md`, `USER.md`, `AGENTS.md`, `HEARTBEAT.md`); `search_sessions`/`read_session` past summary checkpoints; token accounting + cache reuse.

**Sessions** — multi-chat; temporary chats; branching; resumable work; unified session across channels; interrupted-work recovery; summary checkpoints; idle compaction.

**Goals & automation** — `/goal` long-horizon with permission gating; cron (`cron`/`every`/`once`, IANA tz, session binding, persistence, at-least-once retry); local triggers; heartbeat with evaluator notification gate; system jobs registered at gateway start.

**CLI** — `nanobot` (bare → TUI) · `agent` · `gateway` (+`status`/`logs`/`restart`/`stop`/`--background`) · `serve` · `webui` · `onboard` (`-w`/`-c`/`--wizard`/`--refresh`) · `trigger <id> [msg]` · `status` · `sessions restore-workspace` · `channels status|login` · `plugins list|enable|disable` · `provider` (OAuth) · `remote` · `--version`.

**Slash commands** — 3-tier router with 5 lifecycle modes (see §3.2).

**Skills & plugins** — 11 built-in skills; progressive disclosure; `$skill` invocation; `disabledSkills`; Agent Plugin packages; CLI Apps; Apps catalog.

**WebUI** — topics, temporary chats, 4-conversation groups with pane layouts, reasoning/tool-call/file-edit inspection, inline diff, per-round context indicator, compaction notices, workspace access modes, model switcher, Settings, Apps, Skills, Tasks, Calendar, LAN gating.

**API** — `GET /health`, `GET /v1/models`, `POST /v1/chat/completions`; SSE streaming; `session_id` isolation; JSON base64 + multipart uploads (10 MB); synthetic `api` channel; Bearer auth required for non-loopback binds; health unauthenticated.

**Security** — workspace access (Restricted/Full), workspace policy with explicit grants, SSRF guard + CIDR allowlist, shell sandbox, pairing, WebUI Full Access gates, rate limits (`maxSessionMessagesPerMinute` = 6), CLI startup guard.

**Media & documents** — audio transcription, image decoding, PDF/DOCX/XLSX/PPTX readers, image generation, artifacts.

**Ops** — gateway lifecycle + background mode, health `:18790`, WebUI `:8765`, rotating logs, Langfuse, Docker + compose + bwrap, systemd, LaunchAgent, Render Blueprint, multi-instance, `setproctitle`, self-update.

**Quality** — pytest + xdist, coverage ≥75, ruff, basedpyright strict, GitHub Actions.

### 3.2 Slash command table

| Command | Tier | Args | Lifecycle |
|---|---|---|---|
| `/stop` | priority | — | `stop_active_turn` |
| `/restart` | priority | — | `side_channel` |
| `/status` | priority + exact | — | `side_channel` |
| `/new` | exact | — | `finalize_active_turn` |
| `/compact` | exact | — | `side_channel` |
| `/model` | exact + prefix | `[preset]` | `side_channel` |
| `/history` | exact + prefix | `[n]` | `side_channel` |
| `/goal` | exact + prefix | `<goal>` | `agent_turn_with_args` |
| `/trigger` | exact + prefix | `<name>` | `side_channel` |
| `/dream` | exact | — | `side_channel` |
| `/dream-log` | exact + prefix | `[sha]` | `side_channel` |
| `/dream-restore` | exact + prefix | `[sha]` | `side_channel` |
| `/dream-prompt` | exact + prefix | `[init]` | `side_channel` |
| `/evaluator-prompt` | exact + prefix | `[init]` | `side_channel` |
| `/skill` | exact | — | `side_channel` |
| `/help` | exact | — | `side_channel` |
| `/pairing` | exact + prefix | `list\|approve\|deny\|revoke` | `side_channel` |
| `/__shell` | exact + prefix | `<cmd>` | `side_channel` (trusted local client only) |
| `/sessions` `/diff` `/context` `/branch` `/detach` | TUI/WebUI only | | |

Lifecycle modes are load-bearing: the WebUI depends on them to decide whether a command opens or closes a turn.

### 3.3 Key research findings

- **`rmcp` 3.5.1** is the official Rust MCP SDK (33.5M downloads, 2157 dependents, MCP spec 2026-07-28, backward-compatible with 2025-11-25). Use it — do not hand-roll the transport.
- **No mature Anthropic Rust client exists.** `anthropic-async` (4.9k dl, 2 dependents, no streaming), `adk-anthropic` (108 dl), `async-anthropic` (unmaintained fork of an unmaintained crate). Hand-roll the Messages adapter on `reqwest` + `eventsource-stream`.
- **open-vibe's `Tool` trait is materially weaker than Python's** — no `cast_params`, no `read_only`/`concurrency_safe`/`exclusive`, simplified validator (ignores `additionalProperties`, union types, `nullable`, `minItems`/`maxItems`). We port Python's `tools/base.py`, not open-vibe's.
- **Feishu's `lark-websocket-protobuf` is unmaintained** — open-vibe must vendor it via `[patch.crates-io]`. We do the same, feature-gated.

---

## 4. Reference code assessment

### 4.1 open-vibe/nanobot-rs (MIT) — take

- 9 channel implementations: telegram (20 KB), discord (14 KB), slack (12 KB), email (20 KB), feishu (17 KB), dingtalk (8 KB), whatsapp (8 KB), qq (7 KB), mochat (22 KB)
- `src/service/windows.rs` (11 KB) — NSSM service wrapper (**user-confirmed choice**)
- `src/cron/` (service + types), `src/heartbeat.rs`, `src/pairing.rs`, `src/skills.rs`, `src/health.rs` (14 KB, incl. `doctor --fix`), `src/session.rs`
- Ops commands: `health`, `doctor --fix`, `update`, `pairing`, `sessions`, `cron`, `channels login`
- Config shape and `~/.nanobot/config.json` schema alignment
- Feature-flag pattern for Feishu WebSocket / DingTalk Stream / QQ

### 4.2 open-vibe/nanobot-rs — fix, do not copy

| Gap | Correction |
|---|---|
| `Tool` trait has no `cast_params` | Port Python's `Schema::validate_json_schema_value` + `Tool::cast_params` verbatim. Models emit `"5"` for integers; without coercion every tool call fails. |
| No concurrency metadata | Add `read_only` / `concurrency_safe` / `exclusive` for parallel tool execution. |
| Validator ignores `additionalProperties`, union types, `nullable`, `minItems`/`maxItems`, non-finite numbers | Use Python's full validator. |
| No `ToolResult.is_error` | Add structured error results. |
| Flat single-crate `src/` with a 46 KB `main.rs` | Multi-crate workspace per §5. |
| Uses `litellm-rs` for routing | Hand-roll `_match_provider` per §6.3; it's ~250 deterministic lines and part of the contract. |
| `execute` returns `anyhow::Result<String>` | Return structured results; errors must not collapse into strings. |
| Single `ToolRegistry` | Add stable ordering (builtins sorted, `mcp_*` appended), "did you mean" suggestions, `{"arguments": …}` unwrapping, and the `Error: …` + hint suffix. |
| No Anthropic native API | Add it (§6.2). |
| No MCP client | Add it (§6.5). |
| No goals/Dream/context governance | Add it (§6.4). |

### 4.3 yjhmelody/nanobot-rs (MIT) — reference only

11-crate workspace mirroring Python layout; same config shape; ACP support; CI on 3 OSes. Self-described as learning/research-grade. Useful as a layout sanity-check; we build our own.

---

## 5. Crate workspace

```
nanobot-rust/
├── Cargo.toml                     # workspace, resolver = "2", [workspace.dependencies]
├── rust-toolchain.toml            # stable, components = [clippy, rustfmt]
├── LICENSE  NOTICE.md  README.md  PLAN.md
├── crates/
│   ├── nanobot-types/             # content blocks, events, errors, IDs, LLMUsage, cancellation
│   ├── nanobot-config/            # schema, loader, env resolution, ProviderSpec registry, routing
│   ├── nanobot-bus/               # MessageBus, Inbound/Outbound, runtime events, notification
│   ├── nanobot-session/           # Session, SessionManager, JSONL, summary, recovery, keys
│   ├── nanobot-memory/            # MemoryStore, MEMORY.md, Dream, git2 versioning
│   ├── nanobot-provider/          # Provider trait + OpenAI-compat + Anthropic + Responses
│   │                              #   + fallback chain + OAuth + transcription + image gen
│   ├── nanobot-tools/             # Tool trait, registry, schema cast/validate, builtin tools
│   ├── nanobot-mcp/               # rmcp-backed client: stdio / SSE / streamable HTTP / OAuth
│   ├── nanobot-cron/              # schedules, CronService, triggers, heartbeat
│   ├── nanobot-subagent/          # spawn, lifecycle, status, concurrency caps
│   ├── nanobot-skills/            # discovery, progressive disclosure, $invocation
│   ├── nanobot-channels-core/     # Channel trait, manager, pairing, validation, manifest
│   ├── nanobot-channel-telegram/
│   ├── nanobot-channel-discord/
│   ├── nanobot-channel-slack/
│   ├── nanobot-channel-email/
│   ├── nanobot-channel-feishu/    # [features] websocket
│   ├── nanobot-channel-dingtalk/  # [features] stream
│   ├── nanobot-channel-whatsapp/  # node sidecar, feature-gated
│   ├── nanobot-channel-qq/        # [features] botrs
│   ├── nanobot-channel-mochat/
│   ├── nanobot-channel-websocket/ # WebUI + terminal bridge
│   ├── nanobot-api/               # OpenAI-compatible server
│   ├── nanobot-gateway/           # composition root, lifecycle, health, background mode
│   ├── nanobot-cli/               # clap CLI -> `nanobot` binary
│   ├── nanobot-tui/               # optional [features] tui
│   ├── nanobot-sdk/               # embedding API
│   └── nanobot-webui/             # rust-embed static assets
├── webui/                         # frontend (optional)
└── xtask/                         # codegen for provider registry, release
```

One crate per channel so a broken third-party dep (Feishu's `lark-websocket-protobuf`, which open-vibe must vendor) cannot poison the workspace.

---

## 6. Key technology decisions

### 6.1 MCP → `rmcp` 3.5.1 (official Rust SDK)

33.5M downloads, 2157 dependents, implements MCP `2026-07-28`, backward-compatible with `2025-11-25`. Provides `TokioChildProcess` (stdio), SSE + streamable HTTP transports, OAuth, and `schemars` 2020-12 schema generation. **Use it.** Hand-rolling would be ~1200 lines of pure risk.

We add on top: `mcp_<server>_<tool>` name sanitization, resource/prompt wrappers, `enabledTools` allowlisting, per-server timeout, lazy connect + graceful shutdown, and the stdio-pollution diagnostic.

**Deliberate divergence from Python:** a failed MCP connection must not abort startup. Python hard-fails here (issue raised in PR #554). We log, skip the server, and continue.

### 6.2 Anthropic → hand-rolled on `reqwest` + `eventsource-stream`

No mature Rust client exists (see §3.3). The protocol surface we need is small — `POST /v1/messages`, SSE event parsing, `thinking` blocks, `tool_use`/`tool_result`, `cache_control`, `/v1/messages/count_tokens`. Hand-rolling is less code than adapting a weak dependency.

### 6.3 Provider routing → hand-rolled

Python's `_match_provider` is ~250 lines of deterministic precedence: explicit `provider` → registry name → custom-provider name → explicit model prefix → registry keyword match (with local-provider gating and foreign-prefix rejection) → `api_base` keyword detection → gateway fallback → custom fallback. Port exactly. Do not use `litellm-rs`.

### 6.4 Do not port `loop.py`

Re-derive `AgentLoop` and `AgentRunner` from their documented responsibilities in `docs/architecture.md`. This is the main place we deliberately diverge from upstream structure.

### 6.6 Provider catalog: models.dev (considered, deferred)

`https://models.dev/api.json` is a live, community-maintained catalog covering
~100 providers with per-model context limits, `tool_call` / `reasoning` /
`attachment` flags, modalities, and cost. Verified 2026-10-08: NVIDIA 106 models,
OpenRouter 390, Anthropic 17. It also carries each provider's canonical base
URL, npm package, and environment variable name.

It is a better source than the hand-written 45-entry table in
`crates/nanobot-config/src/registry.rs`. It is **not adopted as the routing
source of truth** for three reasons:

1. **Routing precedence is a Python contract.** Upstream `_match_provider` is a
   fixed six-stage algorithm over a fixed registry. Replacing that with a
   downloaded catalog would change which provider wins for a given model, which
   breaks the fidelity requirement in §2.2.
2. **Availability.** Routing must not depend on a network fetch at startup. A
   cached copy with a pinned version is possible but adds a cache-invalidation
   failure mode that a static table does not have.
3. **The registry must stay inspectable.** `nanobot status` lists providers and
   `find_by_name` answers routing questions in unit tests with no network.

Adopted instead, in Phase B:

- Per-model capability flags are added to `ProviderSpec` as Phase C needs them,
  sourced from models.dev where they are known and left `false` where not.
- The environment variable names models.dev records (`NVIDIA_API_KEY`,
  `OPENROUTER_API_KEY`, `ANTHROPIC_API_KEY`, …) become the documented defaults
  for the `${VAR}` form, checked by a test.
- If a static table ever becomes untenable, models.dev is the fallback behind a
  generated `xtask` codegen step — not a runtime dependency.

### 6.7 Unknown config keys warn, never fail

`load_from_path` audits three scopes and logs a `tracing::warn` for any key it
does not recognise:

- top-level `Config` keys
- keys under `agents.defaults`
- keys inside a `providers` entry whose name resolves to a **built-in** registry
  entry

The third scope is the subtle one. `providers` is a free-form map where
user-defined custom providers live by name, so an unknown *name* there is
legitimate and stays silent. But an entry that matches a built-in has a fixed
shape, so a typo inside it is exactly the silent-ignore failure being guarded
against. Tested both ways: `my-local-proxy.totallyCustomField` produces no
warning; `nvidia.timeout` produces one.

**Why a warning and not `deny_unknown_fields`.** This schema is still being
filled in phase by phase, and a Python config written for a fuller build must
keep loading. Hard-failing would make the port reject configs it will support
next month.

Found live while testing Phase B. Three separate typos in one hand-written
config file were silently ignored:

| Written | Reality | Consequence |
|---|---|---|
| `"model": {...}` at top level | `agents.defaults.model` | ran `anthropic/claude-opus-4-5` |
| `"baseUrl"` in a provider | `apiBase` | fell back to `api.openai.com` |
| `"timeout"` in a provider | `api.timeout` | used the 120 s default |

The first is the dangerous one: the config loaded cleanly and reported success
while running a completely different model than requested.

### 6.9 Phase B acceptance: parity against upstream v0.3.5

Upstream `HKUDS/nanobot` v0.3.5 (commit `1bb712d`) is installed at
`D:\nanobot-py\nanobot`. `scripts/capture_request_bodies.py` records the request
bodies it builds by resolving a real `Config` through nanobot's own
`make_provider` factory and calling the same request builder the live call path
calls. No credential and no network call are involved; the builder is where the
request vocabulary is decided.

The capture lives at
`crates/nanobot-provider/tests/fixtures/python_capture.json` and is compared
field-by-field by `tests/python_parity.rs`. **All five adapters now match, with
no ignored tests.**

Bugs the capture found, all now fixed:

| Found | Was | Now |
|---|---|---|
| Anthropic `system` | bare string | block array with `cache_control` |
| Anthropic tools / `tool_use` | no `cache_control` | `cache_control: ephemeral` |
| Anthropic `tool_choice` | absent | `{"type":"auto"}` when tools present |
| Anthropic text-only turns | always a block array | bare string, as upstream |
| Anthropic `tool_result` | always `is_error` | omitted when false |
| Responses message items | `"type":"message"` | field omitted, as upstream |
| Responses `instructions` / `store` | omitted when empty | `instructions: null`, `store: false` |
| Responses tools | `strict: false` | omitted; `tool_choice: "auto"` added |
| Bedrock `toolChoice` | absent | `{"auto":{}}` inside `toolConfig` |
| Bedrock tool results | no `status` | `"success"` / `"error"` |

The first row was a **cost** bug rather than a fidelity one: a string cannot be
cached, so a long system prompt was re-billed on every turn.

Bedrock's capture needed `boto3`, which upstream gates behind a plugin flag, and
an `AWS_REGION`. Both are handled; the capture script is documented as needing
them so the next run does not silently produce nothing.

Two deliberate differences remain, both recorded in `KNOWN_DIFFERENCES` in the
test so they cannot drift unnoticed:

- `stream` — we always stream; the capture came from the buffered builder.

Phase B is **complete** on the criterion as written: request bodies byte-match
the Python original for every adapter we implement, and the comparison fails the
moment either side moves.

### 6.10 AWS SigV4 is hand-rolled and unproven against AWS

`crates/nanobot-provider/src/sigv4.rs` implements Signature Version 4 rather than
taking `aws-sigv4`, which would drag in the SDK request layer for a process held
to an idle-RSS budget. `ring` is already linked for TLS, so HMAC-SHA256 costs
nothing.

What is tested: the construction steps are deterministic and inspectable, so the
canonical request, credential scope, signed-header list, and four-step key
derivation are all asserted. Every signed input is shown to change the signature,
which catches a field being present but ignored.

What is **not** tested: nothing has been accepted by the real service. AWS
publishes a SigV4 test-suite; running it is the obvious next step and is not done.

Bedrock streaming is also absent. `ConverseStream` returns the AWS event-stream
binary format, not SSE, so `supports_streaming()` reports `false` and the buffered
`Converse` call is used. That is a real user-visible limitation — a chat channel
shows the whole reply at once — and it is deferred to Phase D where a channel
exists to exercise the framing.

### 6.11 Dependency manifest

| Concern | Crate | Note |
|---|---|---|
| Async | `tokio` (full), `tokio-util`, `futures`, `async-trait` | |
| HTTP | `reqwest` (`rustls-tls`, `json`, `multipart`, `stream`, `gzip`, `socks`) | rustls, not native-tls |
| SSE | `eventsource-stream` | Anthropic + OpenAI streaming |
| WebSocket | `tokio-tungstenite` (`rustls-tls-webpki-roots`) | |
| Server | `axum` (+ `tower`) | health, `/v1/*`, WS upgrade |
| Serde | `serde`, `serde_json`, `serde_with` | camelCase⇄snake_case alias pairs |
| Schema | `schemars` | tool JSON Schemas |
| MCP | `rmcp` 3.5 | |
| CLI | `clap` (derive, env, completion) | |
| Errors | `anyhow`, `thiserror` | |
| Logging | `tracing`, `tracing-subscriber` (`env-filter`, `json`, `rolling`) | replaces loguru |
| Paths | `dirs` | |
| Time | `chrono`, `chrono-tz`, `cronexpr` | |
| IDs | `uuid` (v4) | |
| Regex | `regex` | replaces `rg` |
| Tokens | `tiktoken-rs` | |
| Git (Dream) | `git2` | replaces `dulwich` |
| PTY | `portable-pty` | replaces `exec_session.py` |
| HTML | `scraper`, `html2text` | replaces `readability-lxml` |
| Embed | `rust-embed` | WebUI assets |
| Watch | `notify` | config watcher |
| Sysinfo | `sysinfo` | `status` output |
| Identity | `setproctitle` (unix), `windows-sys` | |
| Documents | `pdf-extract`, `calamine` (xlsx), `docx-rs`, `zip`+`quick-xml` (pptx) | Phase E, replaceable |
| Email | `imap`, `lettre`, `mailparse` | from open-vibe |
| Feishu | `open-lark` | requires vendored `lark-websocket-protobuf` patch |
| DingTalk | `dingtalk-stream-sdk-rust` | feature-gated |
| QQ | `botrs` | feature-gated |
| CI | `cargo-nextest`, `insta` (snapshot), `wiremock` (HTTP fixtures), `pretty_assertions` | |

---

## 7. Configuration schema

Faithful to `nanobot/config/schema.py`. Deserialize accepts camelCase and snake_case; **serialize emits camelCase**. `NANOBOT_` env prefix with `__` nesting. `${VAR}` and `{{VAR}}` references resolved at load.

```
agents.defaults
  workspace              "~/.nanobot/workspace"
  modelPreset            null | preset name
  model                  "anthropic/claude-opus-4-5"
  provider               "auto"
  maxTokens              8192
  contextWindowTokens    200000
  temperature            0.1
  fallbackModels         []
  maxToolIterations      200
  maxConcurrentSubagents 4
  maxToolResultChars     16000
  providerRetryMode      standard | persistent
  toolHintMaxLength      40        (20..500)
  reasoningEffort        null | low|medium|high|xhigh|max|adaptive|none
  timezone               "UTC"     (IANA)
  timezoneMode           auto | manual
  botName                "nanobot"
  botIcon                "🐈"
  unifiedSession         false
  disabledSkills         []
  idleCompactAfterMinutes  15
  idleCompactCheckIntervalSeconds 60
  dream { enabled=true, intervalH=2, cron=null, modelOverride=null }

channels
  sendProgress=true, sendToolHints=true, showReasoning=true,
  showCompactionNotices=false, sendMaxRetries=3   (0..10)
  + per-channel extra keys (telegram, discord, slack, email, feishu,
    dingtalk, whatsapp, qq, mochat, websocket)

transcription
  enabled=true, provider=null, model=null, language=null (^[a-z]{2,3}$),
  maxDurationSec=120 (1..600), maxUploadMb=25 (1..100)

providers.<name>            45 named + arbitrary custom
  apiKey, apiBase, apiType (auto|chat_completions|responses — openai only),
  extraHeaders, extraBody, extraQuery, proxy,
  thinkingStyle (null|thinking_type|enable_thinking|reasoning_split)
  bedrock adds: region, profile

api
  host="127.0.0.1", port=8900, timeout=120.0, apiKey=""
  validator: host in {0.0.0.0, ::} requires non-empty apiKey

gateway
  host="127.0.0.1", port=18790,
  restartMode (auto|exec|spawn|exit),
  heartbeat { enabled=true, intervalS=1800 }

tools
  web{...}, exec{...}, file{...}, cliApps, my, imageGeneration
  maxSessionMessagesPerMinute = 6
  restrictToWorkspace = false
  webuiAllowLocalServiceAccess = true
  webuiAllowRemotePackageInstall = false
  mcpServers: map<string, {
      type (null|stdio|sse|streamableHttp — auto-detected),
      auth (null|oauth), command="", args=[], env={}, cwd="",
      url="", headers={}, toolTimeout=30,
      enabledTools=["*"]          // raw or mcp_<server>_<tool>
  }>
  ssrfWhitelist = []             // CIDR ranges

modelPresets.<name>
  model, provider="auto", maxTokens=8192,
  contextWindowTokens=200000, temperature=0.1, reasoningEffort=null
```

Validation rules to port exactly: `default` preset name reserved; `modelPreset`/Dream preset/fallback preset refs must exist; `apiType` only valid on `providers.openai`; custom provider names may not collide with built-ins; `timezone` must be a valid IANA zone; `timezoneMode` defaults to `manual` when `timezone` is present in the file, else `auto`.

**Paths:** config `~/.nanobot/config.json` · workspace `~/.nanobot/workspace/` · sessions `<config-dir>/sessions/<workspace-id>/*.jsonl` · memory `<workspace>/memory/` · cron `<workspace>/cron/jobs.json` · plus `webui/`, `media/`, `logs/`. Per-instance data dir is the config file's parent.

---

## 8. Trait contracts

### 8.1 Tool — port Python's `tools/base.py`

```rust
#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn parameters(&self) -> serde_json::Value;      // JSON Schema, object type

    async fn execute(&self, ctx: &ToolCtx, params: &Map<String, Value>)
        -> Result<ToolResult, ToolError>;

    fn read_only(&self) -> bool { false }
    fn exclusive(&self) -> bool { false }
    fn concurrency_safe(&self) -> bool { self.read_only() && !self.exclusive() }
    fn config_key(&self) -> &str { "" }
    fn runtime_context_provider(&self) -> Option<&dyn RuntimeContextProvider> { None }

    fn to_schema(&self) -> Value { /* OpenAI function schema */ }
    fn validate_params(&self, params: &Map<String, Value>) -> Vec<String> {
        validate_json_schema_value(params, &self.parameters(), "")
    }
    fn cast_params(&self, params: &Map<String, Value>) -> Map<String, Value> { /* … */ }
}

pub struct ToolResult { pub content: String, pub is_error: bool }
```

`validate_json_schema_value` and `cast_params` ported line-for-line from Python, covering: type unions, `nullable`, `enum`, `minimum`/`maximum`, `minLength`/`maxLength`, `minItems`/`maxItems`, `required`, `additionalProperties` (bool and schema), `items`, `finite` float check, and the `_cast_value` rules (numeric strings→int/float, `"true"/"1"/"yes"`→bool, recursive object/array casts).

Registry behaviors: stable ordering (builtins sorted, then `mcp_*` sorted); name suggestions via alphanumeric-normalized match; `{"arguments": …}` unwrapping when the tool has no `arguments` property; JSON-string param coercion; error suffix `"\n\n[Analyze the error above and try a different approach.]"`.

### 8.2 Channel — port Python's `channels/base.py`

```rust
#[async_trait]
pub trait Channel: Send + Sync {
    fn name(&self) -> &'static str;
    fn display_name(&self) -> &'static str;

    async fn start(&self) -> Result<()>;
    async fn stop(&self) -> Result<()>;
    async fn send(&self, msg: &OutboundMessage) -> Result<()>;

    async fn send_delta(&self, chat_id: &str, delta: &str,
        meta: &Meta, stream_id: Option<&str>, stream_end: bool,
        resuming: bool, merge_next: bool) -> Result<()> { Ok(()) }

    async fn send_reasoning_delta(&self, …) -> Result<()> { Ok(()) }
    async fn send_reasoning_end(&self, …) -> Result<()> { Ok(()) }
    async fn send_file_edit_events(&self, …) -> Result<()> { Ok(()) }

    fn supports_streaming(&self) -> bool;
    fn is_allowed(&self, sender_id: &str) -> bool;
    fn should_retry_send_error(&self, err: &ChannelError) -> bool { true }
    fn start_error_message(&self, err: &ChannelError) -> Option<String> { None }
    fn progress_transport_defaults(&self) -> Option<(bool, bool)> { None }
    fn default_config() -> Value where Self: Sized;
}
```

Pairing flow in the manager: unauthorized DM → generate code → reply with it; unauthorized non-DM → log and drop. Transient pairing-store I/O failure drops the message rather than crashing the handler.

### 8.3 Provider

```rust
#[async_trait]
pub trait Provider: Send + Sync {
    fn id(&self) -> &str;
    async fn complete(&self, req: CompletionRequest, sink: &mut dyn EventSink)
        -> Result<Completion, ProviderError>;
}
```

`EventSink` receives `TextDelta`, `ReasoningDelta`, `ReasoningEnd`, `ToolCall`, `Usage`, `Done`. Implementations: `OpenAiCompatProvider` (covers ~40), `AnthropicProvider`, `OpenAiResponsesProvider`, `AzureOpenAiProvider`, `BedrockProvider`, `FallbackProvider`.

---

## 9. Implementation phases (channels moved early)

### Phase A — Foundation *(types, config, bus)*
Deliver `nanobot status` byte-comparable with Python.
Tasks: `nanobot-types`; config schema with dual-case serde + env overrides + `${VAR}` refs; 45 `ProviderSpec` entries; 6-stage `_match_provider` with full unit tests; model presets + validation; path helpers; `MessageBus` with inbound/outbound/runtime events; session keys (`<channel>:<chat_id>`, unified, override); `notify` watcher.
**Acceptance:** config round-trips camelCase; `nanobot status` output matches Python's; provider precedence unit-tested against Python's documented cases.

### Phase B — Providers
Tasks: `Provider` trait + `EventSink`; `OpenAiCompatProvider`; `AnthropicProvider` (thinking, cache_control, tool_use, count_tokens); `OpenAiResponsesProvider` (HTTP/SSE first, WebSocket + replay + compaction later); `AzureOpenAiProvider`; `FallbackProvider` + retry modes; `thinkingStyle` injection; local providers; `TranscriptionProvider`; `ImageGenProvider`; OAuth providers (`openai_codex`, `xai_grok`, `github_copilot`).
**Acceptance:** request bodies byte-match Python for Anthropic + OpenAI-compat against captured fixtures; streaming and reasoning deltas correct.

### Phase C — Tools + agent loop *(kernel)*
Tasks: `Tool` trait + full schema cast/validate; `ToolRegistry` with all behaviors above; filesystem tools; `apply_patch`; `exec` + sandbox + `portable-pty` sessions; `web_search` (Brave/Perplexity/Grok/keyless DDG) + `web_fetch` (readability) + `http_request`; `rg`; `message`; session tools; cron tool; image gen tool; `self` tool; `cli_apps`; `long_task`/`runtime_control`; file-edit activity hook; `AgentRunner`; `AgentLoop`; `ContextBuilder` + governance; auto-compaction; agent-owned vs project workspace split.
**Acceptance:** `nanobot agent -m "Hello!"` works. Multi-tool turns, parallel safe-tool execution, and compaction match Python. **← Milestone 1**

### Phase D — Channels *(moved up — headless priority)*
Tasks: `nanobot-channels-core` (trait, manager, lifecycle, retry, backoff, pairing store, validation, manifest, `default_config` injection); **Telegram** (long polling, media download, voice transcription, inline queries); **Discord** (Gateway + REST, typing, reply context); **Slack** (Socket Mode, group policy, dm policy); **Email** (IMAP + SMTP, consent gate); **Mochat** (Claw IM HTTP watch/polling, mention delay); then feature-gated **Feishu**, **DingTalk**, **QQ**, **WhatsApp** (node sidecar); `websocket` transport; pairing CLI; `channels status`/`login`.
**Acceptance:** headless `nanobot gateway` on a clean machine reaches Telegram; pairing flow works end to end; streaming replies and reasoning render; a disabled channel never starts. **← Milestone 2 (user's goal)**

### Phase E — Gateway + API + security + ops
Tasks: `nanobot-gateway` composition root; background mode with PID/lockfile; shared-instance attach; health `:18790`; `restartMode` auto/exec/spawn/exit; `nanobot-api` (`/health`, `/v1/models`, `/v1/chat/completions`, SSE, `session_id`, base64 + multipart uploads 10 MB, synthetic `api` channel, Bearer auth, non-loopback guard); workspace access policy; SSRF guard + CIDR allowlist; rate limits; rotating logs; document readers; `doctor`/`doctor --fix`; `update`; **NSSM Windows service** (`src/service/windows.rs` port: `install`/`remove`/`start`/`stop`/`restart`/`status`, `--system`, `--use-current-user`, `--name` persisted to `service.name`); systemd unit; LaunchAgent; Docker + compose; multi-instance.
**Acceptance:** OpenAI SDK talks to `nanobot serve`; gateway runs as a Windows service and answers Telegram after service start; `0.0.0.0` bind without a key refuses to start.

### Phase F — Sessions + memory + Dream
Tasks: Session JSONL + replay; summary checkpoints; idle auto-compact; `/new` archiving; interrupted-work recovery; branching; temporary chats; unified session; `MEMORY.md`; `memory/history.jsonl` + cursor; Dream scheduler + manual `/dream` + incomplete-run detection (cursor must not advance on failure); `git2` memory versioning with `/dream-log` and `/dream-restore`; Dream prompts; history compaction + session pruning; `/goal` with permission gating; token accounting + cache reuse.
**Acceptance:** session survives restart; Dream commits memory and `/dream-restore` reverts it; idle compaction fires.

### Phase G — MCP + skills + plugins
Tasks: `nanobot-mcp` on `rmcp` — stdio (incl. Windows command normalization), SSE, streamable HTTP, OAuth; resources + prompts wrapped as read-only tools; `enabledTools` allowlist; name sanitization; per-server timeout; lazy connect + graceful shutdown; stdio-pollution diagnostic; **failed server must not abort startup**; skills discovery + progressive disclosure + `$invocation` + `disabledSkills`; 11 built-in skills; Agent Plugin packages; CLI Apps; Apps catalog.
**Acceptance:** GitHub MCP + filesystem MCP + everything MCP simultaneously; tool-hop across servers in one turn; killing one MCP server does not stop the agent.

### Phase H — Automation
Tasks: schedules (`cron`/`every`/`once`) + IANA tz; `CronService` add/list/remove/enable/run + persistence; session binding; at-least-once retry with busy-skip; local triggers + `nanobot trigger` CLI + stdin; heartbeat + evaluator gate + `/evaluator-prompt`; system job registration at gateway start; Tasks/Calendar data for the API.
**Acceptance:** a cron job fires and delivers into Telegram; a CLI trigger reaches the bound chat.

### Phase I — Slash commands + clients
Tasks: 3-tier `CommandRouter` (priority/exact/longest-prefix) with all 19 commands and 5 lifecycle modes; `/cmd@bot` normalization; fuzzy suggestions; invalid-command rejection; `!` user shell (trusted local client only); `@` mentions; `$` completion; `nanobot-tui` (sessions switch, diff, context, send semantics, `/detach`); WebUI frontend (topics, temporary chats, 4-conversation groups + panes, reasoning/tool-call/file-edit inspection, inline diff, context indicator, Settings, Apps, Skills, Tasks, Calendar, LAN gating) with `rust-embed`.
**Acceptance:** every command in §3.2 behaves per its lifecycle; TUI and WebUI share the gateway's conversations.

### Phase K — Migration from Python nanobot

Users who already run Python nanobot must be able to move to the Rust build
without losing their history, memory, or setup. This is an adoption requirement,
not a convenience: the existing user base is the reason a migration path has to
work before anyone can rely on this port.

Command shape:

```
nanobot migrate python [--from <dir>] [--dry-run] [--merge | --replace]
```

`--from` defaults to `~/.nanobot`. `--dry-run` reports what would be copied
without writing. `--merge` keeps existing Rust-side files and adds only what is
missing; `--replace` overwrites (with a timestamped backup either way).

What must migrate:

| Source (Python) | Destination (Rust) | Notes |
|---|---|---|
| `~/.nanobot/config.json` | `~/.nanobot/config.json` | Read as-is; both cases accepted. Provider keys carried over. Secrets **not** logged. |
| `<data-dir>/sessions/**/*.jsonl` | same | Format is read-compatible by construction; verify with a fixture test |
| `<workspace>/memory/MEMORY.md` | same | Plain file |
| `<workspace>/memory/history.jsonl` | same | Dream cursor must be reset: a cursor pointing into a different history would silently skip consolidation |
| `<workspace>/memory/*.md` | same | Dream snapshot files, if any |
| `<workspace>/SOUL.md`, `USER.md`, `AGENTS.md`, `HEARTBEAT.md` | same | Bootstrap identity |
| `<workspace>/skills/**` | same | User skills |
| `<workspace>/plugins/**` | same | Agent Plugin packages |
| `<workspace>/cron/jobs.json` | same | Schedule store |
| `<data-dir>/pairing/**` | same | Approved-pairing store, so the agent does not re-pair everyone |
| `<data-dir>/media/**`, `logs/**` | skipped | Regenerable |

What deliberately does **not** migrate:

- Python bytecode caches and `__pycache__`.
- The WebUI build output (`nanobot/web/dist`) — rebuilt by our own pipeline.
- OAuth token blobs. These are re-created by `nanobot provider login`; copying
  another runtime's token files is a security risk and format is unverified.
- Anything the user has not explicitly asked for. No network calls, no scanning
  outside `--from`.

Requirements:

- **Idempotent.** Running twice must not duplicate sessions or corrupt JSONL.
- **Bounded memory.** Sessions stream file-to-file in chunks; importing a
  2 GB history must not hold it in RAM. This is the §2.1 budget applied to a
  subsystem that is entirely file I/O.
- **Dry run by default in reporting.** The command prints a per-category count
  and what it skipped before writing anything.
- **Backup before overwrite**, regardless of merge/replace.
- Exit non-zero if any category failed, naming the category.

**Acceptance:** a fixture directory laid out exactly as Python nanobot writes it
migrates cleanly, twice in a row with no duplication; `--dry-run` writes nothing;
a multi-gigabyte session history migrates within the RSS budget from §2.1.
Tasks: `onboard` wizard; `plugins list/enable/disable`; `provider` OAuth CLI; `remote` pairing; `sessions restore-workspace`; `status`; shell completions; Windows console UTF-8; `setproctitle`; CI (fmt/clippy/nextest, 3-OS matrix); docs (architecture, configuration, channels, deployment, SDK, plugins); release workflow.
**Acceptance:** `nanobot onboard` → `nanobot agent -m "Hello!"` → `nanobot gateway` works on a fresh machine; CI green on Windows/Linux/macOS.

---

## 10. Security model

| Boundary | Mechanism |
|---|---|
| Workspace scope | Restricted vs Full Access modes; explicit per-capability read-only grants for built-in/agent skills and the exact agent history file. The agent workspace is **not** a blanket allowed root. |
| Path traversal | Canonicalize + prefix-check every tool path against its granted roots; reject symlink escapes. |
| SSRF | Resolve DNS, block private/loopback/link-local/metadata ranges, re-check after redirect; CIDR allowlist escape hatch. |
| Shell sandbox | Allowlisted binaries, timeout, output cap, cwd pinned to the project workspace. |
| Channel auth | Pairing codes, exact `allowFrom`, group policies, `authorization_id` for room-scoped auth. |
| HTTP API auth | Bearer when `apiKey` set; **non-loopback bind without a key is a hard startup failure**; `/health` stays open. |
| Rate limits | `maxSessionMessagesPerMinute`, per-channel `sendMaxRetries`. |
| Secrets | `apiKey` never logged; redaction on config dumps; redaction in error paths. |
| Startup integrity | Rust has no `.pth` analogue. Document a `cargo deny`/`cargo audit` policy and minimal build scripts instead. |

---

## 11. Verification strategy

| Level | Approach |
|---|---|
| Unit | `validate_json_schema_value` + `cast_params` golden tests ported from Python's behavior; `_match_provider` precedence table; cron expression + tz; session key derivation; config alias round-trip. |
| Contract | Request/response fixtures captured from Python for Anthropic, OpenAI-compat, Responses, and each of the 10 channels. |
| Integration | `wiremock` provider; fake MCP server over stdio + streamable HTTP; `insta` snapshots of context assembly and compaction. |
| E2E | `nanobot agent -m` against a real provider; headless gateway → Telegram; cron → Telegram; service install → Telegram. |
| CI | `fmt`, `clippy -D warnings`, `nextest` on Windows/Linux/macOS; coverage gate ≥75% to match upstream. |

---

## 12. Risk register

| Risk | Severity | Mitigation |
|---|---|---|
| **RSS budget exceeded by a subsystem** | **High** | Budgets in §2.1 are phase acceptance criteria. Measure after each phase; fix before proceeding. Watch for: unbounded session maps, per-request `reqwest::Client`, eagerly loaded MCP connections, cached parsed documents, and default-build linking of all channels. |
| Feishu `lark-websocket-protobuf` unmaintained | High | Vendor open-vibe's patch via `[patch.crates-io]`; WebSocket receive behind a feature; REST send always available. |
| `botrs` / `dingtalk-stream-sdk-rust` thin and young | High | Own crates, feature-gated, treated as replaceable. |
| Schema cast/validate fidelity | High | Load-bearing for every tool call. Port line-for-line; golden tests; compare against Python directly. |
| OpenAI Responses API complexity (65 KB upstream) | Medium | Ship chat_completions + Anthropic first. Responses is additive; WebSocket/replay/compaction last. |
| WhatsApp needs Node 18+ | Medium | Optional documented sidecar, not a build dep. Degrades gracefully. |
| Bedrock SigV4 | Medium | Last in Phase B. `aws-sdk-rust` if weight is acceptable, else hand-rolled signing. |
| 10 phases is a lot | Medium | Each phase ends runnable; Milestones 1 and 2 are the gates. Stopping early is safe. |
| Channel API drift (Discord/Feishu/WhatsApp) | Medium | Own crates isolate breakage; contract fixtures catch drift. |
| Python `loop.py` temptation | Medium | Documented non-goal in §6.4. Re-derive from responsibilities. |
| Disk format drift from Python | Low | Session/memory/cron formats are read-compatible by construction; test against Python-written fixtures. |

---

## 13. Out of scope

- Native TUI wheel distribution + signed/checksummed release archives — Rust ships one binary; the problem disappears.
- Bun frontend toolchain (only if the optional WebUI is built).
- Python SDK — `nanobot-sdk` is the Rust equivalent.
- Remaining upstream channels: `weixin`, `wecom`, `msteams`, `matrix`, `mattermost`, `signal`, `linear`, `napcat`, NapCat, QQ group chat. The framework supports adding them; each is one crate later.
- `litellm-rs`, `readability-lxml`, `ddgs`, `dulwich`, `loguru`, `pexpect` — all replaced by stronger Rust equivalents.

---

## 14. Milestones

| # | Milestone | Gate |
|---|---|---|
| 1 | `nanobot agent -m "Hello!"` | Phase C |
| 2 | **Headless gateway reaching Telegram** | Phase D |
| 3 | OpenAI-compatible API + Windows service | Phase E |
| 4 | MCP + cron + Dream | Phases F–H |
| 5 | Full command surface + TUI + WebUI | Phases I–J |

---

## 15. Open questions

1. **Feishu vendored patch** — accept a vendored dependency patch, or drop Feishu WebSocket receive and keep REST-only send?
2. **WhatsApp** — ship the Node sidecar, or defer the channel?
3. **Document readers** — pure-Rust (`pdf-extract`/`calamine`) or shell out to a bundled tool? Pure Rust loses some fidelity on complex DOCX/PPTX.
4. **WebUI** — build the frontend in Phase I, or serve a minimal read-only view and keep the full UI out of scope?
5. **OAuth providers** — needed for a first release, or defer `openai_codex`/`xai_grok`/`github_copilot` to a later phase?

---

## 16. Attribution

This project is an independent Rust reimplementation. It is not affiliated with or endorsed by HKUDS or the open-vibe project.

- **HKUDS/nanobot** — Copyright (c) 2025-present Xubin Ren and the nanobot contributors. MIT License. Behavioral reference for all contracts, config, and command semantics.
- **open-vibe/nanobot-rs** — MIT License. Source for the 9 channel implementations and the NSSM Windows service wrapper.