# Third-Party Notices

`nanobot-rs` is an independent Rust reimplementation. It is not affiliated with or
endorsed by HKUDS or the open-vibe project.

---

## HKUDS/nanobot

This project reimplements the behaviour of **nanobot v0.3.5**.

- Repository: https://github.com/HKUDS/nanobot
- License: MIT
- Copyright (c) 2025-present Xubin Ren and the nanobot contributors

nanobot is used here as the **behavioural specification** for the following
observable contracts:

- Configuration schema, key names, and camelCase/snake_case alias behaviour
- Tool names, JSON Schemas, parameter casting, and validation semantics
- Slash-command names, dispatch tiers, and lifecycle modes
- Provider registry names, model-matching precedence, and API surfaces
- On-disk formats for sessions, memory, and cron jobs
- Error message strings surfaced to the model

---

## open-vibe/nanobot-rs

- Repository: https://github.com/open-vibe/nanobot-rs
- License: MIT
- Copyright (c) 2026 open-vibe contributors

**Consulted as a reference implementation.** When this workspace was set up,
open-vibe's channel implementations were assessed as worth taking rather than
rewriting, and open-vibe's `Tool` trait was **deliberately rejected**: it lacks
`cast_params` and the `read_only` / `concurrency_safe` / `exclusive` markers, and
its validator ignores `additionalProperties`, union types, `nullable`, and
`minItems`/`maxItems`. `Tool` and the schema validation here are ported from
nanobot's `tools/base.py` instead. Both of those claims were checked against
open-vibe's source when this notice was written.

**No file in this repository is a copy of an open-vibe file.** An earlier version
of this notice asserted a file-by-file derivation map naming crates that do not
exist here (`nanobot-channel-telegram`, `nanobot-gateway`, and a vendored
`lark-websocket-protobuf` patch). None of those paths are in this tree, and
publishing the map would have been a false statement about provenance.

What can actually be demonstrated is weaker, and is stated as such. Comparing every
non-trivial, non-comment line of this repository's Rust sources against every such
line in open-vibe's, the highest match on any file is boilerplate of the kind two
people writing Rust against the same domain produce anyway:

```rust
use serde_json::{Map, Value};
use async_trait::async_trait;
#[derive(Debug, Clone, PartialEq, Eq)]
.and_then(Value::as_array)
let status = response.status();
```

`PLAN.md` §4.2 also records that open-vibe's `Tool` trait was **deliberately not**
taken: it lacks `cast_params`, the `read_only` / `concurrency_safe` / `exclusive`
markers, and its validator ignores `additionalProperties`, union types,
`nullable`, and `minItems`/`maxItems`. `Tool` and the schema validation here are
ported from nanobot's `tools/base.py` instead.

### Known limit of the above

A line-level comparison cannot distinguish "written independently" from "read and
then rewritten". Someone who works from a reference implementation produces a file
with almost no identical lines while still being derived in spirit.

So the accurate claim is the narrow one: **no file here is textually copied from
open-vibe.** Whether any part was derived by reading it first is not something a
line matcher can settle, and this notice does not claim to have settled it. If you
know that some of it was, the honest fix is to say which parts in this section —
not to leave a file map that has never been true.

---

## Vendored dependencies

None. No `[patch.crates-io]` entries and no vendored third-party source are present
in this repository. Vendoring `lark-websocket-protobuf` was at one point
anticipated for a Feishu channel, following open-vibe's need for it. There is no
Feishu channel here, and nothing is vendored.