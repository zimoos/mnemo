#![cfg(target_os = "macos")]

use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdout, Command, Stdio},
    time::{Duration, Instant},
};

struct Client {
    child: Child,
    out: BufReader<ChildStdout>,
}

impl Client {
    fn start(bin: &Path, dir: &Path, actor: &str) -> Self {
        let mut child = Command::new(bin)
            .arg("--data-dir")
            .arg(dir)
            .args(["--actor", actor, "mcp", "--offline"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        let mut client = Self { child, out };
        client.send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":actor,"version":"1"}
        }}));
        assert!(client.read()["result"]["capabilities"]["tools"].is_object());
        client.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        client
    }

    fn send(&mut self, value: Value) {
        writeln!(self.child.stdin.as_mut().unwrap(), "{value}").unwrap();
    }
    fn read(&mut self) -> Value {
        let mut line = String::new();
        self.out.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }
    fn finish(&mut self) {
        drop(self.child.stdin.take());
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "{status}");
                return;
            }
            assert!(Instant::now() < until, "MCP still running after EOF");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        if self.child.try_wait().unwrap().is_none() {
            self.child.kill().unwrap();
            self.child.wait().unwrap();
        }
    }
}

#[test]
fn mcp_repeated_disconnects() {
    let dir = tempfile::tempdir().unwrap();
    for _ in 0..3 {
        let mut clients: Vec<_> = (0..4)
            .map(|i| {
                Client::start(
                    Path::new(env!("CARGO_BIN_EXE_mnemo")),
                    dir.path(),
                    &format!("agent-{i}"),
                )
            })
            .collect();
        for c in &mut clients {
            c.finish();
        }
    }
}

#[test]
#[ignore = "uses the pinned local Qwen GGUF"]
fn share_and_recover() {
    let dir = tempfile::tempdir().unwrap();
    // Give this test its own executable identity so it cannot kill or
    // accidentally delegate work to another test's compute owner.
    let bin = dir.path().join("mnemo");
    fs::copy(env!("CARGO_BIN_EXE_mnemo"), &bin).unwrap();
    let mut clients: Vec<_> = (0..4)
        .map(|i| Client::start(&bin, dir.path(), &format!("agent-{i}")))
        .collect();
    clients[0].send(
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
            "name":"create_knowledge","arguments":{"title":"费用","body":"每月二十九元"}
        }}),
    );
    assert_ne!(clients[0].read()["result"]["isError"], true);
    let models = dir.path().join("models");
    fs::create_dir_all(&models).unwrap();
    std::os::unix::fs::symlink(
        std::env::var_os("MNEMO_TEST_GGUF").unwrap(),
        models.join("Qwen3-Embedding-0.6B-Q4_K_M.gguf"),
    )
    .unwrap();
    for round in [3, 4] {
        for c in &mut clients {
            c.send(
                json!({"jsonrpc":"2.0","id":round,"method":"tools/call","params":{
                    "name":"search","arguments":{"query":"费用"}
                }}),
            );
        }
        for c in &mut clients {
            let r = c.read();
            let result: Value =
                serde_json::from_str(r["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
            assert_eq!(result["effective_mode"], "hybrid");
            assert_eq!(result["data"][0]["id"], 1);
        }
        let pids = clients
            .iter()
            .map(|c| c.child.id().to_string())
            .collect::<Vec<_>>()
            .join(",");
        let open = Command::new("/usr/sbin/lsof")
            .args(["-nP", "-a", "-p", &pids, "-U"])
            .output()
            .unwrap();
        let text = String::from_utf8(open.stdout).unwrap();
        let holders: Vec<_> = text.lines().filter(|l| l.contains("qwen.sock")).collect();
        assert_eq!(holders.len(), 1, "{text}");
        if round == 3 {
            let pid = holders[0]
                .split_whitespace()
                .nth(1)
                .unwrap()
                .parse::<u32>()
                .unwrap();
            let index = clients.iter().position(|c| c.child.id() == pid).unwrap();
            drop(clients.remove(index));
        }
    }
    for c in &mut clients {
        c.finish();
    }
    let db = rusqlite::Connection::open(dir.path().join("ordinary.sqlite3")).unwrap();
    let count = |sql| db.query_row(sql, [], |r| r.get::<_, usize>(0)).unwrap();
    assert_eq!(count("SELECT count(*) FROM embedding"), 1);
    assert_eq!(
        count("SELECT count(*) FROM event WHERE op='search' AND outcome='ok'"),
        7
    );
    assert_eq!(
        count("SELECT count(DISTINCT actor) FROM event WHERE op='search'"),
        4
    );
}

// Simulate a launcher dying while a grandparent still owns the write end
// of the stdio pipe. EOF alone cannot detect this disconnect.
#[test]
fn parent_exit_with_inherited_stdin() {
    let dir = tempfile::tempdir().unwrap();
    let mut launcher = Command::new("/bin/sh")
        .args([
            "-c",
            r#"exec 3<&0; "$@" <&3 & pid=$!; echo "$pid"; wait "$pid""#,
            "launcher",
            env!("CARGO_BIN_EXE_mnemo"),
            "mcp",
            "--offline",
        ])
        .env("MNEMO_CORE_DIR", dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = launcher.stdin.take().unwrap();
    let mut output = BufReader::new(launcher.stdout.take().unwrap());
    let mut line = String::new();
    output.read_line(&mut line).unwrap();
    let pid = line.trim().parse::<u32>().unwrap().to_string();
    let hello = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"launcher","version":"1"}
    }});
    writeln!(input, "{hello}").unwrap();
    line.clear();
    output.read_line(&mut line).unwrap();
    assert!(serde_json::from_str::<Value>(&line).unwrap()["result"].is_object());
    launcher.kill().unwrap();
    launcher.wait().unwrap();
    let deadline = Instant::now() + Duration::from_secs(12);
    while Command::new("/bin/ps")
        .args(["-p", &pid, "-o", "state="])
        .output()
        .unwrap()
        .status
        .success()
    {
        assert!(Instant::now() < deadline, "MCP survived its parent");
        std::thread::sleep(Duration::from_millis(250));
    }
    drop(input);
}
