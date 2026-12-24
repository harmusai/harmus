//! End-to-end checks of the JSON-RPC surface that backs the CLI and TUI.

use std::io::Write;
use std::process::{Command, Stdio};

fn temp_project() -> std::path::PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let unique = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("harmus-rpc-{}-{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[package]\nname=\"fixture\"\n").unwrap();
    std::fs::write(dir.join("src/lib.rs"), "pub fn fixture() {}\n").unwrap();
    dir
}

fn exchange(requests: &[serde_json::Value]) -> Vec<serde_json::Value> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_harmus-core"))
        .arg("rpc")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn harmus-core rpc");
    {
        let stdin = child.stdin.as_mut().expect("stdin");
        for request in requests {
            writeln!(stdin, "{request}").unwrap();
        }
        writeln!(
            stdin,
            "{}",
            serde_json::json!({"jsonrpc": "2.0", "id": 9999, "method": "shutdown"})
        )
        .unwrap();
    }
    let output = child.wait_with_output().expect("rpc output");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .collect()
}

fn call(id: u64, method: &str, params: serde_json::Value) -> serde_json::Value {
    serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

fn response(responses: &[serde_json::Value], id: u64) -> &serde_json::Value {
    responses
        .iter()
        .find(|value| value.get("id").and_then(|v| v.as_u64()) == Some(id))
        .unwrap_or_else(|| panic!("no response for id {id}: {responses:?}"))
}

#[test]
fn advertises_and_serves_the_v06_capabilities() {
    let root = temp_project();
    let cwd = root.to_string_lossy().to_string();
    let responses = exchange(&[
        call(1, "initialize", serde_json::json!({"cwd": cwd})),
        call(2, "agents.list", serde_json::json!({})),
        call(3, "workflows.list", serde_json::json!({"cwd": cwd})),
        call(4, "skills.list", serde_json::json!({"cwd": cwd})),
        call(5, "memory.list", serde_json::json!({"cwd": cwd})),
        call(6, "repo.index", serde_json::json!({"cwd": cwd})),
        call(
            7,
            "repo.symbol",
            serde_json::json!({"cwd": cwd, "path": "src/lib.rs"}),
        ),
    ]);

    let capabilities = response(&responses, 1)["result"]["capabilities"]
        .as_array()
        .expect("capabilities")
        .iter()
        .filter_map(|value| value.as_str())
        .collect::<Vec<_>>();
    for expected in ["tasks", "subagents", "workflows", "skills", "memory"] {
        assert!(
            capabilities.contains(&expected),
            "initialize should advertise {expected}: {capabilities:?}"
        );
    }

    let agents = response(&responses, 2)["result"]["agents"]
        .as_array()
        .expect("agents")
        .to_vec();
    let roles = agents
        .iter()
        .filter_map(|agent| agent["role"].as_str())
        .collect::<Vec<_>>();
    assert!(roles.contains(&"research"));
    assert!(roles.contains(&"review"));

    let workflows = response(&responses, 3)["result"]["workflows"]
        .as_array()
        .expect("workflows")
        .to_vec();
    let names = workflows
        .iter()
        .filter_map(|workflow| workflow["name"].as_str())
        .collect::<Vec<_>>();
    assert!(names.contains(&"feature-development"));
    assert!(names.contains(&"bug-investigation"));

    assert!(response(&responses, 4)["result"]["skills"]
        .as_array()
        .is_some());
    assert!(response(&responses, 5)["result"]["entries"]
        .as_array()
        .is_some());

    let index = &response(&responses, 6)["result"];
    assert!(
        index["files"].as_u64().unwrap_or(0) >= 1,
        "index should cover the fixture source: {index}"
    );
    assert!(
        index["stats"]["filesTotal"].as_u64().unwrap_or(0) >= 1,
        "index stats should count the fixture: {index}"
    );

    let definitions = response(&responses, 7)["result"]["definitions"]
        .as_array()
        .expect("definitions")
        .to_vec();
    assert!(
        definitions.iter().any(|item| item == "fixture"),
        "symbol index should find the fixture function: {definitions:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn task_and_workflow_methods_report_errors_instead_of_panicking() {
    let root = temp_project();
    let cwd = root.to_string_lossy().to_string();
    let responses = exchange(&[
        call(1, "tasks.list", serde_json::json!({"cwd": cwd})),
        call(
            2,
            "tasks.cancel",
            serde_json::json!({"sessionId": "missing"}),
        ),
        call(
            3,
            "workflows.show",
            serde_json::json!({"cwd": cwd, "name": "nope"}),
        ),
        call(
            4,
            "skills.validate",
            serde_json::json!({"cwd": cwd, "name": "nope"}),
        ),
    ]);
    assert!(response(&responses, 1)["result"]["plan"].is_null());
    assert!(response(&responses, 2)["error"]["message"]
        .as_str()
        .unwrap()
        .contains("missing"));
    assert!(response(&responses, 3)["error"]["message"]
        .as_str()
        .unwrap()
        .contains("nope"));
    assert!(response(&responses, 4)["error"]["message"]
        .as_str()
        .unwrap()
        .contains("nope"));
    let _ = std::fs::remove_dir_all(&root);
}
