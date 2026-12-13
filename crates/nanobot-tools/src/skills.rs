//! The skill tool.
//!
//! How the agent finds and reads a skill. The prompt carries each skill's
//! name, description and path; the tool is how the agent gets the body.

use async_trait::async_trait;
use nanobot_skills::SkillsLoader;
use serde_json::{Map, Value};

use crate::tool::{Tool, ToolResult};

/// Lists and reads skills.
pub struct SkillTool {
    loader: std::sync::Arc<SkillsLoader>,
}

impl SkillTool {
    /// Builds the tool.
    pub fn new(loader: std::sync::Arc<SkillsLoader>) -> Self {
        Self { loader }
    }
}

#[async_trait]
impl Tool for SkillTool {
    fn name(&self) -> &str {
        "skill"
    }

    fn description(&self) -> &str {
        "List the available skills, or read one. \
         A skill is a markdown file that explains how to do something; \
         read it before doing that something. \
         action='list' needs nothing; action='read' needs a name."
    }

    fn parameters(&self) -> &Map<String, Value> {
        static SCHEMA: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
        SCHEMA.get_or_init(|| {
            serde_json::from_value(serde_json::json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "read"],
                        "description": "What to do: list the skills, or read one."
                    },
                    "name": {
                        "type": "string",
                        "description": "REQUIRED when action='read'. The skill's name."
                    }
                },
                "required": ["action"],
                "additionalProperties": false
            }))
            .expect("the skill schema is valid")
        })
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value) -> ToolResult {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("list")
            .trim()
            .to_lowercase();
        match action.as_str() {
            "list" => self.list(),
            "read" => self.read(&args),
            other => ToolResult::err(format!("Unknown action: {other}. Use list or read.")),
        }
    }
}

impl SkillTool {
    /// Lists the skills.
    fn list(&self) -> ToolResult {
        let summary = self.loader.summary();
        if summary.is_empty() {
            return ToolResult::ok("No skills are installed.");
        }
        ToolResult::ok(summary)
    }

    /// Reads one skill.
    fn read(&self, args: &Value) -> ToolResult {
        let Some(name) = args.get("name").and_then(Value::as_str).map(str::trim) else {
            return ToolResult::err("name is required when action='read'.");
        };
        match self.loader.load(name) {
            Some(skill) => ToolResult::ok(skill.body),
            None => ToolResult::err(format!("No skill named '{name}'.")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::SkillTool;
    use crate::tool::Tool;
    use nanobot_skills::SkillsLoader;
    use serde_json::json;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    fn write_skill(root: &Path, name: &str, description: &str, body: &str) {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).expect("create");
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {description}\n---\n\n{body}\n"),
        )
        .expect("write");
    }

    fn tool() -> (SkillTool, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let root: PathBuf = dir.path().join("workspace");
        write_skill(&root.join("skills"), "demo", "A demo.", "Do it.");
        let loader = Arc::new(SkillsLoader::new(&root, None, Vec::new()));
        (SkillTool::new(loader), dir)
    }

    #[tokio::test]
    async fn the_skills_are_listed() {
        let (tool, _dir) = tool();
        let listed = tool.execute(json!({ "action": "list" })).await;
        assert!(!listed.is_error, "{}", listed.content);
        assert!(listed.content.contains("**demo**"), "{}", listed.content);
    }

    #[tokio::test]
    async fn a_skill_is_read() {
        let (tool, _dir) = tool();
        let read = tool
            .execute(json!({ "action": "read", "name": "demo" }))
            .await;
        assert!(!read.is_error, "{}", read.content);
        assert!(read.content.contains("Do it."), "{}", read.content);
    }

    #[tokio::test]
    async fn reading_a_missing_skill_says_so() {
        let (tool, _dir) = tool();
        let read = tool
            .execute(json!({ "action": "read", "name": "missing" }))
            .await;
        assert!(read.is_error);
        assert!(read.content.contains("No skill named"), "{}", read.content);
    }

    #[tokio::test]
    async fn reading_without_a_name_is_refused() {
        let (tool, _dir) = tool();
        let read = tool.execute(json!({ "action": "read" })).await;
        assert!(read.is_error);
        assert!(
            read.content.contains("name is required"),
            "{}",
            read.content
        );
    }

    #[tokio::test]
    async fn an_unknown_action_is_refused() {
        let (tool, _dir) = tool();
        let result = tool.execute(json!({ "action": "frobnicate" })).await;
        assert!(result.is_error);
        assert!(
            result.content.contains("Unknown action"),
            "{}",
            result.content
        );
    }
}
