// Only pure computations cross the socket. Each client owns its database,
// transactions, audit events and vault. No daemon or fork per connection.
use crate::model;
use anyhow::{Result, bail, ensure};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    net::Shutdown,
    os::unix::{
        fs::{DirBuilderExt, MetadataExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::Mutex,
    thread::{self, JoinHandle},
    time::Duration,
};

#[derive(Serialize, Deserialize)]
enum Job {
    Split(Vec<String>),
    Embed {
        root: PathBuf,
        text: String,
        document: bool,
    },
}
#[derive(Serialize, Deserialize)]
enum Reply {
    Words(Vec<Vec<String>>),
    Vector(Vec<f32>),
    Error(String),
}

// Separate lanes keep tokenization out of the Metal queue, including when
// indexing a title under a SQLite write transaction.
#[derive(Default)]
pub struct Compute {
    words: Lane,
    embeddings: Lane,
}
impl Compute {
    pub fn split(&self, texts: Vec<String>) -> Result<Vec<Vec<String>>> {
        let count = texts.len();
        match self.words.call("words", Job::Split(texts))? {
            Reply::Words(v) if v.len() == count => Ok(v),
            _ => bail!("tokenizer_failed"),
        }
    }

    pub fn embed(&self, root: &Path, text: &str, document: bool) -> Result<Vec<f32>> {
        ensure!(model::is_present(root), "model_unavailable");
        match self.embeddings.call(
            "qwen",
            Job::Embed {
                root: root.into(),
                text: text.into(),
                document,
            },
        )? {
            Reply::Vector(v) => Ok(v),
            Reply::Error(e) => match e.as_str() {
                "model_unavailable" => bail!("model_unavailable"),
                "model_invalid" => bail!("model_invalid"),
                "input_too_long" => bail!("input_too_long"),
                _ => bail!("inference_failed"),
            },
            _ => bail!("inference_failed"),
        }
    }
}

// One endpoint per Mac login user and executable build. Names stay short
// even for very long library paths. Never follow a pre-existing symlink.
fn directory() -> Result<PathBuf> {
    let uid = rustix::process::geteuid().as_raw();
    let exe = fs::metadata(std::env::current_exe()?)?;
    let dir = PathBuf::from(format!("/tmp/mnemo-{uid}-{:x}-{:x}", exe.dev(), exe.ino()));
    if let Err(e) = fs::DirBuilder::new().mode(0o700).create(&dir)
        && e.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(e.into());
    }
    let meta = dir.symlink_metadata()?;
    ensure!(
        meta.is_dir() && meta.uid() == uid && meta.mode() & 0o077 == 0,
        "private_socket_required"
    );
    Ok(dir)
}

#[derive(Default)]
struct Lane(Mutex<Option<Worker>>);
struct Worker {
    stop: UnixStream,
    handle: Option<JoinHandle<()>>,
}
impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.stop.shutdown(Shutdown::Both);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Lane {
    fn call(&self, name: &'static str, job: Job) -> Result<Reply> {
        let base = directory()?.join(name);
        let path = base.with_extension("sock");
        // A kernel wait instead of a retry loop, unbounded send queue or
        // per-request worker. The lock is also the election barrier.
        let turn = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(base.with_extension("lock"))?;
        turn.lock()?;
        let mut local = self
            .0
            .lock()
            .map_err(|_| anyhow::anyhow!("worker_failed"))?;
        // A peer may exit between connect and reply. Only pure jobs retry.
        for _ in 0..2 {
            let stream = match UnixStream::connect(&path) {
                Ok(stream) => stream,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
                    ) =>
                {
                    local.take();
                    if path.try_exists()? {
                        fs::remove_file(&path)?;
                    }
                    let listener = UnixListener::bind(&path)?;
                    let (stop, closed) = UnixStream::pair()?;
                    let handle = thread::Builder::new()
                        .name(format!("mnemo-{name}"))
                        .spawn(move || serve(listener, closed, name))?;
                    *local = Some(Worker {
                        stop,
                        handle: Some(handle),
                    });
                    UnixStream::connect(&path)?
                }
                Err(e) => return Err(e.into()),
            };
            match exchange(stream, &job) {
                Ok(reply) => return Ok(reply),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::UnexpectedEof
                            | io::ErrorKind::BrokenPipe
                            | io::ErrorKind::ConnectionReset
                    ) =>
                {
                    continue;
                }
                Err(e) => return Err(e.into()),
            }
        }
        bail!("worker_failed")
    }
}

fn exchange(mut stream: UnixStream, job: &Job) -> io::Result<Reply> {
    let bound = Some(Duration::from_secs(120));
    stream.set_write_timeout(bound)?;
    stream.set_read_timeout(bound)?;
    stream.write_all(&serde_json::to_vec(job)?)?;
    stream.shutdown(Shutdown::Write)?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response)?;
    if response.is_empty() {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(serde_json::from_slice(&response)?)
}

fn serve(listener: UnixListener, stop: UnixStream, name: &str) {
    let mut model = model::Session::default();
    let mut words = None;
    let mut last_query = None;
    let mut resident = false;
    let idle = Timespec {
        tv_sec: 60,
        tv_nsec: 0,
    };
    loop {
        let mut events = [
            PollFd::new(&listener, PollFlags::IN),
            PollFd::new(&stop, PollFlags::IN),
        ];
        match poll(&mut events, resident.then_some(&idle)) {
            Err(rustix::io::Errno::INTR) => continue,
            Ok(0) => {
                // Keep the rendezvous in the same live client. Rotating
                // owners on every wake leaves Metal and allocator state
                // spread across many otherwise idle agents.
                model = model::Session::default();
                words = None;
                last_query = None;
                resident = false;
                continue;
            }
            Err(_) => break,
            _ if !events[1].revents().is_empty() => break,
            _ => (),
        }
        let Ok((mut stream, _)) = listener.accept() else {
            break;
        };
        let timeout = Some(Duration::from_secs(10));
        let _ = stream.set_read_timeout(timeout);
        let _ = stream.set_write_timeout(timeout);
        let mut bytes = vec![];
        if stream.read_to_end(&mut bytes).is_err() {
            continue;
        }
        let Ok(job) = serde_json::from_slice::<Job>(&bytes) else {
            continue;
        };
        drop(bytes);
        resident = true;
        let reply = match job {
            Job::Split(texts) if name == "words" => {
                let dict = words.get_or_insert_with(jieba_rs::Jieba::new);
                Reply::Words(
                    texts
                        .iter()
                        .map(|t| {
                            dict.cut_for_search(t, false)
                                .into_iter()
                                .filter(|w| w.chars().any(char::is_alphanumeric))
                                .map(str::to_owned)
                                .collect()
                        })
                        .collect(),
                )
            }
            Job::Embed {
                root,
                text,
                document,
            } if name == "qwen" => {
                let result = model.open(&root).and_then(|engine| {
                    if document {
                        return engine.document(&text);
                    }
                    let key = blake3::hash(text.as_bytes());
                    if let Some((prior, value)) = &last_query
                        && *prior == key
                    {
                        return Ok(Vec::clone(value));
                    }
                    let v = engine.embed(&text)?;
                    last_query = Some((key, v.clone()));
                    Ok(v)
                });
                match result {
                    Ok(v) => Reply::Vector(v),
                    Err(e) => Reply::Error(crate::error_code(&e).into()),
                }
            }
            _ => continue,
        };
        if let Ok(data) = serde_json::to_vec(&reply) {
            let _ = stream.write_all(&data);
        }
    }
}
