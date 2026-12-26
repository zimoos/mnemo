// Single global controllable resident daemon (`mnemo daemon start/status/stop/unload/restart`).
// Uses mature building blocks:
// - `fd-lock`: RAII advisory file lock guaranteeing strictly one live daemon per user.
// - `tokio::net::UnixListener` + `tokio_util::codec::LinesCodec`: NDJSON JSON-RPC 2.0 (0 TCP ports).
// - `tokio_util::sync::CancellationToken` + `tokio_util::task::TaskTracker`: clean zero-orphan drain.
// - Single shared `Arc<Qwen>` weights with separate query/batch Metal contexts.
use crate::{args::DaemonCommand, model};
use anyhow::{Result, bail, ensure};
use futures::{SinkExt, StreamExt};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io,
    os::unix::{
        fs::{DirBuilderExt, MetadataExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    net::{UnixListener, UnixStream},
    sync::Notify,
};
use tokio_util::{
    codec::{Framed, LinesCodec},
    sync::CancellationToken,
    task::TaskTracker,
};

// Allow up to 64 MiB JSON-RPC frames so large documents never hit artificial truncation.
const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct DaemonMeta {
    pid: Option<u32>,
    version: String,
    exe: String,
    started_at: u64,
    idle_secs: u64,
    stopped_by_user: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct RpcRequest {
    id: u64,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Serialize, Deserialize)]
struct RpcResponse {
    id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

pub fn state_dir() -> Result<PathBuf> {
    let dir = if let Ok(custom) = std::env::var("MNEMO_DAEMON_DIR")
        && !custom.trim().is_empty()
    {
        PathBuf::from(custom.trim())
    } else {
        let uid = rustix::process::geteuid().as_raw();
        PathBuf::from(format!("/tmp/mnemo-{uid}"))
    };
    if let Err(e) = fs::DirBuilder::new().mode(0o700).create(&dir)
        && e.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(e.into());
    }
    let meta = dir.symlink_metadata()?;
    let uid = rustix::process::geteuid().as_raw();
    ensure!(
        meta.is_dir() && meta.uid() == uid && meta.mode() & 0o077 == 0,
        "private_socket_required"
    );
    Ok(dir)
}

fn sock_path(dir: &Path) -> PathBuf {
    dir.join("daemon.sock")
}
fn lock_path(dir: &Path) -> PathBuf {
    dir.join("daemon.lock")
}
fn meta_path(dir: &Path) -> PathBuf {
    dir.join("daemon.state.json")
}

fn read_meta(dir: &Path) -> DaemonMeta {
    fs::read(meta_path(dir))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn write_meta(dir: &Path, meta: &DaemonMeta) -> Result<()> {
    let path = meta_path(dir);
    let tmp = dir.join(format!("daemon.state.{}.tmp", std::process::id()));
    fs::write(&tmp, serde_json::to_vec_pretty(meta)?)?;
    fs::rename(&tmp, &path)?;
    Ok(())
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn is_stopped_by_user() -> bool {
    state_dir()
        .map(|d| read_meta(&d).stopped_by_user)
        .unwrap_or(false)
}

/// Synchronous RPC client call against the running global daemon socket.
fn rpc_sync(method: &str, params: Value) -> Result<Value> {
    let dir = state_dir()?;
    let socket = sock_path(&dir);
    let stream = std::os::unix::net::UnixStream::connect(&socket)?;
    // Activity-based behavior: no rigid 10s/120s kill timeout on active batch jobs.
    use io::{BufRead, BufReader, Write};
    let mut writer = stream.try_clone()?;
    let req = RpcRequest {
        id: 1,
        method: method.into(),
        params,
    };
    writeln!(writer, "{}", serde_json::to_string(&req)?)?;
    writer.flush()?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let n = reader.read_line(&mut line)?;
    ensure!(n > 0, "daemon_closed");
    let resp: RpcResponse = serde_json::from_str(&line)?;
    if let Some(err) = resp.error {
        bail!("{}", err);
    }
    Ok(resp.result.unwrap_or(Value::Null))
}

fn ensure_running_autostart() -> Result<()> {
    let dir = state_dir()?;
    if rpc_sync("daemon.health", json!({})).is_ok() {
        return Ok(());
    }
    if read_meta(&dir).stopped_by_user {
        bail!("daemon_stopped");
    }
    spawn_daemon(0, false, None, 16, 8192, true)
}

fn spawn_daemon(
    idle_secs: u64,
    preload: bool,
    model_dir: Option<&Path>,
    batch_seqs: u32,
    batch_tokens: u32,
    auto_started: bool,
) -> Result<()> {
    let dir = state_dir()?;
    if !auto_started {
        let mut meta = read_meta(&dir);
        meta.stopped_by_user = false;
        let _ = write_meta(&dir, &meta);
    }
    let exe = std::env::current_exe()?;
    let mut cmd = Command::new(exe);
    cmd.args(["daemon", "serve", "--idle-secs", &idle_secs.to_string()]);
    cmd.args(["--batch-seqs", &batch_seqs.to_string()]);
    cmd.args(["--batch-tokens", &batch_tokens.to_string()]);
    if preload {
        cmd.arg("--preload");
    }
    if let Some(md) = model_dir {
        cmd.arg("--model-dir").arg(md);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Detach cleanly into its own session so terminal closure never kills or zombies it.
    unsafe {
        cmd.pre_exec(|| {
            if libc_setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn()?;
    // Wait up to progress check for daemon socket readiness; if another racer won the lock,
    // our child exits 0 cleanly and we reap it here (zero zombie!).
    let start = Instant::now();
    loop {
        if let Ok(Some(_)) = child.try_wait() {
            // Lost election or exited — verify winner is answering.
            if rpc_sync("daemon.health", json!({})).is_ok() {
                return Ok(());
            }
            bail!("daemon_failed");
        }
        if rpc_sync("daemon.health", json!({})).is_ok() {
            // Reap in a brief detached wait only after confirming socket is live.
            std::thread::Builder::new()
                .name("mnemo-reap".into())
                .spawn(move || {
                    let _ = child.wait();
                })?;
            return Ok(());
        }
        if start.elapsed() > Duration::from_secs(30) {
            let _ = child.kill();
            let _ = child.wait();
            bail!("daemon_start_failed");
        }
        std::thread::sleep(Duration::from_millis(30));
    }
}

unsafe fn libc_setsid() -> i32 {
    unsafe extern "C" {
        fn setsid() -> i32;
    }
    unsafe { setsid() }
}

pub fn handle_command(cmd: &DaemonCommand) -> Result<Value> {
    match cmd {
        DaemonCommand::Start {
            idle_secs,
            preload,
            model_dir,
            batch_seqs,
            batch_tokens,
        } => {
            if let Ok(status) = rpc_sync("daemon.status", json!({})) {
                if *preload
                    && status["model_loaded"] != true
                    && let Ok(root) = crate::library_path(None)
                {
                    let _ = rpc_sync("daemon.preload", json!({"root": root}));
                }
                return rpc_sync("daemon.status", json!({}));
            }
            spawn_daemon(
                *idle_secs,
                *preload,
                model_dir.as_deref(),
                *batch_seqs,
                *batch_tokens,
                false,
            )?;
            rpc_sync("daemon.status", json!({}))
        }
        DaemonCommand::Status => {
            let dir = state_dir()?;
            let meta = read_meta(&dir);
            match rpc_sync("daemon.status", json!({})) {
                Ok(mut v) => {
                    if let Some(obj) = v.as_object_mut() {
                        obj.insert("stopped_by_user".into(), json!(meta.stopped_by_user));
                    }
                    Ok(v)
                }
                Err(_) => Ok(json!({
                    "running": false,
                    "stopped_by_user": meta.stopped_by_user,
                    "socket": sock_path(&dir),
                    "model_loaded": false,
                })),
            }
        }
        DaemonCommand::Stop { timeout_secs } => {
            let dir = state_dir()?;
            let mut meta = read_meta(&dir);
            meta.stopped_by_user = true;
            write_meta(&dir, &meta)?;
            let pid = rpc_sync("daemon.status", json!({}))
                .ok()
                .and_then(|v| v["pid"].as_u64())
                .map(|p| p as u32)
                .or(meta.pid);
            let _ = rpc_sync("daemon.shutdown", json!({}));
            let start = Instant::now();
            let grace = Duration::from_secs((*timeout_secs).max(2));
            let mut sigterm_sent = false;
            while start.elapsed() < grace + Duration::from_secs(5) {
                let alive = pid.is_some_and(pid_alive);
                let socket_live = rpc_sync("daemon.health", json!({})).is_ok();
                if !alive && !socket_live {
                    let _ = fs::remove_file(sock_path(&dir));
                    meta.pid = None;
                    let _ = write_meta(&dir, &meta);
                    return Ok(json!({"stopped": true, "stopped_by_user": true}));
                }
                if !sigterm_sent && start.elapsed() >= grace {
                    if let Some(p) = pid {
                        let _ = rustix::process::kill_process(
                            rustix::process::Pid::from_raw(p as i32).unwrap(),
                            rustix::process::Signal::TERM,
                        );
                    }
                    sigterm_sent = true;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            if let Some(p) = pid
                && pid_alive(p)
            {
                let _ = rustix::process::kill_process(
                    rustix::process::Pid::from_raw(p as i32).unwrap(),
                    rustix::process::Signal::KILL,
                );
            }
            let _ = fs::remove_file(sock_path(&dir));
            meta.pid = None;
            let _ = write_meta(&dir, &meta);
            Ok(json!({"stopped": true, "stopped_by_user": true}))
        }
        DaemonCommand::Unload => {
            ensure!(
                rpc_sync("daemon.health", json!({})).is_ok(),
                "daemon_not_running"
            );
            rpc_sync("daemon.unload", json!({}))
        }
        DaemonCommand::Restart {
            idle_secs,
            preload,
            model_dir,
        } => {
            let _ = handle_command(&DaemonCommand::Stop { timeout_secs: 15 })?;
            handle_command(&DaemonCommand::Start {
                idle_secs: *idle_secs,
                preload: *preload,
                model_dir: model_dir.clone(),
                batch_seqs: 16,
                batch_tokens: 8192,
            })
        }
        DaemonCommand::Serve {
            idle_secs,
            preload,
            model_dir,
            batch_seqs,
            batch_tokens,
        } => {
            serve(
                *idle_secs,
                *preload,
                model_dir.clone(),
                *batch_seqs,
                *batch_tokens,
            )?;
            Ok(json!({"served": true}))
        }
    }
}

fn pid_alive(pid: u32) -> bool {
    let Some(p) = rustix::process::Pid::from_raw(pid as i32) else {
        return false;
    };
    rustix::process::test_kill_process(p).is_ok()
}

// ============================================================================
// Daemon Server Implementation
// ============================================================================

struct DaemonState {
    started: Instant,
    started_at: u64,
    idle_secs: u64,
    socket: PathBuf,
    model_session: Mutex<model::Session>,
    jieba: Mutex<Option<Arc<jieba_rs::Jieba>>>,
    active_queries: AtomicUsize,
    pending_index_jobs: AtomicUsize,
    completed_index_jobs: AtomicU64,
    total_requests: AtomicU64,
    last_activity: Mutex<Instant>,
    cancel: CancellationToken,
    index_notify: Notify,
    index_queue: Mutex<Vec<IndexJob>>,
}

#[derive(Clone)]
struct IndexJob {
    root: PathBuf,
    scope: String,
    only: Option<Vec<i64>>,
}

impl DaemonState {
    fn touch(&self) {
        if let Ok(mut t) = self.last_activity.lock() {
            *t = Instant::now();
        }
    }

    fn status_json(&self) -> Value {
        let model_loaded = self
            .model_session
            .lock()
            .map(|s| s.is_loaded())
            .unwrap_or(false);
        json!({
            "running": true,
            "pid": std::process::id(),
            "version": env!("CARGO_PKG_VERSION"),
            "uptime_secs": self.started.elapsed().as_secs(),
            "started_at": self.started_at,
            "idle_secs": self.idle_secs,
            "socket": self.socket,
            "model_loaded": model_loaded,
            "active_queries": self.active_queries.load(Ordering::Relaxed),
            "pending_index_jobs": self.pending_index_jobs.load(Ordering::Relaxed),
            "completed_index_jobs": self.completed_index_jobs.load(Ordering::Relaxed),
            "total_requests": self.total_requests.load(Ordering::Relaxed),
        })
    }

    fn tokenize(&self, texts: Vec<String>) -> Vec<Vec<String>> {
        let dict = {
            let mut guard = self.jieba.lock().unwrap();
            guard
                .get_or_insert_with(|| Arc::new(jieba_rs::Jieba::new()))
                .clone()
        };
        texts
            .par_iter()
            .map(|t| {
                dict.cut_for_search(t, false)
                    .into_iter()
                    .filter(|w| w.chars().any(char::is_alphanumeric))
                    .map(str::to_owned)
                    .collect()
            })
            .collect()
    }

    fn open_model(&self, root: &Path) -> Result<Arc<model::Qwen>> {
        let mut session = self
            .model_session
            .lock()
            .map_err(|_| anyhow::anyhow!("model_lock_failed"))?;
        session.open(root)
    }

    fn unload(&self) {
        if let Ok(mut s) = self.model_session.lock() {
            s.unload();
        }
        if let Ok(mut j) = self.jieba.lock() {
            *j = None;
        }
    }

    fn enqueue_index(&self, job: IndexJob) {
        if let Ok(mut q) = self.index_queue.lock() {
            // Coalesce identical (root, scope) full-scope jobs so storms don't pile up.
            if job.only.is_none()
                && q.iter()
                    .any(|e| e.root == job.root && e.scope == job.scope && e.only.is_none())
            {
                return;
            }
            q.push(job);
            self.pending_index_jobs.store(q.len(), Ordering::Relaxed);
        }
        self.index_notify.notify_one();
    }
}

fn serve(
    idle_secs: u64,
    preload: bool,
    model_dir: Option<PathBuf>,
    batch_seqs: u32,
    batch_tokens: u32,
) -> Result<()> {
    let dir = state_dir()?;
    let lock_file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_path(&dir))?;
    let mut lock = fd_lock::RwLock::new(lock_file);
    // Non-blocking election: strictly 1 daemon per user. Losers exit 0 cleanly.
    let Ok(_guard) = lock.try_write() else {
        return Ok(());
    };

    let sock = sock_path(&dir);
    if sock.try_exists()? {
        let _ = fs::remove_file(&sock);
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;

    let state = Arc::new(DaemonState {
        started: Instant::now(),
        started_at: unix_now(),
        idle_secs,
        socket: sock.clone(),
        model_session: Mutex::new(model::Session::with_config(
            batch_seqs,
            batch_tokens,
            model_dir,
        )),
        jieba: Mutex::new(None),
        active_queries: AtomicUsize::new(0),
        pending_index_jobs: AtomicUsize::new(0),
        completed_index_jobs: AtomicU64::new(0),
        total_requests: AtomicU64::new(0),
        last_activity: Mutex::new(Instant::now()),
        cancel: CancellationToken::new(),
        index_notify: Notify::new(),
        index_queue: Mutex::new(Vec::new()),
    });

    let meta = DaemonMeta {
        pid: Some(std::process::id()),
        version: env!("CARGO_PKG_VERSION").into(),
        exe: std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
        started_at: state.started_at,
        idle_secs,
        stopped_by_user: false,
    };
    let _ = write_meta(&dir, &meta);

    if preload && let Ok(root) = crate::library_path(None) {
        let _ = state.open_model(&root);
    }

    let result = rt.block_on(async move {
        let listener = UnixListener::bind(&sock)?;
        let tracker = TaskTracker::new();

        // Spawn single serialized background index orchestrator (each job uses multi-seq GPU batch + rayon CPU parallel edges!).
        let idx_state = state.clone();
        tracker.spawn(async move {
            loop {
                let job = {
                    let mut q = idx_state.index_queue.lock().unwrap();
                    if q.is_empty() {
                        None
                    } else {
                        let j = q.remove(0);
                        idx_state
                            .pending_index_jobs
                            .store(q.len(), Ordering::Relaxed);
                        Some(j)
                    }
                };
                if let Some(job) = job {
                    idx_state.touch();
                    let worker_state = idx_state.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        let compute = crate::Compute::in_process_from_daemon(worker_state.clone());
                        if let Ok(mut db) = crate::open_db(&job.root) {
                            let _ = crate::indexer::index_scope(
                                &mut db,
                                &job.scope,
                                job.only.as_deref(),
                                &job.root,
                                &compute,
                            );
                        }
                    })
                    .await;
                    idx_state
                        .completed_index_jobs
                        .fetch_add(1, Ordering::Relaxed);
                    idx_state.touch();
                    continue;
                }
                tokio::select! {
                    _ = idx_state.cancel.cancelled() => break,
                    _ = idx_state.index_notify.notified() => continue,
                }
            }
        });

        // Optional idle watcher (only active when idle_secs > 0).
        if state.idle_secs > 0 {
            let idle_state = state.clone();
            tracker.spawn(async move {
                loop {
                    tokio::select! {
                        _ = idle_state.cancel.cancelled() => break,
                        _ = tokio::time::sleep(Duration::from_secs(5)) => {
                            let idle_for = idle_state
                                .last_activity
                                .lock()
                                .map(|t| t.elapsed())
                                .unwrap_or_default();
                            let busy = idle_state.active_queries.load(Ordering::Relaxed) > 0
                                || idle_state.pending_index_jobs.load(Ordering::Relaxed) > 0;
                            if !busy && idle_for >= Duration::from_secs(idle_state.idle_secs) {
                                idle_state.cancel.cancel();
                                break;
                            }
                        }
                    }
                }
            });
        }

        // Accept loop with graceful CancellationToken exit.
        loop {
            tokio::select! {
                _ = state.cancel.cancelled() => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { break };
                    let conn_state = state.clone();
                    tracker.spawn(async move {
                        handle_connection(stream, conn_state).await;
                    });
                }
            }
        }

        tracker.close();
        tracker.wait().await;
        // Release Metal model weights cleanly before exiting.
        state.unload();
        let _ = fs::remove_file(&sock);
        Ok::<_, anyhow::Error>(())
    });

    rt.shutdown_timeout(Duration::from_secs(3));
    result
}

async fn handle_connection(stream: UnixStream, state: Arc<DaemonState>) {
    let mut framed = Framed::new(stream, LinesCodec::new_with_max_length(MAX_FRAME_BYTES));
    while let Some(line_res) = framed.next().await {
        let Ok(line) = line_res else { break };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<RpcRequest>(&line) else {
            let err = RpcResponse {
                id: 0,
                result: None,
                error: Some("invalid_input".into()),
            };
            let _ = framed.send(serde_json::to_string(&err).unwrap()).await;
            continue;
        };
        state.total_requests.fetch_add(1, Ordering::Relaxed);
        state.touch();

        let resp = dispatch_rpc(&state, req).await;
        if let Ok(encoded) = serde_json::to_string(&resp)
            && framed.send(encoded).await.is_err()
        {
            break;
        }
    }
}

async fn dispatch_rpc(state: &Arc<DaemonState>, req: RpcRequest) -> RpcResponse {
    let id = req.id;
    let res: Result<Value> = match req.method.as_str() {
        "daemon.health" => Ok(json!({"ok": true})),
        "daemon.status" => Ok(state.status_json()),
        "daemon.unload" => {
            state.unload();
            Ok(json!({"unloaded": true}))
        }
        "daemon.preload" => {
            let root = req.params["root"].as_str().unwrap_or_default().to_owned();
            let s = state.clone();
            tokio::task::spawn_blocking(move || {
                s.open_model(Path::new(&root))?;
                Ok::<_, anyhow::Error>(json!({"model_loaded": true}))
            })
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("worker_failed")))
        }
        "daemon.shutdown" => {
            state.cancel.cancel();
            Ok(json!({"shutting_down": true}))
        }
        "compute.tokenize" => {
            let texts: Vec<String> =
                serde_json::from_value(req.params["texts"].clone()).unwrap_or_default();
            let s = state.clone();
            tokio::task::spawn_blocking(move || Ok(json!({"tokens": s.tokenize(texts)})))
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("tokenizer_failed")))
        }
        "compute.embed" => {
            let root = req.params["root"].as_str().unwrap_or_default().to_owned();
            let text = req.params["text"].as_str().unwrap_or_default().to_owned();
            let document = req.params["document"].as_bool().unwrap_or(false);
            let s = state.clone();
            s.active_queries.fetch_add(1, Ordering::Relaxed);
            let out = tokio::task::spawn_blocking(move || {
                let engine = s.open_model(Path::new(&root))?;
                let vec = if document {
                    engine.document(&text)?
                } else {
                    engine.embed(&text)?
                };
                Ok::<_, anyhow::Error>(json!({"vector": vec}))
            })
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("inference_failed")));
            state.active_queries.fetch_sub(1, Ordering::Relaxed);
            out
        }
        "compute.embed_batch" => {
            let root = req.params["root"].as_str().unwrap_or_default().to_owned();
            let texts: Vec<String> =
                serde_json::from_value(req.params["texts"].clone()).unwrap_or_default();
            let s = state.clone();
            s.active_queries.fetch_add(1, Ordering::Relaxed);
            let out = tokio::task::spawn_blocking(move || {
                let engine = s.open_model(Path::new(&root))?;
                let vecs = engine.embed_batch(&texts)?;
                Ok::<_, anyhow::Error>(json!({"vectors": vecs}))
            })
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("inference_failed")));
            state.active_queries.fetch_sub(1, Ordering::Relaxed);
            out
        }
        "index.enqueue" => {
            let root = req.params["root"].as_str().unwrap_or_default();
            let scope = req.params["scope"].as_str().unwrap_or("global");
            let only: Option<Vec<i64>> = serde_json::from_value(req.params["only"].clone()).ok();
            state.enqueue_index(IndexJob {
                root: PathBuf::from(root),
                scope: scope.to_owned(),
                only,
            });
            Ok(json!({
                "queued": true,
                "pending_index_jobs": state.pending_index_jobs.load(Ordering::Relaxed)
            }))
        }
        other => Err(anyhow::anyhow!("unknown_method:{other}")),
    };

    match res {
        Ok(val) => RpcResponse {
            id,
            result: Some(val),
            error: None,
        },
        Err(e) => RpcResponse {
            id,
            result: None,
            error: Some(crate::error_code(&e).to_owned()),
        },
    }
}

// ============================================================================
// Client Facade (`Compute`) used transparently by CLI, MCP and Daemon jobs
// ============================================================================

#[derive(Clone)]
pub struct Compute {
    mode: ComputeMode,
}

#[derive(Clone)]
enum ComputeMode {
    DaemonClient,
    InProcess {
        jieba: Arc<Mutex<Option<Arc<jieba_rs::Jieba>>>>,
        model: Arc<Mutex<model::Session>>,
    },
    DaemonInternal(Arc<DaemonState>),
}

impl Default for Compute {
    fn default() -> Self {
        Self::new(false)
    }
}

impl Compute {
    pub fn new(no_daemon: bool) -> Self {
        if no_daemon {
            Self {
                mode: ComputeMode::InProcess {
                    jieba: Arc::new(Mutex::new(None)),
                    model: Arc::new(Mutex::new(model::Session::default())),
                },
            }
        } else {
            Self {
                mode: ComputeMode::DaemonClient,
            }
        }
    }

    fn in_process_from_daemon(state: Arc<DaemonState>) -> Self {
        Self {
            mode: ComputeMode::DaemonInternal(state),
        }
    }

    pub fn split(&self, texts: Vec<String>) -> Result<Vec<Vec<String>>> {
        match &self.mode {
            ComputeMode::DaemonInternal(s) => Ok(s.tokenize(texts)),
            ComputeMode::InProcess { jieba, .. } => Ok(tokenize_local(jieba, &texts)),
            ComputeMode::DaemonClient => {
                if !is_stopped_by_user()
                    && ensure_running_autostart().is_ok()
                    && let Ok(val) = rpc_sync("compute.tokenize", json!({"texts": texts}))
                    && let Ok(tokens) = serde_json::from_value(val["tokens"].clone())
                {
                    return Ok(tokens);
                }
                // Respect user `daemon stop` cleanly: tokenize fast in-process without restarting daemon.
                let temp = Mutex::new(None);
                Ok(tokenize_local(&temp, &texts))
            }
        }
    }

    pub fn embed(&self, root: &Path, text: &str, document: bool) -> Result<Vec<f32>> {
        ensure!(model::is_present(root), "model_unavailable");
        match &self.mode {
            ComputeMode::DaemonInternal(s) => {
                let engine = s.open_model(root)?;
                if document {
                    engine.document(text)
                } else {
                    engine.embed(text)
                }
            }
            ComputeMode::InProcess { model, .. } => {
                let engine = model
                    .lock()
                    .map_err(|_| anyhow::anyhow!("inference_failed"))?
                    .open(root)?;
                if document {
                    engine.document(text)
                } else {
                    engine.embed(text)
                }
            }
            ComputeMode::DaemonClient => {
                ensure_running_autostart()?;
                let val = rpc_sync(
                    "compute.embed",
                    json!({"root": root, "text": text, "document": document}),
                )?;
                let vec: Vec<f32> = serde_json::from_value(val["vector"].clone())?;
                Ok(vec)
            }
        }
    }

    pub fn embed_batch(&self, root: &Path, texts: &[String]) -> Result<Vec<Option<Vec<f32>>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        ensure!(model::is_present(root), "model_unavailable");
        match &self.mode {
            ComputeMode::DaemonInternal(s) => {
                let engine = s.open_model(root)?;
                engine.embed_batch(texts)
            }
            ComputeMode::InProcess { model, .. } => {
                let engine = model
                    .lock()
                    .map_err(|_| anyhow::anyhow!("inference_failed"))?
                    .open(root)?;
                engine.embed_batch(texts)
            }
            ComputeMode::DaemonClient => {
                ensure_running_autostart()?;
                let val = rpc_sync("compute.embed_batch", json!({"root": root, "texts": texts}))?;
                let vecs: Vec<Option<Vec<f32>>> = serde_json::from_value(val["vectors"].clone())?;
                Ok(vecs)
            }
        }
    }

    /// Fire-and-forget enqueue of parallel indexing + edge building on the global daemon.
    pub fn enqueue_index(&self, root: &Path, scope: &str, only: Option<Vec<i64>>) {
        match &self.mode {
            ComputeMode::DaemonInternal(s) => {
                s.enqueue_index(IndexJob {
                    root: root.to_path_buf(),
                    scope: scope.to_owned(),
                    only,
                });
            }
            ComputeMode::DaemonClient => {
                if is_stopped_by_user() || !model::is_present(root) {
                    return;
                }
                if ensure_running_autostart().is_ok() {
                    let _ = rpc_sync(
                        "index.enqueue",
                        json!({"root": root, "scope": scope, "only": only}),
                    );
                }
            }
            ComputeMode::InProcess { .. } => {}
        }
    }
}

fn tokenize_local(
    jieba: &Mutex<Option<Arc<jieba_rs::Jieba>>>,
    texts: &[String],
) -> Vec<Vec<String>> {
    let dict = {
        let mut g = jieba.lock().unwrap();
        g.get_or_insert_with(|| Arc::new(jieba_rs::Jieba::new()))
            .clone()
    };
    texts
        .par_iter()
        .map(|t| {
            dict.cut_for_search(t, false)
                .into_iter()
                .filter(|w| w.chars().any(char::is_alphanumeric))
                .map(str::to_owned)
                .collect()
        })
        .collect()
}
