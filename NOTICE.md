# Third-Party Notices

`nanobot-rs` is an independent Rust reimplementation. It is not affiliated with
or endorsed by HKUDS or the open-vibe project.

---

## HKUDS/nanobot

This project reimplements the behavior of **nanobot v0.3.5**.

- Repository: https://github.com/HKUDS/nanobot
- License: MIT
- Copyright (c) 2025-present Xubin Ren and the nanobot contributors

nanobot is used here as the **behavioral specification** for the following
observable contracts:

- Configuration schema, key names, and camelCase/snake_case alias behavior
- Tool names, JSON Schemas, parameter casting, and validation semantics
- Slash-command names, dispatch tiers, and lifecycle modes
- Provider registry names, model-matching precedence, and API surfaces
- On-disk formats for sessions, memory, and cron jobs
- Error message strings surfaced to the model

No source code from HKUDS/nanobot has been copied into this repository. The
implementation is written from scratch in Rust against the documented and
observed behavior.

---

## open-vibe/nanobot-rs

Channel implementations and the Windows service wrapper in this project are
**derived from** open-vibe/nanobot-rs.

- Repository: https://github.com/open-vibe/nanobot-rs
- License: MIT
- Copyright (c) 2026 open-vibe contributors

Specifically derived:

- `src/channels/telegram.rs` → `crates/nanobot-channel-telegram`
- `src/channels/discord.rs` → `crates/nanobot-channel-discord`
- `src/channels/slack.rs` → `crates/nanobot-channel-slack`
- `src/channels/email.rs` → `crates/nanobot-channel-email`
- `src/channels/feishu.rs` → `crates/nanobot-channel-feishu`
- `src/channels/dingtalk.rs` → `crates/nanobot-channel-dingtalk`
- `src/channels/whatsapp.rs` → `crates/nanobot-channel-whatsapp`
- `src/channels/qq.rs` → `crates/nanobot-channel-qq`
- `src/channels/mochat.rs` → `crates/nanobot-channel-mochat`
- `src/service/windows.rs` → `crates/nanobot-gateway/src/service/windows.rs`

The `Tool` trait and tool-registry behavior are **not** derived from that
project — see `PLAN.md` §4.2 for why its trait is insufficient. Those are
written from HKUDS/nanobot's `agent/tools/base.py`.

---

## Vendored dependencies

`lark-websocket-protobuf` (Feishu/Lark) is unmaintained upstream. A patched
copy is vendored via `[patch.crates-io]`, as open-vibe/nanobot-rs also does.
The patch and its provenance are documented in
`crates/nanobot-channel-feishu/PATCHES.md`.