// Hybrid recall combining:
// - Stopword-filtered SQLite FTS5 BM25 over title, summary, body, comments, tags, attrs & files
// - Multi-chunk semantic similarity using rayon + simsimd ARM NEON dot product
// - Exact multi-tag intersection, multi-attr intersection & timeline filtering
// - Query-less pure filter search support
// - RRF fusion + feedback adjustment + gentle 1-hop graph resonance boost + related_preview clues
// - Full pagination metadata (`total_hits`, `limit`, `offset`, `has_more`, `next_offset`)
// - Flywheel micro-task payloads (mandatory post-use rating + optional feedback tasks)
use crate::{flywheel, indexer, knowledge, model, rows};
use anyhow::{Result, ensure};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

pub struct SearchOptions<'a> {
    pub scope: &'a str,
    pub query: Option<&'a str>,
    pub mode: &'a str,
    pub limit: usize,
    pub offset: usize,
    pub include_global: bool,
    pub tags: &'a [String],
    pub attrs: &'a [String],
    pub claim_type: Option<&'a str>,
    pub after: Option<&'a str>,
    pub before: Option<&'a str>,
    pub related_limit: usize,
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

pub struct ItemFilter<'a> {
    pub include_archived: bool,
    pub tags: &'a [String],
    pub attrs: &'a [(String, String)],
    pub claim_type: Option<&'a str>,
    pub after_ts: Option<i64>,
    pub before_ts: Option<i64>,
}

/// Filter active item IDs in `scopes` matching exact multi-tag AND, multi-attr AND,
/// `claim_type`, and `[after_ts, before_ts]` timeline bounds.
pub fn filter_matching_ids(
    db: &Connection,
    scopes: &[&str],
    filter: &ItemFilter<'_>,
) -> Result<HashSet<i64>> {
    let scope_json = serde_json::to_string(scopes)?;
    let mut stmt = db.prepare(
        "SELECT c.id FROM current_item c
         JOIN item i ON i.id=c.id
         WHERE c.scope IN (SELECT value FROM json_each(?1))
           AND (?2 OR c.state='active')
           AND (?3 IS NULL OR c.kind=?3)
           AND (?4 IS NULL OR coalesce(i.occurred_at, i.created) >= ?4)
           AND (?5 IS NULL OR coalesce(i.occurred_at, i.created) <= ?5)",
    )?;
    let mut ids: HashSet<i64> = stmt
        .query_map(
            params![
                scope_json,
                filter.include_archived,
                filter.claim_type,
                filter.after_ts,
                filter.before_ts
            ],
            |r| r.get::<_, i64>(0),
        )?
        .collect::<rusqlite::Result<_>>()?;

    for tag in filter.tags {
        if ids.is_empty() {
            break;
        }
        let mut tstmt = db.prepare(
            "SELECT t.item_id FROM item_tag t
             JOIN item i ON i.id=t.item_id
             WHERE i.scope IN (SELECT value FROM json_each(?1))
               AND t.tag=?2 COLLATE NOCASE",
        )?;
        let matched: HashSet<i64> = tstmt
            .query_map(params![scope_json, tag], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<_>>()?;
        ids.retain(|id| matched.contains(id));
    }

    for (k, v) in filter.attrs {
        if ids.is_empty() {
            break;
        }
        let mut astmt = db.prepare(
            "SELECT a.item_id FROM item_attr a
             JOIN item i ON i.id=a.item_id
             WHERE i.scope IN (SELECT value FROM json_each(?1))
               AND a.key=?2 COLLATE NOCASE AND a.value=?3 COLLATE NOCASE",
        )?;
        let matched: HashSet<i64> = astmt
            .query_map(params![scope_json, k, v], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<_>>()?;
        ids.retain(|id| matched.contains(id));
    }

    Ok(ids)
}

fn fetch_related_preview(db: &Connection, id: i64, limit: usize) -> Result<Value> {
    if limit == 0 {
        return Ok(Value::Null);
    }
    rows(
        db,
        "SELECT CASE WHEN e.a=?1 THEN e.b ELSE e.a END AS id,
                c.title, e.kind, e.origin, e.weight, e.note
         FROM edge e
         JOIN current_item c ON c.id=CASE WHEN e.a=?1 THEN e.b ELSE e.a END
         WHERE (e.a=?1 OR e.b=?1) AND c.state='active'
         ORDER BY CASE e.origin WHEN 'manual' THEN 0 WHEN 'body' THEN 1 ELSE 2 END,
                  e.weight DESC, id ASC
         LIMIT ?2",
        params![id, limit as i64],
    )
}

pub fn search(
    compute: &crate::Compute,
    db: &Connection,
    root: &Path,
    opts: &SearchOptions<'_>,
) -> Result<Value> {
    let query_str = opts.query.map(str::trim).unwrap_or("");
    let parsed_tags = knowledge::parse_tags_dedup(opts.tags);
    let parsed_attrs = knowledge::parse_attrs_dedup(opts.attrs)?;
    let after_ts = opts
        .after
        .map(|s| knowledge::parse_timestamp(s, false))
        .transpose()?;
    let before_ts = opts
        .before
        .map(|s| knowledge::parse_timestamp(s, true))
        .transpose()?;

    let has_filters = !parsed_tags.is_empty()
        || !parsed_attrs.is_empty()
        || opts.claim_type.is_some()
        || after_ts.is_some()
        || before_ts.is_some();

    ensure!(!query_str.is_empty() || has_filters, "invalid_query");

    let mut scopes: Vec<&str> = vec![opts.scope];
    if opts.include_global && opts.scope != "global" {
        scopes.push("global");
    }

    let mut pending_index_count = 0i64;
    for sc in &scopes {
        pending_index_count += indexer::count_pending(db, sc);
    }

    // Compute exact filter allowlist if any structured filter is active.
    let filter_allow: Option<HashSet<i64>> = if has_filters {
        Some(filter_matching_ids(
            db,
            &scopes,
            &ItemFilter {
                include_archived: false,
                tags: &parsed_tags,
                attrs: &parsed_attrs,
                claim_type: opts.claim_type,
                after_ts,
                before_ts,
            },
        )?)
    } else {
        None
    };

    let mut effective = if query_str.is_empty() {
        "filter"
    } else {
        opts.mode
    };
    let mut reason: Option<&'static str> = None;
    let mut query_vector = None;

    if !query_str.is_empty() && opts.mode != "fts" {
        if !model::is_present(root) {
            if opts.mode == "hybrid" {
                effective = "fts";
                reason = Some("model_unavailable");
            } else {
                anyhow::bail!("model_unavailable");
            }
        } else {
            if pending_index_count > 0 {
                for sc in &scopes {
                    compute.enqueue_index(root, sc, None);
                }
            }
            match compute.embed(root, query_str, false) {
                Ok(qvec) => query_vector = Some(qvec),
                Err(e) if opts.mode == "hybrid" => {
                    effective = "fts";
                    reason = Some(crate::error_code(&e));
                }
                Err(e) => return Err(e),
            }
        }
    }

    let mut ranks = HashMap::<i64, f64>::new();
    let mut snippets = HashMap::<i64, String>::new();

    if query_str.is_empty() {
        // Pure filter mode: every matched item enters with base score 1.0 (sorted by recency).
        if let Some(ref allow) = filter_allow {
            for id in allow {
                ranks.insert(*id, 1.0);
            }
        }
    } else {
        let chunk_hits: HashMap<i64, (f32, String)> = match query_vector {
            Some(ref qv) => indexer::search_chunks(db, &scopes, qv)?,
            None => HashMap::new(),
        };

        if effective != "vector" {
            for (i, id) in knowledge::keyword_ids(compute, db, &scopes, query_str)?
                .into_iter()
                .enumerate()
            {
                if filter_allow.as_ref().is_none_or(|a| a.contains(&id)) {
                    ranks.insert(id, 1.0 / (61 + i) as f64);
                }
            }
        }

        let mut semantic_list: Vec<(i64, f32, String)> = chunk_hits
            .into_iter()
            .filter(|(id, _)| filter_allow.as_ref().is_none_or(|a| a.contains(id)))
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

        // Gentle 1-hop graph resonance: if two hits in this result set share an explicit
        // manual/body edge, boost them by +5% so mutually corroborating evidence rises cleanly.
        if ranks.len() > 1 {
            let candidate_ids_json = serde_json::to_string(&ranks.keys().collect::<Vec<_>>())?;
            let mut estmt = db.prepare(
                "SELECT a, b FROM edge
                 WHERE origin IN ('manual', 'body')
                   AND kind != 'contradicts'
                   AND a IN (SELECT value FROM json_each(?1))
                   AND b IN (SELECT value FROM json_each(?1))",
            )?;
            let mut connected = HashSet::<i64>::new();
            for pair in estmt.query_map([&candidate_ids_json], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
            })? {
                let (a, b) = pair?;
                connected.insert(a);
                connected.insert(b);
            }
            for id in connected {
                if let Some(s) = ranks.get_mut(&id) {
                    *s *= 1.05;
                }
            }
        }
    }

    let scope_json = serde_json::to_string(&scopes)?;
    let ids = serde_json::to_string(&ranks.keys().collect::<Vec<_>>())?;
    let mut hits = rows(
        db,
        "SELECT c.id, c.scope, c.title, c.summary, c.body, c.tags, c.kind, c.version,
                coalesce(i.occurred_at, i.created) AS timeline_ts,
                i.occurred_at,
                coalesce((SELECT avg(CASE rating WHEN 'helpful' THEN 1.0 ELSE -1.0 END)
                  FROM feedback f WHERE f.id=c.id AND f.version=c.version), 0.0) AS feedback,
                EXISTS(SELECT 1 FROM edge e JOIN item p ON p.id=CASE WHEN e.a=c.id THEN e.b ELSE e.a END
                  WHERE (e.a=c.id OR e.b=c.id) AND e.kind='contradicts' AND p.state='active') AS conflict,
                coalesce((SELECT group_concat(
                    CASE WHEN coalesce(rx.extracted_text,'') = c.body THEN '' ELSE coalesce(rx.extracted_text,'') END,
                    char(10)
                  )
                  FROM attachment a
                  JOIN resource_extract rx ON rx.resource_id=a.resource
                  WHERE a.id=c.id AND a.version=c.version), '') AS _extract
         FROM current_item c
         JOIN item i ON i.id=c.id
         WHERE c.scope IN (SELECT value FROM json_each(?1))
           AND c.state='active'
           AND c.id IN (SELECT value FROM json_each(?2))",
        params![scope_json, ids],
    )?;

    let mut list = std::mem::take(hits.as_array_mut().unwrap());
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
                make_snippet(&body, query_str)
            } else {
                make_snippet(&extract_text, query_str)
            }
        });
        if !snip.is_empty() {
            obj.insert("snippet".into(), json!(snip));
        }
    }

    if query_str.is_empty() {
        list.sort_by(|a, b| {
            b["timeline_ts"]
                .as_i64()
                .cmp(&a["timeline_ts"].as_i64())
                .then(b["id"].as_i64().cmp(&a["id"].as_i64()))
        });
    } else {
        list.sort_by(|a, b| {
            b["score"]
                .as_f64()
                .unwrap()
                .total_cmp(&a["score"].as_f64().unwrap())
                .then(a["id"].as_i64().cmp(&b["id"].as_i64()))
        });
    }

    let total_hits = list.len();
    let mut sliced: Vec<Value> = if opts.limit == 0 {
        list.into_iter().skip(opts.offset).collect()
    } else {
        list.into_iter()
            .skip(opts.offset)
            .take(opts.limit)
            .collect()
    };

    // Attach 1-hop related neighbor previews only to the returned page (keeps cost O(page_size)).
    for h in sliced.iter_mut() {
        let id = h["id"].as_i64().unwrap();
        if let Some(obj) = h.as_object_mut() {
            obj.remove("timeline_ts");
            if opts.related_limit > 0 {
                let preview = fetch_related_preview(db, id, opts.related_limit)?;
                obj.insert("related_preview".into(), preview);
            }
        }
    }

    let has_more = opts.limit > 0 && opts.offset + sliced.len() < total_hits;
    let next_offset = if has_more {
        Value::from(opts.offset + sliced.len())
    } else {
        Value::Null
    };

    let targets = flywheel::targets_from_hits(&sliced);
    let agent_tasks = flywheel::build_agent_tasks(&targets);

    Ok(json!({
        "data": sliced,
        "total_hits": total_hits,
        "limit": opts.limit,
        "offset": opts.offset,
        "has_more": has_more,
        "next_offset": next_offset,
        "requested_mode": opts.mode,
        "effective_mode": effective,
        "degraded_reason": reason,
        "pending_index_count": pending_index_count,
        "agent_tasks": agent_tasks,
    }))
}
