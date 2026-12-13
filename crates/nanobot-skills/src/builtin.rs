//! The skills that ship with nanobot.
//!
//! Embedded in the binary rather than read from disk, so they are there
//! whatever the installation looks like. The files are real markdown, in
//! `skills/<name>/SKILL.md`, and they are parsed with the same parser a
//! user's own skill goes through — a built-in that the parser cannot read is
//! a bug the user would never see.

use crate::types::{Skill, SkillSource};

/// One embedded skill.
#[derive(Debug, Clone, Copy)]
pub struct BuiltinSkill {
    /// The skill's name.
    pub name: &'static str,
    /// The whole file, frontmatter included.
    pub content: &'static str,
}

/// Every built-in skill.
pub static BUILTINS: &[BuiltinSkill] = &[
    BuiltinSkill {
        name: "cron",
        content: include_str!("../skills/cron/SKILL.md"),
    },
    BuiltinSkill {
        name: "github",
        content: include_str!("../skills/github/SKILL.md"),
    },
    BuiltinSkill {
        name: "memory",
        content: include_str!("../skills/memory/SKILL.md"),
    },
    BuiltinSkill {
        name: "skill-creator",
        content: include_str!("../skills/skill-creator/SKILL.md"),
    },
    BuiltinSkill {
        name: "summarize",
        content: include_str!("../skills/summarize/SKILL.md"),
    },
    BuiltinSkill {
        name: "tmux",
        content: include_str!("../skills/tmux/SKILL.md"),
    },
    BuiltinSkill {
        name: "weather",
        content: include_str!("../skills/weather/SKILL.md"),
    },
];

/// The built-in skills, parsed.
///
/// A built-in that does not parse is skipped with a warning rather than
/// failing the whole load: the user's own skills matter more than ours.
pub fn load() -> Vec<Skill> {
    let mut skills = Vec::with_capacity(BUILTINS.len());
    for builtin in BUILTINS {
        let Some(document) = crate::types::parse_document(builtin.content) else {
            tracing::warn!(skill = builtin.name, "a built-in skill could not be parsed");
            continue;
        };
        if !crate::types::valid_metadata(&document.metadata, builtin.name) {
            tracing::warn!(
                skill = builtin.name,
                "a built-in skill has invalid metadata"
            );
            continue;
        }
        skills.push(Skill {
            name: builtin.name.to_string(),
            description: document
                .metadata
                .description
                .clone()
                .unwrap_or_default()
                .trim()
                .to_string(),
            // There is no file on disk for a built-in. The path is empty
            // because the body is already loaded.
            path: std::path::PathBuf::new(),
            source: SkillSource::Builtin,
            body: document.body,
            requires: document.metadata.requires.unwrap_or_default(),
        });
    }
    skills
}

#[cfg(test)]
mod tests {
    use super::{BUILTINS, load};
    use crate::types::{SkillSource, valid_metadata};

    #[test]
    fn every_built_in_skill_parses() {
        for builtin in BUILTINS {
            let document = crate::types::parse_document(builtin.content)
                .unwrap_or_else(|| panic!("{} does not parse", builtin.name));
            assert!(
                valid_metadata(&document.metadata, builtin.name),
                "{} has invalid metadata",
                builtin.name
            );
            assert!(
                !document.body.is_empty(),
                "{} has an empty body",
                builtin.name
            );
        }
    }

    #[test]
    fn the_built_ins_are_loaded() {
        let skills = load();
        assert_eq!(skills.len(), BUILTINS.len());
        assert!(
            skills
                .iter()
                .all(|skill| skill.source == SkillSource::Builtin)
        );
    }

    #[test]
    fn a_built_in_skill_carries_a_description() {
        let skills = load();
        for skill in skills {
            assert!(
                !skill.description.is_empty(),
                "{} has no description",
                skill.name
            );
        }
    }
}
