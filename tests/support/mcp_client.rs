//! Minimal MCP stdio client for tests: spawns the real binary and checks stdout integrity.

use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

pub struct Mcp {
    pub child: Child,
    pub stdin: ChildStdin,
    pub stdout: Lines<BufReader<ChildStdout>>,
}

impl Mcp {
    /// Server isolated to a temp home and the simulator (never touches a real Sonic Pi).
    pub async fn spawn_sim(home: &std::path::Path) -> Mcp {
        let home = home.display().to_string();
        let app = format!("{home}/no-app");
        Self::spawn(&[
            "serve",
            "--no-process-scan",
            "--ack-timeout-ms",
            "400",
            "--log-level",
            "debug",
            "--sonic-pi-home",
            &home,
            "--sonic-pi-app",
            &app,
        ])
        .await
    }

    pub async fn spawn(args: &[&str]) -> Mcp {
        Self::spawn_with_stderr(args, Stdio::piped()).await
    }

    pub async fn spawn_with_stderr(args: &[&str], stderr: Stdio) -> Mcp {
        let mut child = Command::new(env!("CARGO_BIN_EXE_sonic-pi-mcp"))
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(stderr)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap()).lines();
        Mcp {
            child,
            stdin,
            stdout,
        }
    }

    pub async fn send(&mut self, v: Value) {
        self.send_raw(&v.to_string()).await;
    }

    pub async fn send_raw(&mut self, line: &str) {
        self.stdin.write_all(line.as_bytes()).await.unwrap();
        self.stdin.write_all(b"\n").await.unwrap();
        self.stdin.flush().await.unwrap();
    }

    /// Next JSON-RPC message with an id (responses), skipping notifications.
    pub async fn recv(&mut self) -> Value {
        loop {
            let line = tokio::time::timeout(Duration::from_secs(10), self.stdout.next_line())
                .await
                .expect("timed out waiting for server output")
                .unwrap()
                .expect("server closed stdout");
            let v: Value = serde_json::from_str(&line)
                .unwrap_or_else(|e| panic!("stdout corrupted: {e}: {line:?}"));
            assert_eq!(v["jsonrpc"], "2.0", "not JSON-RPC: {line}");
            if v.get("id").is_some() {
                return v;
            }
        }
    }

    pub async fn request(&mut self, id: u64, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        let r = self.recv().await;
        assert_eq!(r["id"], id);
        r
    }

    pub async fn initialize(&mut self) -> Value {
        let r = self
            .request(
                0,
                "initialize",
                json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": {"name": "test", "version": "1"}
                }),
            )
            .await;
        self.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await;
        r
    }

    pub async fn call(&mut self, id: u64, tool: &str, args: Value) -> Value {
        self.request(id, "tools/call", json!({"name": tool, "arguments": args}))
            .await
    }
}
