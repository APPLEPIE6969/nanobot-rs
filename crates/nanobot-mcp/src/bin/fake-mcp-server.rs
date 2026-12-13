//! A fake MCP server, used by the integration tests.
//!
//! It speaks the MCP stdio transport: newline-delimited JSON-RPC on stdin and
//! stdout. It offers one tool, `echo`, which returns its argument — enough to
//! exercise the whole path: connect, list the tools, call one, read the
//! result.
//!
//! It is a test fixture, not a product. It is built as a separate binary so
//! the test can start it as a child process, which is what the stdio
//! transport actually does.

use std::io::{BufRead, Write};

use serde_json::{Value, json};

fn main() {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    let lines = stdin.lock().lines();

    for line in lines {
        let Ok(line) = line else { break };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(id) = message.get("id").cloned() else {
            // A notification: the client is telling us something, and there
            // is nothing to answer.
            continue;
        };
        let method = message
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();

        let result = match method {
            "initialize" => json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {"tools": {"listChanged": false}},
                "serverInfo": {"name": "fake-mcp-server", "version": "0.1.0"},
            }),
            "tools/list" => json!({
                "tools": [{
                    "name": "echo",
                    "description": "Returns the text it is given.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "text": {"type": "string", "description": "What to echo."}
                        },
                        "required": ["text"]
                    }
                }]
            }),
            "tools/call" => {
                let text = message
                    .get("params")
                    .and_then(|params| params.get("arguments"))
                    .and_then(|args| args.get("text"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                json!({
                    "content": [{"type": "text", "text": format!("echo: {text}")}],
                    "isError": false,
                })
            }
            other => json!({
                "code": -32601,
                "message": format!("the fake server does not implement '{other}'"),
            }),
        };

        // An error is reported as a JSON-RPC error object rather than a
        // result, so the client can tell the two apart.
        let response = if result.get("code").is_some() {
            json!({"jsonrpc": "2.0", "id": id, "error": result})
        } else {
            json!({"jsonrpc": "2.0", "id": id, "result": result})
        };

        let mut text = serde_json::to_string(&response).unwrap_or_default();
        text.push('\n');
        if stdout.write_all(text.as_bytes()).is_err() {
            break;
        }
        let _ = stdout.flush();
    }
}
