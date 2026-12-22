use crate::{args::Fields, one, rows};
use anyhow::{Result, ensure};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::sync::LazyLock;
static WORDS: LazyLock<jieba_rs::Jieba> = LazyLock::new(jieba_rs::Jieba::new);
fn split(t: &str) -> Vec<&str> {
    WORDS
        .cut_for_search(t, false)
        .into_iter()
        .filter(|w| w.chars().any(char::is_alphanumeric))
        .collect()
}
pub fn index(db: &Connection, id: i64) -> Result<()> {
    let v = one(
        db,
        "SELECT title,summary,body,tags, coalesce((SELECT group_concat(name,' ') FROM attachment a JOIN resource r ON r.id=a.resource WHERE a.id=c.id AND a.version=c.version),'') AS files FROM current_item c WHERE id=?",
        [id],
    )?;
    db.execute("DELETE FROM search_index WHERE rowid=?", [id])?;
    let [title, summary, body, tags, files] = ["title", "summary", "body", "tags", "files"]
        .map(|k| split(v[k].as_str().unwrap()).join(" "));
    db.execute(
        "INSERT INTO search_index(rowid,title,summary,body,tags,files) VALUES(?,?,?,?,?,?)",
        params![id, title, summary, body, tags, files],
    )?;
    Ok(())
}
pub fn search(db: &Connection, s: &str, q: &str, mode: &str) -> Result<Value> {
    ensure!(mode != "vector", "model_unavailable");
    let query = split(q)
        .iter()
        .map(|w| format!("\"{}\"", w.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" OR ");
    ensure!(!query.is_empty(), "invalid_query");
    let hits = rows(
        db,
        "SELECT id,c.title,c.summary,c.version FROM search_index f JOIN current_item c ON f.rowid=c.id WHERE search_index MATCH ? AND scope=? AND state='active' ORDER BY bm25(search_index,5,3,1,3,2),id",
        params![query, s],
    )?;
    Ok(
        json!({"data":hits,"requested_mode":mode,"effective_mode":"fts","degraded_reason":(mode=="hybrid").then_some("model_unavailable")}),
    )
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
pub fn get(db: &Connection, s: &str, id: i64, version: Option<i64>) -> Result<Value> {
    let mut v = one(
        db,
        "SELECT r.*,i.scope,i.state FROM revision r JOIN item i USING(id) WHERE i.scope=? AND r.id=? AND (?3 IS NULL OR version=?3) ORDER BY version DESC LIMIT 1",
        params![s, id, version],
    )?;
    v["files"] = rows(
        db,
        "SELECT r.id,name FROM resource r JOIN attachment a ON r.id=a.resource WHERE a.id=? AND a.version=? AND r.scope=? ORDER BY r.id",
        params![id, v["version"], s],
    )?;
    Ok(v)
}
pub fn save(db: &Connection, s: &str, prior: Option<(i64, i64)>, f: &Fields) -> Result<Value> {
    let (id, version, old) = if let Some((id, v)) = prior {
        check(db, s, id, v)?;
        (id, v + 1, get(db, s, id, None)?)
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
        return Ok(json!({"id":id,"version":version-1,"changed":false}));
    }
    db.execute("INSERT INTO revision(id,version,title,summary,body,tags,kind,source) VALUES(?,?,?,?,?,?,?,?)",params![id,version,title,summary,body,tags,kind,source])?;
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
            db.execute("INSERT OR IGNORE INTO edge SELECT ?1,id,'wikilink','body' FROM current_item WHERE scope=?2 AND id!=?1 AND state='active' AND title=?3",params![id,s,key])?;
        }
    }
    index(db, id)?;
    Ok(json!({"id":id,"version":version}))
}
