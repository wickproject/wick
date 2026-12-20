use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{json, Value};

const EXPECTED_TOOLS: &[&str] = &[
    "wick_crawl",
    "wick_download",
    "wick_fetch",
    "wick_fetch_to_file",
    "wick_map",
    "wick_request_capability",
    "wick_search",
    "wick_session",
];

fn meta_2026_07_28() -> Value {
    json!({
        "io.modelcontextprotocol/clientCapabilities": {
            "elicitation": { "form": {}, "url": {} },
            "roots": { "listChanged": true }
        },
        "io.modelcontextprotocol/clientInfo": {
            "name": "antigravity-client",
            "version": "v1.0.0"
        },
        "io.modelcontextprotocol/protocolVersion": "2026-07-28"
    })
}

fn discover_request(id: u64) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "server/discover",
        "params": {
            "_meta": meta_2026_07_28()
        }
    })
}

struct McpChild {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl McpChild {
    fn spawn() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_wick"))
            .args(["serve", "--mcp"])
            .env("WICK_TELEMETRY", "0")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn wick serve --mcp");
        let stdin = child.stdin.take().expect("stdin piped");
        let stdout = BufReader::new(child.stdout.take().expect("stdout piped"));
        Self {
            child,
            stdin: Some(stdin),
            stdout,
        }
    }

    fn send(&mut self, msg: &Value) {
        let stdin = self.stdin.as_mut().expect("stdin still open");
        writeln!(stdin, "{msg}").expect("write json-rpc line");
        stdin.flush().expect("flush stdin");
    }

    fn read_response(&mut self) -> Value {
        let mut line = String::new();
        let n = self.stdout.read_line(&mut line).expect("read stdout line");
        if n == 0 {
            let status = self.child.wait().ok();
            let mut stderr = String::new();
            if let Some(mut err) = self.child.stderr.take() {
                use std::io::Read;
                let _ = err.read_to_string(&mut stderr);
            }
            panic!("EOF on stdout (exit {status:?}); stderr:\n{stderr}");
        }
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("invalid JSON {line:?}: {e}"))
    }

    fn close_and_wait_ok(mut self) {
        drop(self.stdin.take());
        let status = self.child.wait().expect("wait on wick");
        assert!(status.success(), "expected clean exit, got {status}");
    }
}

impl Drop for McpChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn assert_has_all_tools(resp: &Value, expected_id: u64) {
    assert_eq!(resp["id"], expected_id, "unexpected id: {resp}");
    assert!(resp.get("error").is_none(), "unexpected error: {resp}");
    let tools = resp["result"]["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("missing result.tools: {resp}"));
    let mut names: Vec<&str> = tools
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    names.sort_unstable();
    assert_eq!(names, EXPECTED_TOOLS, "tool list mismatch: {resp}");
}

#[test]
fn server_discover_then_stateless_tools_list() {
    let mut mcp = McpChild::spawn();

    mcp.send(&discover_request(1));
    let discover = mcp.read_response();
    assert_eq!(discover["id"], 1, "unexpected id: {discover}");
    assert!(discover.get("error").is_none(), "unexpected error: {discover}");
    assert!(
        discover["result"]["capabilities"]["tools"].is_object(),
        "missing tools capability: {discover}"
    );
    let versions = discover["result"]["supportedVersions"]
        .as_array()
        .unwrap_or_else(|| panic!("missing supportedVersions: {discover}"));
    assert!(
        versions.iter().any(|v| v.as_str() == Some("2026-07-28")),
        "2026-07-28 not advertised: {discover}"
    );

    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/list",
        "params": {
            "_meta": meta_2026_07_28()
        }
    }));
    let tools = mcp.read_response();
    assert_has_all_tools(&tools, 2);

    mcp.close_and_wait_ok();
}

#[test]
fn server_discover_then_legacy_initialize_fallback() {
    let mut mcp = McpChild::spawn();

    mcp.send(&discover_request(1));
    let discover = mcp.read_response();
    assert_eq!(discover["id"], 1, "unexpected id: {discover}");
    assert!(discover.get("error").is_none(), "unexpected error: {discover}");

    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "test", "version": "1.0" }
        }
    }));
    let init = mcp.read_response();
    assert_eq!(init["id"], 2, "unexpected id: {init}");
    assert!(init.get("error").is_none(), "unexpected error: {init}");
    assert_eq!(init["result"]["serverInfo"]["name"], "wick", "unexpected init: {init}");

    mcp.send(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    }));
    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/list",
        "params": {}
    }));
    let tools = mcp.read_response();
    assert_has_all_tools(&tools, 3);

    mcp.close_and_wait_ok();
}

#[test]
fn legacy_direct_initialize_still_works() {
    let mut mcp = McpChild::spawn();

    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "legacy-client", "version": "1.0" }
        }
    }));
    let init = mcp.read_response();
    assert_eq!(init["id"], 1, "unexpected id: {init}");
    assert!(init.get("error").is_none(), "unexpected error: {init}");
    assert_eq!(init["result"]["serverInfo"]["name"], "wick", "unexpected init: {init}");

    mcp.send(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    }));
    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/list",
        "params": {}
    }));
    let tools = mcp.read_response();
    assert_has_all_tools(&tools, 2);

    mcp.close_and_wait_ok();
}
