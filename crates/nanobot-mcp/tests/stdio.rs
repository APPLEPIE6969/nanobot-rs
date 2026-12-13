//! The MCP client against a real server.
//!
//! The fake server is a child process speaking the MCP stdio transport, so
//! this exercises the path that matters: connect, list the tools, call one,
//! read the result. A unit test over the name-qualification function would
//! pass with the transport broken.

use nanobot_config::McpServerConfig;
use nanobot_mcp::McpManager;

/// The fake server's path.
///
/// Cargo sets this for a package's integration tests, pointing at the binary
/// it built for them.
fn server_path() -> String {
    env!("CARGO_BIN_EXE_fake-mcp-server").to_string()
}

fn config() -> McpServerConfig {
    McpServerConfig {
        transport: Some("stdio".to_string()),
        auth: None,
        command: server_path(),
        args: Vec::new(),
        env: Default::default(),
        cwd: String::new(),
        url: String::new(),
        headers: Default::default(),
        tool_timeout: 10,
        enabled_tools: vec!["*".to_string()],
    }
}

#[tokio::test]
async fn a_server_is_connected_and_its_tools_are_listed() {
    let mut manager = McpManager::new();
    let mut servers = std::collections::BTreeMap::new();
    servers.insert("fake".to_string(), config());
    manager.connect_all(&servers).await.expect("connected");

    assert_eq!(manager.servers().len(), 1, "the server was not connected");
    assert_eq!(manager.servers()[0].name(), "fake");

    let tools = manager.tools().await;
    assert_eq!(tools.len(), 1, "the tools were not listed");
    assert_eq!(tools[0].name(), "mcp_fake_echo");
    assert_eq!(tools[0].description(), "Returns the text it is given.");

    // The schema comes from the server, not from us.
    let schema = tools[0].parameters();
    assert_eq!(schema.get("type").and_then(|v| v.as_str()), Some("object"));
    assert!(schema.get("properties").is_some(), "{schema:?}");
}

#[tokio::test]
async fn a_tool_is_called_and_its_result_is_read() {
    let mut manager = McpManager::new();
    let mut servers = std::collections::BTreeMap::new();
    servers.insert("fake".to_string(), config());
    manager.connect_all(&servers).await.expect("connected");

    let tools = manager.tools().await;
    let result = tools[0].execute(serde_json::json!({"text": "hello"})).await;

    assert!(!result.is_error, "{}", result.content);
    assert_eq!(result.content, "echo: hello");
}

#[tokio::test]
async fn only_the_enabled_tools_are_registered() {
    // `enabledTools` is a contract: a user who lists one tool means that one.
    let mut manager = McpManager::new();
    let mut servers = std::collections::BTreeMap::new();
    let mut restricted = config();
    restricted.enabled_tools = vec!["echo".to_string()];
    servers.insert("fake".to_string(), restricted);
    manager.connect_all(&servers).await.expect("connected");

    let tools = manager.tools().await;
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name(), "mcp_fake_echo");
}

#[tokio::test]
async fn a_tool_can_be_enabled_by_its_qualified_name() {
    let mut manager = McpManager::new();
    let mut servers = std::collections::BTreeMap::new();
    let mut restricted = config();
    restricted.enabled_tools = vec!["mcp_fake_echo".to_string()];
    servers.insert("fake".to_string(), restricted);
    manager.connect_all(&servers).await.expect("connected");

    assert_eq!(manager.tools().await.len(), 1);
}

#[tokio::test]
async fn a_tool_that_is_not_enabled_is_not_registered() {
    let mut manager = McpManager::new();
    let mut servers = std::collections::BTreeMap::new();
    let mut restricted = config();
    restricted.enabled_tools = vec!["something_else".to_string()];
    servers.insert("fake".to_string(), restricted);
    manager.connect_all(&servers).await.expect("connected");

    assert!(manager.tools().await.is_empty());
}

#[tokio::test]
async fn a_server_that_cannot_be_started_is_skipped_not_fatal() {
    // One broken server must not stop the agent from running: Python
    // hard-fails here, and we deliberately do not.
    let mut manager = McpManager::new();
    let mut servers = std::collections::BTreeMap::new();
    let mut broken = config();
    broken.command = "nanobot-no-such-mcp-server".to_string();
    servers.insert("broken".to_string(), broken);
    servers.insert("fake".to_string(), config());

    manager
        .connect_all(&servers)
        .await
        .expect("the manager does not fail");
    assert_eq!(manager.servers().len(), 1, "the broken server was kept");
    assert_eq!(manager.servers()[0].name(), "fake");
}
