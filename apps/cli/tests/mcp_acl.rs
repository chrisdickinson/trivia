use std::sync::{Arc, LazyLock};

use axum::body::Body;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tower::ServiceExt;
use tower_mcp::transport::http::HttpTransport;

use trivia_cli::acl::Acl;
use trivia_cli::mcp::build_mcp_router;
use trivia_core::{Embedder, MemoryStore, TriviaConfig};

// Shared embedder — model loading is expensive, do it once across all tests.
static EMBEDDER: LazyLock<Arc<Mutex<Embedder>>> = LazyLock::new(|| {
    Arc::new(Mutex::new(Embedder::new().unwrap()))
});

/// Build an MCP HTTP app with the given ACL.
fn test_app(acl: Acl) -> (axum::Router, Arc<Mutex<MemoryStore>>) {
    let store = Arc::new(Mutex::new(MemoryStore::in_memory().unwrap()));
    let mcp = build_mcp_router(
        store.clone(),
        EMBEDDER.clone(),
        TriviaConfig::default(),
        Arc::new(acl),
    );
    let router = HttpTransport::new(mcp)
        .disable_origin_validation()
        .into_router();
    (router, store)
}

/// Seed memories with distinct tags for ACL testing.
/// Uses real embeddings so recall KNN actually works.
async fn seed(store: &Arc<Mutex<MemoryStore>>) {
    let mut e = EMBEDDER.lock().await;
    let emb1 = e.embed("test fact").unwrap();
    let emb2 = e.embed("private fact").unwrap();
    let emb3 = e.embed("project fact").unwrap();
    drop(e);

    let s = store.lock().await;
    s.memorize("test fact", "hello world", &["test".into()], &emb1)
        .unwrap();
    s.memorize("private fact", "secret stuff", &["private".into()], &emb2)
        .unwrap();
    s.memorize(
        "project fact",
        "project data",
        &["project".into()],
        &emb3,
    )
    .unwrap();
}

/// POST a JSON-RPC request. Returns (parsed response, session ID).
async fn post(app: &axum::Router, session: Option<&str>, body: Value) -> (Value, String) {
    let mut req = axum::http::Request::builder()
        .method("POST")
        .uri("/")
        .header("Content-Type", "application/json")
        .header("Accept", "application/json");
    if let Some(sid) = session {
        req = req.header("mcp-session-id", sid);
    }
    let req = req.body(Body::from(body.to_string())).unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let sid = resp
        .headers()
        .get("mcp-session-id")
        .map(|v| v.to_str().unwrap().to_string())
        .unwrap_or_default();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    if text.is_empty() {
        return (Value::Null, sid);
    }
    (parse_response(&text), sid)
}

/// Parse JSON from plain JSON or SSE-wrapped response.
fn parse_response(text: &str) -> Value {
    if text.trim_start().starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(text) {
            return v;
        }
    }
    for line in text.lines() {
        if let Some(data) = line.strip_prefix("data:") {
            if let Ok(v) = serde_json::from_str::<Value>(data.trim()) {
                return v;
            }
        }
    }
    panic!("Could not parse MCP response:\n{text}");
}

/// Initialize an MCP session, returning the session ID.
async fn init(app: &axum::Router) -> String {
    let (_, sid) = post(
        app,
        None,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "test", "version": "0.1"},
            },
        }),
    )
    .await;
    assert!(!sid.is_empty(), "missing session ID from initialize");

    // Send initialized notification
    let _ = post(
        app,
        Some(&sid),
        json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
        }),
    )
    .await;
    sid
}

/// Call an MCP tool, returning the JSON-RPC response.
async fn call_tool(app: &axum::Router, sid: &str, tool: &str, args: Value) -> Value {
    let (resp, _) = post(
        app,
        Some(sid),
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": tool, "arguments": args},
        }),
    )
    .await;
    resp
}

/// Extract text content from a successful tools/call result.
fn result_text(resp: &Value) -> &str {
    resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("expected text content in result: {resp}"))
}

/// Check if the response is an error (JSON-RPC error or tool isError).
fn is_error(resp: &Value) -> bool {
    resp.get("error").is_some() || resp["result"]["isError"].as_bool().unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn open_acl_memorize_and_recall() {
    let (app, _) = test_app(Acl::open());
    let sid = init(&app).await;

    let resp = call_tool(
        &app,
        &sid,
        "memorize",
        json!({"memories": [{"mnemonic": "integration test", "content": "this is a test memory", "tags": ["test"]}]}),
    )
    .await;
    assert!(!is_error(&resp), "memorize should succeed: {resp}");
    assert!(result_text(&resp).contains("Memorized"));

    let resp = call_tool(&app, &sid, "recall", json!({"query": "integration test"})).await;
    assert!(!is_error(&resp), "recall should succeed: {resp}");
    assert!(
        result_text(&resp).contains("integration test"),
        "should find the memory"
    );
}

#[tokio::test]
async fn memorize_links_and_tag_roots() {
    let (app, store) = test_app(Acl::open());
    let sid = init(&app).await;

    let root = "investigation of the billing outage";
    let resp = call_tool(&app, &sid, "memorize", json!({"memories": [{"mnemonic": root, "content": "root", "tags": ["inv/billing"]}]})).await;
    assert!(!is_error(&resp), "{resp}");
    let resp = call_tool(&app, &sid, "edit", json!({"mnemonic": root, "root_of": "inv/billing"})).await;
    assert!(result_text(&resp).contains("Root of tag: inv/billing"), "{resp}");

    let resp = call_tool(&app, &sid, "memorize", json!({"memories": [
        {"mnemonic": "kafka consumer lag metrics", "content": "lag spiked", "tags": ["inv/billing"]},
        {"mnemonic": "postgres vacuum schedule", "content": "nightly", "links": [{"target": "kafka consumer lag metrics"}]},
    ]})).await;
    let text = result_text(&resp);
    assert!(!is_error(&resp), "{resp}");
    assert!(text.contains(&format!("Linked derived_from: {root} (tag root)")), "{text}");
    assert!(text.contains("Linked derived_from: kafka consumer lag metrics"), "{text}");

    let resp = call_tool(&app, &sid, "memorize", json!({"memories": [
        {"mnemonic": "redis eviction policy", "content": "allkeys-lru", "links": [{"target": "no such memory"}]},
    ]})).await;
    assert!(is_error(&resp), "{resp}");
    assert!(store.lock().await.get_memory_by_mnemonic("redis eviction policy").unwrap().is_none());

    let resp = call_tool(&app, &sid, "memorize", json!({"memories": []})).await;
    assert!(is_error(&resp), "{resp}");
}

#[tokio::test]
async fn read_only_share_filters_recall() {
    let (app, store) = test_app(Acl::parse("test:read,*:none").unwrap());
    seed(&store).await;
    let sid = init(&app).await;

    let resp = call_tool(&app, &sid, "recall", json!({"query": "fact"})).await;
    assert!(!is_error(&resp), "recall failed: {resp}");
    let text = result_text(&resp);
    assert!(text.contains("test fact"), "should see test-tagged memory");
    assert!(
        !text.contains("private fact"),
        "should NOT see private-tagged memory"
    );
    assert!(
        !text.contains("project fact"),
        "should NOT see project-tagged memory"
    );
}

#[tokio::test]
async fn read_only_share_denies_memorize() {
    let (app, store) = test_app(Acl::parse("test:read,*:none").unwrap());
    seed(&store).await;
    let sid = init(&app).await;

    let resp = call_tool(
        &app,
        &sid,
        "memorize",
        json!({"memories": [{"mnemonic": "new fact", "content": "should be denied", "tags": ["test"]}]}),
    )
    .await;
    assert!(
        is_error(&resp),
        "memorize should be denied in read-only mode: {resp}"
    );
}

#[tokio::test]
async fn read_only_share_filters_list_tags() {
    let (app, store) = test_app(Acl::parse("test:read,*:none").unwrap());
    seed(&store).await;
    let sid = init(&app).await;

    let resp = call_tool(&app, &sid, "list-tags", json!({})).await;
    assert!(!is_error(&resp));
    let text = result_text(&resp);
    assert!(text.contains("test"), "should see 'test' tag");
    assert!(!text.contains("private"), "should NOT see 'private' tag");
    assert!(!text.contains("project"), "should NOT see 'project' tag");
}

#[tokio::test]
async fn mixed_share_recall_sees_all() {
    let (app, store) = test_app(Acl::parse("project:update,*:read").unwrap());
    seed(&store).await;
    let sid = init(&app).await;

    let resp = call_tool(&app, &sid, "recall", json!({"query": "fact"})).await;
    assert!(!is_error(&resp));
    let text = result_text(&resp);
    assert!(text.contains("test fact"), "should see test memory");
    assert!(text.contains("private fact"), "should see private memory");
    assert!(text.contains("project fact"), "should see project memory");
}

#[tokio::test]
async fn mixed_share_memorize_with_update_tag() {
    let (app, _) = test_app(Acl::parse("project:update,*:read").unwrap());
    let sid = init(&app).await;

    let resp = call_tool(
        &app,
        &sid,
        "memorize",
        json!({"memories": [{"mnemonic": "new project note", "content": "important", "tags": ["project"]}]}),
    )
    .await;
    assert!(
        !is_error(&resp),
        "memorize with update-level tag should succeed: {resp}"
    );
}

#[tokio::test]
async fn mixed_share_memorize_without_update_tag_denied() {
    let (app, _) = test_app(Acl::parse("project:update,*:read").unwrap());
    let sid = init(&app).await;

    let resp = call_tool(
        &app,
        &sid,
        "memorize",
        json!({"memories": [{"mnemonic": "general note", "content": "should fail", "tags": ["general"]}]}),
    )
    .await;
    assert!(
        is_error(&resp),
        "memorize without update-level tag should be denied: {resp}"
    );
}

#[tokio::test]
async fn shared_mode_blocks_import() {
    let (app, _) = test_app(Acl::parse("test:update,*:read").unwrap());
    let sid = init(&app).await;

    let resp = call_tool(
        &app,
        &sid,
        "import",
        json!({"directory": "/tmp/nonexistent"}),
    )
    .await;
    assert!(
        is_error(&resp),
        "import should be blocked in shared mode: {resp}"
    );
}

#[tokio::test]
async fn shared_mode_suppresses_merge_info() {
    let (app, _) = test_app(Acl::parse("test:update,*:read").unwrap());
    let sid = init(&app).await;

    let resp = call_tool(
        &app,
        &sid,
        "memorize",
        json!({"memories": [{"mnemonic": "merge candidate alpha", "content": "first version", "tags": ["test"]}]}),
    )
    .await;
    assert!(!is_error(&resp));
    let text = result_text(&resp);
    assert!(
        !text.contains("Nearby"),
        "should suppress neighbor info in shared mode"
    );

    // Second memorize with similar mnemonic should NOT auto-merge
    let resp = call_tool(
        &app,
        &sid,
        "memorize",
        json!({"memories": [{"mnemonic": "merge candidate alpha v2", "content": "second version", "tags": ["test"]}]}),
    )
    .await;
    assert!(!is_error(&resp));
    let text = result_text(&resp);
    assert!(
        !text.contains("merged"),
        "should NOT auto-merge in shared mode"
    );
    assert!(
        text.starts_with("Memorized:"),
        "should just report memorized"
    );
}

#[tokio::test]
async fn closed_acl_denies_everything() {
    let (app, store) = test_app(Acl::closed());
    seed(&store).await;
    let sid = init(&app).await;

    // Recall returns nothing (all filtered)
    let resp = call_tool(&app, &sid, "recall", json!({"query": "fact"})).await;
    assert!(!is_error(&resp));
    assert_eq!(result_text(&resp), "No memories found.");

    // Memorize denied
    let resp = call_tool(
        &app,
        &sid,
        "memorize",
        json!({"memories": [{"mnemonic": "denied", "content": "nope", "tags": ["anything"]}]}),
    )
    .await;
    assert!(
        is_error(&resp),
        "memorize should be denied with closed ACL: {resp}"
    );

    // List-tags returns nothing
    let resp = call_tool(&app, &sid, "list-tags", json!({})).await;
    assert!(!is_error(&resp));
    assert_eq!(result_text(&resp), "No tags found.");
}

#[tokio::test]
async fn query_tools_are_marked_read_only() {
    let (app, _) = test_app(Acl::open());
    let sid = init(&app).await;

    let (resp, _) = post(
        &app,
        Some(&sid),
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
    )
    .await;
    let tools = resp["result"]["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("expected tools array: {resp}"));
    let annotations = |name: &str| -> &Value {
        &tools
            .iter()
            .find(|t| t["name"] == name)
            .unwrap_or_else(|| panic!("tool {name} not listed"))["annotations"]
    };

    for name in ["recall", "list-tags", "list", "get"] {
        assert_eq!(
            annotations(name)["readOnlyHint"],
            json!(true),
            "{name} should declare readOnlyHint"
        );
    }
    assert_ne!(
        annotations("memorize")["readOnlyHint"],
        json!(true),
        "memorize must not claim to be read-only"
    );
}

#[tokio::test]
async fn read_only_share_filters_list_and_get() {
    let (app, store) = test_app(Acl::parse("test:read,*:none").unwrap());
    seed(&store).await;
    let sid = init(&app).await;

    let resp = call_tool(&app, &sid, "list", json!({"tag": "*"})).await;
    assert!(!is_error(&resp), "list failed: {resp}");
    let text = result_text(&resp);
    assert!(text.contains("test fact"));
    assert!(!text.contains("private fact"), "list leaked: {text}");

    let resp = call_tool(&app, &sid, "get", json!({"ids": ["test fact", "private fact"]})).await;
    let text = result_text(&resp);
    assert!(text.contains("hello world"));
    assert!(!text.contains("secret stuff"), "get leaked: {text}");
}

#[tokio::test]
async fn edit_retire_hides_from_recall_and_get_forwards() {
    let (app, store) = test_app(Acl::open());
    seed(&store).await;
    let sid = init(&app).await;

    let resp = call_tool(
        &app,
        &sid,
        "edit",
        json!({"mnemonic": "private fact", "retire": {"superseded_by": "project fact"}}),
    )
    .await;
    assert!(!is_error(&resp), "retire failed: {resp}");

    let resp = call_tool(&app, &sid, "list", json!({"tag": "*"})).await;
    assert!(!result_text(&resp).contains("private fact"));

    let resp = call_tool(&app, &sid, "get", json!({"ids": ["private fact"]})).await;
    let text = result_text(&resp);
    assert!(text.contains("[project fact]") && text.contains("requested [private fact]"), "{text}");

    let resp = call_tool(&app, &sid, "link", json!({"source": "project fact", "target": "private fact", "link_type": "supersedes", "remove": true})).await;
    assert!(!is_error(&resp), "unlink failed: {resp}");
}

#[tokio::test]
async fn empty_tag_filtered_recall_explains_itself() {
    let (app, store) = test_app(Acl::open());
    seed(&store).await;
    let sid = init(&app).await;

    let resp = call_tool(&app, &sid, "recall", json!({"query": "fact", "tags": ["proj"]})).await;
    let text = result_text(&resp);
    assert!(text.contains("Tag `proj` matches no memories. Similar tags: `project` (1)."), "{text}");
    assert!(text.contains("Without the tag filter: 3 results."), "{text}");

    // Suggestions and counts leave out what the caller cannot read.
    let (app, store) = test_app(Acl::parse("test:read,*:none").unwrap());
    seed(&store).await;
    let sid = init(&app).await;
    let resp = call_tool(&app, &sid, "recall", json!({"query": "fact", "tags": ["proj"]})).await;
    let text = result_text(&resp);
    assert!(!text.contains("project"), "{text}");
    assert!(text.contains("Without the tag filter: 1 result."), "{text}");
}

#[tokio::test]
async fn memorize_warns_about_near_duplicate_tags() {
    let (app, store) = test_app(Acl::open());
    seed(&store).await;
    let sid = init(&app).await;
    let args = json!({"memories": [{"mnemonic": "typo note", "content": "x", "tags": ["projct"]}]});

    let resp = call_tool(&app, &sid, "memorize", args.clone()).await;
    let text = result_text(&resp);
    assert!(text.contains("New tag `projct` resembles existing `project` (1)."), "{text}");

    let resp = call_tool(&app, &sid, "edit", json!({"mnemonic": "test fact", "add_tags": ["Test"]})).await;
    let text = result_text(&resp);
    assert!(text.contains("New tag `Test` resembles existing `test` (1)."), "{text}");

    // Unreadable tags are not suggested.
    let (app, store) = test_app(Acl::parse("projct:update,*:none").unwrap());
    seed(&store).await;
    let sid = init(&app).await;
    let resp = call_tool(&app, &sid, "memorize", args).await;
    let text = result_text(&resp);
    assert!(!text.contains("resembles"), "{text}");
}
