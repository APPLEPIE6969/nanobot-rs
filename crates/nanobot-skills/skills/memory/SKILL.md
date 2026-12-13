---
name: memory
description: Search past conversations in the agent's history log. Use when the user asks what was said earlier, what happened last week, or when you need to recall something outside the current session.
---

# Memory

The history log is a file of append-only JSONL, one entry per event, with a
`cursor`, a `timestamp` and the `content`. It is **not** loaded into the
context: it is too large for that, and most of it is irrelevant to most
turns.

## Finding it

The path is in the system prompt. Search *that* path — a project-relative
`memory/history.jsonl` belongs to a different workspace and will not contain
what you are looking for.

## Searching it

`grep` is enough for most questions:

```
grep -i "invoice" <history-log-path>
grep -n "deploy" <history-log-path> | tail -20
```

For a phrase with spaces, quote it. For a pattern, use `grep -E`.

The entries are JSONL, so one line is one event. A hit gives you the line;
read it with `read_file` to see the whole entry.

## What it is for

- "What did we decide about the pricing?" — a question about a past session.
- "When did I last deploy?" — a question about an event.
- The user referring to something they told you three days ago.

## What it is not for

The current session's own history is already in the context. Do not go
looking for it in the log — and if a question is about *this* conversation,
answer it from the conversation.

## Reading the result

Quote what you found and say when it was said. "On Tuesday you said we would
wait until the API was stable" is an answer; a bare paraphrase loses the
part the user cares about.
