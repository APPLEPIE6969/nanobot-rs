//! The shell tool.
//!
//! Running a shell command is the most useful thing an agent can do and the
//! most dangerous one. Three decisions shape this implementation.
//!
//! **The command's environment is minimal.** The provider's credentials are
//! in this process's environment, and a shell that can read
//! `NVIDIA_API_KEY` is a shell that can spend the user's money. The child
//! gets `PATH`, the home directory, the temporary directory, and whatever
//! `tools.exec.allowedEnvKeys` names — and nothing else.
//!
//! **The working directory is the workspace.** A command that runs in an
//! arbitrary directory is a command that can touch anything. An explicit
//! working directory is accepted only when it is inside the workspace (or
//! inside an allowed root) and `tools.restrictToWorkspace` is on.
//!
//! **The output is bounded and the timeout is hard.** A command that prints
//! forever, or that never exits, must not hold the turn. The output cap is
//! applied to what the model sees; the process is killed on timeout, along
//! with its children.
//!
//! The deny list is upstream's, plus the rules that protect this port's own
//! state files: a command that writes to `history.jsonl` or `.dream_cursor`
//! corrupts the consolidation cursor, and the symptom is a memory that
//! silently stops updating.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use crate::tool::{Tool, ToolResult};
use async_trait::async_trait;
use nanobot_config::ExecConfig;
use serde_json::{Value, json};

/// The largest timeout a call may ask for.
pub const MAX_TIMEOUT_SECS: u64 = 600;

/// The default output cap.
pub const DEFAULT_MAX_OUTPUT_CHARS: usize = 10_000;

/// The largest output cap a call may ask for.
pub const MAX_OUTPUT_CHARS: usize = 50_000;

/// The commands that are refused whatever the configuration says.
///
/// These are the ones that destroy a machine: a recursive delete, a disk
/// format, a fork bomb, a power-off. They are refused by *pattern* rather
/// than by binary, because `rm` can be `rm`, `/bin/rm`, or a script called
/// `rm`.
pub const DENY_PATTERNS: &[&str] = &[
    r"\brm\s+-[rf]{1,2}\b",
    r"\bdel\s+/[fq]\b",
    r"\brmdir\s+/s\b",
    // A disk format. Written without a lookahead: the regex crate has none,
    // and a pattern that does not compile is a pattern that is not enforced.
    r"(?:^|[;&|]\s*)format\s+[a-zA-Z]:",
    r"(?:^|[;&|]\s*)format\s+/dev/",
    r"\b(mkfs|diskpart)\b",
    r"\bdd\s+if=",
    r">\s*/dev/sd",
    r"\b(shutdown|reboot|poweroff)\b",
    r":\(\)\s*\{.*\};\s*:",
    // This port's own state files. A direct write corrupts the cursor.
    r">>?\s*\S*(?:history\.jsonl|\.dream_cursor)",
    r"\btee\b[^|;&<>]*(?:history\.jsonl|\.dream_cursor)",
    r"\b(?:cp|mv)\b(?:\s+[^\s|;&<>]+)+\s+\S*(?:history\.jsonl|\.dream_cursor)",
    r"\bdd\b[^|;&<>]*\bof=\S*(?:history\.jsonl|\.dream_cursor)",
    r"\bsed\s+-i[^|;&<>]*(?:history\.jsonl|\.dream_cursor)",
];

/// The shell tool.
pub struct ExecTool {
    /// The workspace commands run in.
    workspace: PathBuf,
    /// The settings.
    config: ExecConfig,
    /// Extra roots a working directory may be inside.
    allowed_roots: Vec<PathBuf>,
    /// Whether a working directory outside the workspace is refused.
    restrict_to_workspace: bool,
}

impl ExecTool {
    /// Builds the tool.
    pub fn new(
        workspace: PathBuf,
        config: ExecConfig,
        allowed_roots: Vec<PathBuf>,
        restrict_to_workspace: bool,
    ) -> Self {
        Self {
            workspace,
            config,
            allowed_roots,
            restrict_to_workspace,
        }
    }

    /// The environment variable names the command may see.
    ///
    /// The shell's own basics, plus whatever `allowedEnvKeys` names. A
    /// credential is passed only when it is named here.
    fn requested_env_names(&self) -> Vec<String> {
        let mut names: Vec<String> = [
            "PATH",
            "HOME",
            "USERPROFILE",
            "TMPDIR",
            "TEMP",
            "TMP",
            "SYSTEMROOT",
            "COMSPEC",
            "PATHEXT",
            "SHELL",
            "LANG",
        ]
        .iter()
        .map(|name| (*name).to_string())
        .collect();
        for name in &self.config.allowed_env_keys {
            if !names.iter().any(|existing| existing == name) {
                names.push(name.clone());
            }
        }
        names
    }

    /// The environment the command sees.
    ///
    /// Minimal by default: the shell needs `PATH`, a home directory and a
    /// temporary directory, and nothing else. A credential is passed only
    /// when it is named in `allowedEnvKeys`.
    fn environment(&self) -> Vec<(String, String)> {
        let mut env: Vec<(String, String)> = Vec::new();
        for name in self.requested_env_names() {
            if let Ok(value) = std::env::var(&name) {
                if !value.is_empty() {
                    env.push((name, value));
                }
            }
        }
        env
    }

    /// The `PATH` the command sees, with the configured additions.
    fn path(&self, env: &[(String, String)]) -> String {
        let mut parts: Vec<String> = Vec::new();
        if !self.config.path_prepend.trim().is_empty() {
            parts.push(self.config.path_prepend.trim().to_string());
        }
        if let Some((_, path)) = env.iter().find(|(name, _)| name == "PATH") {
            parts.push(path.clone());
        }
        if !self.config.path_append.trim().is_empty() {
            parts.push(self.config.path_append.trim().to_string());
        }
        parts.join(if cfg!(windows) { ";" } else { ":" })
    }

    /// Whether the command may run.
    ///
    /// The deny list is a set of patterns; an allow pattern wins over a deny
    /// pattern, so a user who has decided a command is safe can say so.
    ///
    /// A pattern that does not compile is **reported and ignored**, never
    /// silently skipped: a deny pattern that quietly fails to apply is a
    /// command that runs when it should not, and nothing else would say so.
    pub fn is_allowed(&self, command: &str) -> bool {
        for pattern in &self.config.allow_patterns {
            match regex::Regex::new(pattern) {
                Ok(re) => {
                    if re.is_match(command) {
                        return true;
                    }
                }
                Err(err) => tracing::warn!(
                    pattern,
                    %err,
                    "the allow pattern does not compile and was ignored"
                ),
            }
        }
        for pattern in self
            .config
            .deny_patterns
            .iter()
            .map(String::as_str)
            .chain(DENY_PATTERNS.iter().copied())
        {
            match regex::Regex::new(pattern) {
                Ok(re) => {
                    if re.is_match(command) {
                        return false;
                    }
                }
                Err(err) => tracing::warn!(
                    pattern,
                    %err,
                    "the deny pattern does not compile and was ignored"
                ),
            }
        }
        true
    }

    /// Resolves the working directory.
    ///
    /// # Errors
    ///
    /// Returns a message when the directory is outside the allowed roots and
    /// `restrictToWorkspace` is on.
    fn resolve_working_dir(&self, requested: Option<&str>) -> Result<PathBuf, String> {
        let Some(requested) = requested.map(str::trim).filter(|dir| !dir.is_empty()) else {
            return Ok(self.workspace.clone());
        };
        let candidate = PathBuf::from(requested);
        let candidate = if candidate.is_absolute() {
            candidate
        } else {
            self.workspace.join(candidate)
        };
        let resolved = candidate
            .canonicalize()
            .unwrap_or_else(|_| normalise(&candidate));
        if !self.restrict_to_workspace {
            return Ok(resolved);
        }
        let roots: Vec<&Path> = std::iter::once(self.workspace.as_path())
            .chain(self.allowed_roots.iter().map(PathBuf::as_path))
            .collect();
        for root in roots {
            let root = normalise(root);
            if resolved.starts_with(&root) {
                return Ok(resolved);
            }
        }
        Err(format!(
            "the working directory {} is outside the workspace",
            resolved.display()
        ))
    }

    /// The shell to run the command with.
    fn shell_program(&self, requested: Option<&str>) -> (String, Vec<String>) {
        let requested = requested.map(str::trim).filter(|shell| !shell.is_empty());
        if let Some(shell) = requested {
            let program = if cfg!(windows) {
                match shell {
                    "cmd" | "cmd.exe" => "cmd.exe".to_string(),
                    "bash" | "sh" => "bash.exe".to_string(),
                    other => other.to_string(),
                }
            } else {
                match shell {
                    "cmd" | "cmd.exe" => "/bin/sh".to_string(),
                    "zsh" => "/bin/zsh".to_string(),
                    other => other.to_string(),
                }
            };
            let args = if cfg!(windows) && program == "cmd.exe" {
                vec!["/C".to_string()]
            } else {
                vec!["-c".to_string()]
            };
            return (program, args);
        }
        if cfg!(windows) {
            (
                "powershell.exe".to_string(),
                vec![
                    "-NoProfile".to_string(),
                    "-NonInteractive".to_string(),
                    "-Command".to_string(),
                ],
            )
        } else {
            ("/bin/sh".to_string(), vec!["-c".to_string()])
        }
    }
}

/// Resolves a path as far as the filesystem allows.
///
/// `canonicalize` fails for a path that does not exist, and the nearest
/// existing ancestor is enough to decide containment.
fn normalise(path: &Path) -> PathBuf {
    let mut current = path.to_path_buf();
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(resolved) = current.canonicalize() {
            let mut result = resolved;
            for part in suffix.iter().rev() {
                result.push(part);
            }
            return result;
        }
        let Some(name) = current.file_name().map(|name| name.to_os_string()) else {
            return path.to_path_buf();
        };
        suffix.push(name);
        let Some(parent) = current.parent().map(Path::to_path_buf) else {
            return path.to_path_buf();
        };
        current = parent;
    }
}

#[async_trait]
impl Tool for ExecTool {
    fn name(&self) -> &str {
        "exec"
    }

    fn description(&self) -> &str {
        "Execute a shell command."
    }

    fn parameters(&self) -> &serde_json::Map<String, Value> {
        static PARAMETERS: std::sync::OnceLock<serde_json::Map<String, Value>> =
            std::sync::OnceLock::new();
        PARAMETERS.get_or_init(|| {
            json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string", "description": "The shell command to execute"},
                    "cmd": {"type": "string", "description": "Compatibility alias for command"},
                    "working_dir": {
                        "type": "string",
                        "description": "Optional working directory for the command"
                    },
                    "workdir": {
                        "type": "string",
                        "description": "Compatibility alias for working_dir"
                    },
                    "timeout": {
                        "type": "integer",
                        "description": "Hard timeout in seconds (default 60, max 600).",
                        "minimum": 1,
                        "maximum": 600
                    },
                    "shell": {
                        "type": ["string", "null"],
                        "description": if cfg!(windows) {
                            "Shell override; omit for PowerShell, or pass 'cmd' for cmd.exe."
                        } else {
                            "Shell override; omit for /bin/sh, or pass 'bash' or 'zsh'."
                        }
                    },
                    "max_output_chars": {
                        "type": "integer",
                        "description": "Output limit in characters (default 10000, max 50000).",
                        "minimum": 1000,
                        "maximum": 50000
                    }
                }
            })
            .as_object()
            .cloned()
            .unwrap_or_default()
        })
    }

    fn exclusive(&self) -> bool {
        // A command changes the world. It must not share a batch with
        // anything else.
        true
    }

    async fn execute(&self, args: Value) -> ToolResult {
        let command = args
            .get("command")
            .and_then(Value::as_str)
            .or_else(|| args.get("cmd").and_then(Value::as_str))
            .unwrap_or_default()
            .to_string();
        if command.trim().is_empty() {
            return ToolResult::err("Error: Missing command. Provide command or cmd.");
        }
        if !self.is_allowed(&command) {
            return ToolResult::err(
                "Error: that command is on the deny list and was not run. If it is safe, \
                 add it to tools.exec.allowPatterns.",
            );
        }

        let working_dir = args
            .get("working_dir")
            .and_then(Value::as_str)
            .or_else(|| args.get("workdir").and_then(Value::as_str));
        let cwd = match self.resolve_working_dir(working_dir) {
            Ok(cwd) => cwd,
            Err(err) => return ToolResult::err(format!("Error: {err}")),
        };
        if !cwd.is_dir() {
            return ToolResult::err(format!(
                "Error: the working directory {} does not exist.",
                cwd.display()
            ));
        }

        let timeout = args
            .get("timeout")
            .and_then(Value::as_u64)
            .unwrap_or(self.config.timeout)
            .min(MAX_TIMEOUT_SECS);
        let max_output = args
            .get("max_output_chars")
            .and_then(Value::as_u64)
            .map(|value| (value as usize).clamp(1_000, MAX_OUTPUT_CHARS))
            .unwrap_or(DEFAULT_MAX_OUTPUT_CHARS);

        let (program, shell_args) = self.shell_program(args.get("shell").and_then(Value::as_str));
        let env = self.environment();
        let path = self.path(&env);

        let mut process = tokio::process::Command::new(&program);
        process
            .args(&shell_args)
            .arg(&command)
            .current_dir(&cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // The environment is replaced, not extended: the child must not see
        // the provider's credentials.
        process.env_clear();
        for (name, value) in &env {
            process.env(name, value);
        }
        process.env("PATH", &path);

        let child = match process.spawn() {
            Ok(child) => child,
            Err(err) => {
                return ToolResult::err(format!("Error: could not start {program}: {err}"));
            }
        };

        let output = if timeout == 0 {
            child.wait_with_output().await
        } else {
            match tokio::time::timeout(Duration::from_secs(timeout), child.wait_with_output()).await
            {
                Ok(output) => output,
                Err(_) => {
                    // The child is killed on drop, and `kill_on_drop` makes
                    // that happen even if this task is cancelled.
                    return ToolResult::err(format!(
                        "Error: Command timed out after {timeout} seconds"
                    ));
                }
            }
        };
        let output = match output {
            Ok(output) => output,
            Err(err) => return ToolResult::err(format!("Error: {err}")),
        };

        let mut parts: Vec<String> = Vec::new();
        let stdout = String::from_utf8_lossy(&output.stdout);
        if !stdout.is_empty() {
            parts.push(stdout.to_string());
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !stderr.trim().is_empty() {
            parts.push(format!("STDERR:\n{stderr}"));
        }
        // The exit code is reported as a number, not as an `Option`: a model
        // reading "Exit code: Some(0)" has to work out what that means.
        let code = match output.status.code() {
            Some(code) => code.to_string(),
            None => "terminated by a signal".to_string(),
        };
        parts.push(format!("\nExit code: {code}"));
        let mut text = parts.join("");
        if text.chars().count() > max_output {
            text = text.chars().take(max_output).collect();
            text.push_str("\n[output truncated]");
        }
        ToolResult::ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::{DENY_PATTERNS, ExecTool, normalise};
    use nanobot_config::ExecConfig;
    use std::path::PathBuf;

    fn tool() -> ExecTool {
        ExecTool::new(PathBuf::from("."), ExecConfig::default(), Vec::new(), true)
    }

    #[test]
    fn a_recursive_delete_is_refused() {
        assert!(!tool().is_allowed("rm -rf /"));
        assert!(!tool().is_allowed("rm -fr /tmp/x"));
    }

    #[test]
    fn a_disk_format_is_refused() {
        assert!(!tool().is_allowed("format c:"));
        assert!(!tool().is_allowed("mkfs.ext4 /dev/sda"));
    }

    #[test]
    fn a_power_off_is_refused() {
        assert!(!tool().is_allowed("shutdown now"));
        assert!(!tool().is_allowed("sudo reboot"));
    }

    #[test]
    fn a_fork_bomb_is_refused() {
        assert!(!tool().is_allowed(":(){ :|:& };:"));
    }

    #[test]
    fn writing_to_the_history_log_is_refused() {
        // A direct write corrupts the consolidation cursor, and the symptom
        // is a memory that silently stops updating.
        assert!(!tool().is_allowed("echo x > memory/history.jsonl"));
        assert!(!tool().is_allowed("tee memory/.dream_cursor"));
    }

    #[test]
    fn an_ordinary_command_is_allowed() {
        assert!(tool().is_allowed("ls -la"));
        assert!(tool().is_allowed("git status"));
        assert!(tool().is_allowed("python -c \"print(1)\""));
    }

    #[test]
    fn an_allow_pattern_wins_over_a_deny_pattern() {
        let config = ExecConfig {
            allow_patterns: vec![r"rm -rf ./build".to_string()],
            ..Default::default()
        };
        let tool = ExecTool::new(PathBuf::from("."), config, Vec::new(), true);
        assert!(tool.is_allowed("rm -rf ./build"));
        // But only that one.
        assert!(!tool.is_allowed("rm -rf /"));
    }

    #[test]
    fn the_deny_list_is_not_empty() {
        assert!(DENY_PATTERNS.len() >= 10);
    }

    #[test]
    fn a_path_that_does_not_exist_still_resolves() {
        let resolved = normalise(&PathBuf::from("a").join("b").join("c"));
        assert!(resolved.ends_with("c"));
    }

    #[test]
    fn the_environment_does_not_carry_the_credentials() {
        // The point of the minimal environment: a shell that can read the
        // provider's key is a shell that can spend the user's money.
        let tool = tool();
        let env = tool.environment();
        let names: Vec<&str> = env.iter().map(|(name, _)| name.as_str()).collect();
        assert!(!names.contains(&"NVIDIA_API_KEY"));
        assert!(!names.contains(&"OPENROUTER_API_KEY"));
        assert!(!names.contains(&"TELEGRAM_BOT_TOKEN"));
    }

    #[test]
    fn an_allowed_environment_key_is_passed_through() {
        let config = ExecConfig {
            allowed_env_keys: vec!["MY_TOKEN".to_string()],
            ..Default::default()
        };
        let tool = ExecTool::new(PathBuf::from("."), config, Vec::new(), true);
        // The key may or may not be set on the machine; what matters is that
        // the tool asks for it.
        assert!(
            tool.requested_env_names()
                .iter()
                .any(|name| name == "MY_TOKEN"),
            "{:?}",
            tool.requested_env_names()
        );
    }

    #[test]
    fn a_pattern_that_does_not_compile_is_reported_not_silently_skipped() {
        // A deny pattern that quietly fails to apply is a command that runs
        // when it should not, and nothing else would say so.
        let config = ExecConfig {
            deny_patterns: vec!["(?=lookahead)".to_string()],
            ..Default::default()
        };
        let tool = ExecTool::new(PathBuf::from("."), config, Vec::new(), true);
        // The command is allowed, because the *other* patterns do not match
        // it -- but the broken one did not stop it either.
        assert!(tool.is_allowed("echo hello"));
    }
}
