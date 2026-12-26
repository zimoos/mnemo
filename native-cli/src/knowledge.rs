use crate::{
    args::Fields,
    flywheel::{self, TargetRef},
    one, rows,
};
use anyhow::{Result, ensure};
use rusqlite::{Connection, params};
use serde_json::{Value, json};

const STOPWORDS: &[&str] = &[
    "的",
    "了",
    "吗",
    "呢",
    "啊",
    "吧",
    "哦",
    "呀",
    "是",
    "在",
    "我",
    "你",
    "他",
    "她",
    "它",
    "们",
    "这",
    "那",
    "什么",
    "怎么",
    "如何",
    "为什么",
    "哪些",
    "请问",
    "一下",
    "可以",
    "帮我",
    "the",
    "is",
    "are",
    "was",
    "were",
    "a",
    "an",
    "of",
    "to",
    "in",
    "for",
    "on",
    "with",
    "how",
    "what",
    "why",
];

pub fn index(compute: &crate::Compute, db: &Connection, id: i64) -> Result<()> {
    let v = one(
        db,
        "SELECT title, summary, body, tags,
                coalesce((SELECT group_concat(
                            r.name || ' ' || CASE WHEN coalesce(rx.extracted_text,'') = c.body THEN '' ELSE coalesce(rx.extracted_text,'') END,
                            ' '
                          )
                          FROM attachment a
                          JOIN resource r ON r.id=a.resource
                          LEFT JOIN resource_extract rx ON rx.resource_id=r.id
                          WHERE a.id=c.id AND a.version=c.version), '') AS files
         FROM current_item c WHERE id=?",
        [id],
    )?;
    db.execute("DELETE FROM search_index WHERE rowid=?", [id])?;
    let fields =
        ["title", "summary", "body", "tags", "files"].map(|k| v[k].as_str().unwrap().to_owned());
    let words = compute.split(fields.into())?;
    let [title, summary, body, tags, files] = std::array::from_fn(|i| words[i].join(" "));
    db.execute(
        "INSERT INTO search_index(rowid,title,summary,body,tags,files) VALUES(?,?,?,?,?,?)",
        params![id, title, summary, body, tags, files],
    )?;
    Ok(())
}

pub fn keyword_ids(
    compute: &crate::Compute,
    db: &Connection,
    scopes: &[&str],
    q: &str,
) -> Result<Vec<i64>> {
    let tokens = compute.split(vec![q.into()])?;
    let raw = &tokens[0];
    let filtered: Vec<&str> = raw
        .iter()
        .map(String::as_str)
        .filter(|w| !STOPWORDS.contains(&w.to_ascii_lowercase().as_str()))
        .collect();
    let chosen: Vec<&str> = if !filtered.is_empty() {
        filtered
    } else {
        raw.iter().map(String::as_str).collect()
    };
    let mut unique: Vec<&str> = Vec::new();
    for w in chosen {
        if !unique.contains(&w) {
            unique.push(w);
        }
    }
    ensure!(!unique.is_empty(), "invalid_query");

    let scope_json = serde_json::to_string(scopes)?;
    let quote = |w: &str| format!("\"{}\"", w.replace('"', "\"\""));

    // Rank strict AND matches ahead of relaxed OR matches to cut conversational noise.
    let mut ordered = Vec::new();
    if unique.len() > 1 {
        let and_query = unique
            .iter()
            .map(|w| quote(w))
            .collect::<Vec<_>>()
            .join(" AND ");
        let mut stmt = db.prepare(
            "SELECT c.id FROM search_index f
             JOIN current_item c ON f.rowid=c.id
             WHERE search_index MATCH ?1
               AND c.scope IN (SELECT value FROM json_each(?2))
               AND c.state='active'
             ORDER BY bm25(search_index, 5, 3, 1, 3, 2), c.id",
        )?;
        for id in stmt.query_map(params![and_query, scope_json], |row| row.get::<_, i64>(0))? {
            ordered.push(id?);
        }
    }

    let or_query = unique
        .iter()
        .map(|w| quote(w))
        .collect::<Vec<_>>()
        .join(" OR ");
    let mut stmt = db.prepare(
        "SELECT c.id FROM search_index f
         JOIN current_item c ON f.rowid=c.id
         WHERE search_index MATCH ?1
           AND c.scope IN (SELECT value FROM json_each(?2))
           AND c.state='active'
         ORDER BY bm25(search_index, 5, 3, 1, 3, 2), c.id",
    )?;
    for id in stmt.query_map(params![or_query, scope_json], |row| row.get::<_, i64>(0))? {
        let id = id?;
        if !ordered.contains(&id) {
            ordered.push(id);
        }
    }
    Ok(ordered)
}

pub fn check(db: &Connection, s: &str, id: i64, version: i64) -> Result<()> {
    let v = one(
        db,
        "SELECT version FROM current_item WHERE scope=? AND id=?",
        params![s, id],
    )?;
    ensure!(v["version"] == version, "version_conflict");
    Ok(())
}

pub fn get_raw(db: &Connection, s: &str, id: i64, version: Option<i64>) -> Result<Value> {
    let mut v = one(
        db,
        "SELECT r.*, i.scope, i.state FROM revision r JOIN item i USING(id)
         WHERE i.scope=? AND r.id=? AND (?3 IS NULL OR version=?3)
         ORDER BY version DESC LIMIT 1",
        params![s, id, version],
    )?;
    v["files"] = rows(
        db,
        "SELECT r.id, r.name, rx.media_type, rx.extractor
         FROM resource r
         JOIN attachment a ON r.id=a.resource
         LEFT JOIN resource_extract rx ON rx.resource_id=r.id
         WHERE a.id=? AND a.version=? AND r.scope=? ORDER BY r.id",
        params![id, v["version"], s],
    )?;
    Ok(v)
}

pub fn get(db: &Connection, s: &str, id: i64, version: Option<i64>) -> Result<Value> {
    let mut v = get_raw(db, s, id, version)?;
    let ver = v["version"].as_i64().unwrap_or(1);
    let title = v["title"].as_str().unwrap_or_default().to_owned();

    v["comments"] = rows(
        db,
        "SELECT c.id, c.version, a.name AS actor, c.body, c.created
         FROM comment c JOIN actor a ON a.id=c.actor
         WHERE c.item_id=? ORDER BY c.id DESC",
        [id],
    )?;
    let fb = rows(
        db,
        "SELECT rating, count(*) AS cnt FROM feedback WHERE id=? AND version=? GROUP BY rating",
        params![id, ver],
    )?;
    let mut helpful = 0i64;
    let mut misleading = 0i64;
    let mut outdated = 0i64;
    if let Some(arr) = fb.as_array() {
        for r in arr {
            let cnt = r["cnt"].as_i64().unwrap_or(0);
            match r["rating"].as_str() {
                Some("helpful") => helpful = cnt,
                Some("misleading") => misleading = cnt,
                Some("outdated") => outdated = cnt,
                _ => {}
            }
        }
    }
    v["feedback_summary"] = json!({
        "helpful": helpful,
        "misleading": misleading,
        "outdated": outdated
    });
    if v["state"] == "active" {
        v["agent_tasks"] = flywheel::build_agent_tasks(&[TargetRef {
            id,
            version: ver,
            title,
        }]);
    }
    Ok(v)
}

pub fn add_comment(
    db: &Connection,
    s: &str,
    actor: &str,
    id: i64,
    version: Option<i64>,
    body: &str,
) -> Result<Value> {
    ensure!(!body.trim().is_empty(), "invalid_input");
    let target_ver = match version {
        Some(v) => {
            check(db, s, id, v)?;
            v
        }
        None => one(
            db,
            "SELECT version FROM current_item WHERE scope=? AND id=?",
            params![s, id],
        )?["version"]
            .as_i64()
            .ok_or_else(|| anyhow::anyhow!("not_found"))?,
    };
    db.execute("INSERT OR IGNORE INTO actor(name) VALUES(?)", [actor])?;
    db.execute(
        "INSERT INTO comment(item_id,version,actor,body)
         SELECT ?1,?2,id,?3 FROM actor WHERE name=?4",
        params![id, target_ver, body.trim(), actor],
    )?;
    let comment_id = db.last_insert_rowid();
    Ok(json!({
        "id": comment_id,
        "item_id": id,
        "version": target_ver
    }))
}

pub fn save_feedback(
    db: &Connection,
    s: &str,
    actor: &str,
    id: i64,
    expected_version: i64,
    rating: &str,
    note: Option<&str>,
) -> Result<Value> {
    ensure!(
        matches!(rating, "helpful" | "misleading" | "outdated"),
        "invalid_rating"
    );
    check(db, s, id, expected_version)?;
    let note_text = note.map(str::trim).unwrap_or("");
    db.execute("INSERT OR IGNORE INTO actor(name) VALUES(?)", [actor])?;
    db.execute(
        "INSERT INTO feedback(id,version,actor,rating,note)
         SELECT ?1,?2,id,?3,?4 FROM actor WHERE name=?5
         ON CONFLICT(id,version,actor) DO UPDATE SET rating=excluded.rating, note=excluded.note",
        params![id, expected_version, rating, note_text, actor],
    )?;
    if !note_text.is_empty() {
        db.execute(
            "INSERT INTO comment(item_id,version,actor,body)
             SELECT ?1,?2,id,?3 FROM actor WHERE name=?4",
            params![
                id,
                expected_version,
                format!("[{rating}] {note_text}"),
                actor
            ],
        )?;
    }
    Ok(json!({"id": id, "version": expected_version, "rating": rating}))
}

pub fn save(
    compute: &crate::Compute,
    db: &Connection,
    s: &str,
    prior: Option<(i64, i64)>,
    f: &Fields,
) -> Result<Value> {
    let (id, version, old) = if let Some((id, v)) = prior {
        check(db, s, id, v)?;
        (id, v + 1, get_raw(db, s, id, None)?)
    } else {
        db.execute("INSERT INTO item(scope) VALUES(?)", [s])?;
        (db.last_insert_rowid(), 1, Value::Null)
    };
    let field = |input: &Option<String>, k: &str| {
        input
            .clone()
            .unwrap_or_else(|| old[k].as_str().unwrap_or_default().into())
    };
    let title = field(&f.title, "title");
    ensure!(!title.trim().is_empty(), "title_required");
    let body = field(&f.body, "body");
    let kind = field(&f.claim_type, "kind");
    let collision: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM current_item WHERE title=? AND scope=? AND id!=?)",
        params![title, s, id],
        |r| r.get(0),
    )?;
    ensure!(!collision, "duplicate_title");
    let summary = field(&f.summary, "summary");
    let tags = field(&f.tags, "tags");
    let source = field(&f.source, "source");
    let previous: Vec<i64> = old["files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| row["id"].as_i64())
        .collect();
    let mut attached = if f.attach.is_empty() && !f.clear_files {
        previous.clone()
    } else {
        f.attach.clone()
    };
    attached.sort_unstable();
    attached.dedup();
    if prior.is_some()
        && attached == previous
        && old["title"] == title
        && old["body"] == body
        && old["summary"] == summary
        && old["tags"] == tags
        && old["source"] == source
        && old["kind"] == kind
    {
        return Ok(json!({"id": id, "version": version - 1, "changed": false}));
    }
    db.execute(
        "INSERT INTO revision(id,version,title,summary,body,tags,kind,source)
         VALUES(?,?,?,?,?,?,?,?)",
        params![id, version, title, summary, body, tags, kind, source],
    )?;
    for r in &attached {
        ensure!(
            db.execute(
                "INSERT INTO attachment SELECT ?1,?2,id FROM resource WHERE scope=?3 AND id=?4",
                params![id, version, s, r]
            )? == 1,
            "resource_not_found"
        );
    }
    db.execute("DELETE FROM edge WHERE a=? AND origin='body'", [id])?;
    for chunk in body.split("[[").skip(1) {
        if let Some((key, _)) = chunk.split_once("]]") {
            let key = key.trim();
            db.execute(
                "INSERT OR IGNORE INTO edge
                 SELECT ?1,id,'wikilink','body' FROM current_item
                 WHERE scope=?2 AND id!=?1 AND state='active' AND title=?3",
                params![id, s, key],
            )?;
        }
    }
    index(compute, db, id)?;
    Ok(json!({"id": id, "version": version}))
}
