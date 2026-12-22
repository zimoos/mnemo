use crate::args::ModelCommand;
use anyhow::{Context, Result, bail, ensure};
use llama_cpp_2::{
    context::params::{LlamaContextParams, LlamaPoolingType},
    llama_backend::LlamaBackend,
    llama_batch::LlamaBatch,
    model::{LlamaModel, params::LlamaModelParams},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, ErrorKind},
    path::Path,
};

const NAME: &str = "Qwen3-Embedding-0.6B-Q4_K_M.gguf";
const SIZE: u64 = 639_150_592;
pub const SHA256: &str = "06507c7b42688469c4e7298b0a1e16deff06caf291cf0a5b278c308249c3e439";
const DIMENSIONS: usize = 1024;

fn inspect(path: &Path) -> Result<&'static str> {
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok("missing"),
        Err(e) => return Err(e.into()),
    };
    if !meta.is_file() || meta.len() != SIZE {
        return Ok("invalid");
    }
    let mut file = File::open(path)?;
    let mut hash = Sha256::new();
    io::copy(&mut file, &mut hash)?;
    Ok(if format!("{:x}", hash.finalize()) == SHA256 {
        "ready"
    } else {
        "invalid"
    })
}

pub fn check(root: &Path) -> Result<()> {
    match inspect(&root.join("models").join(NAME))? {
        "missing" => bail!("model_unavailable"),
        "invalid" => bail!("model_invalid"),
        _ => Ok(()),
    }
}

pub fn run(root: &Path, action: &ModelCommand, compute: &crate::Compute) -> Result<Value> {
    let dir = root.join("models");
    fs::create_dir_all(&dir)?;
    let path = dir.join(NAME);
    let status = inspect(&path)?;
    match action {
        ModelCommand::Download | ModelCommand::Index => unreachable!(),
        ModelCommand::Status => Ok(json!({
            "model": NAME, "path": path, "status": status,
            "expected_bytes": SIZE, "expected_sha256": SHA256
        })),
        ModelCommand::Embed => {
            match status {
                "missing" => bail!("model_unavailable"),
                "invalid" => bail!("model_invalid"),
                _ => (),
            }
            let input = io::read_to_string(io::stdin().lock())?;
            ensure!(!input.trim().is_empty(), "empty_input");
            let vector = compute.embed(root, &input, false)?;
            Ok(json!({"model": NAME,"dimensions":vector.len(),"embedding":vector}))
        }
    }
}

// A caller embedding multiple documents can reuse the weights while each
// document gets a separate context. Drop the model before its backend.
pub struct Qwen {
    model: LlamaModel,
    backend: LlamaBackend,
}

impl Qwen {
    fn load(path: &Path) -> Result<Self> {
        llama_cpp_2::send_logs_to_tracing(
            llama_cpp_2::LogOptions::default().with_logs_enabled(false),
        );
        let backend = LlamaBackend::init().context("backend_unavailable")?;
        let params = LlamaModelParams::default().with_n_gpu_layers(u32::MAX);
        let model =
            LlamaModel::load_from_file(&backend, path, &params).context("model_load_failed")?;
        Ok(Self { model, backend })
    }

    pub fn embed(&self, text: &str) -> Result<Vec<f32>> {
        let vocab = self.model.vocab();
        let mut tokens = vocab.tokenize(text.as_bytes(), true, false);
        if tokens.last() != Some(&vocab.eos()) {
            tokens.push(vocab.eos());
        }
        ensure!(
            tokens.len() <= self.model.n_ctx_train() as usize,
            "input_too_long"
        );
        self.encode(&tokens)
    }

    // Bound the Metal working set without dropping the tail of long articles.
    pub fn document(&self, text: &str) -> Result<Vec<f32>> {
        let vocab = self.model.vocab();
        let tokens = vocab.tokenize(text.as_bytes(), true, false);
        let mut sum = vec![0.0; DIMENSIONS];
        for chunk in tokens.chunks(1023) {
            let mut input = chunk.to_vec();
            if input.last() != Some(&vocab.eos()) {
                input.push(vocab.eos());
            }
            for (dst, x) in sum.iter_mut().zip(self.encode(&input)?) {
                *dst += x * chunk.len() as f32;
            }
        }
        normalize(&sum)
    }

    fn encode(&self, tokens: &[llama_cpp_2::token::LlamaToken]) -> Result<Vec<f32>> {
        let model = &self.model;
        // Keep the entire sequence in one microbatch for last-token pooling.
        let n = (tokens.len() as u32).max(512);
        let params = LlamaContextParams::default()
            .with_embeddings(true)
            .with_pooling_type(LlamaPoolingType::Last)
            .with_n_ctx(std::num::NonZeroU32::new(n))
            .with_n_batch(n)
            .with_n_ubatch(n);
        let mut ctx = model
            .new_context(&self.backend, params)
            .context("context_failed")?;
        let mut batch = LlamaBatch::new(tokens.len(), 1);
        batch
            .add_sequence(tokens, 0, false)
            .context("batch_failed")?;
        ctx.decode(&mut batch).context("inference_failed")?;
        let v = ctx.embeddings_seq_ith(0).context("embedding_unavailable")?;
        normalize(v)
    }
}
fn normalize(v: &[f32]) -> Result<Vec<f32>> {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    ensure!(
        v.len() == DIMENSIONS && norm.is_finite() && norm > 0.0,
        "invalid_embedding"
    );
    Ok(v.iter().map(|x| x / norm).collect())
}

// The session must drop before llama.cpp's Metal shutdown. Its lifetime is
// one CLI command or one MCP server, never a process-global static.
use std::sync::Arc;
#[derive(Default)]
pub struct Session(Option<Cached>);
struct Cached {
    verified: std::collections::VecDeque<(u64, u64, i64, i64, u64)>,
    engine: Arc<Qwen>,
}
impl Session {
    pub fn open(&mut self, root: &Path) -> Result<Arc<Qwen>> {
        use std::os::unix::fs::MetadataExt;
        let cache = &mut self.0;
        let path = root.join("models").join(NAME);
        let meta = match fs::metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                *cache = None;
                bail!("model_unavailable")
            }
            Err(e) => return Err(e.into()),
        };
        let stamp = (
            meta.dev(),
            meta.ino(),
            meta.ctime(),
            meta.ctime_nsec(),
            meta.len(),
        );
        if let Some(cached) = cache.as_ref()
            && cached.verified.contains(&stamp)
        {
            return Ok(cached.engine.clone());
        }
        match inspect(&path)? {
            "ready" => {
                // Every accepted file has the same pinned digest, including
                // separate copies in different libraries.
                if let Some(cached) = cache.as_mut() {
                    if cached.verified.len() == 32 {
                        cached.verified.pop_front();
                    }
                    cached.verified.push_back(stamp);
                    return Ok(cached.engine.clone());
                }
                let engine = Arc::new(Qwen::load(&path)?);
                *cache = Some(Cached {
                    verified: [stamp].into(),
                    engine: engine.clone(),
                });
                Ok(engine)
            }
            "missing" => bail!("model_unavailable"),
            _ => bail!("model_invalid"),
        }
    }
}

// Publish only after a complete artifact passes the pinned digest.
pub fn download(root: &Path) -> Result<Value> {
    let dir = root.join("models");
    fs::create_dir_all(&dir)?;
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(".download.lock"))?;
    lock.try_lock().context("download_busy")?;
    let dst = dir.join(NAME);
    if inspect(&dst)? == "ready" {
        return Ok(json!({"status":"ready","downloaded":false}));
    }
    let partial = dir.join(format!("{NAME}.part"));
    if let Ok(meta) = partial.symlink_metadata() {
        ensure!(meta.is_file(), "invalid_partial");
        if meta.len() >= SIZE && inspect(&partial)? != "ready" {
            fs::remove_file(&partial)?;
        }
    }
    if inspect(&partial)? != "ready" {
        let mut result = Err(anyhow::anyhow!("download_failed"));
        for delay in [0, 1, 2, 4] {
            std::thread::sleep(std::time::Duration::from_secs(delay));
            result = transfer(&partial);
            if result.is_ok() {
                break;
            }
        }
        result.context("download_failed")?;
    }
    if inspect(&partial)? != "ready" {
        fs::remove_file(partial)?;
        bail!("checksum_mismatch");
    }
    fs::rename(partial, dst)?;
    Ok(json!({"status":"ready","downloaded":true}))
}
pub fn is_present(root: &Path) -> bool {
    root.join("models").join(NAME).is_file()
}

// Stream directly to disk. A disconnected MCP cannot orphan a network helper.
fn transfer(partial: &Path) -> Result<()> {
    use io::Read;
    use std::time::Duration;
    let offset = match partial.metadata() {
        Ok(meta) => meta.len(),
        Err(e) if e.kind() == ErrorKind::NotFound => 0,
        Err(e) => return Err(e.into()),
    };
    if offset == SIZE {
        return Ok(());
    }
    let mut request = ureq::get(format!("https://cdn.zimoos.com/mnemo/models/{NAME}"))
        .config()
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_per_read(Some(Duration::from_secs(60)))
        .timeout_recv_response(Some(Duration::from_secs(60)))
        .build();
    if offset > 0 {
        request = request.header("Range", format!("bytes={offset}-"));
    }
    let mut response = request.call()?;
    let resume = response.status() == 206;
    if resume {
        let range = format!("bytes {offset}-{}/{}", SIZE - 1, SIZE);
        ensure!(
            response
                .headers()
                .get("Content-Range")
                .is_some_and(|h| h == range.as_str()),
            "invalid_range"
        );
    } else {
        ensure!(response.status() == 200, "download_failed");
    }
    let mut file = File::options()
        .create(true)
        .write(true)
        .truncate(!resume)
        .append(resume)
        .open(partial)?;
    let expected = if resume { SIZE - offset } else { SIZE };
    let size = io::copy(
        &mut response.body_mut().as_reader().take(expected + 1),
        &mut file,
    )?;
    ensure!(size == expected, "download_failed");
    Ok(())
}
