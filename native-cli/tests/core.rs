use serde_json::Value;
use std::{fs, process::Command};
fn cli(tmp: &tempfile::TempDir) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_mnemo"));
    c.env("MNEMO_CORE_DIR", tmp.path().join("数据 目录"));
    c
}
fn call(tmp: &tempfile::TempDir, args: &[&str]) -> Value {
    let o = cli(tmp).args(args).output().unwrap();
    let v: Value = serde_json::from_slice(&o.stdout).unwrap_or_else(|_| panic!("{o:?}"));
    assert_eq!(o.status.success(), v.get("error").is_none(), "{o:?}");
    v
}
#[test]
fn revisions_edges_search() {
    let t = tempfile::tempdir().unwrap();
    let go = |a: &[&str]| call(&t, a);
    assert_eq!(go(&["create", "--title", "发布规范"])["id"], 1);
    assert_eq!(
        go(&[
            "create",
            "--title",
            "执行",
            "--body",
            "[[发布规范]] [[发布规范]] 知识管理"
        ])["id"],
        2
    );
    assert_eq!(go(&["related", "1"]).as_array().unwrap().len(), 1);
    assert_eq!(go(&["link", "1", "2"])["changed"], true);
    assert_eq!(go(&["link", "2", "1"])["changed"], false);
    assert_eq!(
        go(&["search", "知识", "--mode", "hybrid"])["data"][0]["id"],
        2
    );
    assert_eq!(
        go(&["update", "2", "--expected-version", "1", "--body", "测试"])["version"],
        2
    );
    assert_eq!(go(&["get", "2", "--version", "1"])["title"], "执行");
    assert_eq!(go(&["related", "2"])[0]["origin"], "manual");
    assert_eq!(go(&["search", "知识"])["data"].as_array().unwrap().len(), 0);
    assert_eq!(go(&["archive", "2"])["state"], "archived");
    assert_eq!(go(&["list"]).as_array().unwrap().len(), 1);
    assert_eq!(go(&["unarchive", "2"])["state"], "active");
    assert_eq!(
        go(&["delete", "2", "--expected-version", "2"])["deleted"],
        true
    );
    assert_eq!(go(&["related", "1"]).as_array().unwrap().len(), 0);
}
#[test]
fn resources() {
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("素材 1.unknown");
    fs::write(&path, [0, 255, 1]).unwrap();
    let go = |a: &[&str]| call(&t, a);
    for i in 1..=2 {
        assert_eq!(go(&["add-file", path.to_str().unwrap()])["id"], i);
    }
    let a = go(&["file", "1"]);
    let p = a["path"].as_str().unwrap();
    assert_eq!(go(&["file", "2"])["path"], p);
    assert_eq!(
        go(&["add-file", path.to_str().unwrap(), "--reference"])["id"],
        3
    );
    assert_eq!(go(&["create", "--title", "demo", "--attach", "1"])["id"], 1);
    assert_eq!(go(&["rename-file", "1", "clip.mp4"])["id"], 1);
    assert_eq!(go(&["search", "clip"])["data"][0]["id"], 1);
    assert_eq!(go(&["remove-file", "1"])["error"]["code"], "in_use");
    assert_eq!(go(&["remove-file", "2"])["deleted"], true);
    assert_eq!(fs::read(p).unwrap(), [0, 255, 1]);
    assert_eq!(
        go(&["delete", "1", "--expected-version", "1"])["deleted"],
        true
    );
    assert_eq!(go(&["remove-file", "1"])["deleted"], true);
    assert!(!std::path::Path::new(p).exists());
    assert_eq!(go(&["remove-file", "3"])["deleted"], true);
    assert!(path.exists());
}
#[test]
fn boundary_and_trace() {
    let t = tempfile::tempdir().unwrap();
    let go = |a: &[&str]| call(&t, a);
    assert_eq!(
        go(&["--sensitivity", "secret", "add-file", "/never-open"])["error"]["code"],
        "sensitive_unsupported"
    );
    assert_eq!(
        go(&["create", "--title", "test1", "--attach", "42"])["error"]["code"],
        "resource_not_found"
    );
    assert_eq!(go(&["create", "--title", "test2"])["id"], 1);
    assert_eq!(
        go(&["--scope", "project:b", "get", "1"])["error"]["code"],
        "not_found"
    );
    assert_eq!(go(&["--scope", "session:b", "list"]), serde_json::json!([]));
    assert_eq!(
        go(&["search", "test3", "--mode", "vector"])["error"]["code"],
        "model_unavailable"
    );
    let log = go(&["events"]);
    assert_eq!(log.as_array().unwrap().len(), 4);
    for secret in ["test1", "test2", "test3", "never-open"] {
        assert!(!log.to_string().contains(secret));
    }
}
#[test]
fn concurrent_update() {
    let t = tempfile::tempdir().unwrap();
    assert_eq!(call(&t, &["create", "--title", "start"])["version"], 1);
    let start = |v: &str| {
        cli(&t)
            .args(["update", "1", "--expected-version", "1", "--title", v])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };
    let a = start("one");
    let b = start("two");
    let outputs = [a.wait_with_output().unwrap(), b.wait_with_output().unwrap()];
    assert_eq!(outputs.iter().filter(|o| o.status.success()).count(), 1);
    assert!(
        outputs
            .iter()
            .any(|o| String::from_utf8_lossy(&o.stdout).contains("version_conflict"))
    );
}
#[test]
fn no_op_and_history_protection() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path().join("input");
    fs::write(&p, "hello").unwrap();
    let go = |a: &[&str]| call(&t, a);
    assert_eq!(go(&["add-file", p.to_str().unwrap()])["id"], 1);
    assert_eq!(
        go(&["create", "--title", "a", "--attach", "1,1"])["version"],
        1
    );
    assert_eq!(
        go(&["update", "1", "--expected-version", "1", "--title", "a"])["changed"],
        false
    );
    assert_eq!(go(&["history", "1"]).as_array().unwrap().len(), 1);
    assert_eq!(
        go(&["update", "1", "--expected-version", "1", "--clear-files"])["version"],
        2
    );
    assert_eq!(go(&["remove-file", "1"])["error"]["code"], "in_use");
    assert_eq!(go(&["get", "1", "--version", "1"])["files"][0]["id"], 1);
    assert_eq!(
        go(&["--scope", "project:other", "file", "1"])["error"]["code"],
        "not_found"
    );
    assert_eq!(
        go(&[
            "--scope",
            "project:other",
            "create",
            "--title",
            "b",
            "--attach",
            "1"
        ])["error"]["code"],
        "resource_not_found"
    );
}

#[test]
fn model_detection_tracks_the_selected_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let status = || call(&tmp, &["model", "status"]);
    let info = status();
    assert_eq!(info["status"], "missing");
    assert_eq!(
        call(&tmp, &["model", "embed"])["error"]["code"],
        "model_unavailable"
    );
    let path = tmp
        .path()
        .canonicalize()
        .unwrap()
        .join("数据 目录/models")
        .join(info["model"].as_str().unwrap());
    assert_eq!(std::path::Path::new(info["path"].as_str().unwrap()), path);
    assert!(path.parent().unwrap().is_dir());
    fs::write(path.with_extension("gguf.part"), b"GGUF").unwrap();
    assert_eq!(status()["status"], "missing");
    fs::write(&path, b"GGUF").unwrap();
    assert_eq!(status()["status"], "invalid");
    assert_eq!(
        call(&tmp, &["model", "embed"])["error"]["code"],
        "model_invalid"
    );
    fs::File::create(&path)
        .unwrap()
        .set_len(info["expected_bytes"].as_u64().unwrap())
        .unwrap();
    assert_eq!(status()["status"], "invalid");
    let other = tmp.path().join("other");
    assert_eq!(
        call(
            &tmp,
            &["--data-dir", other.to_str().unwrap(), "model", "status"]
        )["status"],
        "missing"
    );
    fs::remove_file(path).unwrap();
    assert_eq!(status()["status"], "missing");
    assert_eq!(
        call(&tmp, &["--sensitivity", "sensitive", "model", "embed"])["error"]["code"],
        "sensitive_unsupported"
    );
}

#[test]
#[ignore = "requires MNEMO_TEST_GGUF pointing to the local Qwen GGUF"]
fn qwen_embeddings() {
    use std::io::Write;
    use std::process::Stdio;
    let tmp = tempfile::tempdir().unwrap();
    let info = call(&tmp, &["model", "status"]);
    let path = std::path::Path::new(info["path"].as_str().unwrap());
    std::os::unix::fs::symlink(std::env::var_os("MNEMO_TEST_GGUF").unwrap(), path).unwrap();
    assert_eq!(call(&tmp, &["model", "status"])["status"], "ready");
    let embed = |input: &str| {
        let mut child = cli(&tmp)
            .args(["model", "embed"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        let result: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(out.status.success(), "{result}");
        let v: Vec<f32> = serde_json::from_value(result["embedding"].clone()).unwrap();
        assert_eq!(v.len(), 1024);
        assert!((v.iter().map(|x| x * x).sum::<f32>() - 1.0).abs() < 1e-4);
        v
    };
    let query = embed("每个月的订阅费用是多少？");
    let score = |v: Vec<f32>| query.iter().zip(v).map(|(x, y)| x * y).sum::<f32>();
    let related = score(embed("会员价格\n每月收费二十九元。"));
    let other = score(embed("东京今天多云，明天有雨。"));
    eprintln!("related={related}, unrelated={other}");
    assert!(related > other);
    let events = call(&tmp, &["events"]);
    assert_eq!(
        events
            .as_array()
            .unwrap()
            .iter()
            .filter(|v| v["op"] == "model_embed")
            .count(),
        3
    );
    assert!(!events.to_string().contains("订阅费用"));
}
