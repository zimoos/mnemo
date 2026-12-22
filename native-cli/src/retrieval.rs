// SQLite stores only current normalized vectors. The primary key is also
// the knowledge id; exact cosine ranking needs no separate index service.
use crate::{knowledge, model::SHA256, rows};
use anyhow::{Result, ensure};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;

fn cosine(blob: &[u8], query: &[f32]) -> f32 {
    blob.as_chunks::<4>()
        .0
        .iter()
        .zip(query)
        .map(|(x, y)| f32::from_le_bytes(*x) * y)
        .sum()
}

fn candidates(db: &Connection, s: &str, query: &[f32]) -> Result<Vec<(i64, f32)>> {
    let mut stmt = db.prepare(
        "SELECT e.id,e.vector FROM embedding e JOIN current_item c USING(id,version)
        WHERE c.scope=? AND c.state='active' AND e.model=?",
    )?;
    let scores = stmt.query_map(params![s, SHA256], |r| {
        Ok((r.get(0)?, cosine(r.get_ref(1)?.as_blob()?, query)))
    })?;
    Ok(scores.collect::<rusqlite::Result<_>>()?)
}

fn store(db: &mut Connection, s: &str, id: i64, version: i64, v: &[f32]) -> Result<bool> {
    let bytes: Vec<u8> = v.iter().flat_map(|x| x.to_le_bytes()).collect();
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    // A concurrent edit while inference was running must win.
    tx.execute(
        "DELETE FROM embedding WHERE id=? AND model<>?",
        params![id, SHA256],
    )?;
    if tx.execute(
        "INSERT OR IGNORE INTO embedding SELECT id,version,?1,?2 FROM current_item
        WHERE id=?3 AND version=?4 AND scope=?5 AND state='active'",
        params![SHA256, bytes, id, version, s],
    )? == 0
    {
        return Ok(false);
    }
    for (peer, score) in candidates(&tx, s, v)? {
        if id == peer || score < 0.82 {
            continue;
        }
        let kind = if score >= 0.95 {
            "duplicate_candidate"
        } else {
            "related"
        };
        tx.execute(
            "INSERT INTO edge SELECT ?1,?2,?3,'semantic' WHERE NOT EXISTS(
          SELECT 1 FROM edge WHERE ((a=?1 AND b=?2) OR (a=?2 AND b=?1))
          AND (kind IN ('contradicts','related') OR origin='body'))",
            params![id.min(peer), id.max(peer), kind],
        )?;
    }
    tx.commit()?;
    Ok(true)
}

pub fn refresh(
    db: &mut Connection,
    s: &str,
    only: Option<i64>,
    root: &Path,
    session: &crate::Compute,
) -> Result<Value> {
    // Claim the backlog before taking a snapshot. A second client will
    // see committed embeddings instead of inferring the same revisions.
    let claim = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(root.join(".index.lock"))?;
    claim.lock()?;
    let pending: Vec<(i64, i64)> = db
        .prepare(
            "SELECT c.id,c.version FROM current_item c LEFT JOIN embedding e
        ON c.id=e.id AND c.version=e.version AND e.model=?1 WHERE scope=?2 AND state='active'
        AND e.id IS NULL AND (?3 IS NULL OR c.id=?3) ORDER BY c.id",
        )?
        .query_map(params![SHA256, s, only], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut indexed = 0;
    for (id, ver) in pending {
        use rusqlite::OptionalExtension;
        let text: Option<String> = db
            .query_row(
                "SELECT title||char(10)||summary||char(10)||body||char(10)||tags
            FROM current_item WHERE scope=? AND id=? AND version=? AND state='active'",
                params![s, id, ver],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(text) = text {
            let v = session.embed(root, &text, true)?;
            indexed += usize::from(store(db, s, id, ver, &v)?);
        }
    }
    Ok(json!({"indexed":indexed}))
}

pub fn search(
    session: &crate::Compute,
    db: &mut Connection,
    root: &Path,
    s: &str,
    q: &str,
    mode: &str,
) -> Result<Value> {
    ensure!(!q.trim().is_empty(), "invalid_query");
    let mut effective = mode;
    let mut reason = None;
    let mut query_vector = None;
    if mode != "fts" {
        let result = (|| -> Result<_> {
            let query = session.embed(root, q, false)?;
            refresh(db, s, None, root, session)?;
            Ok(query)
        })();
        match result {
            Ok(query) => query_vector = Some(query),
            Err(e) if mode == "hybrid" => {
                effective = "fts";
                reason = Some(crate::error_code(&e));
            }
            Err(e) => return Err(e),
        }
    }
    // Both ranking channels and the returned revisions see one snapshot.
    let snapshot = db.transaction()?;
    let db = &*snapshot;
    let mut semantic = match query_vector {
        Some(query) => candidates(db, s, &query)?,
        None => Vec::new(),
    };
    let mut ranks = HashMap::<i64, f64>::new();
    if effective != "vector" {
        for (i, id) in knowledge::keyword_ids(session, db, s, q)?
            .into_iter()
            .enumerate()
        {
            ranks.insert(id, 1.0 / (61 + i) as f64);
        }
    }
    semantic.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    for (i, (id, score)) in semantic.into_iter().enumerate() {
        if effective == "hybrid" && score < 0.45 {
            continue;
        }
        *ranks.entry(id).or_default() += 1.0 / (61 + i) as f64;
    }
    let ids = serde_json::to_string(&ranks.keys().collect::<Vec<_>>())?;
    let mut hits=rows(db,"SELECT c.id,c.title,c.summary,c.version,
        coalesce((SELECT avg(CASE rating WHEN 'helpful' THEN 1.0 ELSE -1.0 END)
          FROM feedback f WHERE f.id=c.id AND f.version=c.version),0.0) AS feedback,
        EXISTS(SELECT 1 FROM edge e JOIN item i ON i.id=CASE WHEN e.a=c.id THEN e.b ELSE e.a END
          WHERE (e.a=c.id OR e.b=c.id) AND e.kind='contradicts' AND i.state='active') AS conflict
        FROM current_item c WHERE c.scope=? AND c.state='active' AND c.id IN (SELECT value FROM json_each(?))",
        params![s,ids])?;
    let list = hits.as_array_mut().unwrap();
    for h in list.iter_mut() {
        let score =
            ranks[&h["id"].as_i64().unwrap()] * (1.0 + 0.1 * h["feedback"].as_f64().unwrap());
        h["score"] = json!(score);
    }
    list.sort_by(|a, b| {
        b["score"]
            .as_f64()
            .unwrap()
            .total_cmp(&a["score"].as_f64().unwrap())
            .then(a["id"].as_i64().cmp(&b["id"].as_i64()))
    });
    Ok(
        json!({"data":hits,"requested_mode":mode,"effective_mode":effective,"degraded_reason":reason}),
    )
}
