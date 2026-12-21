//! bivious fetches the trivia release named by its own plugin.json version, so
//! every plugin version must match the workspace's.

use std::path::Path;

fn json_version(root: &Path, rel: &str) -> Vec<String> {
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(root.join(rel)).unwrap()).unwrap();
    match v.get("plugins") {
        Some(plugins) => plugins.as_array().unwrap().iter().map(|p| p["version"].as_str().unwrap().to_string()).collect(),
        None => vec![v["version"].as_str().unwrap().to_string()],
    }
}

#[test]
fn plugin_versions_match_the_workspace() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let cargo = std::fs::read_to_string(root.join("Cargo.toml")).unwrap();
    let workspace = cargo
        .lines()
        .find_map(|l| l.strip_prefix("version = \""))
        .and_then(|v| v.strip_suffix('"'))
        .unwrap();
    for rel in [
        ".claude-plugin/plugin.json",
        ".claude-plugin/marketplace.json",
        "plugins/bivious/.claude-plugin/plugin.json",
    ] {
        for v in json_version(&root, rel) {
            assert_eq!(v, workspace, "{rel}");
        }
    }
}
