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