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
    fn start(bin: &Path, dir: &Path, daemon_dir: &Path, actor: &str) -> Self {
        let mut child = Command::new(bin)
            .arg("--data-dir")
            .arg(dir)
            .env("MNEMO_DAEMON_DIR", daemon_dir)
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

fn call_daemon(bin: &Path, dir: &Path, daemon_dir: &Path, args: &[&str]) -> Value {
    let o = Command::new(bin)
        .arg("--data-dir")
        .arg(dir)
        .env("MNEMO_DAEMON_DIR", daemon_dir)
        .args(args)
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&o.stdout).unwrap_or_else(|_| panic!("{o:?}"));
    assert!(o.status.success(), "{v}");
    v
}

#[test]
fn mcp_repeated_disconnects() {
    let dir = tempfile::tempdir().unwrap();
    let ddir = dir.path().join("daemon");
    let bin = Path::new(env!("CARGO_BIN_EXE_mnemo"));
    for _ in 0..3 {
        let mut clients: Vec<_> = (0..4)
            .map(|i| Client::start(bin, dir.path(), &ddir, &format!("agent-{i}")))
            .collect();
        for c in &mut clients {
            c.finish();
        }
    }
    let _ = call_daemon(bin, dir.path(), &ddir, &["daemon", "stop"]);
}

#[test]
fn daemon_single_instance_unload_and_stop_respect() {
    let dir = tempfile::tempdir().unwrap();
    let ddir = dir.path().join("daemon");
    let bin = Path::new(env!("CARGO_BIN_EXE_mnemo"));

    // Race 10 concurrent starts -> strictly 1 winning daemon PID.
    let children: Vec<_> = (0..10)
        .map(|_| {
            Command::new(bin)
                .env("MNEMO_CORE_DIR", dir.path())
                .env("MNEMO_DAEMON_DIR", &ddir)
                .args(["daemon", "start"])
                .stdout(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    let mut pids = std::collections::HashSet::new();
    for c in children {
        let out = c.wait_with_output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["running"], true);
        pids.insert(v["pid"].as_u64().unwrap());
    }
    assert_eq!(pids.len(), 1, "expected exactly 1 daemon PID, got {pids:?}");

    let status = call_daemon(bin, dir.path(), &ddir, &["daemon", "status"]);
    assert_eq!(status["running"], true);
    assert_eq!(
        call_daemon(bin, dir.path(), &ddir, &["daemon", "unload"])["unloaded"],
        true
    );
    assert_eq!(
        call_daemon(bin, dir.path(), &ddir, &["daemon", "stop"])["stopped"],
        true
    );

    let after = call_daemon(bin, dir.path(), &ddir, &["daemon", "status"]);
    assert_eq!(after["running"], false);
    assert_eq!(after["stopped_by_user"], true);

    // Confirm PID exited cleanly (zero orphan)
    let pid = (*pids.iter().next().unwrap()).to_string();
    assert!(
        !Command::new("/bin/ps")
            .args(["-p", &pid, "-o", "state="])
            .output()
            .unwrap()
            .status
            .success(),
        "daemon PID {pid} still alive after stop"
    );
}

#[test]
#[ignore = "uses the pinned local Qwen GGUF"]
fn share_and_recover() {
    let dir = tempfile::tempdir().unwrap();
    let ddir = dir.path().join("daemon");
    let bin = Path::new(env!("CARGO_BIN_EXE_mnemo"));
    let models = dir.path().join("models");
    fs::create_dir_all(&models).unwrap();
    std::os::unix::fs::symlink(
        std::env::var_os("MNEMO_TEST_GGUF").unwrap(),
        models.join("Qwen3-Embedding-0.6B-Q4_K_M.gguf"),
    )
    .unwrap();

    let mut clients: Vec<_> = (0..4)
        .map(|i| Client::start(bin, dir.path(), &ddir, &format!("agent-{i}")))
        .collect();
    clients[0].send(
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
            "name":"create_knowledge","arguments":{"title":"费用","body":"每月二十九元"}
        }}),
    );
    assert_ne!(clients[0].read()["result"]["isError"], true);
    let _ = call_daemon(bin, dir.path(), &ddir, &["model", "index"]);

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
            assert_eq!(result["agent_tasks"]["required_task"]["mandatory"], true);
        }
        let dstatus = call_daemon(bin, dir.path(), &ddir, &["daemon", "status"]);
        assert_eq!(dstatus["running"], true);
        assert_eq!(dstatus["model_loaded"], true);
        if round == 3 {
            // Restart daemon mid-session and confirm all MCP clients recover transparently.
            let _ = call_daemon(bin, dir.path(), &ddir, &["daemon", "restart"]);
        }
    }
    for c in &mut clients {
        c.finish();
    }
    let _ = call_daemon(bin, dir.path(), &ddir, &["daemon", "stop"]);
    let db = rusqlite::Connection::open(dir.path().join("ordinary.sqlite3")).unwrap();
    let count = |sql| db.query_row(sql, [], |r| r.get::<_, usize>(0)).unwrap();
    assert_eq!(count("SELECT count(*) FROM embedding"), 1);
    assert_eq!(count("SELECT count(*) FROM chunk_embedding"), 1);
    assert_eq!(
        count("SELECT count(*) FROM event WHERE op='search' AND outcome='ok'"),
        8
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
    let ddir = dir.path().join("daemon");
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
        .env("MNEMO_DAEMON_DIR", &ddir)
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
    let _ = call_daemon(
        Path::new(env!("CARGO_BIN_EXE_mnemo")),
        dir.path(),
        &ddir,
        &["daemon", "stop"],
    );
}
