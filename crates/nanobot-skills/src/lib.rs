//! Agent skills.
//!
//! A skill is a markdown file — `SKILL.md` — that teaches the agent how to do
//! something: how to use a particular tool, how to follow a procedure, how to
//! write in a house style. It is the extension mechanism that needs no code
//! change: a user drops a directory into their workspace and the agent can
//! use it.
//!
//! The discovery is *progressive*. The prompt carries each skill's name,
//! description and path — not its body — and the agent reads the body with
//! `read_file` when it decides the skill applies. A workspace with fifty
//! skills does not put fifty skill bodies into every request.
//!
//! A message may also name a skill directly, with `$skill-name`. The skill's
//! instructions are then loaded into the context for that turn.

pub mod builtin;
pub mod loader;
pub mod types;

pub use builtin::{BUILTINS, BuiltinSkill};
pub use loader::SkillsLoader;
pub use types::{
    Requires, Skill, SkillDocument, SkillMetadata, SkillSource, invoked_skills, parse_document,
    valid_metadata, valid_name,
};
