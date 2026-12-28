// 4-stage parallel indexing and edge-building pipeline:
//   Stage 1: Snapshot pending active items + extracted attachment text (read lock only)
//   Stage 2: Multi-sequence GPU batch embedding via shared Qwen weights
//   Stage 3: Multi-core CPU parallel cosine edge discovery (rayon + simsimd NEON,
//            default related threshold 0.62, respects `edge_dismissed` blacklist)
//   Stage 4: Single short WAL write transaction with optimistic version verification
use crate::{
    Compute,
    model::{self, SHA256},
};
use anyhow::Result;
use rayon::prelude::*;
use rusqlite::{Connection, TransactionBehavior, params};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

const DEFAULT_RELATED_THRESHOLD: f32 = 0.62;
const DEFAULT_DUPLICATE_THRESHOLD: f32 = 0.95;

pub fn related_threshold() -> f32 {
    std::env::var("MNEMO_RELATED_THRESHOLD")
        .ok()
        .and_then(|s| s.parse::<f32>().ok())
        .filter(|v| v.is_finite() && *v > 0.0 && *v <= 1.0)
        .unwrap_or(DEFAULT_RELATED_THRESHOLD)
}

pub fn duplicate_threshold() -> f32 {
    std::env::var("MNEMO_DUPLICATE_THRESHOLD")
        .ok()
        .and_then(|s| s.parse::<f32>().ok())
        .filter(|v| v.is_finite() && *v > 0.0 && *v <= 1.0)
        .unwrap_or(DEFAULT_DUPLICATE_THRESHOLD)
}

struct PendingItem {
    id: i64,
    version: i64,
    chunks: Vec<String>,
}

struct ComputedItem {
    id: i64,
    version: i64,
    chunks: Vec<(usize, String, Vec<f32>)>,
    centroid: Vec<f32>,
}

pub fn count_pending(db: &Connection, scope: &str) -> i64 {
    db.query_row(
        "SELECT count(*) FROM current_item c
         LEFT JOIN embedding e ON c.id=e.id AND c.version=e.version AND e.model=?1
         WHERE c.scope=?2 AND c.state='active' AND e.id IS NULL",
        params![SHA256, scope],
        |r| r.get(0),
    )
    .unwrap_or(0)
}

pub fn index_scope(
    db: &mut Connection,
    scope: &str,
    only: Option<&[i64]>,
    root: &Path,
    compute: &Compute,
) -> Result<Value> {
    let claim = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(root.join(".index.lock"))?;
    let mut lock = fd_lock::RwLock::new(claim);
    let _guard = lock.write()?;

    // Stage 1: Collect pending items and their full text (including extracted attachment contents).
    let pending = load_pending(db, scope, only)?;
    if pending.is_empty() {
        return Ok(json!({"indexed": 0, "chunks": 0, "edges": 0}));
    }

    let mut flat_texts = Vec::new();
    let mut owners: Vec<(usize, usize)> = Vec::new();
    for (item_idx, item) in pending.iter().enumerate() {
        for (chunk_idx, text) in item.chunks.iter().enumerate() {
            flat_texts.push(text.clone());
            owners.push((item_idx, chunk_idx));
        }
    }

    // Stage 2: Parallel multi-sequence GPU batch embedding.
    let vectors = compute.embed_batch(root, &flat_texts)?;
    let mut grouped: Vec<Vec<(usize, String, Vec<f32>)>> = vec![Vec::new(); pending.len()];
    for ((item_idx, chunk_idx), (text, vec_opt)) in
        owners.into_iter().zip(flat_texts.into_iter().zip(vectors))
    {
        if let Some(vec) = vec_opt {
            grouped[item_idx].push((chunk_idx, text, vec));
        }
    }

    let mut computed: Vec<ComputedItem> = Vec::with_capacity(pending.len());
    for (item, chunks) in pending.into_iter().zip(grouped) {
        if chunks.is_empty() {
            continue;
        }
        let weighted: Vec<(usize, Vec<f32>)> = chunks
            .iter()
            .map(|(_, s, v)| (s.chars().count().max(1), v.clone()))
            .collect();
        if let Some(centroid) = model::weighted_centroid(&weighted) {
            computed.push(ComputedItem {
                id: item.id,
                version: item.version,
                chunks,
                centroid,
            });
        }
    }

    if computed.is_empty() {
        return Ok(json!({"indexed": 0, "chunks": 0, "edges": 0}));
    }

    // Stage 3: Snapshot existing vectors, protected pairs & dismissed blacklist outside writer lock.
    let (existing_vecs, blocked_pairs) = snapshot_peers(db, scope)?;
    let batch_ids: HashSet<i64> = computed.iter().map(|c| c.id).collect();
    let existing_filtered: Vec<(i64, Vec<f32>)> = existing_vecs
        .into_iter()
        .filter(|(id, _)| !batch_ids.contains(id))
        .collect();

    let rel_th = related_threshold();
    let dup_th = duplicate_threshold();

    let new_edges: Vec<(i64, i64, &'static str, f64)> = computed
        .par_iter()
        .enumerate()
        .flat_map_iter(|(idx, item)| {
            let mut found = Vec::new();
            for (peer_id, peer_vec) in &existing_filtered {
                let score = model::cosine_normalized(&item.centroid, peer_vec);
                if score >= rel_th {
                    let a = item.id.min(*peer_id);
                    let b = item.id.max(*peer_id);
                    if !blocked_pairs.contains(&(a, b)) {
                        let kind = if score >= dup_th {
                            "duplicate_candidate"
                        } else {
                            "related"
                        };
                        found.push((a, b, kind, score as f64));
                    }
                }
            }
            for other in &computed[idx + 1..] {
                let score = model::cosine_normalized(&item.centroid, &other.centroid);
                if score >= rel_th {
                    let a = item.id.min(other.id);
                    let b = item.id.max(other.id);
                    if !blocked_pairs.contains(&(a, b)) {
                        let kind = if score >= dup_th {
                            "duplicate_candidate"
                        } else {
                            "related"
                        };
                        found.push((a, b, kind, score as f64));
                    }
                }
            }
            found
        })
        .collect();

    // Stage 4: Single short WAL write transaction with optimistic version protection.
    let mut indexed = 0usize;
    let mut chunks_written = 0usize;
    let mut edges_written = 0usize;
    let mut committed_ids = HashSet::new();

    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for item in &computed {
        tx.execute(
            "DELETE FROM embedding WHERE id=? AND model<>?",
            params![item.id, SHA256],
        )?;
        let bytes = model::vector_to_bytes(&item.centroid);
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO embedding(id,version,model,vector)
             SELECT id,version,?1,?2 FROM current_item
             WHERE id=?3 AND version=?4 AND scope=?5 AND state='active'",
            params![SHA256, bytes, item.id, item.version, scope],
        )?;
        if inserted == 0 {
            continue;
        }
        tx.execute("DELETE FROM chunk_embedding WHERE id=?", [item.id])?;
        for (chunk_idx, snippet, vec) in &item.chunks {
            let snippet_preview: String = snippet.chars().take(280).collect();
            let cbytes = model::vector_to_bytes(vec);
            tx.execute(
                "INSERT OR REPLACE INTO chunk_embedding(id,version,chunk_idx,snippet,model,vector)
                 VALUES(?,?,?,?,?,?)",
                params![
                    item.id,
                    item.version,
                    *chunk_idx as i64,
                    snippet_preview,
                    SHA256,
                    cbytes
                ],
            )?;
            chunks_written += 1;
        }
        committed_ids.insert(item.id);
        indexed += 1;
    }

    let existing_id_set: HashSet<i64> = existing_filtered.iter().map(|(id, _)| *id).collect();
    for (a, b, kind, weight) in new_edges {
        let a_ok = committed_ids.contains(&a) || existing_id_set.contains(&a);
        let b_ok = committed_ids.contains(&b) || existing_id_set.contains(&b);
        if !(a_ok && b_ok) {
            continue;
        }
        edges_written += tx.execute(
            "INSERT OR IGNORE INTO edge(a,b,kind,origin,weight,note)
             SELECT ?1,?2,?3,'semantic',?4,''
             WHERE NOT EXISTS(
               SELECT 1 FROM edge WHERE ((a=?1 AND b=?2) OR (a=?2 AND b=?1))
               AND (kind IN ('contradicts','related') OR origin='body')
             )
             AND NOT EXISTS(
               SELECT 1 FROM edge_dismissed WHERE a=?1 AND b=?2
             )",
            params![a, b, kind, weight],
        )?;
    }
    tx.commit()?;

    Ok(json!({
        "indexed": indexed,
        "chunks": chunks_written,
        "edges": edges_written
    }))
}

fn load_pending(db: &Connection, scope: &str, only: Option<&[i64]>) -> Result<Vec<PendingItem>> {
    let filter_ids: Option<HashSet<i64>> = only.map(|ids| ids.iter().copied().collect());
    let mut stmt = db.prepare(
        "SELECT c.id, c.version, c.title, c.summary, c.body,
                coalesce((SELECT group_concat(tag, ' ') FROM item_tag WHERE item_id=c.id), c.tags) AS all_tags,
                coalesce((SELECT group_concat(key || ':' || value, ' ') FROM item_attr WHERE item_id=c.id), '') AS all_attrs,
                coalesce((SELECT group_concat(
                            r.name || char(10) || CASE WHEN coalesce(rx.extracted_text,'') = c.body THEN '' ELSE coalesce(rx.extracted_text,'') END,
                            char(10)
                          )
                          FROM attachment a
                          JOIN resource r ON r.id=a.resource
                          LEFT JOIN resource_extract rx ON rx.resource_id=r.id
                          WHERE a.id=c.id AND a.version=c.version), '') AS attach_text
         FROM current_item c
         LEFT JOIN embedding e ON c.id=e.id AND c.version=e.version AND e.model=?1
         WHERE c.scope=?2 AND c.state='active' AND e.id IS NULL
         ORDER BY c.id",
    )?;
    let rows = stmt.query_map(params![SHA256, scope], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, String>(6)?,
            r.get::<_, String>(7)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, version, title, summary, body, tags, attrs, attach_text) = row?;
        if let Some(ref set) = filter_ids
            && !set.contains(&id)
        {
            continue;
        }
        let mut combined = String::new();
        for part in [&title, &summary, &body, &tags, &attrs, &attach_text] {
            let t = part.trim();
            if !t.is_empty() {
                if !combined.is_empty() {
                    combined.push('\n');
                }
                combined.push_str(t);
            }
        }
        let chunks = model::split_document_chunks(&combined);
        if chunks.is_empty() {
            continue;
        }
        out.push(PendingItem {
            id,
            version,
            chunks,
        });
    }
    Ok(out)
}

type PeerSnapshot = (Vec<(i64, Vec<f32>)>, HashSet<(i64, i64)>);

fn snapshot_peers(db: &Connection, scope: &str) -> Result<PeerSnapshot> {
    let mut stmt = db.prepare(
        "SELECT e.id, e.vector FROM embedding e
         JOIN current_item c USING(id, version)
         WHERE c.scope=? AND c.state='active' AND e.model=?",
    )?;
    let vecs: Vec<(i64, Vec<f32>)> = stmt
        .query_map(params![scope, SHA256], |r| {
            Ok((r.get::<_, i64>(0)?, r.get_ref(1)?.as_blob()?.to_vec()))
        })?
        .filter_map(|res| {
            let (id, blob) = res.ok()?;
            Some((id, model::bytes_to_vector(&blob)?))
        })
        .collect();

    let mut blocked = HashSet::new();
    let mut estmt = db.prepare(
        "SELECT e.a, e.b FROM edge e
         JOIN item x ON x.id=e.a JOIN item y ON y.id=e.b
         WHERE x.scope=?1 AND y.scope=?1
           AND (e.kind IN ('contradicts','related') OR e.origin='body')",
    )?;
    for pair in estmt.query_map([scope], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))? {
        let (a, b) = pair?;
        blocked.insert((a.min(b), a.max(b)));
    }
    let mut dstmt = db.prepare(
        "SELECT d.a, d.b FROM edge_dismissed d
         JOIN item x ON x.id=d.a JOIN item y ON y.id=d.b
         WHERE x.scope=?1 AND y.scope=?1",
    )?;
    for pair in dstmt.query_map([scope], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))? {
        let (a, b) = pair?;
        blocked.insert((a.min(b), a.max(b)));
    }
    Ok((vecs, blocked))
}

/// Fast multi-core SIMD semantic search across chunk embeddings (taking best chunk per item).
pub fn search_chunks(
    db: &Connection,
    scopes: &[&str],
    query: &[f32],
) -> Result<HashMap<i64, (f32, String)>> {
    let scope_json = serde_json::to_string(scopes)?;
    let mut stmt = db.prepare(
        "SELECT ce.id, ce.snippet, ce.vector
         FROM chunk_embedding ce
         JOIN current_item c USING(id, version)
         WHERE c.scope IN (SELECT value FROM json_each(?1))
           AND c.state='active' AND ce.model=?2",
    )?;
    let raw: Vec<(i64, String, Vec<u8>)> = stmt
        .query_map(params![scope_json, SHA256], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get_ref(2)?.as_blob()?.to_vec()))
        })?
        .collect::<rusqlite::Result<_>>()?;

    let scored: Vec<(i64, f32, String)> = raw
        .into_par_iter()
        .map(|(id, snippet, blob)| {
            let score = model::cosine_blob_normalized(&blob, query);
            (id, score, snippet)
        })
        .collect();

    let mut best: HashMap<i64, (f32, String)> = HashMap::new();
    for (id, score, snippet) in scored {
        match best.get_mut(&id) {
            Some((cur_score, cur_snippet)) => {
                if score > *cur_score {
                    *cur_score = score;
                    *cur_snippet = snippet;
                }
            }
            None => {
                best.insert(id, (score, snippet));
            }
        }
    }
    Ok(best)
}
