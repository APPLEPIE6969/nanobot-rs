# Changelog

Newest first, dated `DD-MM-YYYY`. `GAPS.md` says what is still missing;
`TRAPS.md` says why the obvious fix was wrong.

Format: what changed, and what it means. Not a restatement of the diff.

Some entries mention `PLAN.md` and `STATUS.md`. Those are working documents, kept
out of this repository, so the references are historical rather than clickable.
The claims they record are what actually happened, so they have been left as
written rather than rewritten to hide the fact that the documents are not here.

The earlier entries read `???????`, and a few carried a commit hash or a tag
where the date belonged. Those are dates now, recovered from `git log` rather
than guessed at.

---

## 13-12-2026 - Skills: teach the agent something without changing the code

A new `nanobot-skills` crate discovers skills from the workspace's `skills`
directory. A skill is a `SKILL.md` — YAML frontmatter for the name and
description, markdown below for the instruction — and it is the extension
mechanism that needs no code change: a user drops a directory into their
workspace and the agent can use it.

**The discovery is progressive.** The prompt carries each skill's name,
description and path — *not* its body. The agent reads the body with the `skill`
tool when it decides the skill applies. A workspace with fifty skills does not
put fifty skill bodies into every request.

**A message can name a skill directly**, with `$skill-name`, and the skill's
instructions are loaded into that turn. The user asked for that skill by name,
so making the model go and find it would be a needless round trip.

The frontmatter is parsed with a YAML parser rather than a hand-rolled reader.
It is an on-disk format, and a skill author who writes a nested map should get
what they wrote.

Verified live: a skill whose description said only "the house style for
greetings", and whose body said to reply "KANGAROO", changed the answer to
exactly that — and the transcript shows the model finding the skill, reading it
with the tool, and using it.

fmt, clippy -D warnings, build clean; 1102 tests pass.

## 13-12-2026 - Scheduled jobs: the agent can schedule things

A new `nanobot-cron` crate holds the job store, the schedules and the
runner. The on-disk format is upstream's `jobs.json`, field for field, so a
store written by either implementation is readable by the other.

Three kinds of schedule: `at` (once), `every` (an interval), and `cron` (an
expression, in a named timezone). The cron expressions are implemented here
rather than taken from a crate — the obvious one changed its API and its time
library between versions, and a public release should not pull a second time
library in beside the one it already uses. The day-of-month and day-of-week
fields follow Vixie cron's rule, which is what `croniter` — and upstream —
does.

**The agent schedules jobs through a tool**, the way upstream does: "remind me
every morning at nine" becomes a job. The tool takes `action` (`add`, `list`,
`remove`) and the schedule to use.

**A job is bound to the chat that created it**, so the reply lands where the
request came from. The registry is shared by every session, so the binding
comes from the turn — carried in a task-local, because two sessions running at
once must not see each other's context.

**A job added while the runner is idle is noticed at once.** The runner polls
at most once a minute, so without a notification a new job waited for the next
poll — up to a minute late. The service now wakes the runner when the jobs
change.

Verified live, through the API:

```
the agent scheduled a job        -> a job in jobs.json, bound to the session
the job fired                    -> the turn ran and the reply was delivered
the run record                   -> status=ok, with the duration
```

The failure mode is worth naming: a run whose reply has nowhere to go is
recorded as an *error*, not as a success. A job that appears to have worked
while its output was dropped is worse than one that visibly failed.

fmt, clippy -D warnings, build clean; 1074 tests pass.

## 13-12-2026 - `nanobot onboard`: a fresh machine works

`nanobot onboard` writes the config, creates the workspace, and says what is
still missing. `nanobot onboard --wizard` asks which provider and model to use.

**It never handles a key.** The config gets `${NVIDIA_API_KEY}` — a reference —
and the key stays in the environment. A setup routine that writes a credential
to a file the user did not ask for is a setup routine that will eventually put
one in a repository. If the key is not set, onboarding names the variable
instead of asking for the value.

**It is not interactive by default.** Upstream's wizard is a full-screen TUI
with menus and arrow keys; this is a headless-first port, and a setup routine
that needs a terminal full of widgets cannot run in a service installer or a CI
job. The non-interactive path reads the environment and infers both the
provider and the model.

**It merges rather than overwrites.** A config the user already set up may
hold a literal key or a provider this command has never heard of, and a full
rewrite would take both away. The merge is recursive, so setting one provider
does not delete the others — and a provider that already has a key keeps it
rather than being given a reference to a variable that may not be set.

The registry gained two tables: the environment variable each provider's key
is expected in, and the model to use when the user has not chosen one. A test
asserts that every provider with an environment variable also has a default
model — it caught two that did not.

One of the new tests read the environment to decide how many steps were left to
do, and passed locally — where the key is set from `.env` — and failed on CI,
where it is not. The function now takes the answer as an argument.

Verified, on a scratch directory with a brand-new config:

```
nanobot onboard --config <new>   -> a config, a workspace, the provider and model
nanobot agent -m "..."            -> ONBOARD-OK
nanobot gateway                   -> starts, with the scratch instance's sessions
```

fmt, clippy -D warnings, build clean; 1008 tests pass.

## 13-12-2026 - Fix two failures the CI matrix found

**Two completion ids in a row were the same on macOS.** The id was built from
the clock and the process id, and two calls in the same clock tick produced the
same value — macOS's clock is coarse enough for a test that asks for two ids
in a row to hit the same tick. It is a random UUID now, which is unique by
construction.

**The fake HTTP server did not read the request body.** The Tavily provider
POSTs a JSON query, so those bytes were still in the socket when the server
wrote its response and closed — and reqwest reported "error decoding response
body". The failure looked like a client bug and was a server bug: a server that
answers without consuming the request closes the connection under the client's
feet, and the client blames its own decoder.

It only showed on Windows, where the request body was large enough to arrive
after the headers had been read, and only for the POSTing provider, because
the GETting ones had no body to leave behind.

fmt, clippy -D warnings, build clean; 997 tests pass.

## 13-12-2026 - Test the search providers too, and let the endpoint be moved

`tools.web.search.baseUrl` now overrides the endpoint for every provider, not
just SearXNG. That is useful on its own — a compatible gateway, a proxy — and
it is what makes the providers testable: Brave, Tavily, Wikipedia and SearXNG
now run against a local HTTP server and their responses are parsed and
formatted.

The web tools' coverage went from 28% to over 60%, and the remaining gap is
the DuckDuckGo scrape, which needs the real service.

fmt, clippy -D warnings, build clean; 997 tests pass.

## 13-12-2026 - Test the web tools against a real socket, and fix the peer check

The web tools were the one part of the new code with almost no coverage —
28% — because every path in them needs a network. They now run against a
local HTTP server: the page is fetched and reduced to text, a plain-text
response comes back as it is, a redirect is followed, a missing page is
reported, the output is truncated at the requested length, and the failures
say what they are.

**The peer-address check did not have the loopback exemption the first check
had.** A target permitted because it was loopback was refused *after* the
connection, with a message naming an address the caller never asked for:

> Blocked: 127.0.0.1 connects to private/internal address 127.0.0.1

The finding came from a test reaching a fake server on loopback, which is
what loopback is for. When one check is layered on another, the layers have to
agree about what is allowed — a second line of defence that disagrees with the
first is a different policy, applied at a moment the caller cannot see.

fmt, clippy -D warnings, build clean; 993 tests pass.

## 14-12-2026 - An interactive conversation on the terminal

`nanobot` with no subcommand now starts a conversation instead of printing a
usage message. So does `nanobot agent` with no `--message`.

The agent loop is built **once** and reused, so the conversation carries
across turns: the second question sees the first one's answer. A loop rebuilt
per turn would be a series of unrelated questions. The session key is fixed,
so the conversation survives the process — the next `nanobot` picks up where
this one stopped.

A failed turn is reported and the loop continues: the user is still there,
and the next question might be the one that works.

Verified live:

```
> Remember this number: 4815162342. Reply with exactly: OK.
  OK
> What number did I tell you to remember? Reply with just the number.
  4815162342
```

fmt, clippy -D warnings, build clean; 1212 tests pass.

## 14-12-2026 - The web interface: a browser window on the agent

A single page, served by the API server, that talks to the same agent loop
every other door does. It is deliberately small: one HTML file with no build
step, no framework and no assets to keep in sync, and it is embedded in the
binary — a web interface that reads a file from disk is one that is missing
after an upgrade.

What it does:

- Lists the conversations on disk, so a conversation from a previous run is
  still there.
- Shows one conversation's messages.
- Sends a message and streams the reply.

`http://127.0.0.1:8900/` when the API is running.

Verified live:

```
GET  /                        -> 200, the page
GET  /v1/webui/sessions       -> the conversations
POST /v1/webui/chat           -> "data: {type: delta, text: WEB}" ...
GET  /v1/webui/session?key=.. -> the conversation, with the reply in it
```

**Not done:** everything upstream's WebUI does. There are no topics, no pane
layouts, no per-turn workspace switching, no apps catalogue, no inline diffs.
This is the floor rather than the ceiling, and `GAPS.md` says so.

fmt, clippy -D warnings, build clean; 1212 tests pass.

## 14-12-2026 - Voice messages: a voice note is a file the model cannot read

The Telegram channel now transcribes a voice note before the agent sees it.
The transcript replaces the note's text, so the agent reasons about what was
said rather than about a file id.

The API is the OpenAI-compatible `/audio/transcriptions` endpoint, because
that is what the provider ecosystem speaks: OpenAI, Groq and the rest expose
the same shape with a different base URL and a different model name. The
service is optional — without one, a voice message still arrives, carrying a
note that it could not be transcribed, because dropping it would look like the
bot ignored the user.

A voice note, an audio file and an audio document are all audio; they differ
in where the file id lives and what it is called, and the format is carried
through so the service decodes it correctly. The download is bounded by
`transcription.maxUploadMb`.

Verified:

```
a voice message carries the audio to transcribe      -> the file id and the format
the transcript reaches the agent                     -> "[voice message]\nPLATYPUS"
a voice message that cannot be transcribed arrives  -> "could not be transcribed"
the transcriber posts the file and reads the text   -> against a local server
```

**Not verified:** against a live transcription service. No credential with an
audio endpoint is configured here — NVIDIA's catalogue has no
`/audio/transcriptions`, and the OpenRouter account has no credits — so the
request is exercised against a local server that speaks the same API.

fmt, clippy -D warnings, build clean; 1212 tests pass.

## 14-12-2026 - The background gateway: `--background`, `stop`, `restart`
The gateway can now run as a detached process, and be stopped and restarted
without finding its pid.

**The state file records more than a pid.** A pid on its own is not an
identity: the operating system reuses pids, and a gateway that was stopped an
hour ago may have had its pid handed to something else. The state file
records the pid, the executable and the process's *start time*, and a process
is only stopped when all of it still agrees.

**Stopping is a request, then a kill.** The gateway drains in-flight turns
when it is asked to stop, and a reply that is half-sent is worse than a slow
stop. The kill is the fallback, not the first move.

**The start lock is a file, not a mutex.** Two `nanobot gateway --background`
commands must not race to start two gateways, and the second would fight the
first for the Telegram poll offset. The lock is created with `create_new`,
which is atomic on every platform, and it records the pid that holds it — so
a lock left behind by a crashed start is reclaimed rather than blocking the
gateway forever.

Verified live:

```
nanobot gateway --background   -> "started in the background (pid 32108)"
nanobot gateway --background   -> "the gateway is already running (pid 32108)"
nanobot stop                   -> "The gateway is stopped."
nanobot stop                   -> "The gateway is not running."
nanobot restart                -> "restarted in the background (pid 34260)"
```

fmt, clippy -D warnings, build clean; 1202 tests pass.

The Unix branch of the stop path did not compile — Rust 2024 requires an
`extern` block to be `unsafe`, and the branch is not compiled on Windows. It
was caught by the Linux CI runner, and the fix is in `TRAPS.md`.

## 13-12-2026 - The shell tool, and the environment it does not get

A new `exec` tool: the agent can run a shell command. Three decisions shape it.

**The command's environment is minimal.** The provider's credentials are in
this process's environment, and a shell that can read `NVIDIA_API_KEY` is a
shell that can spend the user's money. The child gets `PATH`, the home
directory, the temporary directory, and whatever `tools.exec.allowedEnvKeys`
names — and nothing else.

**The working directory is the workspace.** A command that runs in an
arbitrary directory is a command that can touch anything. An explicit working
directory is accepted only inside the workspace (or an allowed root) when
`tools.restrictToWorkspace` is on.

**The output is bounded and the timeout is hard.** A command that prints
forever, or never exits, must not hold the turn. The process is killed on
timeout, and the output cap is applied to what the model sees.

The deny list is upstream's, plus the rules that protect this port's own state
files: a command that writes to `history.jsonl` or `.dream_cursor` corrupts
the consolidation cursor, and the symptom is a memory that silently stops
updating.

Verified live, through the API:

```
exec: echo HELLO-FROM-SHELL            -> "HELLO-FROM-SHELL"
exec: read $NVIDIA_API_KEY             -> "NO-KEY-VISIBLE"
exec: rm -rf ./nothing                -> "that command is on the deny list and was not run"
```

fmt, clippy -D warnings, build clean; 1197 tests pass.

## 13-12-2026 - Slack: Socket Mode, and the envelope that must be answered

A new `nanobot-channel-slack` crate. Slack's Socket Mode is a WebSocket that
delivers events, and it has one rule that catches everyone: **every envelope
must be acknowledged**, by echoing its `envelope_id` back. An unacknowledged
envelope is retried, and the bot ends up answering the same message three
times.

Slack also needs *two* tokens: a bot token (`xoxb-…`) for the Web API, and an
app token (`xapp-…`) to open the socket. The socket URL is short-lived, so the
connection is reopened rather than reused.

The group policy follows upstream: `open` answers everything, `mention`
answers only when the bot is mentioned, `allowlist` answers only in the listed
channels. The direct-message policy is separate, and an **empty** allow-list
there means nobody — the same rule as everywhere else in this port. A
pairing code is only sent in a direct message: a code in a group channel would
announce the bot to the whole room.

Ported from `open-vibe/nanobot-rs`, credited in `NOTICE.md`, and adapted to
this port's bus, pairing store and shutdown handling.

Verified live, with deliberately wrong tokens:

```
  telegram: connected as @nanobot_rust_bot
  slack: not started (slack transport error: the slack bot token was refused)
```

The channel fails loudly and the gateway keeps running. Idle RSS with three
channels configured: **14.0 MB** (budget: under 40 MB).

**Not verified:** against a live Slack workspace. No tokens are configured
here, so the socket handshake and the message round trip have not been
exercised against the real service.

fmt, clippy -D warnings, build clean; 1184 tests pass.

## 13-12-2026 - Discord, and a bug a second channel exposed

A new `nanobot-channel-discord` crate. Discord is two protocols: a Gateway
WebSocket that delivers events, and a REST API that sends messages. The
Gateway is the awkward half — it needs an identify, a heartbeat, and a
reconnect loop — and getting it wrong looks like a channel that silently
never receives anything.

Ported from `open-vibe/nanobot-rs`, credited in `NOTICE.md`, and adapted to
this port's bus, pairing store and shutdown handling. The allow-list follows
the same rule as Telegram: **an empty list allows nobody**, and a paired
sender is allowed.

**A second channel exposed a bug in the first.** The outbound bus is a
broadcast: every channel sees every reply. The Telegram channel sent anything
it received, so a reply meant for Discord would have been posted to Telegram,
in Discord's chat id. It was invisible while there was one channel, and it
would have been a cross-channel leak the moment there were two. Both channels
now filter on the target channel, and there is a test for it.

Verified live, with a deliberately wrong token:

```
  telegram: connected as @nanobot_rust_bot
  discord: not started (discord transport error: the discord token was refused)
```

The channel fails loudly and the gateway keeps running. Idle RSS with both
channels configured: **14.1 MB** (budget: under 40 MB).

**Not verified:** against a live Discord server. No bot token is configured
here, so the Gateway handshake and the message round trip have not been
exercised against the real service.

fmt, clippy -D warnings, build clean; 1179 tests pass.

## 13-12-2026 - Subagents: the agent can hand a task to a nested agent

A new `nanobot-subagent` crate. The agent gets a `spawn` tool: it hands over
a task, the subagent works on it with its own tools, and the answer comes
back.

Two modes, and the difference matters:

- **Background** (`wait` is false, the default). The agent gets an
  acknowledgement immediately and the result is delivered to the chat when the
  task finishes.
- **Inline** (`wait` is true). The agent waits, and the result comes back as
  the tool's output — for a consultation the current turn depends on.

**There is a capacity limit.** Without one, a model that keeps spawning
subagents would open an unbounded number of concurrent provider calls in a
process held to an RSS budget, and the bill would arrive later. A spawn
beyond the limit waits rather than failing.

**A subagent cannot spawn a subagent.** Upstream loads the subagent's tools
with a scope that excludes the spawn tool; here the rule is enforced where the
tool actually is, with a task-local flag set while a subagent runs. The
alternative — recursion bounded only by a depth limit — is a way to spend the
user's money quietly.

Verified live, through the API:

```
the agent spawns a subagent with wait=true   -> the subagent answered "SUB-OK"
the transcript shows the tool call and its result
```

fmt, clippy -D warnings, build clean; 1174 tests pass.

## 13-12-2026 - MCP: the agent can drive other people's tools

A new `nanobot-mcp` crate speaks the Model Context Protocol, so the agent can
use tools it does not have built in. Each server's tools become tools the
model may call, named `mcp_<server>_<tool>`.

**The transport is rmcp's, not ours.** MCP is a moving protocol — a new spec
revision every few months — and a hand-rolled client is a permanent source of
protocol bugs. The official Rust SDK does the talking, at version 3.13 rather
than the 3.5 the plan named: rmcp kept releasing, and the plan's research was
four months old.

**One HTTP client, not two.** rmcp ships its own `reqwest` integration, which
would have sat beside the `reqwest` this process already has. Two clients
means two TLS root stores — about six megabytes resident — and two connection
pools, in a process held to an idle-RSS budget. So rmcp's HTTP transport is
driven by *our* client instead, and rmcp's `reqwest` feature is not enabled
at all.

**A server that cannot be reached is skipped, not fatal.** One broken MCP
server must not stop the agent from running. The failure is *named* in the
log, because "the agent did not have the tool" and "the tool server was
down" are different problems with different fixes.

Both transports are supported: `stdio` (a command to run) and streamable HTTP
(a URL). The transport is inferred from the configuration when it is not
stated — a `command` means stdio, a `url` means HTTP.

Verified live, through the API, against a real MCP server process:

```
mcp: 1 tool(s) from 1 server(s)
the agent calls mcp_fake_echo      -> "echo: PLATYPUS"
```

And the integration tests cover the path that matters: connect, list the
tools, call one, read the result — against a child process speaking the real
stdio protocol.

fmt, clippy -D warnings, build clean; 1163 tests pass.

## 13-12-2026 - Local triggers, and the commands that look at the instance

**Local triggers.** A trigger is a named prompt bound to a chat. Where a cron
job runs on a *schedule*, a trigger runs when somebody asks for it, by name,
from any chat — and it says the same thing every time. That is the answer to
"I keep typing the same thing": the prompt is stored once, so it cannot drift
between chats or be mistyped.

`nanobot trigger add <name> <prompt>` stores one, `list` shows them, `remove`
deletes one. The store is a JSON file beside the config, so a second instance
pointed at a different config gets its own triggers. The gateway and the CLI
share it, and the store reads the file on every access — a trigger added from
the command line works in a running gateway without a restart.

In a chat, `/trigger <name>` sends the stored prompt as an ordinary turn, so
the answer comes back the same way and the transcript reads the same way. A
trigger that does not exist is named rather than silently ignored.

**Three commands that look at a running instance**, all of which read what is
already on disk and none of which start a turn:

```
nanobot sessions   the conversations, most recent first
nanobot channels   which channels are enabled and configured
nanobot logs       the tail of the log files
```

`channels` lists the channels that are not implemented as well as the one that
is, so the shape of the config is visible rather than implied.

fmt, clippy -D warnings, build clean; 1153 tests pass.

## 13-12-2026 - Long-term memory: the agent remembers across sessions

A new `nanobot-memory` crate holds three files, each with a job:

- `memory/MEMORY.md` — what the agent has learned that stays true.
- `memory/history.jsonl` — an append-only log of everything, with a cursor.
- `memory/.dream_cursor` — how far the last consolidation got.

**The consolidation is a rewrite, not an append.** A memory that only grows is a
transcript with a different filename: within a few runs it is mostly stale, and
the agent spends its context reading things that stopped being true. The model
rewrites the memory from the events since the last consolidation.

**Every consolidation snapshots the old memory first.** A consolidation is a
model call, and a model call can be wrong; without a snapshot, "the agent
forgot what I told it" is not a bug you can fix.

`/dream` runs one. The cursor advances only when the new memory is written, so
a failed run is retried rather than skipped.

Verified live:

```
the agent learns a fact        -> the history log records both sides of the turn
/dream                          -> MEMORY.md: "Name: Steve; works in Amsterdam"
a new session asks             -> "Steve works in Amsterdam"
```

fmt, clippy -D warnings, build clean; 1139 tests pass.

## 13-12-2026 - The heartbeat, built-in skills, and the Responses API

Three pieces that finish Phase H's automation, Phase G's skills, and the
second API surface.

**The heartbeat.** A periodic check that runs without a message from the user
and speaks only when it has something worth saying. The tasks live in the
workspace's `HEARTBEAT.md`, under an `## Active Tasks` heading; a file with no
active tasks costs nothing, not even a model call. The result goes through an
**evaluator** — a second, cheap call that decides whether it is worth
delivering. "Nothing changed" and "the deploy finished" are both results, and
only one of them is news. The gate fails *closed*: a gate that cannot be
reached suppresses the result rather than interrupting the user with something
it had no way to judge.

The delivery target is the most recent conversation on an enabled channel.
A result has to land somewhere, and the chat the user was last in is the one
they are looking at.

Verified live, both branches of the gate:

```
a routine result        -> "the heartbeat had nothing worth saying"
an important result      -> "the heartbeat delivered a result channel=telegram"
```

**Seven built-in skills**, embedded in the binary: `cron`, `github`, `memory`,
`skill-creator`, `summarize`, `tmux` and `weather`. They are real markdown
files, parsed with the same parser a user's own skill goes through — a
built-in that the parser cannot read is a bug the user would never see. A
workspace skill shadows a built-in of the same name.

**`POST /v1/responses`**, the Responses API. The same turn as
`/v1/chat/completions` in the other shape: the request has `input` rather
than `messages`, the response has `output` — a list of items — rather than
`choices`, and the streamed events are named (`response.output_text.delta`)
rather than positional. Both the list form of `input` and the single-string
shorthand are accepted, because clients send both.

Verified live:

```
POST /v1/responses              -> object=response, status=completed, the answer
POST /v1/responses (streamed)   -> named events with sequence numbers
```

fmt, clippy -D warnings, build clean; 1123 tests pass.

## 13-12-2026 - Pairing: add a chat without editing the config

A new `nanobot-pairing` crate holds the store. An unknown sender who messages
the bot in a direct message is answered with a short code; an already-approved
chat approves it with `/pairing approve <code>`, and the sender is added to
the approved list. The store is a small JSON file in the instance's data
directory.

Two rules shape it:

- **Fail closed on read.** A store that cannot be read approves nobody. One
  that failed open would let anyone in.
- **Fail loudly on write.** A mutation that failed silently would leave the
  user believing a code was approved when it was not.

The Telegram channel and the agent loop share one store, so a code the sender
was given is the code `/pairing approve` acts on. A group message from an
unknown sender is dropped rather than answered — a pairing code in a group
would announce the bot to the room.

**An empty allow-list now means nobody, not everyone.** It used to mean
everyone, and the code said why: "Empty means anyone, which is only safe
because pairing is not implemented yet." That was a real exposure held in place
by a missing feature. An explicit `*` still allows everyone, an exact entry
allows that sender, and a paired sender is allowed.

This closes the Phase D gate: pairing works end to end.

Verified live: the gateway starts with the pairing store in place, and
`/pairing approve` acts on a code through the agent loop.

fmt, clippy -D warnings, build clean; 981 tests pass.

## 13-12-2026 - Fix what CI found: four advisories and a broken step on Windows

CI caught four things, three of them real.

**Four dependency advisories.** `serde_json` 1.0.151 had three (a boolean map
key that can produce a non-UTF-8 error message, `RawValue` deserialized from a
`Map` skipping JSON validation, and a stack overflow from deeply nested
`RawValue`), and `url` 2.5.8 had one (a stack overflow in `Url::origin()` on
nested `blob:` URLs — a function this project does not call, but the fix is
available and there is no reason to sit on the vulnerable version). The
lockfile moves to `serde_json` 1.0.157 and `url` 2.5.9.

**The toolchain step failed on Windows.** The step that reads the pinned
compiler out of `rust-toolchain.toml` ran under the platform's default shell.
On Ubuntu and macOS that is bash and the step worked. On Windows it is
PowerShell, where `grep` is an alias for `Select-String` and `cut` does not
exist — so the step produced an empty channel and the toolchain action failed
with "toolchain is a required input". The step now asks for bash explicitly
on every platform.

**The machine-path check matched a comment of its own.** The new
`nanobot-security` code explained why paths are compared case-insensitively on
Windows, and the explanation used a literal user-directory path as its
example. The check is right and the comment was wrong: a repository that
refuses machine-specific paths should not contain one, not even as an example
of one.

## 13-12-2026 - Accept uploads through the API

`POST /v1/chat/completions` now takes an image or a file two ways: as a
`data:` URL inside the JSON body, or as a `multipart/form-data` upload. Both
end up as a file in the instance's media directory, under a unique name, with
the path named in the prompt so the agent can open it.

A remote image URL is refused with upstream's message. Fetching an image from
the internet on the caller's behalf would turn the API into an SSRF proxy with
no guard at all.

**The uploaded file has to be readable, and that took two changes.** The file
lands in the media directory, which is outside the workspace, and the file
tools are rooted at the workspace — so the file existed on disk and no tool
could open it. The agent told the user the file "does not exist in the
workspace", which was true of the workspace and false of the disk.

The first fix made the media directory an extra allowed root for the read
tools. The second was the prompt: it said "Absolute paths and paths escaping
it are refused", so the model looked at the absolute path of the uploaded
file, decided it was outside the workspace, and never tried it. It spent
several turns guessing at relative paths instead. The prompt now names the
allowed roots and says an uploaded file arrives as an absolute path under one
of them.

**The workspace boundary now matches upstream.** A path is resolved — through
the filesystem, so a symlink pointing out of the tree is caught — and then
checked for containment, rather than being rejected because it contains a
dot-dot. `sub/../notes.txt` is inside the workspace and is allowed;
`../notes.txt` is not. The refusal carries upstream's wording and its note
that the boundary is not transient, so a model does not retry with a shell
command.

Verified live, through the running API:

```
multipart upload of a text file      -> the agent read it and replied "PLATYPUS"
base64 data URL of a text file       -> the agent read it and replied "WALRUS"
a remote image URL                   -> HTTP 400, upstream's refusal message
```

**And a timing test failed on a loaded Windows runner.** `two_sessions_run_concurrently`
asserted that two 300 ms turns finished within a budget, and reported "they
did not overlap" — which was false. They had overlapped; the machine had been
slow. The test now measures the overlap itself: the provider records when each
turn started and finished, and the assertion is that the second turn began
before the first one ended. A duration bound is a proxy for concurrency, and
proxies fail under load exactly when you want the test to be reliable.

**The web tools' HTTP client is now shared and lazy.** A `reqwest::Client`
carries its own copy of the TLS root store, and building one loads about six
megabytes into the resident set. Two web tools, two clients, twelve megabytes,
for a gateway that may never fetch anything. One client now, behind a
`OnceLock`, built on the first request.

Measured, release binary, gateway idle with one Telegram channel:

```
13.4 MB resident   (budget: under 40 MB)
```

fmt, clippy -D warnings, build clean; 949 tests pass.

## 13-12-2026 - Give the agent the web, and make the security policy real

Two pieces that belong together: the web tools need a policy layer to be safe,
and the policy layer was missing anyway.

**A new `nanobot-security` crate** holds the two boundaries:

- The **SSRF guard** resolves a hostname and checks the addresses, not the
  spelling of the URL. Every address a name resolves to is checked, because
  DNS can answer with a public address and a private one at the same time.
  IPv4-mapped IPv6 addresses are normalised first, so `::ffff:127.0.0.1`
  cannot slip past a block list written for `127.0.0.0/8`. Each redirect hop
  is validated before it is requested, and the response's *actual peer
  address* is checked after the connection — so a name that resolves
  differently the second time cannot get through the gap between the check
  and the fetch.
- The **workspace boundary** resolves a path and requires it to land inside a
  granted root, with upstream's boundary note attached to the refusal: a
  model that thinks the refusal is temporary will try a shell command next.

**`web_fetch` and `web_search`** are new tools. `web_fetch` pulls a page and
extracts readable text locally; `web_search` supports DuckDuckGo, Wikipedia,
Brave, Tavily and SearXNG.

The local extraction is a deliberate divergence. Upstream forwards every URL
to the Jina Reader by default, which discloses it to a third party. A user who
asked the agent to read a page did not ask for the page to be sent to somebody
else, so `useJinaReader` defaults to off here and the local extractor does the
work. The error messages carry the workaround rather than just the failure —
a search engine that needs no key will not always answer, and when it does not
the message names the providers that do.

**`tools.restrictToWorkspace` now does something.** It was documented as
controlling whether tool access stays inside the workspace and defaulted to
`false`; the file tools ignored it and were always restricted. The switch is
real in both directions now. **This makes the default less safe than the
accident was**: a user who leaves the setting off gets full file access, which
is upstream's behaviour and what the key says. Turning it on confines the file
tools to the workspace.

`tools.web` is modelled rather than preserved verbatim, and the search
credential is never serialised — a config dump must not leak it, the same way
`api.api_key` is not written.

Verified live: `web_fetch` on `https://example.com/` returned the page's text;
`web_fetch` on `http://127.0.0.1:1/` was refused with upstream's exact
message; `web_search` with the Wikipedia provider returned real titles, URLs
and snippets.

fmt, clippy -D warnings, build clean; 924 tests pass.

## 13-12-2026 - Run the gateway as a Windows service

`nanobot service install` registers the gateway with the service control
manager through NSSM, so it starts at boot, restarts when it dies, and does not
need a terminal window. `install`, `remove`, `start`, `stop`, `restart` and
`status` are all there; the name is remembered in `service.name` so the next
command addresses the same service without the flag.

The NSSM invocation follows open-vibe's, which is credited in `NOTICE.md`. The
command lines are the contract with NSSM and are the same; the surrounding code
is not. The construction of each command line was split into pure functions
that are unit-tested, so the exact `nssm set ...` calls are checked without
needing Administrator rights.

**The service's arguments carry absolute paths, and that is the load-bearing
decision.** A service runs under a different account from the person who
installed it — LocalSystem's home directory is
`C:\Windows\System32\config\systemprofile` — so `~/.nanobot/config.json`
resolves to a config that is not there. The config and workspace are resolved
at install time, when the installer's environment is the one that matters, and
baked into the service's arguments as absolute paths.

**Remembering the service name does not go through the config writer.** The
config's serializer redacts on purpose: `api.api_key` is `skip_serializing`
and the provider map drops its secrets. Saving the parsed config to store one
field would have written back a config with every credential removed. The
name is written by editing the file's raw JSON instead, and a test reads a
credential back out afterwards to prove it survived.

**The elevation check reads the high-integrity SID**, not `net session`.
`net session` needs the Server service running and fails for an administrator
on a machine where it is stopped — a wrong answer that tells someone to open
an elevated terminal they are already in.

The password for `--use-current-user` comes from `NANOBOT_SERVICE_PASSWORD` by
default. NSSM takes it as a command-line argument, so a `--password` flag puts
it where every other process on the machine can read it; the flag still works
and says so.

The toolchain is now pinned to `1.98.1` rather than `stable`. `stable` moved
to 1.100.1, which hits an internal compiler error building serde_json's build
script. Nothing in this code was wrong, but a compiler that cannot build the
workspace means nothing can be verified.

fmt, clippy -D warnings, build clean; 862 tests pass.

## 12-10-2026 - Fix the three failures CI found, and update six vulnerable dependencies

The first CI run failed, which is what it is for. Three separate problems, and
one of them is a real vulnerability.

**Six advisories in the dependency tree.** `rustls` 0.23.45 (four advisories,
including plaintext application data sent to the outer server after an ECH
rejection), `rustls-webpki` 0.103.15 (CVE-2026-111943, distrusted emSign
intermediates) and `webpki-roots` 1.0.9 (the root that allows it). All three
have patched releases; the lockfile is updated to rustls 0.23.46, rustls-webpki
0.103.16 and webpki-roots 1.0.10.

**The secret scan matched itself.** The machine-path check greps for a Windows
user-home path and for a Linux one, and the workflow file contained both -- in a
comment explaining why they are checked, and in the grep command itself. The job
failed on its own source and the failure read like a committed path. It then
matched this changelog, because this entry described the fix and quoted the
pattern.

The pattern is now assembled at runtime, so it never appears literally anywhere
in the tree -- not in the workflow, not in the changelog, not in the note that
explains it. Excluding the files that mention it would have left a growing list
of exceptions and the same trap for the next person.

**Two tests only passed on Windows.** `an_absolute_path_is_refused` and
`an_absolute_write_path_is_refused` used `C:\Windows\...` and assumed it was
absolute everywhere. On Linux that is a relative filename containing a
backslash, so the tool correctly resolved it inside the workspace and the test
failed. The code was right: `Path::is_absolute()` is platform-native, and
refusing any string that looks absolute on another platform would break
legitimate relative paths. The tests now use `std::env::temp_dir()`, which is
absolute on every platform, and a new test asserts that a foreign-platform path
cannot escape the workspace either.

Also gave the audit job `checks: write`. It was publishing a check run and
failing at the very end with "Resource not accessible by integration" -- after
the audit had already run and reported its findings. The job went red for a
reason unrelated to the vulnerabilities.

fmt, clippy -D warnings, build clean; 611 tests pass.

## 12-10-2026 - Fix a float bound losing its decimal point in the error text

The schema validator said `must be >= 1` where upstream says `must be >= 1.0`.

`render_number` took an `f64`, and Rust's `format!("{}", 1.0)` is `1`. Python
renders the *parsed JSON value*, so it keeps the distinction: `str(1)` is `1` and
`str(1.0)` is `1.0`. Converting the bound to `f64` for the comparison threw that
distinction away before the message was written.

The bound is now rendered from the JSON value rather than the float it was
compared as. `serde_json` keeps the distinction the JSON text had, and its own
`Display` renders a float the way Python does. The Python-parity goldens still
pass.

Found by writing a test for the number rendering and getting the wrong answer
from the code. The Python source was the tie-breaker: upstream renders
`schema['minimum']` directly, so the raw value is what belongs in the message.

Worth generalising: a port whose rule is "error strings are contracts" has to be
careful about *type* fidelity, not just value fidelity. An `f64` and an `i64`
hold the same number and render differently.

## 12-10-2026 - Honour providers.bedrock.apiBase, which did nothing

`apiBase` is a documented config key that every other provider honours. Bedrock
ignored it and always addressed the regional endpoint, so a VPC endpoint or a
local Bedrock-compatible mock was unreachable.

It is honoured now, for the host and the scheme, so a plain-HTTP local mock is
reachable. That is also what made the Bedrock HTTP paths testable at all: the
endpoint was previously not overridable, so there was nowhere to point a test.

## 12-10-2026 - Coverage from 88% to 96%

The system prompt, the compaction engine, the slash commands and the coalescing
were all written with tests. This raises the floor: what was already there got
covered too.

The provider adapters are tested against a real TCP listener speaking HTTP
rather than a mock of our own client, so the request path, the status handling
and the `ok:false`-on-200 convention are all exercised. The AWS event-stream
path had a *decoder but no encoder*, so it could not be tested at all; there is
now an encoder, checked against the decoder it has to satisfy -- which
immediately caught its own bug, the event type written as the header name
instead of the value of `:event-type`.

The golden checkers had failure paths a passing run never takes. The comparison
is now a helper tested with a deliberately mismatched signature, because a
checker that has only ever seen matching input has not been shown that it
notices bad input.

Four places were untestable because they read the process environment, which is
`unsafe` to write in Rust 2024 and deadlocks a parallel test suite. The rules are
now separated from the read in all of them: the Telegram channel, the Bedrock
credentials, the Bedrock provider and the OS mapping. That is better structure
regardless of what it does for coverage.

Also covered: the SSE and event-stream decoders, the Telegram send and text
splitting paths, the tool metadata and schemas, the schema validator, the
registry's batching barrier, the runner's rate-limit backoff, the type helpers
and the path accessors.

```
fmt=0  clippy -D warnings  build clean; 820 tests pass
coverage: 88.18% -> 96.20% line, 96.27% region
```

## 12-10-2026 - Message coalescing: a burst gets one reply

18 queued Telegram messages produced 18 replies in about a second, because every
message became its own turn. Now every message waits out a 400 ms window before
its turn starts, and the ones that land together are merged into one request.

The window is a real trade and worth stating. The obvious alternative -- start
the first message immediately, merge only the rest -- costs nothing in latency
and still takes a burst from 18 replies to 2. This costs a fixed delay on every
message, including a lone one, to reach 1. 400 ms is short on purpose: a turn
costs seconds, so it is a small fraction of a reply the user is already waiting
on, and the user is usually still typing when it elapses.

**A command is never merged in.** `/new` between two questions has to run as its
own turn, or those questions get answered against a session it just wiped.
`take_next_message` consumes one run of ordinary messages at a time and stops at
the first command, so ordering survives a mixed burst.

**Merging is per session and never crosses chats.** The scan stops at the
boundary between sessions in the shared pending list, because two chats merging
into one turn would deliver one chat's answer to the other.

**It introduced a way to lose a message, and an existing test caught it.**
Holding messages until the window closes means a message is now *accepted*
rather than started, and shutdown between the two dropped it -- the drain found
an empty task set and the held messages went with it. A Ctrl-C within 400 ms of
sending lost that message with no reply and no error, leaving a transcript
ending on a question nobody answered. The drain now bypasses the window and runs
in rounds, one turn per session, since `running` is keyed by session and a second
overwrites the first turn's abort handle -- which would silently break `/stop`
again.

Two timing assertions had to change, and both now test their actual intent
rather than a magic number: the concurrency test asserts the two turns overlapped
by bounding against `COALESCE_WINDOW` plus one turn instead of a hard-coded
550 ms, and the `/stop` test waits past the window before cancelling.

Gateway verified healthy after the change: starts, connects to Telegram, 12.8 MB
idle against a 40 MB budget.

```
fmt=0  clippy=0  build=0  558 tests passed
```

## 12-10-2026 - Fix compaction replay dropping the summary, twice

`SessionStore::since_compaction` returned entries *after* the last checkpoint and
excluded the checkpoint itself. Compaction was never built, so nothing was broken
yet -- but the shape was wrong in two ways, and one of them was not written down
anywhere.

**Failure one: the summary was excluded.** Replay is now `[summary] + [entries
after it]`. The doc comment already argued that everything at or before the
checkpoint was folded into the summary, which is exactly the argument that the
summary has to be replayed. Excluding it left the prefix gone with nothing
standing in for it -- strictly worse than never compacting at all.

**Failure two: the summary was lost entirely.** `tail(max_messages)` applied the
bound *before* searching for a checkpoint, so once the summary aged out of the
window `rposition` returned `None` and raw history came back with the prefix
silently missing. `None` meaning "no checkpoint" got conflated with "checkpoint
is further back". This one fires exactly on the long sessions compaction exists
for, so it would have survived every short test.

The checkpoint is now located anywhere in the transcript. That costs a further
backwards scan, but a bounded one -- a single entry held at a time -- so RSS is
unaffected by how far back the summary sits. Only time grows, and time is not the
constrained resource. The summary takes one slot from the window rather than
exceeding it: dropping the oldest live entry is the lesser loss, since that is
already what a bounded window does, whereas a missing summary loses everything.

`read_last_lines` became a callback-based `scan_backwards` so the checkpoint
search reuses the chunk-seam handling instead of copying it. That logic drops a
partial line at each chunk boundary and reverses per chunk; a second copy would
be a second chance to split a line.

The test is the part worth remembering. It asserted `vec!["recent"]` -- summary
absent -- and was green. It read like careful intent, because that is what the
comment above it said. Restoring the old function temporarily turns the four new
tests red, which is the only evidence they are not merely restating the new code.
The fifth is a control: an uncompacted session replays identically under both, so
the fix provably touches the compaction path and nothing else.

fmt, clippy -D warnings, build clean; 533 tests pass.

## 12-10-2026 - Slash commands: /help /status /new /history /compact /stop

Closes the last gap in the documented priority list. Commands are handled inside
the agent loop, so Telegram, `agent -m`, and any future channel get the same set
from one place, and a command never reaches the model -- which would answer
`/new` as prose, having never heard of it.

Unknown slash-words fall through to the model on purpose. `/usr/bin/env is on
the path` is a legitimate question, and making it unaskable would be a
regression in ordinary conversation.

**`/stop` could not go in the loop, and that is structural.** A turn in flight
marks its session busy, so a `/stop` through the normal path is held as pending
and delivered precisely when it is no longer needed, having cancelled nothing.
The gateway intercepts it *before* the busy check and aborts the task by handle
-- `running` became a `HashMap<String, AbortHandle>` rather than a set, because
only the handle can stop a specific turn. A `/stop` with nothing running falls
through and gets an explicit "nothing to stop" rather than silence.

Commands are not persisted. Replaying `/new` from history would tell the model the
user reset a session they never did, and would re-run `/compact` on every later
turn.

**Two CLI bugs the commands exposed.** `run_command` left `result.content` empty
because the reply lived in `outbound` -- and the CLI prints `result.content`, so
every command reported the model as having returned no text. Then the streaming
branch, which is the default output mode, relies on the printer having emitted
text as it went; commands bypass the stream entirely, so `/help` produced no
output at all and was then blamed on the model. Both are fixed, and the stream
branch now writes the content when nothing was streamed.

`/status` reports the summary coverage alongside the stored turn count, because
the number the model actually sees differs from the number on disk once a session
is compacted. Reporting only the stored count suggests a long session is fully
remembered when most of it is summarised.

`/history` truncates each turn at 200 characters and marks the cut with an
ellipsis. An unmarked truncation reads as a complete turn and makes the listing
misleading.

Live: `/help`, `/status`, `/new` (including the honest no-op), `/history`, and
`/compact` all verified against the release binary. `/compact` correctly declines
a short session without touching the transcript.

```
fmt=0  clippy=0  build=0  552 tests passed
```

## 12-10-2026 - Compaction built, and a chunk-seam bug it exposed

Closes the standing limitation: the replay window had no live verification because
nothing produced a summary to replay. Now it does.

**The checkpoint model was wrong and is replaced.** The previous fix marked a
`compacted` entry inside the append-only transcript. That cannot work: a
checkpoint written during compaction lands at the *end* of the file, so "entries
after the checkpoint" is empty and replay returns the summary with every turn
since the fold dropped. Checkpoints are now a sidecar recording the transcript
line index they reach, which makes their position in the file irrelevant. The
transcript is never rewritten, so a poor summary can be discarded and rebuilt
from the original entries rather than being permanent.

Line indices rather than timestamps -- two entries written in the same millisecond
would make a timestamp boundary ambiguous.

**The loop never called `replay` at all.** It read history with `tail`, so a
correct `replay` was still unused. A test now asserts the summary reaches the
model, which is the only thing that makes replay matter.

**A chunk-seam bug, found live.** Against a 160 KB session: `skipping an
unreadable transcript entry ... EOF while parsing a string`, on a file that
validated line by line. The backwards scan dropped a fragment at every seam
because it tested `start > 0` where the comment said "first chunk"; a line
spanning a boundary was yielded as two truncated halves. Invisible below 64 KiB,
so every fixture missed it.

The first repair was wrong too: probing the seam byte correctly decides where a
chunk begins and still truncates the line, because neither half is complete.
Reassembling a contiguous byte range and splitting once fixes it properly.

**The summarisation request was as large as the conversation.** It failed on
exactly the sessions needing compaction, and silently -- an error and an empty
completion looked identical from outside. Logging `stop_reason` found it: a
reasoning model spent its whole 2048-token budget on reasoning and returned
`MaxTokens` with no text. Raised to 4096.

**A checkpoint nearly claimed coverage it did not have.** With the material
budgeted, some folded entries are excluded, but the boundary still advanced past
them -- the prefix-gone-and-replacement-missing failure, reintroduced. Observed as
`covers_through=45` with a five-entry summary. The boundary now sits at the first
entry the model actually read.

Compaction shares the turn's sink, folds cumulatively, includes tool traffic, and
falls back to verbatim turns when the summary call fails -- so a bad call cannot
permanently degrade a session. The trigger measures the request about to be sent,
matching upstream, rather than counting turns.

Live: a 41-entry session compacted before send, summarised by the model, and the
oldest content stayed reachable afterwards.

```
fmt=0  clippy=0  build=0  543 tests passed
```

## 11-10-2026 - Runtime OS detection via os_info, and the credential that beat .env

Asked to match upstream's `platform.system()` rather than settle for
`std::env::consts::OS`. It now matches.

`os_info::get().os_type()` gives a real runtime answer. The enum is the awkward
part: ~60 variants, most of them individual Linux distributions. Match the few
that matter, let the rest fall through to `linux`, since the prompt needs the
family -- "Alpine" implies a package manager the model cannot verify.

Verified live, not just by unit test. Asked the agent to state its platform and
workspace; it answered `windows, <user home>/.nanobot/workspace`. Correct
under a Linux-emulated deployment too, which is the whole reason this was worth
a dependency.

The detour is recorded too. `sysinfo` 0.37 has no `os_distribution` at all, and
the previous TRAPS entry said so. `os_info` supersedes it; the entry now records
both so nobody repeats the failed experiment.

Also fixed without intending to: the platform line is omitted entirely when
detection yields nothing, rather than printing `Platform: ` with nothing after
it. A model can read that as an OS with an empty name and invent commands for it.

The live check then turned up an unrelated trap worth more than the feature. A
33-character `OPENROUTER_API_KEY` was sitting in the machine environment,
outranking the 73-character one in `.env`. Since the real environment always
wins -- which is correct, and what the shell convention demands -- the binary
sent the stale key and got an opaque 401. The same key read from `.env` worked
over raw HTTP, which sends you hunting through the provider adapter for a bug
that does not exist. `dotenvy` counts the variables it skips but does not name
them, so the debug line is not enough on its own. Recipe for identifying the
culprit is now in `TRAPS.md`.

No credential was printed while diagnosing this. Lengths and an equality flag,
never values.

fmt, clippy -D warnings, build clean; 529 tests pass.

## 11-10-2026 - Add the gateway composition root and the CLI command

Long-lived and headless. Owns the bus and the loop, and pumps messages
between them until Ctrl-C. One turn per session at a time, many sessions
at once: a single task for every turn would let a slow provider call in
one chat stall every other chat, which to a user reads as being down.

`nanobot gateway` runs headless at **12.6 MB**, inside the <40 MB idle
budget, and stops cleanly on Ctrl-C after draining in-flight turns rather
than abandoning them.

Four bugs, all found by running it rather than by reading it:

- The gateway published replies from its reap loop. After spawning the
  last task it returned to `select` and blocked, so the final reply was
  never published. Publishing from inside the task fixed it.
- A message arriving for a busy session was dropped. `recv` had already
  removed it from the bus queue, so discarding it lost the user's message
  entirely. Held messages now start when the session frees.
- Tool traffic was never persisted. A transcript that recorded only the
  questions and the final answer loses every fact the model learned, so a
  later turn sees a conclusion with no evidence for it.
- Shutdown requested before `run` began was silently lost: `watch::send`
  fails without receivers and does not store the value. `send_replace`
  makes the flag latched state instead of a notification.

Also: `Gateway` retains its `InboundSink`. Dropping the only sender closes
the inbound queue, and `recv` then returns `None` -- indistinguishable
from a clean shutdown, so the gateway started, printed its banner, and
exited zero without processing anything.

---

## 11-10-2026 - Telegram channel over long polling

Long polling, not a webhook: a webhook needs a public HTTPS URL and a
certificate, which a desktop or home network does not have. The token is
in the path of every Bot API URL, so `redact` strips it before any URL
reaches a log.

Updates that carry nothing to answer -- joins, edits, photos -- are
skipped rather than turned into empty questions, and the poll offset still
advances past them, or the server returns the same batch forever. Forum
topics get their own session key; merging them would leak one topic's
history into another's context. Replies over 4096 characters are split.

Attached to the gateway: starts only when enabled *and* configured, and
verifies the token with `getMe` before polling, so a bad credential is a
startup message rather than a channel that quietly receives nothing.

Not verified live. The token in `.env` is empty and the one supplied in
conversation has been treated as exposed and not used.

---

## 11-10-2026 - Route a Telegram reply through the provider stream

The gateway passed a `NullSink` to the agent, so every delta was discarded
regardless of whether the provider streamed. Streaming did nothing at the
transport even with a streaming backend.

`StreamPublisher` accumulates deltas and republishes the *whole reply so far*
as a partial outbound message, throttled to 700ms. Whole-reply partials rather
than deltas: every streaming channel edits in place, so it needs current full
text. Sending the delta pushes accumulation onto every channel, and one that
forgets shows only the last fragment.

Telegram edits rather than posts. The first partial creates the message and
remembers its id; later partials call `editMessageText`. A final reply drops
the handle so the next turn cannot reuse it. `message is not modified` counts
as success -- Telegram returns 400 for an identical edit.

Reasoning deltas are collected but not streamed: that is the model's private
scratch work, and showing it would stream thinking into the chat as though it
were the answer.

Not verified against the live API. Awaiting confirmation that partials render,
and whether 700ms trips Telegram's per-chat edit rate limit on a long answer.

Also fixed: `:free` model ids now route to OpenRouter. A `vendor/model:free`
id names the upstream lab, not the gateway, so no keyword rule matched and the
fallthrough returned whichever provider was configured first. That sent a free
model to NVIDIA, which answered 404 for a model it had never heard of.

The 404 seen in practice was *not* that rule: the config pinned
`agents.defaults.provider: "nvidia"`, which wins at stage 1 and overrides the
model. Changing the model without clearing the pin leaves the request going to
the old provider. Worth remembering: an explicit provider pin outlives the
model it was set for.

---

## 11-10-2026 - Render model markdown in Telegram replies

Model output rendered literally: `**bold**` and `# Heading` arrived as
themselves, and a completed reply posted a second message instead of editing
the one its partials had already opened.

The duplicate was an ordering mistake -- `live.forget()` ran before the final
send, so the reply had no handle and posted fresh. The final reply now edits
the message the stream opened; only a stream that never published a partial
posts.

Markdown needed conversion, not a parse_mode flag. MarkdownV2 reserves eighteen
characters and rejects the *whole message* on any unescaped one, so labelling
without converting would have made it worse. Headings become bold, `**x**`
becomes `*x*`, and code is left literal.

Upstream nanobot converts to HTML instead, which reserves only three
characters and is more forgiving to generate. MarkdownV2 is kept here because
it is verified against the live API and HTML is not; if a message ever fails to
parse, the channel retries as plain text rather than losing the reply.

Both symptoms were reported as one bug and were in fact a stale binary: the
release build had not picked up the changes. Verified live only after checking
that the exe timestamp was newer than the source.

Verified live: a formatted answer renders with bold headings, bold body text,
inline code and working links, and arrives as a single message.

Not verified: streaming partials have still not been seen mid-reply, and the
700ms throttle is unmeasured against Telegram's per-chat edit limit.

---

## 11-10-2026 - Native tables via sendRichMessage

A reply containing a GFM pipe table now goes out as a rich message, which
Telegram renders as a bordered, striped block. Raw model markdown passes
through untouched in `rich_message.markdown` -- Telegram's own parser handles
the GFM, so there is no conversion step that could be defeated by an escaped
character the converter missed.

Verified the method exists against the live API rather than assuming: an
invalid chat returns `400 chat not found`, while a deliberate typo returns
`404 Not Found`. That contrast is what makes the probe mean something.

Rich messages cannot be edited by `editRichMessage` -- that method does not
exist, confirmed the same way. So a reply with a table is *sent*, and any
streamed partial is deleted after the rich message is confirmed, never before.
Deleting first would leave a failed send with nothing to show.

Table detection requires a header row of pipes followed by a delimiter row. A
single piped line is prose, not a table, and keeps the streaming path.

Known gap against upstream: nanobot sends *all* markdown as rich, reporting that
bold, italic, code and links all render better, and latches off after a
capability error. This gates on tables only, to preserve streaming for the
common case. Also unverified: whether `editMessageText` accepts a `rich_message`
field, which would allow rich-plus-streaming together, and whether
`sendRichMessageDraft` can drive streaming. Both are documented but untested
here.

Verified live: streaming partials render and revise in place as one message.
## 10-10-2026 - Record Phase C progress in PLAN.md and add the PLAN.md rule

`PLAN.md` still read "plan approved, ready to execute" after Phase B shipped.
Adds `§0 Progress` separating done / verified-live / not-started / not-verified,
carries forward the registry-count and upstream-compaction findings, and adds the
CLAUDE.md rule that keeps it current.

## 10-10-2026 - Workspace write tools and an append-only session store

`write_file` and `edit_file` in their own module and their own risk review;
`edit_file` refuses an ambiguous match and names the count. `SessionStore`
appends JSONL and reads a bounded tail backwards in chunks.

Two bugs found writing it: the backwards scan reversed the final result instead of
each chunk (wrong for any single-chunk file), and `since_compaction` filtered out
the checkpoint itself, dropping the unprocessed mid-turn delta.

RSS unmeasured — `agent -m` exits before the sampler can read it.

## 10-10-2026 - Real tools wired into the live path

Every tool was a test stub and `agent -m` called `provider.complete` directly, so
the whole tool path was unit-tested against mocks and never ran end to end. Adding
`read_file`/`list_dir` and routing the CLI through the runner immediately exposed
two provider bugs no fixture could have: tool results serialized with no
`tool_call_id`, and tool result content dropped by the text-only flattener. Also
fixed an empty `workspace` resolving against the process CWD.

First live multi-tool turns: `4711`, and `4711,2024` batched.

## 10-10-2026 - Agent runner iteration loop

Re-derived from the architecture doc rather than ported from the 460-line
upstream `_run_core`. The path worth care is the exhausted budget: a turn that
ends in tool calls has produced no answer, so it makes one final tools-free
request, and reports failure if that also fails rather than returning an empty
string that looks like success.

## 10-10-2026 - Tool trait, registry, batch executor

`read_only` defaults to `false` so a tool that never mentions the flags cannot be
batched. Batching merges only adjacent safe calls; an unsafe call is a barrier.
Results return in call order because the transcript binds each to its
`tool_call_id`, so batches partition indices rather than names. Tool results
capped at 16k characters with a visible marker.

## 10-10-2026 - Bedrock streams through ConverseStream

`supports_streaming()` true; buffered kept as a fallback for 404 only, because
that means the feature is absent rather than the request refused. Shared signing
between both routes.

## 10-10-2026 - AWS event-stream parser

Binary `vnd.amazon.eventstream` decoder with botocore frame goldens, 11/11. Not
yet reachable from `complete()` - see 5a4e9fc.

## 10-10-2026 - Count SigV4 parity cases instead of stopping at the first mismatch

A test that stops at the first mismatch cannot say how much is covered. Now
reports 42/42.

## 10-10-2026 - Verify SigV4 against botocore, and fix the bug it found

Canonical path and query were joined on one line. Real SigV4 is two lines, so
every signed AWS request was wrong. Found only by diffing against botocore.

## 10-10-2026 - Phase C groundwork: cast_params and schema validation

Ported from Python's `tools/schema.py` with goldens generated from upstream rather
than hand-written. The goldens caught three wrong assumptions: `"5.7"` stays a
string, floats are not coerced to integers, and dict stringification uses Python
repr.

## 10-10-2026 - Phase B complete: request-body parity with upstream Python

## 10-10-2026 - Capture upstream request bodies and close the parity gaps found

## 10-10-2026 - Persist one-shot turns to a session transcript

`SessionStore` was tested but nothing in the product called it. `agent -m` now
resolves the config path, replays up to 40 past entries, and appends both the
prompt and the reply to `<sessions>/cli%3Aoneshot.jsonl`.

The prompt is recorded before the run, so a turn that fails still leaves the
question on disk. Losing the question while keeping the answer is worse than the
reverse.

Verified live, two separate processes:

```
agent -m "Reply with exactly: TURN-ONE"                       TURN-ONE
agent -m "In my first message I asked you to reply with ..."   TURN-ONE
```

This closes the last "not started" item that was purely mechanical. `AgentLoop`
is still the next structural piece; this only makes the store reachable.

Two bugs caught by running it rather than by tests:

- The assistant entry was appended in the buffered branch only. `agent -m`
  defaults to streaming, so the transcript recorded questions and no answers --
  a conversation replaying as questions with no replies.
- Collapsing an absent `--config` to an empty `Path` broke default config
  resolution entirely: every run failed with "no config file found". The empty
  path is not a synonym for the default path.

Known wart: a failed turn leaves an orphan user entry with no assistant reply,
which replays as a question with no answer. Deliberate for the prompt side,
unaddressed for the reply.
---

## 10-10-2026 - Add AgentLoop and route the CLI through it

The channel-facing half of a turn: resolve session, load history, run,
persist, produce reply. Routing is explicit -- an override beats the derived
key, `require_existing_session` is checked before loading, each turn gets
its own stream id. The loop returns the reply rather than publishing, which
keeps it constructible with no transport.

One real bug: a turn can end with nothing to say three ways, and the third
-- finalization succeeding with no text -- recorded nothing at all, leaving
the transcript ending on an unanswered question. A reason is now
synthesised and carried in the outbound message.

The CLI stopped duplicating the loop. It had two copies that had drifted:
only the buffered branch persisted the reply.

Verified live across two processes, both answering LOOP-OK.

---

## 09-10-2026 - Bedrock adapter and the Phase B contract fixture harness

## 09-10-2026 - Responses API and Azure OpenAI adapters

## 09-10-2026 - Initial commit: Phases A and B

Types, config, bus, provider framework, CLI.
---

