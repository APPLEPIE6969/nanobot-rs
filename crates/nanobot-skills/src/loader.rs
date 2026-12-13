//! The skill loader.
//!
//! Skills are discovered from three places, in the order upstream uses:
//! the workspace's own `skills` directory, a plugin's `skills` directory, and
//! the skills shipped with nanobot. A skill in a higher-priority place wins:
//! the workspace's `demo` shadows the built-in `demo`, because the user's own
//! version is the one they meant.
//!
//! Discovery is lazy in the sense that matters: the list carries a name, a
//! description and a path, and the body is read only when the agent asks for
//! it. A workspace with fifty skills does not put fifty skill bodies into
//! every request.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::types::{
    Requires, Skill, SkillSource, invoked_skills, parse_document, relative_path, valid_metadata,
};

/// Discovers and loads skills.
#[derive(Debug, Clone)]
pub struct SkillsLoader {
    workspace: PathBuf,
    builtin_dir: Option<PathBuf>,
    disabled: BTreeSet<String>,
}

impl SkillsLoader {
    /// Builds a loader.
    ///
    /// `builtin_dir` is `None` for a build with no built-in skills.
    pub fn new(
        workspace: impl Into<PathBuf>,
        builtin_dir: Option<PathBuf>,
        disabled: Vec<String>,
    ) -> Self {
        Self {
            workspace: workspace.into(),
            builtin_dir,
            disabled: disabled
                .into_iter()
                .map(|name| name.trim().to_lowercase())
                .filter(|name| !name.is_empty())
                .collect(),
        }
    }

    /// The workspace the loader looks in.
    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// Every skill, whether or not it is enabled.
    ///
    /// A skill that cannot be parsed is skipped rather than failing the load:
    /// one malformed file in a directory should not cost the user every other
    /// skill.
    pub fn list_all(&self) -> Vec<Skill> {
        let mut skills: Vec<Skill> = Vec::new();
        let mut seen: BTreeSet<String> = BTreeSet::new();

        let roots = [
            (self.workspace.join("skills"), SkillSource::Workspace),
            (self.workspace.join("plugins"), SkillSource::Plugin),
        ];
        for (root, source) in roots {
            for skill in self.entries_in(&root, source) {
                if seen.insert(skill.name.clone()) {
                    skills.push(skill);
                }
            }
        }
        if let Some(builtin) = &self.builtin_dir {
            for skill in self.entries_in(builtin, SkillSource::Builtin) {
                if seen.insert(skill.name.clone()) {
                    skills.push(skill);
                }
            }
        }

        skills
            .into_iter()
            .filter(|skill| !self.disabled.contains(&skill.name.to_lowercase()))
            .collect()
    }

    /// The skills that are enabled and usable.
    ///
    /// "Usable" means the requirements are met: a skill that needs a command
    /// that is not installed is not offered, because the agent would try it and
    /// fail.
    pub fn list_available(&self) -> Vec<Skill> {
        self.list_all()
            .into_iter()
            .filter(|skill| {
                skill.is_available(&|bin| command_exists(bin), &|key| {
                    std::env::var_os(key).is_some_and(|value| !value.is_empty())
                })
            })
            .collect()
    }

    /// One skill by name.
    pub fn load(&self, name: &str) -> Option<Skill> {
        self.list_all().into_iter().find(|skill| skill.name == name)
    }

    /// The skills a message explicitly invokes.
    pub fn invoked_by(&self, text: &str) -> Vec<String> {
        let available: Vec<String> = self
            .list_available()
            .into_iter()
            .map(|skill| skill.name)
            .collect();
        invoked_skills(text, &available)
    }

    /// The instructions for the skills a message invokes.
    pub fn context_for(&self, text: &str) -> String {
        let mut parts: Vec<String> = Vec::new();
        for name in self.invoked_by(text) {
            if let Some(skill) = self.load(&name) {
                if !skill.body.is_empty() {
                    parts.push(format!("### Skill: {name}\n\n{}", skill.body));
                }
            }
        }
        if parts.is_empty() {
            return String::new();
        }
        format!(
            "[Active Skills — instructions for this user turn]\n{}\n[/Active Skills]",
            parts.join("\n\n---\n\n")
        )
    }

    /// The summary the prompt carries.
    ///
    /// Name, description and path — not the body. The model reads the body
    /// with `read_file` when it decides the skill applies, which is what keeps
    /// the prompt small when there are many skills.
    pub fn summary(&self) -> String {
        let all = self.list_all();
        if all.is_empty() {
            return String::new();
        }
        let mut sections: Vec<String> = Vec::new();
        for (label, source, root) in [
            (
                "Workspace skills",
                SkillSource::Workspace,
                self.workspace.join("skills"),
            ),
            (
                "Agent Plugin skills",
                SkillSource::Plugin,
                self.workspace.join("plugins"),
            ),
        ] {
            let entries: Vec<&Skill> = all.iter().filter(|skill| skill.source == source).collect();
            if entries.is_empty() {
                continue;
            }
            let mut lines = vec![format!("### {label} (`skills`)")];
            for skill in entries {
                let available = skill.is_available(&|bin| command_exists(bin), &|key| {
                    std::env::var_os(key).is_some_and(|value| !value.is_empty())
                });
                let suffix = if available {
                    String::new()
                } else {
                    let missing = skill.missing(&|bin| command_exists(bin), &|key| {
                        std::env::var_os(key).is_some_and(|value| !value.is_empty())
                    });
                    if missing.is_empty() {
                        " (unavailable)".to_string()
                    } else {
                        format!(" (unavailable: {missing})")
                    }
                };
                lines.push(format!(
                    "- **{}** — {}{suffix}  `{}`",
                    skill.name,
                    skill.description,
                    relative_path(&root, &skill.path)
                ));
            }
            sections.push(lines.join("\n"));
        }
        if let Some(builtin) = &self.builtin_dir {
            let entries: Vec<&Skill> = all
                .iter()
                .filter(|skill| skill.source == SkillSource::Builtin)
                .collect();
            if !entries.is_empty() {
                let mut lines = vec!["### Built-in skills (`skills`)".to_string()];
                for skill in entries {
                    lines.push(format!(
                        "- **{}** — {}  `{}`",
                        skill.name,
                        skill.description,
                        relative_path(builtin, &skill.path)
                    ));
                }
                sections.push(lines.join("\n"));
            }
        }
        sections.join("\n\n")
    }

    /// The skills in one directory.
    fn entries_in(&self, root: &Path, source: SkillSource) -> Vec<Skill> {
        let Ok(entries) = std::fs::read_dir(root) else {
            return Vec::new();
        };
        let mut skills = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let file = path.join("SKILL.md");
            let Ok(content) = std::fs::read_to_string(&file) else {
                continue;
            };
            let Some(document) = parse_document(&content) else {
                tracing::warn!(skill = name, path = %file.display(), "a skill file could not be parsed");
                continue;
            };
            if !valid_metadata(&document.metadata, name) {
                tracing::warn!(skill = name, path = %file.display(), "a skill file has invalid metadata");
                continue;
            }
            skills.push(Skill {
                name: name.to_string(),
                description: document
                    .metadata
                    .description
                    .clone()
                    .unwrap_or_default()
                    .trim()
                    .to_string(),
                path: file,
                source,
                body: document.body,
                requires: document.metadata.requires.unwrap_or(Requires::default()),
            });
        }
        skills.sort_by(|left, right| left.name.cmp(&right.name));
        skills
    }
}

/// Whether a command is on `PATH`.
fn command_exists(name: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| {
        let candidate = dir.join(name);
        candidate.is_file()
    })
}

#[cfg(test)]
mod tests {
    use super::SkillsLoader;
    use std::path::{Path, PathBuf};

    /// Writes a skill into a directory.
    fn write_skill(root: &Path, name: &str, description: &str, body: &str) {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).expect("create");
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {description}\n---\n\n{body}\n"),
        )
        .expect("write");
    }

    fn workspace() -> (PathBuf, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        (dir.path().join("workspace"), dir)
    }

    #[test]
    fn a_skill_in_the_workspace_is_found() {
        let (root, _dir) = workspace();
        write_skill(&root.join("skills"), "demo", "A demo.", "Do it.");
        let loader = SkillsLoader::new(&root, None, Vec::new());

        let skills = loader.list_all();
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].name, "demo");
        assert_eq!(skills[0].description, "A demo.");
        assert_eq!(skills[0].body, "Do it.");
    }

    #[test]
    fn a_skill_with_invalid_metadata_is_skipped() {
        let (root, _dir) = workspace();
        // The frontmatter's name does not match the directory.
        let dir = root.join("skills/demo");
        std::fs::create_dir_all(&dir).expect("create");
        std::fs::write(
            dir.join("SKILL.md"),
            "---\nname: other\ndescription: x\n---\nbody\n",
        )
        .expect("write");
        let loader = SkillsLoader::new(&root, None, Vec::new());
        assert!(loader.list_all().is_empty());
    }

    #[test]
    fn a_workspace_skill_shadows_a_builtin_one() {
        let (root, dir) = workspace();
        write_skill(&root.join("skills"), "demo", "The workspace one.", "w");
        let builtin = dir.path().join("builtin");
        write_skill(&builtin, "demo", "The builtin one.", "b");
        let loader = SkillsLoader::new(&root, Some(builtin), Vec::new());

        let skills = loader.list_all();
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].description, "The workspace one.");
    }

    #[test]
    fn a_disabled_skill_is_not_listed() {
        let (root, _dir) = workspace();
        write_skill(&root.join("skills"), "demo", "A demo.", "Do it.");
        let loader = SkillsLoader::new(&root, None, vec!["demo".to_string()]);
        assert!(loader.list_all().is_empty());
    }

    #[test]
    fn a_skill_is_loaded_by_name() {
        let (root, _dir) = workspace();
        write_skill(&root.join("skills"), "demo", "A demo.", "Do it.");
        let loader = SkillsLoader::new(&root, None, Vec::new());
        assert_eq!(
            loader.load("demo").map(|skill| skill.body),
            Some("Do it.".to_string())
        );
        assert!(loader.load("missing").is_none());
    }

    #[test]
    fn a_dollar_reference_loads_the_skill_into_the_context() {
        let (root, _dir) = workspace();
        write_skill(&root.join("skills"), "demo", "A demo.", "Do it.");
        let loader = SkillsLoader::new(&root, None, Vec::new());

        let context = loader.context_for("please $demo now");
        assert!(context.contains("### Skill: demo"), "{context}");
        assert!(context.contains("Do it."), "{context}");
        assert!(context.contains("[Active Skills"), "{context}");
    }

    #[test]
    fn a_message_without_a_reference_has_no_skill_context() {
        let (root, _dir) = workspace();
        write_skill(&root.join("skills"), "demo", "A demo.", "Do it.");
        let loader = SkillsLoader::new(&root, None, Vec::new());
        assert!(loader.context_for("just a question").is_empty());
    }

    #[test]
    fn the_summary_lists_the_skills_without_their_bodies() {
        let (root, _dir) = workspace();
        write_skill(&root.join("skills"), "demo", "A demo.", "Do it.");
        let loader = SkillsLoader::new(&root, None, Vec::new());

        let summary = loader.summary();
        assert!(summary.contains("**demo**"), "{summary}");
        assert!(summary.contains("A demo."), "{summary}");
        // The body is read on demand, not carried in the summary.
        assert!(!summary.contains("Do it."), "{summary}");
    }

    #[test]
    fn a_skill_needing_a_missing_command_is_unavailable() {
        let (root, _dir) = workspace();
        let dir = root.join("skills/needs-git");
        std::fs::create_dir_all(&dir).expect("create");
        std::fs::write(
            dir.join("SKILL.md"),
            "---\nname: needs-git\ndescription: d\nrequires:\n  bins: [definitely-not-a-real-command]\n---\nbody\n",
        )
        .expect("write");
        let loader = SkillsLoader::new(&root, None, Vec::new());

        assert_eq!(loader.list_all().len(), 1);
        assert!(loader.list_available().is_empty());
        let summary = loader.summary();
        assert!(summary.contains("unavailable"), "{summary}");
    }
}
