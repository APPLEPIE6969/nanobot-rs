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

**Thanks.** open-vibe/nanobot-rs is the project that made a Rust nanobot worth
attempting, and it was the reference this one was set up against. Its channel
implementations were assessed as worth taking rather than rewriting, and the
plan at the time said so. Its `Tool` trait was looked at closely and deliberately
**not** used: it lacks `cast_params` and the `read_only` / `concurrency_safe` /
`exclusive` markers, and its validator ignores `additionalProperties`, union
types, `nullable`, and `minItems`/`maxItems`, so `Tool` and the schema validation
here are ported from nanobot's `tools/base.py` instead. Both of those points were
checked against open-vibe's source when this notice was written.

**No file in this repository is a verbatim copy of an open-vibe file.** An earlier
version of this notice asserted a file-by-file derivation map naming crates that do
not exist here (`nanobot-channel-telegram`, `nanobot-gateway`, and a vendored
`lark-websocket-protobuf` patch). None of those paths are in this tree, and
publishing the map would have been a false statement about provenance.

### Derived work: the Windows service wrapper

One file here **was** written by reading open-vibe's
`src/service/windows.rs` and re-implementing it:

- `crates/nanobot-cli/src/service/windows.rs`

It drives the same NSSM command lines (`nssm install`, `nssm set`, `nssm start`,
`nssm stop`, `nssm remove`) with the same NSSM parameters (`Application`,
`AppParameters`, `AppDirectory`, `AppStdout`, `AppStderr`, `AppRotateFiles`,
`AppRotateOnline`, `AppExit`, `ObjectName`, `Start`), because those *are* the
contract with NSSM and the service control manager. The structure, the error
hints, and the "marked for deletion" handling follow the reference.

It is not a copy: the command-line construction was split into pure functions
that are unit-tested, the elevation check uses the high-integrity SID rather
than `net session`, the CLI surface is clap rather than open-vibe's, and the
config and workspace paths are baked into the service arguments as absolute
paths — a decision the reference does not make, and one that matters (see
`TRAPS.md`).

For the record, and without making anything of it: comparing every non-trivial,
non-comment line of this repository's Rust sources against open-vibe's, the
matches are boilerplate of the kind two people writing Rust against the same
domain produce anyway:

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

### Derived work: the Discord channel

One crate here **was** written by reading open-vibe's `src/channels/discord.rs`
and re-implementing it:

- `crates/nanobot-channel-discord/src/lib.rs`

The Discord Gateway protocol is the contract with Discord, not with open-vibe:
the identify payload, the heartbeat interval, the reconnect behaviour and the
`429` retry are Discord's, and the reference gets them right. The structure —
a Gateway WebSocket for inbound events, the REST API for replies, a typing
indicator task per channel — follows the reference.

It is not a copy: the allow-list follows this port's rule that **an empty
list allows nobody** (the reference allows everyone), pairing goes through
this port's `PairingStore` rather than a module-level global, the channel
takes an `InboundSink` instead of publishing to a bus it owns, the outbound
bus is filtered by target channel, the attachment download is asynchronous
rather than blocking the runtime, and the channel is its own crate rather
than a module in a single crate.

### Derived work: the Discord and Slack channels

Two crates here **were** written by reading open-vibe's
`src/channels/discord.rs` and `src/channels/slack.rs` and re-implementing
them:

- `crates/nanobot-channel-discord/src/lib.rs`
- `crates/nanobot-channel-slack/src/lib.rs`

The protocols are the contracts with Discord and Slack, not with open-vibe:
the Gateway identify payload and heartbeat, the `429` retry, the Socket Mode
envelope acknowledgement, and the two-token split are theirs, and the
reference gets them right. The structure — a WebSocket for inbound events,
the REST API for replies — follows the reference.

They are not copies: the allow-list follows this port's rule that **an empty
list allows nobody** (the reference allows everyone), pairing goes through
this port's `PairingStore` rather than a module-level global, the channels
take an `InboundSink` instead of publishing to a bus they own, the outbound
bus is filtered by target channel, attachment downloads are asynchronous
rather than blocking the runtime, and each channel is its own crate rather
than a module in a single crate.

### A note on how far that comparison goes

A line-level comparison cannot distinguish "written independently" from "read the
reference, then rewrote it". Both produce a file with almost no identical lines.
So the claim being made here is the narrow one: no file is textually copied from
open-vibe. Whether any part was informed by reading it first is not something this
method settles, and it is not worth over-claiming in either direction — the credit
above stands either way.

---

## Vendored dependencies

None. No `[patch.crates-io]` entries and no vendored third-party source are present
in this repository. Vendoring `lark-websocket-protobuf` was at one point
anticipated for a Feishu channel, following open-vibe's need for it. There is no
Feishu channel here, and nothing is vendored.