//! End-to-end test through the real child-process transport: the manager
//! spawns the `mcp-test-server` helper binary, lists its tools, calls one,
//! and disconnects.

use std::collections::BTreeMap;

use shuvarie_mcp::{EnvSpec, McpManager, McpServerSpec};

/// The helper server, built and located by cargo for this test (it is a
/// `[[bin]]` of the package, so `cargo test` cannot run this test without
/// having built it).
const TEST_SERVER: &str = env!("CARGO_BIN_EXE_mcp-test-server");

#[tokio::test]
async fn stdio_end_to_end_through_child_process() {
    let mut manager = McpManager::new(BTreeMap::from([(
        "test".to_string(),
        McpServerSpec::Stdio {
            command: TEST_SERVER.to_string(),
            args: Vec::new(),
            envs: EnvSpec::default(),
        },
    )]));

    manager.ensure_connected("test").await.expect("connect");
    assert!(manager.connected("test"));

    let tools = manager.cached_tools("test").expect("cached tools");
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
    assert!(names.contains(&"echo"), "tools: {names:?}");
    assert!(names.contains(&"fail"));

    let out = manager
        .call_tool(
            "test",
            "echo",
            Some(
                serde_json::json!({"message": "hello child process"})
                    .as_object()
                    .expect("object")
                    .clone(),
            ),
            Some(std::time::Duration::from_secs(10)),
        )
        .await
        .expect("echo call");
    assert!(!out.is_error);
    assert_eq!(out.text, "echo: hello child process");

    let failed = manager
        .call_tool(
            "test",
            "fail",
            None,
            Some(std::time::Duration::from_secs(10)),
        )
        .await
        .expect("fail call");
    assert!(failed.is_error);
    assert_eq!(failed.text, "boom");

    manager.disconnect("test");
    assert!(!manager.connected("test"));
}
