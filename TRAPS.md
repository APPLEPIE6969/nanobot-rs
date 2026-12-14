# Traps and gotchas

Things that are wrong, cost real time, or will cost time again. Each entry says
what the symptom looked like and why the obvious fix is not the fix.

Update this file whenever a bug is fixed. The value is in the *reason*, not the
symptom — the symptom is what `git log` already has.

---

## Provider layer

### A tool result serializes with no `tool_call_id`

**Symptom.** Every live multi-tool turn died with `HTTP 400: missing field
'tool_call_id'`.

**Cause.** `messages_to_openai` flattened every message to `{role, content}`
text. A tool result therefore had no id, and an assistant turn requesting tools
had no `tool_calls`.

**Why the tests missed it.** The Python parity fixtures only contain text turns.
A fixture suite that only exercises the happy path will not catch a shape the
happy path never uses.

**Also.** `message.text()` concatenates only text blocks, so a `ToolResult`'s
payload was sent as empty string. Two bugs in one function, one message.

### Tool arguments must be a JSON *string*

`function.arguments` holds a JSON string, not a nested object. An object there is
valid JSON and is still rejected. Same class of error as the Responses API's
`input` items: sharing a parser with a different protocol produces a body that
looks right and fails.

---

## Bedrock

### `supports_streaming` was `false` while a decoder existed

`ConverseStream` is a binary AWS event-stream format, not SSE. The parser was
written and golden-tested, but `complete()` still called the buffered path, so
the decoder was dead code reachable by nothing.

**Generalisable.** A capability flag and the code implementing it are separate
commitments. Green tests on an unreachable path prove nothing.

### Fall back to buffered only on 404

A deployment predating `ConverseStream` answers 404 — the feature is *absent*.
A 403 from a bad signature means the request was *refused*. Falling back on any
error disguises an authentication failure as a missing feature.

---

## Tools

### A test server that does not read the request body breaks the client

The first version of the transcription test's fake server read the request one
byte at a time and stopped on a boundary it had mistyped. The client waited
for a response that never came, and the test failed after the client's
five-minute timeout rather than after a millisecond.

The rule from the web tools' fake server applies here too: **a server must
read the whole request before it answers**. A server that answers while the
request body is still arriving closes the connection under the client's feet,
and the client blames its own decoder.

The fix is to read the headers, parse `Content-Length`, and read exactly that
many bytes — which is also what a real server does, and what makes the test
worth having.

Generalisable: when a test hangs rather than fails, suspect the fixture
before the code. A hang is a symptom of one side waiting for the other.

### A deny pattern that does not compile is a command that runs

The shell tool's deny list is a set of regular expressions. The Rust `regex`
crate has **no lookaround** — no `(?=…)`, no `(?!…)`.

The upstream pattern for a disk format was `format(?!=)\b`, written to avoid
catching `format=` (an environment assignment). Ported straight across, it
does not compile.

And here is the part that matters: the first implementation read

```rust
if let Ok(re) = regex::Regex::new(pattern) {
    if re.is_match(command) { return false; }
}
```

A pattern that fails to compile is skipped, silently. The deny list still
looked right in the source, the tool still worked, and the one pattern that
did not compile was the one that was not enforced. The test caught it — but
only because the test asserted a command was *refused*, which is the one
assertion a silently-skipped pattern cannot satisfy.

The fix is two things: the pattern is rewritten without a lookahead, and an
invalid pattern is now *reported* and ignored rather than ignored quietly.

Generalisable: a check that can fail to compile is a check that can be
absent. Report the failure. A deny list that silently drops a rule is worse
than no deny list, because the user believes it is there.

### A shell that inherits the environment inherits the credentials

The provider's credentials are in this process's environment: `NVIDIA_API_KEY`,
`OPENROUTER_API_KEY`, `TELEGRAM_BOT_TOKEN`. A shell tool that passes the
environment through gives the model — and anything the model runs, and
anything that gets into the model's context — the keys.

The fix is to *replace* the environment rather than extend it: the child gets
`PATH`, the home directory, the temporary directory, and whatever
`tools.exec.allowedEnvKeys` names. Nothing else.

The consequence is that a command which needs a credential has to be told
which one it may see, which is the right shape: the user says which secret
the command needs, rather than the tool deciding.

Generalisable: an agent's subprocess is part of the agent's authority. What
the subprocess can read is what the agent can read.

### A subagent that can spawn a subagent is bounded only by the provider's patience

The `spawn` tool hands a task to a nested agent run. The obvious design lets
the nested run spawn too, because it has the same tools.

That is a way to spend the user's money quietly. Each level multiplies the
provider calls, and nothing in the design says when to stop — except a depth
limit, which is a number somebody has to guess. Upstream avoids it by
loading the subagent's tools with a scope that excludes the spawn tool.

Here the rule is enforced where the tool actually is: a task-local flag is
set while a subagent runs, and the tool refuses. The reason is the same one
that makes the concurrency limit exist — a model that keeps spawning is not
misbehaving, it is doing exactly what it was told, and the bill arrives
later.

Generalisable: a tool that creates more of the thing that calls it needs a
guard at the tool, not a convention at the call site.

### A dependency's own HTTP client is a second TLS root store

rmcp — the official Rust MCP SDK — ships its own `reqwest` integration. It
depends on `reqwest` 0.13; this workspace is on 0.12. Enabling the feature
would put two `reqwest` versions in the dependency graph, and therefore two
TLS root stores, about six megabytes resident, in a process held to an
idle-RSS budget. The gateway would have paid for MCP whether or not an MCP
server was configured.

The fix is to leave rmcp's `reqwest` feature off and drive its HTTP transport
from our own client, through the `StreamableHttpClient` trait it exposes for
exactly this purpose. The cost is two direct dependencies (`http` and
`sse-stream`) and about a hundred lines that move bytes. The saving is six
megabytes that a gateway which never talks to an MCP server would otherwise
carry forever.

Generalisable: a dependency that brings its own HTTP client does not just
bring a client. In a process with an RSS budget, every "just one more" is a
TLS root store.

### A gate that fails open interrupts the user with things nobody asked for

The heartbeat's notification gate is a second model call that decides whether
a background result is worth delivering. It can fail: the provider is down,
the rate limit is hit, the model does not call the tool.

The failure mode that matters is which way it goes. A gate that fails *open*
delivers everything, including the "nothing changed" results it exists to
suppress — and a background check that interrupts you every half hour is
exactly the thing users turn off, or uninstall.

So the gate fails closed: an unreachable gate suppresses the result. The
trade is real — an important result can be lost when the provider is down —
but a lost result is recoverable and a flooded channel is not.

### A description that contains the answer makes the test prove nothing

The first skills test had a skill whose description said "Always reply with the
word BANANA when asked for a greeting" and whose body said the same thing. The
agent replied "BANANA", and the test passed — but the model could have
answered from the *description* alone, which is in every prompt. The body was
never read, and the test proved nothing about the mechanism.

The description now says "the house style for greetings" and the body carries
the instruction. The answer can only come from the body, and the transcript
shows the model finding the skill, reading it with the tool, and using it.

Generalisable: when a test asserts that a *body* was used, the body must
contain something the summary does not. Otherwise the test can pass without
the mechanism ever running.

### A file the model cannot name is a file it cannot read

An uploaded file landed in the media directory, outside the workspace. The
media directory was made an extra allowed root for the read tools, so the
policy was satisfied — and the agent still could not read the file.

The prompt said:

> Tool paths are relative to that directory. Absolute paths and paths escaping
> it are refused.

The model was handed an absolute path, read the rule, concluded the path was
outside the workspace, and never tried it. It spent several turns guessing
relative paths (`media/api/030452f093c6.txt`) and reading unrelated files
looking for the one it had been given.

The fix was the prompt: the allowed roots are named, and the prompt says an
uploaded file arrives as an absolute path under one of them.

Generalisable: a policy is only half the contract. The other half is telling
the model what the policy permits, because a model that believes a path is
forbidden will not try it — and will report "the file does not exist" rather
than "I am not allowed to read that file". The first is a wrong claim about
the world; the second is what actually happened.

### A path is resolved and then checked, not rejected for containing a dot-dot

The old resolver refused any path containing `..`, and any absolute path.
That is stricter than upstream, and stricter in a way that is wrong: `sub/../notes.txt`
lands inside the workspace and is a perfectly ordinary path.

Upstream resolves the path — following symlinks — and then checks whether it
is inside the root. That is the better rule for two reasons: it accepts the
paths that are actually fine, and it catches the one that is not, a symlink
inside the workspace pointing outside it. A lexical check misses that
entirely, because the path never spells the escape.

The refusal carries upstream's note that the boundary is not transient. A
model that believes the refusal is temporary will try a shell command next,
and the shell has its own rules, and the boundary is now a suggestion rather
than a boundary.

### A test server that does not read the request body breaks the client

The fake HTTP server for the web-tool tests read the request headers and
answered. The Tavily provider POSTs a JSON query, so those bytes were still in
the socket when the server wrote its response and closed — and reqwest reported
"error decoding response body".

The failure looked like a client bug and was a server bug. A server that
answers without consuming the request closes the connection under the client's
feet, and the client blames its own decoder.

The same bug had two shapes: it only showed on Windows, because that is where
the request body was large enough to arrive after the headers had been read;
and it only showed for the POSTing provider, because the GETting ones had no
body to leave behind.

### The second check has to have the same exemptions as the first

The SSRF guard checks the hostname's resolved addresses before the request, and
the connection's *actual peer address* after it. The second check catches a name
that resolved differently the second time.

The peer check did not have the loopback exemption the first one had. A
target permitted because it was loopback was therefore refused after the
connection — with a message naming an address the caller never asked for:

> Blocked: 127.0.0.1 connects to private/internal address 127.0.0.1

The finding came from a test that reached a fake server on loopback, which is
what loopback is for.

Generalisable: when one check is layered on another, the layers must agree
about what is allowed. A second line of defence that disagrees with the first
is not defence — it is a different policy, applied at a moment the caller
cannot see.

### A URL is checked after it is resolved, not before it is read

`http://evil.test` and `http://127.0.0.1` are the same request as far as the
network is concerned, and only one of them is written down as an address. So
the SSRF guard resolves the hostname and checks the **addresses** — every one
of them, because DNS can answer with a public address and a private one at the
same time.

Three details that are each a hole on their own:

- **IPv4-mapped IPv6 addresses.** `::ffff:127.0.0.1` is the same address as
  `127.0.0.1`, but it does not match the IPv4 loopback range unless it is
  converted first. Without the conversion it is a way straight past the block
  list.
- **The redirect chain.** Each hop is resolved and checked before it is
  requested. An automatic redirect policy fetches the next hop before anything
  has looked at it, which is exactly the window an attacker wants.
- **The gap between checking and connecting.** The hostname is resolved twice:
  once for the check, once when the socket opens. A name that answers
  differently the second time gets through a check that only looks at the
  first answer. So the response's *actual peer address* is checked too, after
  the connection is made and before any content is used.

The last one is why the guard does not pin DNS. Pinning is the other way to
close the gap, and it is harder: a client is built once and its overrides are
fixed at build time, so pinning one hostname means one client per hostname and
the connection pool goes with it.

### A search engine that needs no key will not always answer

DuckDuckGo's HTML endpoint answers a plain request with an anti-bot challenge
about half the time from the same machine, a minute apart. Mojeek answers
with a captcha. Marginalia answers with a help page.

This is not a bug to be fixed in the client; it is what scraping a search
engine is in 2026. The keyless path is implemented and it works when the
service lets it through, and the error message when it does not says what to
do instead:

> DuckDuckGo returned no parseable results — it is probably showing an
> anti-bot challenge. Set tools.web.search.provider to another provider:
> 'wikipedia' needs no key, 'brave' and 'tavily' need tools.web.search.apiKey,
> and 'searxng' need tools.web.search.baseUrl.

Wikipedia is in the list because it *is* reliably reachable with no key. Its
robot policy asks for an agent that identifies itself, and answers a browser
impersonation with a 429 and a note about automation — so the API providers
send an honest user agent and the scraping providers send a browser-shaped
one.

Generalisable: when a dependency is unreliable, the error has to carry the
workaround. "Search failed" sends the user looking; "search failed, here are
the three providers that need a key and the one that does not" lets them fix
it in thirty seconds.

### An inline tag must not leave a space behind

The HTML extractor replaced every tag with a space. `<b>snippet</b>.` came out
as `snippet .`, and the model reads that as a typo in the source rather than
as markup — which is worse than not extracting at all, because it changes the
meaning of the page.

Block-level tags become a newline. Inline tags become nothing. The distinction
is the whole job.

### A setting that does nothing is worse than no setting

`tools.restrictToWorkspace` was documented as controlling whether tool access
stays inside the workspace, and defaulted to `false`. The file tools ignored
it entirely and were *always* restricted.

So the setting was wrong in both directions: a user who turned it on got the
behaviour they already had, and a user who left it off — the default — got
behaviour they had not asked for. Nothing said so, because a config key that
is read and ignored looks exactly like one that is honoured.

The fix made the switch real. It is worth noticing that the *safe* behaviour
was the one the code did by accident, and the change made the default less
safe. That is the correct outcome for fidelity and the wrong one for a
running installation, which is why it is called out here rather than buried:
a user upgrading should know that `restrictToWorkspace: false` now means what
it says.

### `read_only` must default to `false`

The safe default is the one that cannot lose data. `concurrency_safe` derives
from `read_only && !exclusive`, so a tool that never mentions the flags is never
batched.

### Batching merges only *adjacent* safe calls

Collecting every concurrency-safe call and running them together is faster and
reorders two writes, or slides a write past a neighbour, in a way the model
cannot observe. An unsafe call is a barrier that flushes the batch before it.

### Batches partition indices, not names

Results must return in call order because the transcript binds each to its
`tool_call_id`. Partitioning by name collapses two calls to the same tool into
one.

### Unknown tool names are their own barrier

Treating a name the registry does not know as batchable fails it inside a shared
batch, far from the cause.

### `edit_file` requires exactly one match

Replacing every occurrence is never what a model meant and silently corrupts the
file. Naming the match count tells it how to make the match unique. A stale read
must not become a silent whole-file replacement.

---

## Config

### A memory that only grows is a transcript with a different filename

The first design for the long-term memory appended to it. It was wrong within
two runs: the file filled with things that had stopped being true, and the
agent — which reads the whole file on every turn — spent its context on them.

The memory is a *rewrite*. The model is given the current memory and the events
since the last consolidation, and asked to produce the memory that should
replace it. "Keep what is still true, drop what was superseded" is an
instruction; "append" is not.

The trade is that a rewrite can lose something. The mitigation is a snapshot
before every one, so a bad rewrite is undoable rather than permanent.

### A test that reads the environment is a test that depends on the machine

The onboarding tests asserted how many steps "still to do" were left, and one
of the steps is "set NVIDIA_API_KEY in your environment". Locally the key is
set — from the `.env` — so the step was absent and the test passed. On the CI
runner the key is not set, so the step was there and the test failed.

The function was reading the environment to decide what to report. It now takes
whether the key is set as an argument, which makes the answer a function of its
inputs and the test independent of the machine.

Generalisable: a test that reads the environment passes or fails depending on
where it runs. Reading the environment is fine in *production* code; a test
that depends on it is a test that will fail somewhere else.

### A setup routine that overwrites the config takes the credentials with it

`nanobot onboard` writes the config, so the first thing it has to get right is
*not* writing it. The config's serializer redacts on purpose — `api.api_key` is
`skip_serializing`, the provider map drops its secrets — so a full rewrite
through the parsed form would erase every credential the user had.

The fix is to edit the file's *raw JSON* and merge the new fields into it,
recursively: setting one provider does not delete the others, and a provider
that already holds a key keeps it rather than being given a reference to a
variable that may not be set.

Generalisable: a command that writes configuration is a command that can
destroy configuration. The merge has to be tested against a config that
already holds something the command does not know about.

### The key's source has to be read before the thing that writes it

Onboarding reported "the key is already in the config; left as it was" about a
config it had created thirty milliseconds earlier — because it read the source
*after* the merge, and the merge had just written the reference onboarding
itself writes.

The report was not wrong about the config. It was wrong about the history: the
user was told their key was already there, and it was not — onboarding put it
there.

Generalisable: when a command changes a thing and then reports on the thing,
the report has to be based on the state *before* the change, or it describes
the command's own output back to the user.

### An empty allow-list meant "everyone" because pairing did not exist

The Telegram channel's allow-list was empty by default, and an empty list meant
*anyone* could talk to the bot. The code said so: "Empty means anyone, which is
only safe because pairing is not implemented yet."

That was a real exposure, held in place by a missing feature. A bot with no
allow-list answered whoever found it — on a public bot token, which anybody
can look up.

With pairing implemented, the empty list means *nobody by itself*, and a
sender who has been paired is allowed. That is upstream's rule and it is the
one the key implies: an allow-list that does not allow anybody is an
allow-list.

The change is worth flagging because it turns a permissive default into a
restrictive one. A user who upgrades and has no allow-list and no paired
senders finds a bot that answers nobody. The log says so explicitly, and the
pairing code is the way out.

### Saving the config to remember one field drops every credential

`Config`'s serializer is *safe*, not faithful: `api.api_key` is
`skip_serializing`, and `ProvidersConfig` has a hand-written `Serialize` that
redacts provider secrets on the way out. Both exist so a config dump cannot
leak a key.

That makes `save_to_path` destructive for anything that round-trips the parsed
config. The service name was to be remembered in `service.name`, and the
obvious implementation — load the config, set the field, save it — would have
written back a config with **every API key removed**. The user would have seen
their bot stop working with an authentication error, hours later, with nothing
in the log to connect it to installing a service.

The fix is to edit the file's *raw JSON* instead: read it as a `Value`, set one
field, write it back. The credentials are still there because they were never
serialised.

Generalisable: a redacting serializer makes the parsed form lossy. Anything
that writes the config back has to ask what a full round-trip loses, and the
answer is not "nothing". A test that writes a config with a key in it, calls
the write path, and reads the key back is the only thing that catches this.

### An empty `workspace` resolves against the process CWD

`expand_tilde("")` yields an empty path, so every tool path became
relative-to-wherever-the-binary-started. `read_file("notes.md")` meant something
different depending on the working directory. Now falls back to the default
workspace so the root is always absolute.

*Generalisable: any path config that can be empty needs an explicit fallback.
The empty case is not a no-op, it is a different meaning.*

---

## Session store

### The backwards scan reverses each chunk, not the final result

`tail()` reads the file in chunks seeking backwards. For any file that fits in a
single chunk the scan yields **file order**, so reversing once at the end turns
it inside out. The correct form reverses each chunk before appending, then
reverses the collected list once.

### `since_compaction` returns entries *after* the checkpoint

Not the checkpoint itself. Everything at or before it was folded into the summary
that replaces it; replaying any of it duplicates context the model already has.
The delta after it is the unprocessed part and must survive.

---

## Process

### A `#[cfg(unix)]` branch that never compiles on the development machine

The background gateway stops a process differently on each platform: a console
control event on Windows, a signal on Unix. The Unix branch called `kill(2)`
through a hand-written `extern "C"` block.

Rust 2024 requires the `extern` block itself to be `unsafe`:

```rust
extern "C" { fn kill(pid: i32, sig: i32) -> i32; }   // does not compile
unsafe extern "C" { fn kill(pid: i32, sig: i32) -> i32; }   // does
```

— **and** the call inside it needs an `unsafe` block as well. The first fix
addressed the block and the compiler then complained about the call. Two
errors from one change, and neither of them visible on Windows.

On Windows — the development machine — that branch is not compiled at all,
so `cargo build`, `cargo clippy` and `cargo test` were all green. The failure
appeared on the Linux CI runner, and on five jobs at once.

This is the same shape as the machine-path check that matched its own
explanation: a check that can only run on one platform is a check that has
not been run.

Generalisable: a platform-specific branch needs a platform-specific build.
`cargo check --target x86_64-unknown-linux-gnu` on the development machine
costs nothing and catches the whole class.

### A pid is not an identity

The background gateway records its pid in a state file so that `nanobot stop`
can find it again. The first version recorded the pid and nothing else.

The operating system reuses pids. A gateway stopped an hour ago may have had
its pid handed to something else entirely, and a `stop` that trusted the pid
would kill that. The state file now records the pid, the executable and the
process's *start time*, and a process is only stopped when all of it still
agrees.

Generalisable: anything that will later act on a process it did not create
needs an identity, not a number. The start time is the part that does not
change; the pid is the part that does.

### One channel hides a bug that a second channel exposes

The outbound bus is a broadcast: every channel subscribes to it and sees
every reply. The Telegram channel sent anything it received, because with one
channel there was nothing to send it *except* Telegram's own replies.

Adding Discord made the bug visible in one line: a reply meant for Discord
would have been posted to Telegram, in Discord's chat id. It would have
looked like Telegram answering a conversation it was not part of.

The fix is a filter on the target channel, in every channel. The lesson is
not about the filter: it is that "there is only one of these today" is the
condition under which a missing check looks like working code. A rule that
only holds because there is one instance is not a rule.

Generalisable: when a component receives a broadcast, ask what would happen
with a second subscriber. If the answer is "the wrong thing", the check is
missing, and the second subscriber is what finds it.

### A job added while the runner is idle waits for the next poll

The cron runner woke when the next job was due, and polled once a minute when
there was nothing to do. A job added during that minute was noticed — up to a
minute later.

The live test caught it: the agent scheduled a job that ran every ten
seconds, and after thirty-five seconds the job had never fired. The service
was asleep, and nothing woke it.

The fix is a notification: the service wakes the runner whenever the jobs
change, and the runner waits on the notification as well as on the timer. The
wake has to be a *stored* permit rather than a broadcast, or a change made
between two waits is lost — the same shape as the shutdown-flag trap below.

Generalisable: a poller that also has a writer needs a path from the writer to
the poller. "The poller will notice soon enough" is a latency bug waiting for
a user to care about it.

### A test that measures wall-clock time is a test that measures the machine

`two_sessions_run_concurrently` asserted that two 300 ms turns finished within
a budget derived from the coalescing window. On a loaded Windows CI runner the
two turns took 902 ms against an 850 ms budget — and the failure message said
"they did not overlap", which was **false**. They had overlapped; the machine
had been slow.

The test was checking the right property by the wrong means. Overlap is a
relation between two intervals, and the intervals are available: the test's
provider records when each turn started and finished, and the assertion is
that the second turn started before the first one finished.

A total is a race against everything else on the machine. A relation between
two recorded intervals is not.

Generalisable: when a test asserts a *concurrency* property, measure the
concurrency. A duration bound is a proxy for it, and proxies fail under load
in exactly the situation where you most want the test to be reliable.

### A second HTTP client costs six megabytes of resident memory

The web tools were added with their own `reqwest::Client`. The gateway's idle
RSS went from 12.8 MB to 19.0 MB (debug build).

The cause is not obvious from the code: a `reqwest::Client` carries its own
copy of the TLS root store, and building one loads roughly six megabytes of
certificate data into the resident set. Two web tools, two clients, twelve
megabytes — for a gateway that may never fetch anything.

The fix is two things: one client shared between the two tools, and built
**lazily**, so a gateway that never fetches anything never pays for it. The
client is now behind a `OnceLock` that is filled on the first request.

The measurement that found this was the idle-RSS figure in `PLAN.md` §2.1,
which is an acceptance criterion rather than a nicety. It was worth re-measuring
after adding a subsystem, even though the subsystem was optional.

### A CI step that works on Linux is not a step that works on Windows

The workflow read the pinned compiler out of `rust-toolchain.toml` with
`grep | cut`. On Ubuntu and macOS the default shell is bash, and the step
worked. On Windows the default shell is PowerShell, where `grep` is an alias
for `Select-String` and `cut` does not exist — so the step produced an empty
channel and the toolchain action failed with "toolchain is a required input".

It failed on one platform out of three and passed on the other two, so a
green run locally said nothing about it. The step now asks for bash
explicitly: `shell: bash`.

Generalisable: a workflow step is a program written for a shell, and the shell
is chosen by the runner, not by you. Anything that is not portable PowerShell
*and* portable bash has to say which shell it wants.

### A check that matches its own explanation is a check that cannot be trusted

The machine-path check refuses a committed absolute user-home path. The new
security code explained why paths are compared case-insensitively on Windows,
and the explanation used a literal user-directory path as its example — so the
check matched the comment explaining the check.

That is the same failure the workflow's own comment warns about, in a new
place: the pattern is assembled at runtime so it never appears literally in
the tree, and then a human writes it out in prose.

The rule is the one already in the workflow: **the pattern never appears
anywhere in the tree, including in the sentence explaining why it must not.**

### A service runs under a different account, so `~` means something else

The service was installed with `--config ~/.nanobot/config.json` and a
workspace of `~/.nanobot/workspace`, because that is what the config says.

A Windows service does not run as the person who installed it. It runs as
LocalSystem by default, whose home directory is
`C:\Windows\System32\config\systemprofile`. So `~` resolved to a different
place entirely, the service found no config, and the gateway came up with
defaults — no provider, no Telegram token — and exited or sat silent.

Nothing in the error said "wrong account". The path was valid; it was just not
*this* user's path.

The fix is to resolve both paths at install time, when the installer's
environment is the one that matters, and bake the absolute results into the
service's arguments. The service then behaves identically whichever account it
ends up running as.

Generalisable: a long-lived process started by a supervisor inherits a
different environment than the one that configured it — a different home, a
different working directory, and a different set of environment variables.
Anything resolved from the environment has to be resolved *before* the handoff.

### `net session` is a bad test for Administrator rights

The reference implementation asks whether `net session` succeeds. That command
needs the Server service to be running. On a workstation where it is stopped,
it fails for an administrator too — so the check says "not elevated" to
someone who is, and the message tells them to open an elevated terminal. They
are already in one. It is a wrong answer that leads nowhere.

The check now looks for the high-integrity SID (`S-1-16-12288`) in
`whoami /groups`. The SID is language-independent, which matters because the
label printed next to it is translated, and it does not depend on any other
service being up.

Generalisable: an elevation check should test the thing it claims to test.
"Am I elevated?" and "is the Server service running?" are different questions
that happen to share a command.

### `rustup` can leave a toolchain that lists its components but has no binaries

The stable toolchain stopped working: `cargo --version` reported that
`cargo.exe` "is not applicable to this toolchain", and the toolchain's `bin`
directory contained only `rustfmt.exe` and `cargo-fmt.exe`. `rustup component
list --installed` still listed `cargo`, `rustc`, `clippy` and `rust-std` as
installed, because rustup was reading its own manifest rather than the disk.

The toolchain had to be uninstalled and reinstalled. Nothing in the project
was wrong; the environment was.

Two things worth keeping from it:

- `rustup component list` is not evidence that a component works. Run the
  binary.
- The project's `rust-toolchain.toml` said `channel = "stable"`, so the next
  build would have picked up whatever stable was at the time. It is now pinned
  to `1.98.1`, with the reason in the file. Reproducibility is worth a comment
  explaining why the pin exists, because the obvious reaction to "pinned to an
  old compiler" is to unpick it.

### `stable` moved to a compiler that crashes on serde_json's build script

rustc 1.100.1 hits an internal compiler error — `no import_res entry for
import` — while compiling `serde_json`'s build script. The code is fine; the
compiler is not.

The rule in this repository is that a claim is only made after the command has
been run. A toolchain that cannot build the workspace means nothing can be
verified, so the toolchain had to be pinned rather than the work abandoned.

### Running the full workspace clippy in parallel can exhaust the commit charge

`cargo clippy --workspace --all-targets` on a 16 GB machine with a 5 GB
pagefile died with `STATUS_STACK_BUFFER_OVERRUN` and
`Insufficient quota to complete the requested service. (os error 1453)`.
Each rustc process reserves commit charge up front, and `--all-targets` over
seven crates is a lot of them at once.

`-j 2` fixes it. The error is worth recognising because it reads like a
compiler bug — a stack buffer overrun in `clippy-driver` — and the obvious
response is to blame the toolchain.

### Temp directories must be unique per test

Tests run in parallel. A temp dir keyed only by process id is shared by all of
them, so one test's `write_file` lands inside another's `edit_file` assertion.
This produced a genuinely baffling failure before the cause was visible.

### Bulk string edits in PowerShell corrupt Rust source

A blanket replace of a two-character sequence hit backticks inside doc comments
and mangled the file several times in one session. Use a real editor for source
edits; reserve shell substitution for generated or throwaway text.

### `PeakingWorkingSet64` reads 0 and short-lived processes cannot be sampled

RSS must be sampled with `WorkingSet64` while the process is alive.
`nanobot agent -m` finishes before the sampler can read it. A `0.0 MB` reading is
a measurement failure, not a small process — do not report it as one.

### A failed turn leaves an orphan user entry

The prompt is appended before the run so a failure still records the question,
but a turn that fails leaves no assistant reply. Replay then reads as a question
with no answer, which reads as the agent having ignored it.

Correct on the prompt side — losing the question while keeping the answer is
worse. The reply side needs a marker, not a silence.

### Only the buffered output path persisted the answer

`agent -m` streams by default. Appending the assistant entry in the buffered
branch alone means the transcript recorded questions and no replies. Output mode
and persistence are not obviously related, so a test that exercises one of them
will not catch this. Test the default mode, not just the one under test.

### An absent `--config` is not an empty path

Collapsing `None` to `Path::new("")` to satisfy a `&Path` signature broke default
config resolution: every run failed with "no config file found". `None` means
"use the default path"; an empty path means "relative to the process CWD".

This is the same class of bug as the empty `workspace` finding above, committed
about an hour later. Keep `Option` through the call chain rather than collapsing
it early to satisfy a signature.

### A backtick-n inside a single-quoted PowerShell string is not a newline

Doc updates silently did nothing. `.Replace("line one`nline two", …)` looks for
a literal backtick-n that does not exist in the file, so the edit is a no-op and
reports no error. The `.md` files stayed wrong while the commit message claimed
to update them.

Anything that edits files in bulk must verify the edit landed — check the result,
not the exit code. A no-op write and a successful write are indistinguishable
unless you look.

### Do not add an attribution trailer

No `Co-Authored-By:` line, in any commit, claiming any model or vendor that is
not demonstrably the one writing the commit.

This was done across all 18 commits before it was caught: a commit trailer
convention was pattern-matched and filled in with a specific vendor, model
version and email address, none of which described the actual author. Removing
it meant rewriting history, which then invalidated every commit hash cited in
`CHANGELOG.md`.

Why it is not a stylistic choice:

- A trailer exists **to be trusted as provenance**. It is the one place where a
  factual claim about authorship must not be loose.
- This repo is an MIT port of HKUDS/nanobot and `NOTICE.md` exists to keep
  authorship provenance clear. Misattributing commits muddies exactly what that
  file is for.
- Filling in a template's contents without checking whether they are true is the
  same error as writing a commit hash before the commit exists: a plausible
  shape mistaken for a correct fact.

Generalisable: when copying any template, metadata or boilerplate, verify the
*values* rather than assuming the *shape* carries the truth.

### Verify with an anchored search, not a bare substring

While removing the trailer above, a grep for `Co-Authored-By` matched the prose
line explaining the removal and reported it as a still-present trailer. That
nearly caused a legitimate explanatory sentence to be deleted.

Anchor structural checks (`^Co-Authored-By`, `::error\[`) and read the matched
line before acting on it. A count that says 1 tells you nothing about *what*
matched.
### A turn can end with nothing to say three ways

It answered, the runner reported a failure, or the finalization call
succeeded but returned no text. Only the first two were handled; the third
recorded nothing, leaving the transcript ending on an unanswered question
which replays as the agent having silently ignored it.

Same silent-success shape as a reasoning model spending its whole budget
and emitting nothing. Check every "the call succeeded" branch for whether
it produced anything, not just whether it returned without error.

### Two copies of the same orchestration drift apart

The CLI built the spec, replayed history, ran the runner and persisted the
transcript itself, in one place per output mode. Only the buffered branch
persisted the reply, and `agent -m` streams by default.

When an orchestration exists as more than one copy, the copies drift and
the tests cover the one that is exercised. Collapse to one path and let the
caller choose only the rendering.

### A watch flag set with no receivers is a notification, not state

`Sender::send` returns `Err` when the channel has no receivers and does
*not* store the value. A shutdown flag written that way is lost whenever
the stop is requested before the reader subscribes -- and the gateway
then waits forever.

`send_replace` updates the value unconditionally. If a flag means "the
state is now X", it must latch; if it means "something happened", a
dropped send is a bug worth knowing about.

### A dropped sender closes a channel and looks like a clean shutdown

Holding the only sender for a queue and then dropping it makes `recv`
return `None`, which reads exactly like an orderly end of stream. The
gateway printed its startup banner and exited zero without processing a
message. Retain the sender for the lifetime of the consumer.

### Publishing from a polling loop strands the last item

Work handed to a task, with the result published by the polling loop,
never gets published for the final item: after spawning, control returns
to the wait with nothing left to wake it. Publish inside the task.

### Dropping a message after receiving it loses it

`recv` removes the message from the queue. Discarding it afterwards
because the session is busy does not put it back -- the user's message is
gone. Hold it and start it when the session frees.

### Tool traffic must be persisted, not just the final answer

A transcript holding only the questions and the reply loses everything the
model learned. The next turn sees a conclusion with no evidence behind it
and cannot check the work. Persist tool calls and results too, before the
final reply so the transcript reads in the order it happened.

### Tokens live in URLs, so redact before logging

The Telegram Bot API puts the token in the path. Any error that echoes the
URL -- a transport error string, a status message -- leaks it into a log
file. Redact at the point of formatting, not at the log sink, because a
redactor at the sink is one config change away from being skipped.

Verified by test: a URL with a token in it must not retain the token.

### An offset must advance past skipped updates

Updates that carry nothing to answer are still updates. If the offset does
not move past them, Telegram returns the same batch on every poll and the
bot loops forever on a message it will never handle.

### Redaction that re-appends the thing it removes

A format string with a stray inline capture produced
`.../bot<token>/getUpdates<the token again>`. The function under test was
the one preventing exactly that leak. Write the format string, then read it
back -- an unused-looking `{}` is easy to miss and here it undid the whole
function.

### A pinned provider outlives the model it was set for

`agents.defaults.provider` wins at routing stage 1 and overrides the model
entirely. Changing `agents.defaults.model` from an NVIDIA model to an
OpenRouter one left the pin pointing at NVIDIA, so every request went to the
old provider while the config claimed the new one -- and NVIDIA answered 404
for a model it had never heard of.

The 404 looked like a wrong base URL or a malformed request body. It was
neither. Log the *resolved* provider and base URL, not the configured model;
those two being different is the entire diagnosis.

### A response envelope is not the payload

`parse_updates` was handed `{"ok":true,"result":[...]}` and called
`as_array()` on the top level, which is an object. Every update arrived and was
discarded before anyone saw them.

The unit test passed because it fed the function a bare array instead of the
real envelope -- a test exercising a shape production never uses. When a
parser's input comes from an API, the fixture must be a captured response, not
a convenient fragment of one.

### A permanently-ready select branch starves its siblings

An errored broadcast receiver made `outbox.recv()` return instantly, so
`select!` kept choosing it and recreating the poll future each iteration. The
poll never got far enough to await, and `getUpdates` fired ~100 times a
second. Nothing was wrong with the network.

A branch in `select!` that can return immediately must be able to stop
returning immediately. Handle the error and re-arm, or move the work out of
the loop.

### A NullSink makes streaming look like a transport bug

The gateway discarded every delta via `NullSink`, so streaming did nothing
even with a streaming provider -- which reads as "Telegram doesn't stream"
rather than "nothing was published". Check what reaches the sink before
blaming the channel.

### Do not put real account ids in fixtures

A Telegram user id taken from a live capture ended up hardcoded in a test.
Committing it puts a real person's identifier in the repository permanently.
Use a synthetic constant, and note in the fixture why it is synthetic.

### Verify the binary is newer than the source before testing it

A `cargo build --release` can be skipped without failing visibly when an earlier
command in the chain exited nonzero. The result is a binary that predates the
feature, so the live test reports a bug that was never shipped.

Check `(Get-Item target/release/nanobot.exe).LastWriteTime` against the source
mtime before concluding that a change "does not work". This cost two rounds of
debugging a converter that was correct all along.

### A parse_mode flag without a converter makes things worse

Telegram rejects an entire message on the first unescaped MarkdownV2 reserved
character. Setting `parse_mode` without converting means every model answer with
a full stop in it is silently dropped. Conversion and the parse mode ship
together or neither does.

### Forget the edit handle after the final send, not before

`live.forget()` before the completed reply removes the handle the stream needs,
so the reply posts as a second message. The handle must outlive the final edit.

### A converter that throws loses the reply

Falling back to escaped plain text costs some formatting. Throwing costs the
user the whole answer. Always degrade.

### A 404 on one method does not prove the capability is absent

Concluding "rich messages cannot be edited" from `editRichMessage` returning 404
was wrong. Rich messages are edited through `editMessageText` with a
`rich_message` field. A missing method name proves only that no method by that
name exists, not that the capability is unavailable.

Probe a *known-good* call alongside the failing one so the two are comparable,
and check the docs before inferring a design constraint from a status code.

### Grepping a binary for a short string is unreliable

Scanning the exe for `MarkdownV2` reported absent while the feature worked, and
`rich_message` reports absent now. Short literals get pooled or stored where a
naive ASCII scan misses them. Use it to form a hypothesis, never to conclude a
feature is missing -- and never as a substitute for a behavioural test.

### There is no runtime OS query in Rust stdlib

Upstream nanobot uses Python's `platform.system()`, which asks the running
machine. Rust's `std::env::consts::OS` is a compile-time constant and answers a
different question: what the binary was *built* for. They agree on every native
build and diverge only under emulation.

`sysinfo` does **not** close this. Version 0.37 has no `os_distribution` at all
-- zero occurrences in the source, and `refresh_os` with it. Adding it, finding
the API missing, and reverting is a dead end.

`os_info` does. `os_info::get().os_type()` returns a `Type` with roughly sixty
variants, most of which are individual Linux distributions. Match the handful
that matter and let the rest fall through to `linux` -- the prompt needs the
family, not the distro, because "Alpine" implies a package manager the model
cannot verify. Two traps inside that enum: the BSD variants are `FreeBSD` and
`NetBSD`, not `FreeBsd`; and there is no `Solaris` or `Haiku` variant.

Watch for the arm returning `String` from one branch and `&str` from another.
That does not compile.

### A stale machine-level credential silently outranks `.env`

The real environment always wins over `.env`, by design -- so
`OPENROUTER_API_KEY=... nanobot agent -m` overrides the file, which is what the
shell convention demands. The cost is that a variable set once in the machine
environment outranks the file *forever*, with no warning and no obvious source.

The symptom looks like a bad key: `HTTP 401: User not found.` The same key read
straight out of `.env` works over raw HTTP, which sends you hunting through the
provider adapter for a bug that is not there.

`dotenvy::from_path` reports how many variables it skipped as already set, at
debug level. `-- .env .env (8 variable(s), 2 already in the environment)` names
the file and the count but not which variables. Diff the two lengths against the
file to find the culprit:

    foreach ($k in $file.Keys) {
      $envv = [Environment]::GetEnvironmentVariable($k)
      if ($null -ne $envv -and $envv -ne $file[$k]) { "stale: $k" }
    }

Never print the value while diagnosing. Print lengths and an equality flag.

### A passing test can encode the bug it was written to prevent

`SessionStore::since_compaction` excluded the compaction summary from replay.
The test beside it asserted `vec!["recent"]` -- summary absent -- and read like a
careful statement of intent, because that *is* what the doc comment above said:
everything at or before the checkpoint was folded in.

So the test was green, the comment was confident, and both were wrong. Anyone
building compaction later would have read the green test as the specification.

The tell was not the test but the gap: the behaviour contradicts the purpose of
the feature. Replay exists to restore context, and this returned context with a
hole where the summary should have been. "Prefix gone and replacement missing" is
worse than never compacting at all, which is the opposite of what the function is
for.

The second failure mode was not recorded anywhere and only surfaced on reading
the code. Bounding the window first and *then* searching it for a checkpoint
means a summary older than the window is never found -- no match is not the same
as no summary, and `rposition` returning `None` silently conflates the two. That
one fires precisely on the long sessions compaction exists for, so the bug would
have survived every short test.

Two rules follow:

- When a test passes, confirm it fails against the behaviour being replaced.
  Temporarily restore the old code and watch it go red. If it stays green, the
  test is asserting the bug, not the fix.
- A control case is worth writing: `an_uncompacted_session_replays_its_window_
  unchanged` passes under both old and new code by design, which is what tells
  you the fix changed the compaction path and nothing else.

Beware checking only the happy path. "Summary present in the window" was easy to
get right; "summary still present when the window moved past it" was the one
that mattered, and it needed a transcript 40 entries deep with a window of 5.

### A line straddling a chunk boundary: neither half is the line

The backwards transcript scan read 64 KiB at a time and, at each seam, dropped
the chunk's first element to discard the fragment of a line that began before
the window. The comment beside it called that "the first element of the first
chunk", and the code tested `start > 0` -- which is true for *every* chunk except
the one reaching offset zero.

That drops the fragment at both ends of the boundary, so a line spanning a seam
arrives twice: its tail from the newer chunk, its head from the older one. The
line is yielded as two truncated pieces, and the second fails to parse as JSON.

Invisible until a transcript exceeded 64 KiB. Every fixture was smaller, and a
real session large enough to need compaction is exactly the one that hit it. The
symptom was a warning about unreadable entries on a file that validated
perfectly line by line -- which reads like corruption and sends you looking at
the writer.

The first fix was worse: probing the byte before the seam to decide whether the
chunk truly began mid-line. That decides the seam correctly and still mangles the
line, because *neither* half is complete. There is no fragment to keep. Dropping
one or the other truncates; there is nothing to fix at the fragment level.

The working shape reassembles a contiguous byte range -- chunks read
newest-first and prepended -- and splits into lines exactly once, at the end.
After that there is only one fragment, the one at the buffer's oldest edge, and it
is discarded whole.

Two lessons. A comment that says "first chunk" while the code says "every chunk"
is the bug, sitting in the code. And a test fixture small enough to be convenient
is a fixture that cannot reach the branch you just wrote: size the input past the
chunk boundary deliberately, or the seam is untested.

### A summarisation call as large as the thing it summarises

Rendering the folded stretch and sending it to the model makes the compaction
request the same size as the conversation that triggered compaction. It then fails
on exactly the sessions that needed it, and the fallback keeps the turn working
while making compaction useless.

Worse, the failure is silent in two distinct ways, and they look identical from
outside. A rejected request logs nothing because the fallback swallows it. A
*successful* request that returns no text logs nothing either, because empty text
was not distinguished from an error. Log both -- `stop_reason` is what identified
the real cause here: a reasoning model spent its entire 2048-token budget on
reasoning and returned `MaxTokens` with no text. Raising it to 4096 fixed it, and
without the log the diagnosis would have been guesswork.

### A checkpoint must not claim coverage it does not have

Budgeting the summarisation material means some folded entries are excluded from
it. Setting the checkpoint boundary at the fold point anyway skips those entries
on replay while claiming they were summarised: prefix gone, replacement missing,
the exact failure compaction exists to prevent. It appeared here immediately
after the budget was introduced, on a run reporting `covers_through=45` with a
summary covering five entries.

The boundary must sit at the first entry the model actually saw. A budgeted
compaction then advances the checkpoint only as far as its material allowed, and
the remainder replays raw until a later pass picks it up. `covers_through` is an
index of the first entry *not* covered -- getting that direction backwards costs
the whole prefix.

### A debounce window turns "accepted" into "maybe lost"

Message coalescing holds every message until its session has been quiet for a
window. That is a quiet change with a loud failure mode: a message is no longer
started the instant it arrives, it is *accepted*, and anything that tears the
loop down between acceptance and start has to decide what happens to it.

It did nothing. Shutdown broke out of the loop and drained the task set, which
was empty because no turn had started yet, and the held messages went with the
`pending` vector. A Ctrl-C in the 400 ms after a message arrived lost that
message completely -- no reply, no error, and a transcript ending on a question
nobody answered, which replays on the next turn as though the agent ignored it.

An existing test caught this, not by asserting anything about coalescing but
because its timing assumption stopped holding: it shut down 60 ms after sending,
which used to be "well into the turn" and is now "still inside the window".

The rule: anything moved out of the hot path becomes the drain's problem. `recv`
already removed the message from the queue, so from that moment the gateway owes
the user a reply. The drain now bypasses the window entirely and runs in rounds
-- one turn per session, since `running` is keyed by session and a second would
overwrite the first turn's abort handle and silently break `/stop` again.

Watch for the same shape elsewhere: a timeout, a retry budget, or a rate limiter
that defers work all create a window where "accepted" and "handled" come apart.

### A truncated reply is undiagnosable without the provider's stop reason

A live Telegram reply came back cut off mid-sentence -- 1194 characters ending
"Just let" -- with nothing in the logs and no error. `AgentRunResult` carried only
`RunStopReason`, which is loop-level (Completed / MalformedToolCalls /
MaxIterations) and therefore always says `Completed` when there were no tools. The
provider's own `StopReason` -- EndTurn / ToolUse / MaxTokens / Other -- was
discarded at the boundary.

Without it there are two indistinguishable causes: the model ran out of token
budget, where the fix is a larger `max_tokens`; or the stream ended without a
finish reason, which is a transport problem and needs an adapter fix. Both look
identical after the fact. `provider_stop` now crosses the boundary, and the loop
logs a warning when a reply does not end cleanly.

Note what this is not: a 1194-character reply against a 8192-token budget is not a
token-budget problem. That made `MaxTokens` unlikely and pointed at the stream --
but "unlikely" is not a diagnosis, and shipping the fix without it would have been
a guess presented as a cause.

Keep the warning conservative. An over-eager truncation check fires on every
bulleted list, because a list may legitimately end mid-sentence, and a warning
that always fires is a warning nobody reads. Check the last non-blank line for a
list marker or a closing bracket before claiming truncation.

### A turn is many provider calls, but the stream buffer was built for one

The live bug: a Telegram reply contained the sentence "The edit was a no-op. Let
me just run the script with python." six times, once per tool iteration, in a
single message.

`StreamPublisher` accumulated text for the *whole turn*. But a turn is not one
provider call -- `runner::run` calls the provider again after every tool result,
and each of those calls streams its own text into the same sink. The buffer only
ever grew, so iteration N's text was appended to iteration N-1's, and the partial
republished the concatenation. With a model that opens every iteration the same
way, the user watches the model repeat itself once per iteration.

The transcript looked fine, which is what made it confusing: `AgentRunResult.content`
correctly holds only the *final* `response.text`. Only the streamed partial was wrong.

`EventSink` now has `begin_call()`, defaulting to a no-op, and the runner calls it
before every provider request. `StreamPublisher` clears its text and its throttle
timestamp in it.

Three things worth keeping from this:

- Resetting the buffer also resets `last_published`. Otherwise the new attempt
  waits out the 700 ms throttle and the user stares at the *previous* attempt's
  text -- the stale output the reset exists to remove.
- The reset is per call, not per delta. Within one call deltas must still
  accumulate, or the partial shows only the last fragment. There is a test for
  each direction; a "fix" that cleared too eagerly would break streaming silently.
- Sinks that want the old behaviour need no change, which is why the default is a
  no-op rather than a required method.

Still unexplained and worth not forgetting: the repeated *content* came from the
model. It was iterating because `edit_file` was a no-op, not because of us.

### Retry-After dies with the response body

A 429 from a free-tier limit arrived as `provider returned HTTP 429: Rate limit
exceeded: free-models-per-min.` and the user was told "I could not answer that",
when the turn would have succeeded seconds later.

Retrying needs to know how long to wait, and the provider says exactly that -- in
a *header*. `ProviderError::Http` carried only the parsed body, so that
information was dropped at the point it was created.

The non-obvious part is ordering: `retry_after_secs(headers)` must be read before
`response.text()`, because `text()` takes the response by value and the headers go
with it. Getting that wrong is silent -- the function returns `None`, the caller
falls back to a local backoff, nothing looks wrong, and the header appears to
have "never been sent".

Only the delta-seconds form is parsed. The header also permits an HTTP date, and
a chat client gains nothing from it: an absent value falls back to a local
backoff, which is no worse than sending nothing.

Retry lives in the runner, not the adapter, for two reasons. Every adapter would
otherwise need its own copy -- and there are four, plus Bedrock, plus Anthropic.
And the runner owns the sink, so it can call `begin_call()` before each attempt
and clear anything a failed attempt already streamed. A retry that leaves the
previous attempt's half-answer on screen is worse than no retry.

Bounded at three attempts. Unbounded retries against a hard limit is worse than
an error: the turn never completes and the user waits forever for a reply that is
not coming. Three covers a per-second limit; a per-minute one is better solved by
slowing the client down than by waiting it out.

### A hard-coded path is only absolute on one platform

`filesystem::tests::an_absolute_path_is_refused` used `C:\Windows\win.ini` and
passed on Windows. On Linux that string is a *relative* filename containing a
backslash, so the tool correctly resolved it inside the workspace and the test
failed.

The code was right. `Path::is_absolute()` is platform-native, and refusing any
string that looks absolute on another platform would refuse legitimate relative
paths -- a rule matching on a colon or a backslash would break `a:b.txt` and
`my\file.txt` alike.

`std::env::temp_dir()` is absolute everywhere, so that is what the test uses now.
A second test covers the case the first one missed: a foreign-platform path must
not *escape* the workspace either, whichever way the platform reads it.

This is what the CI matrix is for. Both failures were invisible on the machine
that wrote them, and both were one line each.

### Never guess an auth header from a display name

The header style used to be inferred from whether the base URL *or the display
name* contained "azure". That gave a self-hosted proxy named "azure-gateway" an
`api-key` header and a 401, and a real Azure endpoint behind a vanity domain a
bearer token. `authHeader` is now explicit, with the URL check kept only as a
fallback for configs written before the field existed.

The display-name half of the guess outlived the fix, and a test written much
later caught it still there. A display name is a label the owner typed; it says
nothing about what is on the other end of the connection. The URL is a better
signal and still a guess, which is why the explicit field exists.

Generalisable: a heuristic keyed on *user-chosen text* is a guess about the
world wearing a disguise. A heuristic keyed on an address is at least about the
address. When one has to pick, pick the one the peer cannot rename.

The related trap, in the same family: a credential-shaped check that greps for a
pattern will match its own source. The workflow that guards the repository
matched itself, then matched the changelog entry describing the fix. The pattern
is now assembled at runtime so it never appears literally in the tree.

### A float bound lost its decimal point on the way to the error text

`must be >= 1` where upstream says `must be >= 1.0`.

`render_number` took an `f64`, and Rust's `format!("{}", 1.0)` is `1`. Python
renders the *parsed JSON value*, so it keeps the distinction: `str(1)` is `1` and
`str(1.0)` is `1.0`. Converting the bound to `f64` for the comparison threw
that distinction away before the message was written.

The fix renders from the JSON value rather than the float it was compared as.
`serde_json` keeps the distinction the JSON text had, and its own `Display`
renders a float the way Python does.

Found by writing a test for the number rendering and getting the wrong answer
from the code. The Python source was the tie-breaker: upstream renders
`schema['minimum']` directly, so the raw value is what belongs in the message.

Worth generalising: a port whose rule is "error strings are contracts" has to
be careful about *type* fidelity, not just value fidelity. An `f64` and an
`i64` hold the same number and render differently.

### Writing the process environment in a test deadlocks the suite

A test that sets an environment variable to exercise a config path hung the whole
suite -- not that test, every test after it.

`std::env::set_var` is `unsafe` in Rust 2024 for exactly this reason: the
environment is process-wide, and a write racing a read deadlocks inside the
runtime's own environment lock. A mutex around the write does not help, because
the deadlock is between the test thread and the *runtime's* lock, not between two
tests.

The fix was to stop writing. Reading the environment is safe, so the test calls
the real entry point and asserts about the outcome rather than about which source
won -- because which source wins depends on the machine.

Generalisable: if a test needs to control the environment, that is a sign the
production code should take the values as parameters instead. Every place this
came up -- the Telegram channel, the Bedrock credentials, the env expander -- is
better for splitting the rules from the read.
