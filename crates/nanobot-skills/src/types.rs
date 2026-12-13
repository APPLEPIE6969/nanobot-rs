//! The skill data model.
//!
//! A skill is a markdown file — `SKILL.md` — that teaches the agent how to
//! do something: how to use a particular tool, how to follow a procedure, how
//! to write in a house style. The file's YAML frontmatter carries the name and
//! description; the body is the instruction.
//!
//! The frontmatter is a *contract*, so it is parsed with a YAML parser rather
//! than with a hand-rolled reader. A skill author who writes a nested map
//! should get what they wrote.

use std::path::{Path, PathBuf};

use serde::Deserialize;

/// Where a skill came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillSource {
    /// The workspace's own `skills` directory.
    Workspace,
    /// A plugin's `skills` directory.
    Plugin,
    /// The skills shipped with nanobot.
    Builtin,
}

impl SkillSource {
    /// The name as upstream writes it.
    pub fn as_str(self) -> &'static str {
        match self {
            SkillSource::Workspace => "workspace",
            SkillSource::Plugin => "plugin",
            SkillSource::Builtin => "builtin",
        }
    }
}

/// What a skill needs to be usable.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Requires {
    /// Programs that must be on `PATH`.
    #[serde(default)]
    pub bins: Vec<String>,
    /// Environment variables that must be set.
    #[serde(default)]
    pub env: Vec<String>,
}

/// A skill's frontmatter.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct SkillMetadata {
    /// The skill's name. Must match the directory name.
    #[serde(default)]
    pub name: Option<String>,
    /// What the skill does. Shown to the model when it chooses.
    #[serde(default)]
    pub description: Option<String>,
    /// What the skill needs.
    #[serde(default)]
    pub requires: Option<Requires>,
    /// Whether the skill is always in the context.
    #[serde(default)]
    pub always: bool,
}

/// A loaded skill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    /// The skill's name — the directory it lives in.
    pub name: String,
    /// What it does.
    pub description: String,
    /// The file it came from.
    pub path: PathBuf,
    /// Where it came from.
    pub source: SkillSource,
    /// The instruction, without the frontmatter.
    pub body: String,
    /// What it needs.
    pub requires: Requires,
}

impl Skill {
    /// Whether the skill's requirements are met.
    ///
    /// The check is at load time rather than at use time, so a skill whose
    /// tooling is missing is reported as unavailable instead of failing
    /// halfway through a task.
    pub fn is_available(
        &self,
        path_lookup: &dyn Fn(&str) -> bool,
        env_lookup: &dyn Fn(&str) -> bool,
    ) -> bool {
        self.requires.bins.iter().all(|bin| path_lookup(bin))
            && self.requires.env.iter().all(|key| env_lookup(key))
    }

    /// What is missing, in words.
    pub fn missing(
        &self,
        path_lookup: &dyn Fn(&str) -> bool,
        env_lookup: &dyn Fn(&str) -> bool,
    ) -> String {
        let mut missing: Vec<String> = Vec::new();
        for bin in &self.requires.bins {
            if !path_lookup(bin) {
                missing.push(format!("the '{bin}' command"));
            }
        }
        for key in &self.requires.env {
            if !env_lookup(key) {
                missing.push(format!("the {key} environment variable"));
            }
        }
        missing.join(", ")
    }
}

/// The frontmatter and the body of a skill file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillDocument {
    /// The frontmatter.
    pub metadata: SkillMetadata,
    /// The body.
    pub body: String,
}

/// Splits a skill file into its frontmatter and its body.
///
/// Returns `None` when the file has no frontmatter or the frontmatter is not
/// a YAML mapping — both of which mean the file is not a skill.
pub fn parse_document(content: &str) -> Option<SkillDocument> {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let rest = content
        .strip_prefix("---\n")
        .or_else(|| content.strip_prefix("---\r\n"))?;
    // The frontmatter ends at the next `---` on its own line.
    let mut frontmatter = String::new();
    let mut body = String::new();
    let mut in_frontmatter = true;
    for line in rest.lines() {
        if in_frontmatter && (line.trim_end() == "---" || line.trim_end() == "...") {
            in_frontmatter = false;
            continue;
        }
        if in_frontmatter {
            frontmatter.push_str(line);
            frontmatter.push('\n');
        } else {
            body.push_str(line);
            body.push('\n');
        }
    }
    if in_frontmatter {
        // No closing marker: the file is not a skill.
        return None;
    }
    let value: serde_json::Value = yaml_serde::from_str(&frontmatter).ok()?;
    let metadata: SkillMetadata = serde_json::from_value(value).ok()?;
    Some(SkillDocument {
        metadata,
        body: body.trim().to_string(),
    })
}

/// Whether the metadata satisfies the identity contract.
///
/// The name has to match the directory, be at most 64 characters, and look
/// like a slug. The description has to be present and short enough to be
/// worth showing the model.
pub fn valid_metadata(metadata: &SkillMetadata, name: &str) -> bool {
    let description_ok = metadata
        .description
        .as_deref()
        .map(|description| {
            let trimmed = description.trim();
            !trimmed.is_empty() && trimmed.chars().count() <= 1024
        })
        .unwrap_or(false);
    metadata.name.as_deref() == Some(name)
        && name.chars().count() <= 64
        && valid_name(name)
        && description_ok
}

/// Whether a name looks like a skill name.
///
/// Lower-case letters, digits and dashes, starting and ending with a letter
/// or a digit. The same rule upstream uses.
pub fn valid_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 64 {
        return false;
    }
    let bytes = name.as_bytes();
    let alnum = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    if !alnum(bytes[0]) || !alnum(bytes[bytes.len() - 1]) {
        return false;
    }
    bytes.iter().all(|byte| alnum(*byte) || *byte == b'-')
}

/// The skills a message explicitly invokes.
///
/// A `$name` reference in the text. The reference has to be at the start of a
/// word — `$` preceded by a letter or a digit is part of a shell variable, not
/// a skill invocation.
pub fn invoked_skills(text: &str, available: &[String]) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut found: Vec<String> = Vec::new();
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] != b'$' {
            index += 1;
            continue;
        }
        // The character before the `$` must not be a word character.
        if index > 0 && (bytes[index - 1].is_ascii_alphanumeric() || bytes[index - 1] == b'_') {
            index += 1;
            continue;
        }
        let start = index + 1;
        let mut end = start;
        while end < bytes.len()
            && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_' || bytes[end] == b'-')
        {
            end += 1;
        }
        if end == start {
            index += 1;
            continue;
        }
        let name = &text[start..end];
        if available.iter().any(|known| known == name) && !found.iter().any(|seen| seen == name) {
            found.push(name.to_string());
        }
        index = end;
    }
    found
}

/// The relative path of a skill file inside its root.
pub fn relative_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::{
        Requires, SkillDocument, SkillMetadata, invoked_skills, parse_document, valid_metadata,
        valid_name,
    };

    #[test]
    fn a_skill_document_is_split_into_frontmatter_and_body() {
        let content = "---\nname: demo\ndescription: A demo skill.\n---\n\nDo the thing.\n";
        let document = parse_document(content).expect("a document");
        assert_eq!(document.metadata.name.as_deref(), Some("demo"));
        assert_eq!(
            document.metadata.description.as_deref(),
            Some("A demo skill.")
        );
        assert_eq!(document.body, "Do the thing.");
    }

    #[test]
    fn a_file_without_frontmatter_is_not_a_skill() {
        assert!(parse_document("# Just markdown\n").is_none());
        assert!(parse_document("---\nname: demo\n").is_none());
    }

    #[test]
    fn frontmatter_that_is_not_yaml_is_not_a_skill() {
        assert!(parse_document("---\n: : :\n\tbad\n---\nbody\n").is_none());
    }

    #[test]
    fn the_requirements_are_read() {
        let content = "---\nname: demo\ndescription: d\nrequires:\n  bins: [git, rg]\n  env: [TOKEN]\n---\nbody\n";
        let document = parse_document(content).expect("a document");
        let requires = document.metadata.requires.expect("requirements");
        assert_eq!(requires.bins, vec!["git".to_string(), "rg".to_string()]);
        assert_eq!(requires.env, vec!["TOKEN".to_string()]);
    }

    #[test]
    fn a_null_requirements_block_is_tolerated() {
        let content = "---\nname: demo\ndescription: d\nrequires: null\n---\nbody\n";
        let document = parse_document(content).expect("a document");
        assert!(document.metadata.requires.is_none());
    }

    #[test]
    fn the_metadata_has_to_match_the_directory_name() {
        let metadata = SkillMetadata {
            name: Some("demo".to_string()),
            description: Some("A demo.".to_string()),
            ..Default::default()
        };
        assert!(valid_metadata(&metadata, "demo"));
        assert!(!valid_metadata(&metadata, "other"));
    }

    #[test]
    fn a_skill_needs_a_description() {
        let metadata = SkillMetadata {
            name: Some("demo".to_string()),
            ..Default::default()
        };
        assert!(!valid_metadata(&metadata, "demo"));
    }

    #[test]
    fn a_name_has_to_look_like_a_slug() {
        for name in ["demo", "a", "a-b-c", "x1"] {
            assert!(valid_name(name), "{name}");
        }
        for name in ["", "Demo", "-demo", "demo-", "demo_x", "a b"] {
            assert!(!valid_name(name), "{name}");
        }
    }

    #[test]
    fn a_dollar_reference_invokes_a_skill() {
        let available = vec!["demo".to_string(), "other".to_string()];
        assert_eq!(invoked_skills("please $demo now", &available), vec!["demo"]);
        assert_eq!(
            invoked_skills("$demo and $other", &available),
            vec!["demo".to_string(), "other".to_string()]
        );
        // The same skill twice is one skill.
        assert_eq!(invoked_skills("$demo $demo", &available), vec!["demo"]);
        // A skill that does not exist is not invoked.
        assert!(invoked_skills("$missing", &available).is_empty());
    }

    #[test]
    fn a_dollar_inside_a_word_is_not_an_invocation() {
        // `foo$bar` is one word, not a reference.
        let available = vec!["bar".to_string()];
        assert!(invoked_skills("foo$bar", &available).is_empty());
    }

    #[test]
    fn a_reference_that_is_not_a_skill_name_is_not_an_invocation() {
        // Skill names are lower-case slugs, so `$PATH` is a shell variable
        // however it is spelled.
        let available = vec!["demo".to_string()];
        assert!(invoked_skills("echo $PATH", &available).is_empty());
    }

    #[test]
    fn a_document_round_trips() {
        let document = SkillDocument {
            metadata: SkillMetadata {
                name: Some("demo".to_string()),
                description: Some("d".to_string()),
                requires: Some(Requires::default()),
                always: false,
            },
            body: "body".to_string(),
        };
        assert_eq!(document.metadata.name.as_deref(), Some("demo"));
    }
}
