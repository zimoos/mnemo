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
const SHA256: &str = "06507c7b42688469c4e7298b0a1e16deff06caf291cf0a5b278c308249c3e439";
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

pub fn run(root: &Path, action: &ModelCommand) -> Result<Value> {
    let dir = root.join("models");
    fs::create_dir_all(&dir)?;
    let path = dir.join(NAME);
    let status = inspect(&path)?;
    match action {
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
            let vector = Qwen::load(&path)?.embed(&input)?;
            Ok(json!({"model": NAME,"dimensions":vector.len(),"embedding":vector}))
        }
    }
}

// A caller embedding multiple documents can reuse the weights while each
// document gets a separate context. Drop the model before its backend.
struct Qwen {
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

    fn embed(&self, text: &str) -> Result<Vec<f32>> {
        let model = &self.model;
        let vocab = model.vocab();
        let mut tokens = vocab.tokenize(text.as_bytes(), true, false);
        if tokens.last() != Some(&vocab.eos()) {
            tokens.push(vocab.eos());
        }
        ensure!(
            tokens.len() <= model.n_ctx_train() as usize,
            "input_too_long"
        );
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
            .add_sequence(&tokens, 0, false)
            .context("batch_failed")?;
        ctx.decode(&mut batch).context("inference_failed")?;
        let v = ctx.embeddings_seq_ith(0).context("embedding_unavailable")?;
        let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        ensure!(
            v.len() == DIMENSIONS && norm.is_finite() && norm > 0.0,
            "invalid_embedding"
        );
        Ok(v.iter().map(|x| x / norm).collect())
    }
}
