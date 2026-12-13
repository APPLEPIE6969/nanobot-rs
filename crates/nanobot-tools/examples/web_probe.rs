//! Live probe for the web tools. Not part of the test suite.

use nanobot_config::{WebFetchConfig, WebSearchConfig};
use nanobot_security::NetworkPolicy;
use nanobot_tools::Tool;
use nanobot_tools::web::{WebFetch, WebSearch};
use serde_json::json;

#[tokio::main]
async fn main() {
    let policy = NetworkPolicy::new();
    let fetch = WebFetch::new(policy.clone(), WebFetchConfig::default(), String::new())
        .expect("fetch tool");
    let result = fetch
        .execute(json!({ "url": "https://example.com/", "maxChars": 400 }))
        .await;
    println!("=== web_fetch https://example.com/ ===");
    println!("error: {}", result.is_error);
    println!("{}", result.content);

    let blocked = fetch.execute(json!({ "url": "http://127.0.0.1:1/" })).await;
    println!("\n=== web_fetch http://127.0.0.1:1/ ===");
    println!("{}", blocked.content);

    let search =
        WebSearch::new(policy, WebSearchConfig::default(), String::new()).expect("search tool");
    let result = search
        .execute(json!({ "query": "rust programming language", "count": 3 }))
        .await;
    println!("\n=== web_search (duckduckgo) ===");
    println!("error: {}", result.is_error);
    println!("{}", result.content);

    let config = WebSearchConfig {
        provider: "wikipedia".to_string(),
        ..Default::default()
    };
    let search = WebSearch::new(
        nanobot_security::NetworkPolicy::new(),
        config,
        String::new(),
    )
    .expect("search tool");
    let result = search
        .execute(json!({ "query": "rust programming language", "count": 3 }))
        .await;
    println!("\n=== web_search (wikipedia) ===");
    println!("error: {}", result.is_error);
    println!("{}", result.content);
}
