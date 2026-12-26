use crate::args::ModelCommand;
use anyhow::{Context, Result, bail, ensure};
use llama_cpp_2::{
    context::{
        LlamaContext,
        params::{LlamaContextParams, LlamaPoolingType},
    },
    llama_backend::LlamaBackend,
    llama_batch::LlamaBatch,
    model::{LlamaModel, params::LlamaModelParams},
    token::LlamaToken,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use simsimd::SpatialSimilarity;
use std::{
    collections::VecDeque,
    fs::{self, File},
    io::{self, ErrorKind},
    num::NonZeroU32,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use text_splitter::{ChunkConfig, MarkdownSplitter};

pub const NAME: &str = "Qwen3-Embedding-0.6B-Q4_K_M.gguf";
const SIZE: u64 = 639_150_592;
pub const SHA256: &str = "06507c7b42688469c4e7298b0a1e16deff06caf291cf0a5b278c308249c3e439";
pub const DIMENSIONS: usize = 1024;
const QUERY_CACHE_CAP: usize = 256;
const DEFAULT_BATCH_SEQS: u32 = 16;
const DEFAULT_BATCH_TOKENS: u32 = 8192;
const DEFAULT_QUERY_CTX: u32 = 2048;

#[derive(Serialize, Deserialize)]
struct VerifiedStamp {
    dev: u64,
    ino: u64,
    mtime: i64,
    mtime_nsec: i64,
    len: u64,
    sha256: String,
}

fn stamp_of(meta: &fs::Metadata) -> VerifiedStamp {
    VerifiedStamp {
        dev: meta.dev(),
        ino: meta.ino(),
        mtime: meta.mtime(),
        mtime_nsec: meta.mtime_nsec(),
        len: meta.len(),
        sha256: SHA256.to_owned(),
    }
}

fn sidecar_path(model_path: &Path) -> PathBuf {
    model_path.with_file_name(format!("{NAME}.verified"))
}

fn inspect_cached(path: &Path, use_sidecar: bool) -> Result<&'static str> {
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok("missing"),
        Err(e) => return Err(e.into()),
    };
    if !meta.is_file() || meta.len() != SIZE {
        return Ok("invalid");
    }
    let current = stamp_of(&meta);
    let sidecar = sidecar_path(path);
    if use_sidecar
        && let Ok(bytes) = fs::read(&sidecar)
        && let Ok(saved) = serde_json::from_slice::<VerifiedStamp>(&bytes)
        && saved.dev == current.dev
        && saved.ino == current.ino
        && saved.mtime == current.mtime
        && saved.mtime_nsec == current.mtime_nsec
        && saved.len == current.len
        && saved.sha256 == SHA256
    {
        return Ok("ready");
    }
    let mut file = File::open(path)?;
    let mut hash = Sha256::new();
    io::copy(&mut file, &mut hash)?;
    let hex = format!("{:x}", hash.finalize());
    if hex == SHA256 {
        if use_sidecar && let Ok(data) = serde_json::to_vec(&current) {
            let _ = fs::write(&sidecar, data);
        }
        Ok("ready")
    } else {
        let _ = fs::remove_file(&sidecar);
        Ok("invalid")
    }
}

fn inspect(path: &Path) -> Result<&'static str> {
    inspect_cached(path, true)
}

/// Resolve the model file path for a library:
/// 1. `<root>/models/<NAME>` (if it exists — even if invalid — respect library-local override)
/// 2. `extra_model_dir/<NAME>` (if explicitly passed to daemon)
/// 3. `$MNEMO_MODEL_DIR/<NAME>` (explicit shared model directory)
/// 4. Returns `<root>/models/<NAME>` as the canonical target path if none exist.
pub fn resolve_model_path(root: &Path, extra_model_dir: Option<&Path>) -> PathBuf {
    let local = root.join("models").join(NAME);
    if local.exists() || local.is_symlink() {
        return local;
    }
    if let Some(dir) = extra_model_dir {
        let candidate = dir.join(NAME);
        if candidate.is_file() {
            return candidate;
        }
    }
    if let Ok(dir) = std::env::var("MNEMO_MODEL_DIR")
        && !dir.trim().is_empty()
    {
        let candidate = PathBuf::from(dir.trim()).join(NAME);
        if candidate.is_file() {
            return candidate;
        }
    }
    local
}

pub fn check(root: &Path) -> Result<()> {
    let path = resolve_model_path(root, None);
    match inspect(&path)? {
        "missing" => bail!("model_unavailable"),
        "invalid" => bail!("model_invalid"),
        _ => Ok(()),
    }
}

pub fn run(root: &Path, action: &ModelCommand, compute: &crate::Compute) -> Result<Value> {
    let dir = root.join("models");
    fs::create_dir_all(&dir)?;
    let path = resolve_model_path(root, None);
    let status = inspect(&path)?;
    match action {
        ModelCommand::Download | ModelCommand::Index => unreachable!(),
        ModelCommand::Status => Ok(json!({
            "model": NAME,
            "path": path,
            "status": status,
            "expected_bytes": SIZE,
            "expected_sha256": SHA256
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
            Ok(json!({"model": NAME, "dimensions": vector.len(), "embedding": vector}))
        }
    }
}

/// Fast ARM NEON / SIMD dot product on L2-normalized vectors (= exact cosine similarity).
/// Note: `simsimd::SpatialSimilarity::cosine` returns distance (1 - cos), so we use `dot`.
#[inline]
pub fn cosine_normalized(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    f32::dot(a, b)
        .map(|d| d as f32)
        .unwrap_or_else(|| a.iter().zip(b).map(|(x, y)| x * y).sum())
}

#[inline]
pub fn cosine_blob_normalized(blob: &[u8], query: &[f32]) -> f32 {
    let (chunks, _) = blob.as_chunks::<4>();
    if chunks.len() != query.len() {
        return 0.0;
    }
    // Fast aligned copy on stack avoids UB for unaligned SQLite BLOB pointers.
    let mut tmp = [0.0f32; DIMENSIONS];
    if chunks.len() == DIMENSIONS {
        for (dst, src) in tmp.iter_mut().zip(chunks) {
            *dst = f32::from_le_bytes(*src);
        }
        return cosine_normalized(&tmp, query);
    }
    chunks
        .iter()
        .zip(query)
        .map(|(x, y)| f32::from_le_bytes(*x) * y)
        .sum()
}

/// Convert a normalized `f32` vector into little-endian bytes for SQLite storage.
pub fn vector_to_bytes(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

pub fn bytes_to_vector(blob: &[u8]) -> Option<Vec<f32>> {
    let (chunks, rem) = blob.as_chunks::<4>();
    if !rem.is_empty() || chunks.len() != DIMENSIONS {
        return None;
    }
    Some(chunks.iter().map(|b| f32::from_le_bytes(*b)).collect())
}

/// Weighted normalized centroid of non-empty chunk vectors.
pub fn weighted_centroid(chunks: &[(usize, Vec<f32>)]) -> Option<Vec<f32>> {
    if chunks.is_empty() {
        return None;
    }
    if chunks.len() == 1 {
        return Some(chunks[0].1.clone());
    }
    let mut sum = vec![0.0f32; DIMENSIONS];
    for (weight, vec) in chunks {
        let w = (*weight).max(1) as f32;
        for (dst, x) in sum.iter_mut().zip(vec) {
            *dst += x * w;
        }
    }
    normalize(&sum).ok()
}

/// Split document text into structure-aware semantic chunks using `text-splitter`.
/// Returns `(snippet_text)` pieces ready to be embedded separately without dropping tails.
pub fn split_document_chunks(text: &str) -> Vec<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    // ~900 chars keeps typical mixed Chinese/English chunks comfortably under 900 tokens
    // while preserving complete Markdown headings, paragraphs and sentences.
    let splitter = MarkdownSplitter::new(ChunkConfig::new(900));
    let mut chunks: Vec<String> = splitter
        .chunks(trimmed)
        .map(|s| s.trim().to_owned())
        .filter(|s| s.chars().any(char::is_alphanumeric))
        .collect();
    if chunks.is_empty() && trimmed.chars().any(char::is_alphanumeric) {
        chunks.push(trimmed.to_owned());
    }
    chunks
}

struct ReusableContext {
    ctx: LlamaContext<'static>,
    n_ctx: u32,
    n_seq_max: u32,
}

// SAFETY: `QwenWeights` keeps `LlamaModel` and `LlamaBackend` alive in `Arc`
// and all `ReusableContext` instances live inside `Qwen` and are dropped before `weights`.
unsafe impl Send for ReusableContext {}

/// Single shared model weights (~639MB) with two dedicated reusable Metal contexts:
/// - `query_slot`: low-latency single-sequence context for real-time search queries
/// - `batch_slot`: multi-sequence batched context for parallel document/chunk indexing
pub struct Qwen {
    query_slot: Mutex<Option<ReusableContext>>,
    batch_slot: Mutex<Option<ReusableContext>>,
    query_cache: Mutex<VecDeque<([u8; 32], Vec<f32>)>>,
    batch_seqs: u32,
    batch_tokens: u32,
    // Declared last so contexts are dropped strictly before model & backend.
    weights: Box<QwenWeights>,
}

struct QwenWeights {
    model: LlamaModel,
    backend: LlamaBackend,
}

// SAFETY: `Qwen` never mutates `weights`; `LlamaModel` is Send + Sync and contexts
// are guarded by separate Mutexes and dropped in `Drop` before `weights`.
unsafe impl Send for Qwen {}
unsafe impl Sync for Qwen {}

impl Drop for Qwen {
    fn drop(&mut self) {
        // Explicitly destroy contexts before `weights` (model + backend).
        if let Ok(q) = self.query_slot.get_mut() {
            *q = None;
        }
        if let Ok(b) = self.batch_slot.get_mut() {
            *b = None;
        }
    }
}

impl Qwen {
    fn load(path: &Path, batch_seqs: u32, batch_tokens: u32) -> Result<Self> {
        llama_cpp_2::send_logs_to_tracing(
            llama_cpp_2::LogOptions::default().with_logs_enabled(false),
        );
        let backend = LlamaBackend::init().context("backend_unavailable")?;
        let params = LlamaModelParams::default().with_n_gpu_layers(u32::MAX);
        let model =
            LlamaModel::load_from_file(&backend, path, &params).context("model_load_failed")?;
        let weights = Box::new(QwenWeights { model, backend });
        Ok(Self {
            query_slot: Mutex::new(None),
            batch_slot: Mutex::new(None),
            query_cache: Mutex::new(VecDeque::with_capacity(QUERY_CACHE_CAP)),
            batch_seqs: batch_seqs.max(1),
            batch_tokens: batch_tokens.max(1024),
            weights,
        })
    }

    fn make_context(&self, n_ctx: u32, n_seq_max: u32) -> Result<ReusableContext> {
        let n_ctx = n_ctx.max(512);
        let params = LlamaContextParams::default()
            .with_embeddings(true)
            .with_pooling_type(LlamaPoolingType::Last)
            .with_n_ctx(NonZeroU32::new(n_ctx))
            .with_n_batch(n_ctx)
            .with_n_ubatch(n_ctx)
            .with_n_seq_max(n_seq_max.max(1));
        let ctx = self
            .weights
            .model
            .new_context(&self.weights.backend, params)
            .context("context_failed")?;
        // SAFETY: `weights` is boxed (heap-pinned address) and `Drop` destroys both
        // context slots strictly before `weights` is dropped.
        let ctx: LlamaContext<'static> = unsafe { std::mem::transmute(ctx) };
        Ok(ReusableContext {
            ctx,
            n_ctx,
            n_seq_max: n_seq_max.max(1),
        })
    }

    fn tokenize_with_eos(&self, text: &str) -> Vec<LlamaToken> {
        let vocab = self.weights.model.vocab();
        let mut tokens = vocab.tokenize(text.as_bytes(), true, false);
        if tokens.is_empty() {
            return tokens;
        }
        if tokens.last() != Some(&vocab.eos()) {
            tokens.push(vocab.eos());
        }
        tokens
    }

    fn encode_single_locked(
        &self,
        slot: &mut Option<ReusableContext>,
        tokens: &[LlamaToken],
    ) -> Result<Vec<f32>> {
        let needed = (tokens.len() as u32).max(512);
        let need_rebuild = match slot.as_ref() {
            None => true,
            Some(c) => c.n_ctx < needed,
        };
        if need_rebuild {
            let cap = needed.max(DEFAULT_QUERY_CTX);
            let seq_max = slot.as_ref().map(|c| c.n_seq_max).unwrap_or(1);
            *slot = Some(self.make_context(cap, seq_max)?);
        }
        let reusable = slot.as_mut().unwrap();
        reusable.ctx.clear_kv_cache();
        let mut batch = LlamaBatch::new(tokens.len(), 1);
        batch
            .add_sequence(tokens, 0, false)
            .context("batch_failed")?;
        reusable
            .ctx
            .decode(&mut batch)
            .context("inference_failed")?;
        let v = reusable
            .ctx
            .embeddings_seq_ith(0)
            .context("embedding_unavailable")?;
        normalize(v)
    }

    /// Low-latency single-query embedding using the dedicated reusable query context + LRU cache.
    pub fn embed(&self, text: &str) -> Result<Vec<f32>> {
        let key = *blake3::hash(text.as_bytes()).as_bytes();
        if let Ok(mut cache) = self.query_cache.lock()
            && let Some(pos) = cache.iter().position(|(k, _)| *k == key)
        {
            let entry = cache.remove(pos).unwrap();
            let v = entry.1.clone();
            cache.push_back(entry);
            return Ok(v);
        }
        let tokens = self.tokenize_with_eos(text);
        ensure!(!tokens.is_empty(), "empty_input");
        ensure!(
            tokens.len() <= self.weights.model.n_ctx_train() as usize,
            "input_too_long"
        );
        let vec = {
            let mut slot = self
                .query_slot
                .lock()
                .map_err(|_| anyhow::anyhow!("inference_failed"))?;
            self.encode_single_locked(&mut slot, &tokens)?
        };
        if let Ok(mut cache) = self.query_cache.lock() {
            if cache.len() >= QUERY_CACHE_CAP {
                cache.pop_front();
            }
            cache.push_back((key, vec.clone()));
        }
        Ok(vec)
    }

    /// Embed a document into one normalized vector (chunk-weighted average).
    /// Returns `Ok(None)` if the text tokenizes to empty (graceful skip instead of stalling indexing).
    pub fn document_opt(&self, text: &str) -> Result<Option<Vec<f32>>> {
        let chunks = self.embed_document_chunks(text)?;
        if chunks.is_empty() {
            return Ok(None);
        }
        let weighted: Vec<(usize, Vec<f32>)> = chunks
            .into_iter()
            .map(|(s, v)| (s.chars().count().max(1), v))
            .collect();
        Ok(weighted_centroid(&weighted))
    }

    pub fn document(&self, text: &str) -> Result<Vec<f32>> {
        self.document_opt(text)?
            .ok_or_else(|| anyhow::anyhow!("empty_input"))
    }

    /// Embed a document as separate semantic chunks using the batched GPU context.
    pub fn embed_document_chunks(&self, text: &str) -> Result<Vec<(String, Vec<f32>)>> {
        let pieces = split_document_chunks(text);
        if pieces.is_empty() {
            return Ok(Vec::new());
        }
        let vectors = self.embed_batch(&pieces)?;
        let mut out = Vec::new();
        for (piece, vec_opt) in pieces.into_iter().zip(vectors) {
            if let Some(v) = vec_opt {
                out.push((piece, v));
            }
        }
        Ok(out)
    }

    /// Parallel multi-sequence GPU batch embedding using the dedicated reusable batch context.
    /// Returns `None` for any item that tokenizes to empty (no stalling).
    pub fn embed_batch(&self, texts: &[String]) -> Result<Vec<Option<Vec<f32>>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let vocab = self.weights.model.vocab();
        let eos = vocab.eos();
        let max_chunk_tokens = 1023usize;

        // Expand each input into token slices (splitting overly long single chunks gracefully).
        struct SubItem {
            owner: usize,
            tokens: Vec<LlamaToken>,
            weight: usize,
        }
        let mut subs: Vec<SubItem> = Vec::new();
        for (owner, text) in texts.iter().enumerate() {
            let raw = vocab.tokenize(text.as_bytes(), true, false);
            if raw.is_empty() {
                continue;
            }
            for piece in raw.chunks(max_chunk_tokens) {
                let mut toks = piece.to_vec();
                if toks.last() != Some(&eos) {
                    toks.push(eos);
                }
                subs.push(SubItem {
                    owner,
                    tokens: toks,
                    weight: piece.len().max(1),
                });
            }
        }

        let mut acc: Vec<Vec<(usize, Vec<f32>)>> = vec![Vec::new(); texts.len()];
        if subs.is_empty() {
            return Ok(vec![None; texts.len()]);
        }

        let mut slot = self
            .batch_slot
            .lock()
            .map_err(|_| anyhow::anyhow!("inference_failed"))?;
        let batch_cap = self.batch_tokens as usize;
        let max_seqs = self.batch_seqs as usize;
        if slot.is_none() {
            *slot = Some(self.make_context(self.batch_tokens, self.batch_seqs)?);
        }

        let mut cursor = 0usize;
        while cursor < subs.len() {
            let mut count = 0usize;
            let mut total_tokens = 0usize;
            while cursor + count < subs.len() && count < max_seqs {
                let len = subs[cursor + count].tokens.len();
                if count > 0 && total_tokens + len > batch_cap {
                    break;
                }
                total_tokens += len;
                count += 1;
            }

            let group = &subs[cursor..cursor + count];
            if count == 1 || total_tokens > batch_cap {
                let vec = self.encode_single_locked(&mut slot, &group[0].tokens)?;
                acc[group[0].owner].push((group[0].weight, vec));
                cursor += 1;
                continue;
            }

            let reusable = slot.as_mut().unwrap();
            if reusable.n_ctx < total_tokens as u32 || reusable.n_seq_max < count as u32 {
                *slot = Some(
                    self.make_context(self.batch_tokens.max(total_tokens as u32), self.batch_seqs)?,
                );
            }
            let reusable = slot.as_mut().unwrap();
            reusable.ctx.clear_kv_cache();
            let mut batch = LlamaBatch::new(total_tokens, 1);
            for (seq_id, item) in group.iter().enumerate() {
                batch
                    .add_sequence(&item.tokens, seq_id as i32, false)
                    .context("batch_failed")?;
            }
            reusable
                .ctx
                .decode(&mut batch)
                .context("inference_failed")?;
            for (seq_id, item) in group.iter().enumerate() {
                let raw = reusable
                    .ctx
                    .embeddings_seq_ith(seq_id as i32)
                    .context("embedding_unavailable")?;
                let vec = normalize(raw)?;
                acc[item.owner].push((item.weight, vec));
            }
            cursor += count;
        }

        Ok(acc
            .into_iter()
            .map(|parts| weighted_centroid(&parts))
            .collect())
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

pub struct Session {
    cached: Option<Cached>,
    batch_seqs: u32,
    batch_tokens: u32,
    extra_model_dir: Option<PathBuf>,
}

impl Default for Session {
    fn default() -> Self {
        Self {
            cached: None,
            batch_seqs: DEFAULT_BATCH_SEQS,
            batch_tokens: DEFAULT_BATCH_TOKENS,
            extra_model_dir: None,
        }
    }
}

struct Cached {
    verified: VecDeque<(u64, u64, i64, i64, u64)>,
    engine: Arc<Qwen>,
}

impl Session {
    pub fn with_config(
        batch_seqs: u32,
        batch_tokens: u32,
        extra_model_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            cached: None,
            batch_seqs: batch_seqs.max(1),
            batch_tokens: batch_tokens.max(1024),
            extra_model_dir,
        }
    }

    pub fn is_loaded(&self) -> bool {
        self.cached.is_some()
    }

    pub fn unload(&mut self) {
        self.cached = None;
    }

    pub fn open(&mut self, root: &Path) -> Result<Arc<Qwen>> {
        let path = resolve_model_path(root, self.extra_model_dir.as_deref());
        let meta = match fs::metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound => {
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
        if let Some(cached) = self.cached.as_ref()
            && cached.verified.contains(&stamp)
        {
            return Ok(cached.engine.clone());
        }
        match inspect(&path)? {
            "ready" => {
                if let Some(cached) = self.cached.as_mut() {
                    if cached.verified.len() == 32 {
                        cached.verified.pop_front();
                    }
                    cached.verified.push_back(stamp);
                    return Ok(cached.engine.clone());
                }
                let engine = Arc::new(Qwen::load(&path, self.batch_seqs, self.batch_tokens)?);
                self.cached = Some(Cached {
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
        return Ok(json!({"status": "ready", "downloaded": false}));
    }
    let partial = dir.join(format!("{NAME}.part"));
    if let Ok(meta) = partial.symlink_metadata() {
        ensure!(meta.is_file(), "invalid_partial");
        if meta.len() >= SIZE && inspect_cached(&partial, false)? != "ready" {
            fs::remove_file(&partial)?;
        }
    }
    if inspect_cached(&partial, false)? != "ready" {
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
    if inspect_cached(&partial, false)? != "ready" {
        fs::remove_file(partial)?;
        bail!("checksum_mismatch");
    }
    fs::rename(partial, &dst)?;
    let _ = inspect_cached(&dst, true);
    Ok(json!({"status": "ready", "downloaded": true}))
}

pub fn is_present(root: &Path) -> bool {
    resolve_model_path(root, None).is_file()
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
