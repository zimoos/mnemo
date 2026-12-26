// Hybrid recall combining:
// - Improved stopword-filtered SQLite FTS5 BM25 (strict AND prioritized over OR)
// - Multi-chunk semantic similarity using rayon + simsimd ARM NEON dot product
// - RRF fusion + feedback adjustment + conflict signal
// - Non-blocking background indexing enqueue (never stalls reads on full backlog)
// - Flywheel micro-task payloads (mandatory post-use rating + optional feedback tasks)
use crate::{
    flywheel, indexer, knowledge,
    model::{self, SHA256},
    rows,
};
use anyhow::{Result, ensure};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::{collections::HashMap, path::Path};

pub struct SearchOptions<'a> {
    pub scope: &'a str,
    pub query: &'a str,
    pub mode: &'a str,
    pub limit: usize,
    pub offset: usize,
    pub include_global: bool,
    pub tag: Option<&'a str>,
    pub claim_type: Option<&'a str>,
}

fn make_snippet(text: &str, query: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let lower_text = trimmed.to_lowercase();
    let first_pos = query
        .split_whitespace()
        .filter_map(|term| lower_text.find(&term.to_lowercase()))
        .min()
        .unwrap_or(0);
    // Align byte offset cleanly to a UTF-8 char boundary.
    let mut start = first_pos.saturating_sub(80);
    while start > 0 && !trimmed.is_char_boundary(start) {
        start -= 1;
    }
    let slice = &trimmed[start..];
    let preview: String = slice.chars().take(240).collect();
    if start > 0 {
        format!("...{preview}")
    } else {
        preview
    }
}

pub fn search(
    compute: &crate::Compute,
    db: &Connection,
    root: &Path,
    opts: &SearchOptions<'_>,
) -> Result<Value> {
    ensure!(!opts.query.trim().is_empty(), "invalid_query");

    let mut scopes: Vec<&str> = vec![opts.scope];
    if opts.include_global && opts.scope != "global" {
        scopes.push("global");
    }

    let mut pending_index_count = 0i64;
    for sc in &scopes {
        pending_index_count += indexer::count_pending(db, sc);
    }

    let mut effective = opts.mode;
    let mut reason: Option<&'static str> = None;
    let mut query_vector = None;

    if opts.mode != "fts" {
        if !model::is_present(root) {
            if opts.mode == "hybrid" {
                effective = "fts";
                reason = Some("model_unavailable");
            } else {
                anyhow::bail!("model_unavailable");
            }
        } else {
            // If items are missing embeddings, enqueue background parallel indexing
            // instead of blocking this search read!
            if pending_index_count > 0 {
                for sc in &scopes {
                    compute.enqueue_index(root, sc, None);
                }
            }
            match compute.embed(root, opts.query, false) {
                Ok(qvec) => query_vector = Some(qvec),
                Err(e) if opts.mode == "hybrid" => {
                    effective = "fts";
                    reason = Some(crate::error_code(&e));
                }
                Err(e) => return Err(e),
            }
        }
    }

    // Parallel SIMD search over chunk embeddings (never writes inside search).
    let chunk_hits: HashMap<i64, (f32, String)> = match query_vector {
        Some(ref qv) => indexer::search_chunks(db, &scopes, qv)?,
        None => HashMap::new(),
    };

    let mut ranks = HashMap::<i64, f64>::new();
    let mut snippets = HashMap::<i64, String>::new();

    if effective != "vector" {
        for (i, id) in knowledge::keyword_ids(compute, db, &scopes, opts.query)?
            .into_iter()
            .enumerate()
        {
            ranks.insert(id, 1.0 / (61 + i) as f64);
        }
    }

    let mut semantic_list: Vec<(i64, f32, String)> = chunk_hits
        .into_iter()
        .map(|(id, (score, snip))| (id, score, snip))
        .collect();
    semantic_list.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));

    for (i, (id, score, snip)) in semantic_list.into_iter().enumerate() {
        if effective == "hybrid" && score < 0.45 {
            continue;
        }
        *ranks.entry(id).or_default() += 1.0 / (61 + i) as f64;
        if !snip.trim().is_empty() {
            snippets.entry(id).or_insert(snip);
        }
    }

    let scope_json = serde_json::to_string(&scopes)?;
    let ids = serde_json::to_string(&ranks.keys().collect::<Vec<_>>())?;
    let mut hits = rows(
        db,
        "SELECT c.id, c.scope, c.title, c.summary, c.body, c.tags, c.kind, c.version,
                coalesce((SELECT avg(CASE rating WHEN 'helpful' THEN 1.0 ELSE -1.0 END)
                  FROM feedback f WHERE f.id=c.id AND f.version=c.version), 0.0) AS feedback,
                EXISTS(SELECT 1 FROM edge e JOIN item i ON i.id=CASE WHEN e.a=c.id THEN e.b ELSE e.a END
                  WHERE (e.a=c.id OR e.b=c.id) AND e.kind='contradicts' AND i.state='active') AS conflict,
                coalesce((SELECT group_concat(
                    CASE WHEN coalesce(rx.extracted_text,'') = c.body THEN '' ELSE coalesce(rx.extracted_text,'') END,
                    char(10)
                  )
                  FROM attachment a
                  JOIN resource_extract rx ON rx.resource_id=a.resource
                  WHERE a.id=c.id AND a.version=c.version), '') AS _extract
         FROM current_item c
         WHERE c.scope IN (SELECT value FROM json_each(?1))
           AND c.state='active'
           AND c.id IN (SELECT value FROM json_each(?2))",
        params![scope_json, ids],
    )?;

    let mut list = std::mem::take(hits.as_array_mut().unwrap());
    // Apply optional tag / claim_type filters.
    if let Some(tag_filter) = opts.tag {
        let needle = tag_filter.trim().to_ascii_lowercase();
        list.retain(|h| {
            h["tags"]
                .as_str()
                .unwrap_or_default()
                .to_ascii_lowercase()
                .contains(&needle)
        });
    }
    if let Some(ct_filter) = opts.claim_type {
        list.retain(|h| h["kind"].as_str() == Some(ct_filter));
    }

    for h in list.iter_mut() {
        let id = h["id"].as_i64().unwrap();
        let score = ranks[&id] * (1.0 + 0.1 * h["feedback"].as_f64().unwrap_or(0.0));
        h["score"] = json!(score);

        let obj = h.as_object_mut().unwrap();
        let body = obj
            .remove("body")
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default();
        let extract_text = obj
            .remove("_extract")
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default();

        let snip = snippets.remove(&id).unwrap_or_else(|| {
            if !body.trim().is_empty() {
                make_snippet(&body, opts.query)
            } else {
                make_snippet(&extract_text, opts.query)
            }
        });
        if !snip.is_empty() {
            obj.insert("snippet".into(), json!(snip));
        }
    }

    list.sort_by(|a, b| {
        b["score"]
            .as_f64()
            .unwrap()
            .total_cmp(&a["score"].as_f64().unwrap())
            .then(a["id"].as_i64().cmp(&b["id"].as_i64()))
    });

    let total_hits = list.len();
    let sliced: Vec<Value> = if opts.limit == 0 {
        list.into_iter().skip(opts.offset).collect()
    } else {
        list.into_iter()
            .skip(opts.offset)
            .take(opts.limit)
            .collect()
    };

    let targets = flywheel::targets_from_hits(&sliced);
    let agent_tasks = flywheel::build_agent_tasks(&targets);

    Ok(json!({
        "data": sliced,
        "total_hits": total_hits,
        "requested_mode": opts.mode,
        "effective_mode": effective,
        "degraded_reason": reason,
        "pending_index_count": pending_index_count,
        "agent_tasks": agent_tasks,
    }))
}

#[allow(dead_code)]
fn _unused_sha_check() -> &'static str {
    SHA256
}
