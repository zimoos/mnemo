use crate::{
    args::{Fields, PresetMeta},
    flywheel::{self, TargetRef},
    one, rows,
};
use anyhow::{Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};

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

// ============================================================================
// Normalization, Silent Deduplication & Time Parsing Helpers
// ============================================================================

/// Split comma/semicolon-separated tags, trim, drop empties, and silently deduplicate
/// case-insensitively while preserving the original casing of the first occurrence.
pub fn parse_tags_dedup(raw: &[String]) -> Vec<String> {
    let mut seen = HashSet::<String>::new();
    let mut out = Vec::new();
    for entry in raw {
        for part in entry.split([',', '，', ';', '；']) {
            let clean = part.trim();
            if clean.is_empty() || clean.chars().any(char::is_control) {
                continue;
            }
            let key = clean.to_lowercase();
            if seen.insert(key) {
                out.push(clean.to_owned());
            }
        }
    }
    out
}

pub fn parse_tags_str(raw: &str) -> Vec<String> {
    parse_tags_dedup(&[raw.to_owned()])
}

/// Parse `key=value` pairs with unlimited count and silent case-insensitive deduplication.
pub fn parse_attrs_dedup(raw: &[String]) -> Result<Vec<(String, String)>> {
    let mut seen = HashSet::<(String, String)>::new();
    let mut out = Vec::new();
    for entry in raw {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (k, v) = trimmed
            .split_once('=')
            .ok_or_else(|| anyhow::anyhow!("invalid_attr"))?;
        let key = normalize_attr_key(k)?;
        let val = v.trim();
        ensure!(
            !val.is_empty() && !val.chars().any(char::is_control),
            "invalid_attr"
        );
        let dedup_key = (key.to_lowercase(), val.to_lowercase());
        if seen.insert(dedup_key) {
            out.push((key, val.to_owned()));
        }
    }
    Ok(out)
}

pub fn normalize_attr_key(raw: &str) -> Result<String> {
    let key = raw.trim();
    ensure!(
        !key.is_empty() && !key.chars().any(char::is_control),
        "invalid_attr"
    );
    Ok(key.to_owned())
}

/// Normalize open relationship kind (no hardcoded allowlist).
pub fn normalize_relation_kind(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    ensure!(
        !trimmed.is_empty() && !trimmed.chars().any(char::is_control),
        "invalid_relation"
    );
    let normalized: String = trimmed
        .chars()
        .map(|c| {
            if c.is_whitespace() {
                '_'
            } else {
                c.to_ascii_lowercase()
            }
        })
        .collect();
    ensure!(!normalized.is_empty(), "invalid_relation");
    Ok(normalized)
}

pub type AttrPairs = Vec<(String, String)>;

/// Collect preset non-required metadata fields + unlimited custom `--attr key=value` pairs,
/// silently deduplicating everything.
pub fn collect_preset_attrs(meta: &PresetMeta) -> Result<(AttrPairs, Option<i64>)> {
    let mut pairs = Vec::new();
    if let Some(ref loc) = meta.location
        && !loc.trim().is_empty()
    {
        pairs.push(format!("location={}", loc.trim()));
    }
    let mut occurred_ts = None;
    if let Some(ref occ) = meta.occurred_at
        && !occ.trim().is_empty()
    {
        occurred_ts = Some(parse_timestamp(occ, false)?);
        pairs.push(format!("occurred_at={}", occ.trim()));
    }
    for person in parse_tags_dedup(&meta.people) {
        pairs.push(format!("people={person}"));
    }
    for topic in parse_tags_dedup(&meta.topic) {
        pairs.push(format!("topic={topic}"));
    }
    pairs.extend(meta.attr.iter().cloned());
    let deduped = parse_attrs_dedup(&pairs)?;
    // Also detect explicit `--attr occurred_at=...` if `--occurred-at` wasn't passed.
    if occurred_ts.is_none() {
        for (k, v) in &deduped {
            if k.eq_ignore_ascii_case("occurred_at")
                && let Ok(ts) = parse_timestamp(v, false)
            {
                occurred_ts = Some(ts);
                break;
            }
        }
    }
    Ok((deduped, occurred_ts))
}

/// Parse Unix epoch seconds or ISO date/datetime (`YYYY`, `YYYY-MM`, `YYYY-MM-DD`,
/// `YYYY-MM-DD HH:MM:SS`, `YYYY-MM-DDTHH:MM:SSZ`).
/// When `end_of_period` is true (used for `--before`), partial dates like `2025-12-31`
/// resolve to `23:59:59` of that period.
pub fn parse_timestamp(raw: &str, end_of_period: bool) -> Result<i64> {
    let s = raw.trim();
    ensure!(!s.is_empty(), "invalid_time");
    if !(s.len() == 4 && s.bytes().all(|b| b.is_ascii_digit()))
        && let Ok(epoch) = s.parse::<i64>()
    {
        return Ok(epoch);
    }
    let cleaned = s.trim_end_matches('Z').trim_end_matches('z');
    let (date_str, time_opt) = if let Some((d, t)) = cleaned.split_once('T') {
        (d, Some(t))
    } else if let Some((d, t)) = cleaned.split_once(' ') {
        (d, Some(t))
    } else {
        (cleaned, None)
    };
    let dparts: Vec<&str> = date_str.split('-').collect();
    ensure!((1..=3).contains(&dparts.len()), "invalid_time");
    let year: i64 = dparts[0]
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid_time"))?;
    let month: u32 = if dparts.len() >= 2 {
        dparts[1]
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid_time"))?
    } else if end_of_period {
        12
    } else {
        1
    };
    ensure!((1..=12).contains(&month), "invalid_time");
    let max_day = days_in_month(year, month);
    let day: u32 = if dparts.len() == 3 {
        dparts[2]
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid_time"))?
    } else if end_of_period {
        max_day
    } else {
        1
    };
    ensure!((1..=max_day).contains(&day), "invalid_time");

    let (hour, min, sec) = if let Some(t) = time_opt {
        let t_base = t.split(['.', '+', '-']).next().unwrap_or(t);
        let tparts: Vec<&str> = t_base.split(':').collect();
        ensure!((2..=3).contains(&tparts.len()), "invalid_time");
        let h: u32 = tparts[0]
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid_time"))?;
        let m: u32 = tparts[1]
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid_time"))?;
        let sc: u32 = if tparts.len() == 3 {
            tparts[2]
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid_time"))?
        } else if end_of_period {
            59
        } else {
            0
        };
        ensure!(h < 24 && m < 60 && sc < 60, "invalid_time");
        (h, m, sc)
    } else if end_of_period {
        (23, 59, 59)
    } else {
        (0, 0, 0)
    };

    let days = days_from_civil(year, month, day);
    Ok(days * 86_400 + (hour as i64) * 3600 + (min as i64) * 60 + (sec as i64))
}

fn is_leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0)
}

fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap(y) {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

// Howard Hinnant's civil-to-days algorithm (days since 1970-01-01).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400) as u64;
    let m = m as u64;
    let d = d as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// Migrate existing comma-separated `revision.tags` into `item_tag` during v3 -> v4 upgrade.
pub fn backfill_v4_tags(db: &Connection) -> Result<()> {
    let mut stmt = db.prepare("SELECT id, tags FROM current_item WHERE trim(tags) != ''")?;
    let pairs: Vec<(i64, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, raw) in pairs {
        for tag in parse_tags_str(&raw) {
            db.execute(
                "INSERT OR IGNORE INTO item_tag(item_id,tag,origin,actor) VALUES(?,?,'manual','migrated')",
                params![id, tag],
            )?;
        }
    }
    Ok(())
}

// ============================================================================
// Full-Text Indexing (Title + Summary + Body + Comments + Tags + Attrs + Files)
// ============================================================================

pub fn index(compute: &crate::Compute, db: &Connection, id: i64) -> Result<()> {
    let v = one(
        db,
        "SELECT title, summary,
                body || ' ' || coalesce((SELECT group_concat(cm.body, ' ') FROM comment cm WHERE cm.item_id=c.id), '') AS body,
                coalesce((SELECT group_concat(t.tag, ' ') FROM item_tag t WHERE t.item_id=c.id), c.tags)
                  || ' ' || coalesce((SELECT group_concat(a.key || ' ' || a.value, ' ') FROM item_attr a WHERE a.item_id=c.id), '') AS tags,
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

// ============================================================================
// First-Class Tag & Attribute CRUD (Silent Dedup, No Embedding Invalidation)
// ============================================================================

fn ensure_item_in_scope(db: &Connection, scope: &str, id: i64) -> Result<()> {
    let exists: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM item WHERE scope=? AND id=?)",
        params![scope, id],
        |r| r.get(0),
    )?;
    ensure!(exists, "not_found");
    Ok(())
}

fn sync_revision_tags_cache(db: &Connection, id: i64) -> Result<Vec<String>> {
    let mut stmt =
        db.prepare("SELECT tag FROM item_tag WHERE item_id=? ORDER BY tag COLLATE NOCASE")?;
    let tags: Vec<String> = stmt
        .query_map([id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let joined = tags.join(",");
    // Update the latest revision's cached `tags` display column without inserting a new revision
    // (does NOT trigger `invalidate_vector` or delete embeddings!).
    db.execute(
        "UPDATE revision SET tags=?1 WHERE id=?2 AND version=(SELECT max(version) FROM revision WHERE id=?2)",
        params![joined, id],
    )?;
    Ok(tags)
}

pub fn tag_add(
    compute: &crate::Compute,
    db: &Connection,
    scope: &str,
    actor: &str,
    id: i64,
    raw_tags: &str,
    origin: &str,
) -> Result<Value> {
    ensure_item_in_scope(db, scope, id)?;
    let parsed = parse_tags_str(raw_tags);
    let mut added = 0usize;
    for tag in &parsed {
        added += db.execute(
            "INSERT OR IGNORE INTO item_tag(item_id,tag,origin,actor) VALUES(?,?,?,?)",
            params![id, tag, origin, actor],
        )?;
    }
    let tags = sync_revision_tags_cache(db, id)?;
    if added > 0 {
        index(compute, db, id)?;
    }
    Ok(json!({"id": id, "added": added, "tags": tags}))
}

pub fn tag_remove(
    compute: &crate::Compute,
    db: &Connection,
    scope: &str,
    id: i64,
    raw_tags: &str,
) -> Result<Value> {
    ensure_item_in_scope(db, scope, id)?;
    let parsed = parse_tags_str(raw_tags);
    let mut removed = 0usize;
    for tag in &parsed {
        removed += db.execute(
            "DELETE FROM item_tag WHERE item_id=? AND tag=? COLLATE NOCASE",
            params![id, tag],
        )?;
    }
    let tags = sync_revision_tags_cache(db, id)?;
    if removed > 0 {
        index(compute, db, id)?;
    }
    Ok(json!({"id": id, "removed": removed, "tags": tags}))
}

pub fn tag_rename(
    compute: &crate::Compute,
    db: &Connection,
    scope: &str,
    old_tag: &str,
    new_tag: &str,
) -> Result<Value> {
    let old_clean = old_tag.trim();
    let new_clean = new_tag.trim();
    ensure!(
        !old_clean.is_empty() && !new_clean.is_empty() && !new_clean.chars().any(char::is_control),
        "invalid_input"
    );
    let mut stmt = db.prepare(
        "SELECT t.item_id, t.origin, t.actor FROM item_tag t
         JOIN item i ON i.id=t.item_id
         WHERE i.scope=?1 AND t.tag=?2 COLLATE NOCASE",
    )?;
    let rows_found: Vec<(i64, String, String)> = stmt
        .query_map(params![scope, old_clean], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    for (id, origin, actor) in &rows_found {
        // Silent merge/dedup if item already has `new_clean`.
        db.execute(
            "DELETE FROM item_tag WHERE item_id=? AND tag=? COLLATE NOCASE",
            params![id, old_clean],
        )?;
        db.execute(
            "INSERT OR IGNORE INTO item_tag(item_id,tag,origin,actor) VALUES(?,?,?,?)",
            params![id, new_clean, origin, actor],
        )?;
        let _ = sync_revision_tags_cache(db, *id)?;
        index(compute, db, *id)?;
    }
    Ok(json!({
        "old": old_clean,
        "new": new_clean,
        "affected_items": rows_found.len()
    }))
}

pub fn list_tags(
    db: &Connection,
    scope: &str,
    prefix: Option<&str>,
    limit: usize,
    offset: usize,
) -> Result<Value> {
    let lim = if limit == 0 { -1 } else { limit as i64 };
    let pref = prefix.unwrap_or("").trim();
    let like_pat = format!("{}%", pref.replace('%', "\\%").replace('_', "\\_"));
    rows(
        db,
        "SELECT t.tag, count(DISTINCT t.item_id) AS count
         FROM item_tag t
         JOIN item i ON i.id=t.item_id
         WHERE i.scope=?1 AND i.state='active'
           AND (?2='' OR t.tag LIKE ?3 ESCAPE '\\' COLLATE NOCASE)
         GROUP BY lower(t.tag)
         ORDER BY count DESC, t.tag COLLATE NOCASE ASC
         LIMIT ?4 OFFSET ?5",
        params![scope, pref, like_pat, lim, offset as i64],
    )
}

pub fn get_attrs_grouped(db: &Connection, id: i64) -> Result<Value> {
    let mut stmt = db.prepare(
        "SELECT key, value FROM item_attr WHERE item_id=? ORDER BY key COLLATE NOCASE, value COLLATE NOCASE",
    )?;
    let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for row in stmt.query_map([id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })? {
        let (k, v) = row?;
        map.entry(k).or_default().push(v);
    }
    Ok(json!(map))
}

pub fn get_attrs_detail(db: &Connection, scope: &str, id: i64) -> Result<Value> {
    ensure_item_in_scope(db, scope, id)?;
    let grouped = get_attrs_grouped(db, id)?;
    let entries = rows(
        db,
        "SELECT key, value, origin, actor, created FROM item_attr
         WHERE item_id=? ORDER BY key COLLATE NOCASE, value COLLATE NOCASE",
        [id],
    )?;
    Ok(json!({
        "id": id,
        "attributes": grouped,
        "entries": entries
    }))
}

pub fn insert_attrs_silent(
    db: &Connection,
    id: i64,
    pairs: &[(String, String)],
    origin: &str,
    actor: &str,
) -> Result<usize> {
    let mut added = 0usize;
    for (k, v) in pairs {
        added += db.execute(
            "INSERT OR IGNORE INTO item_attr(item_id,key,value,origin,actor) VALUES(?,?,?,?,?)",
            params![id, k, v, origin, actor],
        )?;
        if k.eq_ignore_ascii_case("occurred_at")
            && let Ok(ts) = parse_timestamp(v, false)
        {
            db.execute("UPDATE item SET occurred_at=? WHERE id=?", params![ts, id])?;
        }
    }
    Ok(added)
}

pub fn attr_add(
    compute: &crate::Compute,
    db: &Connection,
    scope: &str,
    actor: &str,
    id: i64,
    raw_pairs: &[String],
    origin: &str,
) -> Result<Value> {
    ensure_item_in_scope(db, scope, id)?;
    let pairs = parse_attrs_dedup(raw_pairs)?;
    let added = insert_attrs_silent(db, id, &pairs, origin, actor)?;
    if added > 0 {
        index(compute, db, id)?;
    }
    let attributes = get_attrs_grouped(db, id)?;
    Ok(json!({"id": id, "added": added, "attributes": attributes}))
}

pub fn attr_set(
    compute: &crate::Compute,
    db: &Connection,
    (scope, actor): (&str, &str),
    id: i64,
    raw_key: &str,
    raw_values: &[String],
    origin: &str,
) -> Result<Value> {
    ensure_item_in_scope(db, scope, id)?;
    let key = normalize_attr_key(raw_key)?;
    let mut seen = HashSet::<String>::new();
    let mut vals = Vec::new();
    for v in raw_values {
        let clean = v.trim();
        ensure!(
            !clean.is_empty() && !clean.chars().any(char::is_control),
            "invalid_attr"
        );
        if seen.insert(clean.to_lowercase()) {
            vals.push(clean.to_owned());
        }
    }
    db.execute(
        "DELETE FROM item_attr WHERE item_id=? AND key=? COLLATE NOCASE",
        params![id, key],
    )?;
    let pairs: Vec<(String, String)> = vals.into_iter().map(|v| (key.clone(), v)).collect();
    let added = insert_attrs_silent(db, id, &pairs, origin, actor)?;
    index(compute, db, id)?;
    let attributes = get_attrs_grouped(db, id)?;
    Ok(json!({"id": id, "key": key, "count": added, "attributes": attributes}))
}

pub fn attr_remove(
    compute: &crate::Compute,
    db: &Connection,
    scope: &str,
    id: i64,
    raw_key: &str,
    value: Option<&str>,
) -> Result<Value> {
    ensure_item_in_scope(db, scope, id)?;
    let key = normalize_attr_key(raw_key)?;
    let removed = match value {
        Some(val) => db.execute(
            "DELETE FROM item_attr WHERE item_id=? AND key=? COLLATE NOCASE AND value=? COLLATE NOCASE",
            params![id, key, val.trim()],
        )?,
        None => db.execute(
            "DELETE FROM item_attr WHERE item_id=? AND key=? COLLATE NOCASE",
            params![id, key],
        )?,
    };
    if removed > 0 {
        if key.eq_ignore_ascii_case("occurred_at") {
            let next_val: Option<String> = db
                .query_row(
                    "SELECT value FROM item_attr WHERE item_id=? AND key='occurred_at' COLLATE NOCASE LIMIT 1",
                    [id],
                    |r| r.get(0),
                )
                .optional()?;
            let ts = next_val.and_then(|v| parse_timestamp(&v, false).ok());
            db.execute("UPDATE item SET occurred_at=? WHERE id=?", params![ts, id])?;
        }
        index(compute, db, id)?;
    }
    let attributes = get_attrs_grouped(db, id)?;
    Ok(json!({"id": id, "removed": removed, "attributes": attributes}))
}

// ============================================================================
// Core Knowledge Read, Comment, Feedback, Save
// ============================================================================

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
        "SELECT r.*, i.scope, i.state, i.occurred_at
         FROM revision r JOIN item i USING(id)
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

    v["tag_list"] = rows(
        db,
        "SELECT tag, origin FROM item_tag WHERE item_id=? ORDER BY tag COLLATE NOCASE",
        [id],
    )?;
    v["attributes"] = get_attrs_grouped(db, id)?;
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
    compute: &crate::Compute,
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
    // Re-index FTS5 immediately so comment text is searchable right away.
    index(compute, db, id)?;
    Ok(json!({
        "id": comment_id,
        "item_id": id,
        "version": target_ver
    }))
}

pub fn save_feedback(
    compute: &crate::Compute,
    db: &Connection,
    (s, actor): (&str, &str),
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
        index(compute, db, id)?;
    }
    Ok(json!({"id": id, "version": expected_version, "rating": rating}))
}

pub fn save(
    compute: &crate::Compute,
    db: &Connection,
    s: &str,
    actor: &str,
    prior: Option<(i64, i64)>,
    f: &Fields,
) -> Result<Value> {
    let (preset_attrs, occurred_ts) = collect_preset_attrs(&f.meta)?;
    let (id, version, old) = if let Some((id, v)) = prior {
        check(db, s, id, v)?;
        (id, v + 1, get_raw(db, s, id, None)?)
    } else {
        db.execute(
            "INSERT INTO item(scope,occurred_at) VALUES(?,?)",
            params![s, occurred_ts],
        )?;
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
    let tags_raw = field(&f.tags, "tags");
    let parsed_tags = parse_tags_str(&tags_raw);
    let tags = parsed_tags.join(",");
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

    let mut attrs_changed = false;
    if !preset_attrs.is_empty() {
        attrs_changed = insert_attrs_silent(db, id, &preset_attrs, "manual", actor)? > 0;
    }
    if let Some(ts) = occurred_ts
        && old["occurred_at"].as_i64() != Some(ts)
    {
        db.execute("UPDATE item SET occurred_at=? WHERE id=?", params![ts, id])?;
        attrs_changed = true;
    }

    let content_same = prior.is_some()
        && attached == previous
        && old["title"] == title
        && old["body"] == body
        && old["summary"] == summary
        && old["tags"] == tags
        && old["source"] == source
        && old["kind"] == kind;

    if content_same {
        if attrs_changed {
            index(compute, db, id)?;
            return Ok(json!({"id": id, "version": version - 1, "changed": true}));
        }
        return Ok(json!({"id": id, "version": version - 1, "changed": false}));
    }

    db.execute(
        "INSERT INTO revision(id,version,title,summary,body,tags,kind,source)
         VALUES(?,?,?,?,?,?,?,?)",
        params![id, version, title, summary, body, tags, kind, source],
    )?;

    // Sync `item_tag` on create or when `--tags` was explicitly passed on update.
    if prior.is_none() || f.tags.is_some() {
        db.execute(
            "DELETE FROM item_tag WHERE item_id=? AND origin='manual'",
            [id],
        )?;
        for tag in &parsed_tags {
            db.execute(
                "INSERT OR IGNORE INTO item_tag(item_id,tag,origin,actor) VALUES(?,?,'manual',?)",
                params![id, tag, actor],
            )?;
        }
        let _ = sync_revision_tags_cache(db, id)?;
    }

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
                "INSERT OR IGNORE INTO edge(a,b,kind,origin,weight,note)
                 SELECT ?1,id,'wikilink','body',1.0,'' FROM current_item
                 WHERE scope=?2 AND id!=?1 AND state='active' AND title=?3",
                params![id, s, key],
            )?;
        }
    }
    index(compute, db, id)?;
    Ok(json!({"id": id, "version": version}))
}

#[allow(dead_code)]
fn _bail_guard() -> Result<()> {
    bail!("unreachable")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silent_dedup_tags_and_attrs() {
        let tags = parse_tags_dedup(&[
            "老婆,杭州，2025".into(),
            "杭州".into(),
            "LAOPO".into(),
            "laopo".into(),
        ]);
        assert_eq!(tags, vec!["老婆", "杭州", "2025", "LAOPO"]);

        let attrs = parse_attrs_dedup(&[
            "location=杭州".into(),
            "LOCATION = 杭州 ".into(),
            "people=老婆".into(),
            "people=老婆".into(),
            "camera=iPhone 16".into(),
        ])
        .unwrap();
        assert_eq!(attrs.len(), 3);
    }

    #[test]
    fn parses_dates_and_ranges() {
        let s = parse_timestamp("2025-01-01", false).unwrap();
        let e = parse_timestamp("2025-12-31", true).unwrap();
        assert!(e > s);
        assert_eq!(
            parse_timestamp("2025-01-01", false).unwrap(),
            parse_timestamp("2025", false).unwrap()
        );
        assert_eq!(parse_timestamp("1700000000", false).unwrap(), 1_700_000_000);
        assert!(parse_timestamp("2025-10-03 14:22:10", false).is_ok());
    }

    #[test]
    fn open_relation_kinds() {
        assert_eq!(normalize_relation_kind("depicts").unwrap(), "depicts");
        assert_eq!(normalize_relation_kind("Located At").unwrap(), "located_at");
        assert_eq!(normalize_relation_kind("属于").unwrap(), "属于");
        assert!(normalize_relation_kind("   ").is_err());
    }
}
