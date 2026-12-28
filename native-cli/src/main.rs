mod args;
mod daemon;
mod extract;
mod files;
mod flywheel;
mod indexer;
mod knowledge;
mod mcp;
mod model;
mod retrieval;
mod vault;

use anyhow::{Result, bail, ensure};
use args::{AttrCommand, Cli, Command, Fields, PresetMeta, TagCommand};
use clap::Parser;
use daemon::Compute;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params, types::ValueRef};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

fn rows(db: &Connection, sql: &str, p: impl rusqlite::Params) -> Result<Value> {
    let mut st = db.prepare(sql)?;
    let list = st
        .query_map(p, |r| {
            let mut obj = serde_json::Map::new();
            for (i, key) in r.as_ref().column_names().iter().enumerate() {
                let v = match r.get_ref(i)? {
                    ValueRef::Null => Value::Null,
                    ValueRef::Integer(n) => json!(n),
                    ValueRef::Real(n) => json!(n),
                    ValueRef::Text(_) => json!(r.get::<_, String>(i)?),
                    ValueRef::Blob(_) => Value::Null,
                };
                obj.insert(key.to_string(), v);
            }
            Ok(Value::Object(obj))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Value::Array(list))
}

fn one(db: &Connection, sql: &str, p: impl rusqlite::Params) -> Result<Value> {
    rows(db, sql, p)?
        .as_array_mut()
        .unwrap()
        .pop()
        .ok_or_else(|| anyhow::anyhow!("not_found"))
}

pub fn library_path(dir: Option<PathBuf>) -> Result<PathBuf> {
    Ok(match dir {
        Some(dir) => dir,
        None => std::env::home_dir()
            .ok_or_else(|| anyhow::anyhow!("no_home"))?
            .join(".mnemo-core"),
    })
}

pub fn open_db(root: &Path) -> Result<Connection> {
    std::fs::create_dir_all(root)?;
    let mut db = Connection::open(root.join("ordinary.sqlite3"))?;
    db.busy_timeout(std::time::Duration::from_secs(15))?;
    db.pragma_update(None, "foreign_keys", true)?;
    let _ = db.pragma_update_and_check(None, "journal_mode", "WAL", |_| Ok(()));
    db.pragma_update(None, "synchronous", "NORMAL")?;
    db.pragma_update(None, "temp_store", "MEMORY")?;
    migrate_db(&mut db)?;
    Ok(db)
}

fn migrate_db(db: &mut Connection) -> Result<()> {
    let version: i64 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version == 4 {
        return Ok(());
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let v: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if v == 0 {
        tx.execute_batch(include_str!("schema.sql"))?;
    }
    if v < 2 {
        tx.execute_batch(include_str!("migration2.sql"))?;
    }
    if v < 3 {
        tx.execute_batch(include_str!("migration3.sql"))?;
    }
    if v < 4 {
        tx.execute_batch(include_str!("migration4.sql"))?;
        knowledge::backfill_v4_tags(&tx)?;
    }
    if v > 4 {
        bail!("unsupported_schema");
    }
    tx.commit()?;
    Ok(())
}

fn validate_boundary(c: &Cli) -> Result<()> {
    let s = &c.scope;
    ensure!(c.sensitivity == "ordinary", "sensitive_unsupported");
    ensure!(
        s == "global"
            || ["project:", "session:"]
                .iter()
                .any(|prefix| s.strip_prefix(prefix).is_some_and(|x| !x.trim().is_empty())),
        "invalid_scope"
    );
    Ok(())
}

fn execute_read(session: &Compute, db: &Connection, root: &Path, c: &Cli) -> Result<Value> {
    use Command::*;
    let s = &c.scope;
    match &c.cmd {
        Search {
            query,
            mode,
            limit,
            offset,
            include_global,
            tag,
            attr,
            claim_type,
            after,
            before,
            related_limit,
        } => retrieval::search(
            session,
            db,
            root,
            &retrieval::SearchOptions {
                scope: s,
                query: query.as_deref(),
                mode,
                limit: *limit,
                offset: *offset,
                include_global: *include_global,
                tags: tag,
                attrs: attr,
                claim_type: claim_type.as_deref(),
                after: after.as_deref(),
                before: before.as_deref(),
                related_limit: *related_limit,
            },
        ),
        Get { id, version } => knowledge::get(db, s, *id, *version),
        History { id } => rows(
            db,
            "SELECT version,title,revision.created FROM revision JOIN item USING(id)
             WHERE scope=? AND id=? ORDER BY version DESC",
            params![s, id],
        ),
        List {
            archived,
            limit,
            offset,
            include_global,
            tag,
            attr,
            claim_type,
            after,
            before,
        } => {
            let mut scopes: Vec<&str> = vec![s];
            if *include_global && s != "global" {
                scopes.push("global");
            }
            let parsed_tags = knowledge::parse_tags_dedup(tag);
            let parsed_attrs = knowledge::parse_attrs_dedup(attr)?;
            let after_ts = after
                .as_deref()
                .map(|x| knowledge::parse_timestamp(x, false))
                .transpose()?;
            let before_ts = before
                .as_deref()
                .map(|x| knowledge::parse_timestamp(x, true))
                .transpose()?;
            let has_filters = !parsed_tags.is_empty()
                || !parsed_attrs.is_empty()
                || claim_type.is_some()
                || after_ts.is_some()
                || before_ts.is_some();

            let lim = if *limit == 0 { -1 } else { *limit as i64 };
            let scope_json = serde_json::to_string(&scopes)?;
            if !has_filters {
                rows(
                    db,
                    "SELECT c.id, c.scope, c.title, c.summary, c.kind, c.tags, c.version, c.state, i.occurred_at
                     FROM current_item c JOIN item i ON i.id=c.id
                     WHERE c.scope IN (SELECT value FROM json_each(?1))
                       AND (?2 OR c.state='active')
                     ORDER BY c.id DESC LIMIT ?3 OFFSET ?4",
                    params![scope_json, archived, lim, *offset as i64],
                )
            } else {
                let allow = retrieval::filter_matching_ids(
                    db,
                    &scopes,
                    &retrieval::ItemFilter {
                        include_archived: *archived,
                        tags: &parsed_tags,
                        attrs: &parsed_attrs,
                        claim_type: claim_type.as_deref(),
                        after_ts,
                        before_ts,
                    },
                )?;
                let ids_json = serde_json::to_string(&allow.into_iter().collect::<Vec<_>>())?;
                rows(
                    db,
                    "SELECT c.id, c.scope, c.title, c.summary, c.kind, c.tags, c.version, c.state, i.occurred_at
                     FROM current_item c JOIN item i ON i.id=c.id
                     WHERE c.id IN (SELECT value FROM json_each(?1))
                     ORDER BY coalesce(i.occurred_at, i.created) DESC, c.id DESC
                     LIMIT ?2 OFFSET ?3",
                    params![ids_json, lim, *offset as i64],
                )
            }
        }
        Tags {
            prefix,
            limit,
            offset,
        } => knowledge::list_tags(db, s, prefix.as_deref(), *limit, *offset),
        Attrs { id } => knowledge::get_attrs_detail(db, s, *id),
        Review => rows(
            db,
            "SELECT a,b,e.kind AS reason FROM edge e
             JOIN item x ON e.a=x.id JOIN item y ON e.b=y.id
             WHERE x.scope=?1 AND y.scope=?1 AND x.state='active' AND y.state='active'
               AND e.kind IN ('contradicts','duplicate_candidate')
             UNION SELECT c.id,NULL,f.rating FROM current_item c JOIN feedback f USING(id,version)
             WHERE c.scope=?1 AND c.state='active' AND f.rating!='helpful'
             ORDER BY 1,2,3",
            [s],
        ),
        File { id } => files::get(db, root, s, *id),
        Files { query, limit } => {
            let lim = if *limit == 0 { -1 } else { *limit as i64 };
            rows(
                db,
                "SELECT r.id, r.name, r.size, r.path IS NOT NULL AS external,
                        rx.media_type, rx.extractor
                 FROM resource r
                 LEFT JOIN resource_extract rx ON rx.resource_id=r.id
                 WHERE r.scope=? AND instr(lower(r.name),lower(?))>0
                 ORDER BY r.id LIMIT ?",
                params![s, query.as_deref().unwrap_or(""), lim],
            )
        }
        Related {
            id,
            kind,
            origin,
            limit,
            offset,
        } => {
            let norm_kind = kind
                .as_deref()
                .map(knowledge::normalize_relation_kind)
                .transpose()?;
            let lim = if *limit == 0 { -1 } else { *limit as i64 };
            rows(
                db,
                "SELECT e.a, e.b, e.kind, e.origin, e.weight, e.note,
                        CASE WHEN e.a=?2 THEN e.b ELSE e.a END AS peer_id,
                        p.title AS peer_title, p.state AS peer_state
                 FROM edge e
                 JOIN item x ON x.id=e.a
                 JOIN item y ON y.id=e.b
                 JOIN current_item p ON p.id=CASE WHEN e.a=?2 THEN e.b ELSE e.a END
                 WHERE x.scope=?1 AND y.scope=?1 AND (e.a=?2 OR e.b=?2)
                   AND (?3 IS NULL OR e.kind=?3)
                   AND (?4 IS NULL OR e.origin=?4)
                 ORDER BY CASE e.origin WHEN 'manual' THEN 0 WHEN 'body' THEN 1 ELSE 2 END,
                          e.weight DESC, e.a, e.b, e.kind
                 LIMIT ?5 OFFSET ?6",
                params![s, id, norm_kind, origin, lim, *offset as i64],
            )
        }
        Events { limit } => {
            let lim = if *limit == 0 { -1 } else { *limit as i64 };
            rows(
                db,
                "SELECT event.id,ts,name AS actor,op,target,peer,outcome
                 FROM event JOIN actor ON actor.id=event.actor
                 WHERE scope=? ORDER BY event.id DESC LIMIT ?",
                params![s, lim],
            )
        }
        Model(action) => model::run(root, action, session),
        _ => unreachable!("non-read command routed to execute_read"),
    }
}

struct IngestOpts<'a> {
    target: &'a Path,
    reference: bool,
    title_override: Option<&'a str>,
    summary_override: Option<&'a str>,
    tags_override: Option<&'a str>,
    recursive: bool,
    meta: &'a PresetMeta,
}

fn auto_attrs_from_extract(meta: &Value) -> (Vec<(String, String)>, Option<i64>) {
    let mut pairs = Vec::new();
    let mut occurred_ts = None;
    if let Some(obj) = meta.as_object() {
        for key in [
            "taken_at",
            "gps_lat",
            "gps_lon",
            "face_count",
            "duration_secs",
        ] {
            if let Some(val) = obj.get(key).and_then(|v| v.as_str())
                && !val.trim().is_empty()
            {
                let v = val.trim().to_owned();
                if key == "taken_at"
                    && let Ok(ts) = knowledge::parse_timestamp(&v, false)
                {
                    occurred_ts = Some(ts);
                }
                pairs.push((key.to_owned(), v));
            }
        }
    }
    (pairs, occurred_ts)
}

fn execute_ingest(
    session: &Compute,
    db: &mut Connection,
    root: &Path,
    c: &Cli,
    opts: &IngestOpts<'_>,
) -> Result<(Value, Vec<i64>)> {
    let IngestOpts {
        target,
        reference,
        title_override,
        summary_override,
        tags_override,
        recursive,
        meta,
    } = *opts;
    let paths = files::collect_ingest_paths(root, target, recursive)?;
    ensure!(!paths.is_empty(), "not_found");
    let single = paths.len() == 1;
    let base_dir = if target.is_dir() {
        target.canonicalize().ok()
    } else {
        None
    };

    let mut ingested = 0usize;
    let mut updated = 0usize;
    let mut unchanged = 0usize;
    let mut items_out = Vec::new();
    let mut touched_ids = Vec::new();

    for p in paths {
        let import = files::prepare_with_dedup(db, root, &p, reference)?;
        let (file_name, src_path, media_type, extracted_text, extract_meta) =
            files::import_meta(&import);
        let (auto_attrs, auto_occurred_ts) = auto_attrs_from_extract(&extract_meta);
        let default_title = if single {
            title_override
                .map(str::to_owned)
                .unwrap_or_else(|| file_name.clone())
        } else if let Some(ref base) = base_dir
            && let Ok(rel) = p.strip_prefix(base)
        {
            rel.display().to_string()
        } else {
            file_name.clone()
        };

        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let added = files::add_or_reuse(&tx, root, &c.scope, import)?;
        let res_id = added["id"].as_i64().unwrap();

        let existing: Option<(i64, i64, String)> = tx
            .query_row(
                "SELECT id, version, title FROM current_item WHERE scope=? AND source=? ORDER BY id DESC LIMIT 1",
                params![c.scope, src_path],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;

        let (item_id, ver, status) = if let Some((id, ver, cur_title)) = existing {
            let fields = Fields {
                literal_body: true,
                title: Some(if single {
                    title_override.map(str::to_owned).unwrap_or(cur_title)
                } else {
                    cur_title
                }),
                summary: summary_override
                    .map(str::to_owned)
                    .or_else(|| Some(format!("Ingested {media_type}"))),
                body: Some(extracted_text),
                tags: tags_override.map(str::to_owned),
                claim_type: Some("fact".into()),
                source: Some(src_path.clone()),
                attach: vec![res_id],
                clear_files: false,
                meta: meta.clone(),
            };
            let res = knowledge::save(session, &tx, &c.scope, &c.actor, Some((id, ver)), &fields)?;
            if !auto_attrs.is_empty() {
                let _ = knowledge::insert_attrs_silent(&tx, id, &auto_attrs, "auto", &c.actor)?;
            }
            if meta.occurred_at.is_none()
                && let Some(ts) = auto_occurred_ts
            {
                let _ = tx.execute(
                    "UPDATE item SET occurred_at=coalesce(occurred_at, ?) WHERE id=?",
                    params![ts, id],
                );
            }
            if res["changed"] == false {
                unchanged += 1;
                (id, ver, "unchanged")
            } else {
                updated += 1;
                touched_ids.push(id);
                (id, res["version"].as_i64().unwrap_or(ver + 1), "updated")
            }
        } else {
            let mut candidate_title = default_title;
            let exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM current_item WHERE scope=? AND title=?)",
                params![c.scope, candidate_title],
                |r| r.get(0),
            )?;
            if exists {
                candidate_title = format!("{candidate_title} ({res_id})");
            }
            let fields = Fields {
                literal_body: true,
                title: Some(candidate_title),
                summary: summary_override
                    .map(str::to_owned)
                    .or_else(|| Some(format!("Ingested {media_type}"))),
                body: Some(extracted_text),
                tags: tags_override.map(str::to_owned),
                claim_type: Some("fact".into()),
                source: Some(src_path.clone()),
                attach: vec![res_id],
                clear_files: false,
                meta: meta.clone(),
            };
            let res = knowledge::save(session, &tx, &c.scope, &c.actor, None, &fields)?;
            let id = res["id"].as_i64().unwrap();
            if !auto_attrs.is_empty() {
                let added_auto =
                    knowledge::insert_attrs_silent(&tx, id, &auto_attrs, "auto", &c.actor)?;
                if added_auto > 0 {
                    knowledge::index(session, &tx, id)?;
                }
            }
            if meta.occurred_at.is_none()
                && let Some(ts) = auto_occurred_ts
            {
                let _ = tx.execute(
                    "UPDATE item SET occurred_at=coalesce(occurred_at, ?) WHERE id=?",
                    params![ts, id],
                );
            }
            ingested += 1;
            touched_ids.push(id);
            (id, res["version"].as_i64().unwrap_or(1), "ingested")
        };
        tx.commit()?;
        items_out.push(json!({
            "id": item_id,
            "version": ver,
            "resource_id": res_id,
            "name": file_name,
            "media_type": media_type,
            "extracted_chars": added["extracted_chars"],
            "status": status,
        }));
    }

    Ok((
        json!({
            "ingested": ingested,
            "updated": updated,
            "unchanged": unchanged,
            "items": items_out,
        }),
        touched_ids,
    ))
}

fn record_event(
    db: &Connection,
    scope: &str,
    actor: &str,
    op: &str,
    target: Option<i64>,
    peer: Option<i64>,
    outcome: &str,
) {
    if let Ok(tx) = db.unchecked_transaction() {
        let _ = tx.execute("INSERT OR IGNORE INTO actor(name) VALUES(?)", [actor]);
        let _ = tx.execute(
            "INSERT INTO event(scope,actor,op,target,peer,outcome)
             SELECT ?,id,?,?,?,? FROM actor WHERE name=?",
            params![scope, op, target, peer, outcome, actor],
        );
        let _ = tx.commit();
    }
}

fn execute_write(
    session: &Compute,
    db: &Connection,
    root: &Path,
    c: &Cli,
    import: Option<files::Import>,
) -> Result<Value> {
    use Command::*;
    let s = &c.scope;
    match &c.cmd {
        Create(f) => knowledge::save(session, db, s, &c.actor, None, f),
        Update {
            id,
            expected_version,
            fields,
        } => knowledge::save(
            session,
            db,
            s,
            &c.actor,
            Some((*id, *expected_version)),
            fields,
        ),
        Tag(TagCommand::Add { id, tags, origin }) => {
            knowledge::tag_add(session, db, s, &c.actor, *id, tags, origin)
        }
        Tag(TagCommand::Remove { id, tags }) => knowledge::tag_remove(session, db, s, *id, tags),
        Tag(TagCommand::Rename { old_tag, new_tag }) => {
            knowledge::tag_rename(session, db, s, old_tag, new_tag)
        }
        Attr(AttrCommand::Add { id, pairs, origin }) => {
            knowledge::attr_add(session, db, s, &c.actor, *id, pairs, origin)
        }
        Attr(AttrCommand::Set {
            id,
            key,
            values,
            origin,
        }) => knowledge::attr_set(session, db, (s, &c.actor), *id, key, values, origin),
        Attr(AttrCommand::Remove { id, key, value }) => {
            knowledge::attr_remove(session, db, s, *id, key, value.as_deref())
        }
        Comment { id, body, version } => {
            knowledge::add_comment(session, db, s, &c.actor, *id, *version, body)
        }
        Feedback {
            id,
            expected_version,
            rating,
            comment,
        } => knowledge::save_feedback(
            session,
            db,
            (s, &c.actor),
            *id,
            *expected_version,
            rating,
            comment.as_deref(),
        ),
        FeedbackBatch { spec, comment } => {
            let pairs = flywheel::parse_feedback_batch(spec)?;
            let mut results = Vec::new();
            for (id, ver, rating) in pairs {
                let r = knowledge::save_feedback(
                    session,
                    db,
                    (s, &c.actor),
                    id,
                    ver,
                    &rating,
                    comment.as_deref(),
                )?;
                results.push(r);
            }
            Ok(json!({"rated": results.len(), "items": results}))
        }
        Archive { id } => {
            ensure!(
                db.execute(
                    "UPDATE item SET state='archived' WHERE id=? AND scope=?",
                    params![id, s]
                )? == 1,
                "not_found"
            );
            db.execute("DELETE FROM search_index WHERE rowid=?", [id])?;
            Ok(json!({"id": id, "state": "archived"}))
        }
        Unarchive { id } => {
            ensure!(
                db.execute(
                    "UPDATE item SET state='active' WHERE id=? AND scope=?",
                    params![id, s]
                )? == 1,
                "not_found"
            );
            knowledge::index(session, db, *id)?;
            Ok(json!({"id": id, "state": "active"}))
        }
        Delete {
            id,
            expected_version,
        } => {
            knowledge::check(db, s, *id, *expected_version)?;
            db.execute("DELETE FROM search_index WHERE rowid=?", [id])?;
            db.execute("DELETE FROM item WHERE id=?", [id])?;
            Ok(json!({"id": id, "deleted": true}))
        }
        AddFile { .. } => files::add(db, root, s, import.expect("prepared file")),
        RenameFile { id, name } => files::rename(session, db, s, *id, name),
        RemoveFile { id } => files::remove(db, s, *id),
        Link(l) => {
            let k = knowledge::normalize_relation_kind(&l.kind)?;
            ensure!(l.from != l.to, "self_link");
            ensure!(l.weight.is_finite() && l.weight >= 0.0, "invalid_input");
            let n: i64 = db.query_row(
                "SELECT count(*) FROM item WHERE scope=? AND id IN (?,?)",
                params![s, l.from, l.to],
                |r| r.get(0),
            )?;
            ensure!(n == 2, "not_found");
            let (a, b) = if matches!(
                k.as_str(),
                "related" | "contradicts" | "duplicate_candidate"
            ) && l.from > l.to
            {
                (l.to, l.from)
            } else {
                (l.from, l.to)
            };
            // Explicit manual link clears any prior auto-edge dismissal for this pair.
            db.execute(
                "DELETE FROM edge_dismissed WHERE a=? AND b=?",
                params![l.from.min(l.to), l.from.max(l.to)],
            )?;
            if matches!(k.as_str(), "related" | "contradicts") {
                db.execute(
                    "DELETE FROM edge WHERE a=? AND b=? AND origin='semantic'",
                    params![a, b],
                )?;
            }
            let existing: Option<(f64, String)> = db
                .query_row(
                    "SELECT weight, note FROM edge WHERE a=? AND b=? AND kind=? AND origin='manual'",
                    params![a, b, k],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let note = l.note.trim();
            let changed = match existing {
                Some((w, n)) if (w - l.weight).abs() < 1e-9 && n == note => false,
                Some(_) => {
                    db.execute(
                        "UPDATE edge SET weight=?, note=? WHERE a=? AND b=? AND kind=? AND origin='manual'",
                        params![l.weight, note, a, b, k],
                    )?;
                    true
                }
                None => {
                    db.execute(
                        "INSERT INTO edge(a,b,kind,origin,weight,note) VALUES(?,?,?,'manual',?,?)",
                        params![a, b, k, l.weight, note],
                    )?;
                    true
                }
            };
            Ok(json!({"changed": changed, "a": a, "b": b, "kind": k, "weight": l.weight}))
        }
        Unlink(u) => {
            ensure!(u.from != u.to, "self_link");
            let n: i64 = db.query_row(
                "SELECT count(*) FROM item WHERE scope=? AND id IN (?,?)",
                params![s, u.from, u.to],
                |r| r.get(0),
            )?;
            ensure!(n == 2, "not_found");
            let lo = u.from.min(u.to);
            let hi = u.from.max(u.to);
            let norm_kind = u
                .kind
                .as_deref()
                .map(knowledge::normalize_relation_kind)
                .transpose()?;
            let mut removed = 0usize;
            let mut dismissed = false;

            match u.origin.as_str() {
                "manual" => {
                    let k = norm_kind.unwrap_or_else(|| "related".into());
                    let (a, b) = if matches!(k.as_str(), "related" | "contradicts") {
                        (lo, hi)
                    } else {
                        (u.from, u.to)
                    };
                    removed += db.execute(
                        "DELETE FROM edge WHERE a=? AND b=? AND kind=? AND origin='manual'",
                        params![a, b, k],
                    )?;
                }
                "semantic" => {
                    if let Some(ref k) = norm_kind {
                        removed += db.execute(
                            "DELETE FROM edge WHERE a=? AND b=? AND kind=? AND origin='semantic'",
                            params![lo, hi, k],
                        )?;
                    } else {
                        removed += db.execute(
                            "DELETE FROM edge WHERE a=? AND b=? AND origin='semantic'",
                            params![lo, hi],
                        )?;
                    }
                    // Blacklist pair so background re-indexing will never auto-relink it.
                    db.execute(
                        "INSERT OR IGNORE INTO edge_dismissed(a,b) VALUES(?,?)",
                        params![lo, hi],
                    )?;
                    dismissed = true;
                }
                "all" => {
                    if let Some(ref k) = norm_kind {
                        removed += db.execute(
                            "DELETE FROM edge WHERE ((a=?1 AND b=?2) OR (a=?2 AND b=?1)) AND kind=?3",
                            params![u.from, u.to, k],
                        )?;
                    } else {
                        removed += db.execute(
                            "DELETE FROM edge WHERE (a=?1 AND b=?2) OR (a=?2 AND b=?1)",
                            params![u.from, u.to],
                        )?;
                    }
                    db.execute(
                        "INSERT OR IGNORE INTO edge_dismissed(a,b) VALUES(?,?)",
                        params![lo, hi],
                    )?;
                    dismissed = true;
                }
                _ => bail!("invalid_input"),
            }
            Ok(json!({
                "changed": removed > 0 || dismissed,
                "removed": removed,
                "dismissed": dismissed
            }))
        }
        _ => unreachable!("handled before execute_write"),
    }
}

pub fn run(mut c: Cli, session: &Compute) -> Result<Value> {
    match &c.cmd {
        Command::Daemon(action) => return daemon::handle_command(action),
        Command::Skill => return Ok(json!({"skill": flywheel::skill_instructions()})),
        Command::McpConfig { bin } => {
            let cmd = bin.clone().unwrap_or_else(|| "mnemo".into());
            return Ok(json!({
                "mcpServers": {
                    "mnemo": {
                        "command": cmd,
                        "args": ["mcp"]
                    }
                }
            }));
        }
        _ => {}
    }

    let root = library_path(c.data_dir.clone())?;
    std::fs::create_dir_all(&root)?;
    let root = root.canonicalize()?;
    let mut db = open_db(&root)?;
    let (op, target, peer) = c.cmd.audit();

    if let Err(e) = validate_boundary(&c) {
        record_event(&db, &c.scope, &c.actor, op, target, peer, error_code(&e));
        return Err(e);
    }

    if let Command::Create(f) | Command::Update { fields: f, .. } = &mut c.cmd
        && !f.literal_body
        && f.body.as_deref() == Some("-")
    {
        f.body = Some(std::io::read_to_string(std::io::stdin().lock())?);
    }

    match &c.cmd {
        Command::Model(args::ModelCommand::Download) => {
            let res = model::download(&root);
            let outcome = match &res {
                Ok(_) => "ok",
                Err(e) => error_code(e),
            };
            record_event(&db, &c.scope, &c.actor, op, target, peer, outcome);
            return res;
        }
        Command::Model(args::ModelCommand::Index) => {
            let res = model::check(&root)
                .and_then(|_| indexer::index_scope(&mut db, &c.scope, None, &root, session));
            let outcome = match &res {
                Ok(_) => "ok",
                Err(e) => error_code(e),
            };
            record_event(&db, &c.scope, &c.actor, op, target, peer, outcome);
            return res;
        }
        Command::Vault(action) => {
            let res = vault::run(&db, &c.scope, action);
            let outcome = match &res {
                Ok(_) => "ok",
                Err(e) => error_code(e),
            };
            record_event(&db, &c.scope, &c.actor, op, target, peer, outcome);
            return res;
        }
        Command::Ingest {
            path,
            reference,
            title,
            summary,
            tags,
            recursive,
            meta,
        } => {
            let res = execute_ingest(
                session,
                &mut db,
                &root,
                &c,
                &IngestOpts {
                    target: path,
                    reference: *reference,
                    title_override: title.as_deref(),
                    summary_override: summary.as_deref(),
                    tags_override: tags.as_deref(),
                    recursive: *recursive,
                    meta,
                },
            );
            let outcome = match &res {
                Ok(_) => "ok",
                Err(e) => error_code(e),
            };
            record_event(&db, &c.scope, &c.actor, op, target, peer, outcome);
            let (val, touched) = res?;
            if !touched.is_empty() && model::is_present(&root) {
                if c.sync_index || c.no_daemon {
                    let _ = indexer::index_scope(&mut db, &c.scope, Some(&touched), &root, session);
                } else {
                    session.enqueue_index(&root, &c.scope, Some(touched));
                }
            }
            return Ok(val);
        }
        _ => {}
    }

    if c.cmd.is_read_only() {
        let result = execute_read(session, &db, &root, &c);
        let outcome = match &result {
            Ok(_) => "ok",
            Err(e) => error_code(e),
        };
        record_event(&db, &c.scope, &c.actor, op, target, peer, outcome);
        return result;
    }

    let prepared_import = match &c.cmd {
        Command::AddFile { path, reference } => {
            match files::prepare_with_dedup(&db, &root, path, *reference) {
                Ok(imp) => Some(imp),
                Err(e) => {
                    record_event(&db, &c.scope, &c.actor, op, target, peer, error_code(&e));
                    return Err(e);
                }
            }
        }
        _ => None,
    };

    let mut tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut save = tx.savepoint()?;
    let result = execute_write(session, &save, &root, &c, prepared_import);
    if result.is_ok() {
        save.commit()?;
    } else {
        save.rollback()?;
        save.commit()?;
    }
    let target = target.or_else(|| result.as_ref().ok()?.get("id")?.as_i64());
    let outcome = match &result {
        Ok(_) => "ok",
        Err(e) => error_code(e),
    };
    tx.execute("INSERT OR IGNORE INTO actor(name) VALUES(?)", [&c.actor])?;
    tx.execute(
        "INSERT INTO event(scope,actor,op,target,peer,outcome)
         SELECT ?,id,?,?,?,? FROM actor WHERE name=?",
        params![c.scope, op, target, peer, outcome, c.actor],
    )?;
    tx.commit()?;

    if let (Ok(value), Some(id)) = (&result, target)
        && matches!(
            c.cmd,
            Command::Create(_) | Command::Update { .. } | Command::Unarchive { .. }
        )
        && value["changed"] != false
        && model::is_present(&root)
    {
        if c.sync_index || c.no_daemon {
            if indexer::index_scope(&mut db, &c.scope, Some(&[id]), &root, session).is_err() {
                eprintln!("index_pending");
            }
        } else {
            session.enqueue_index(&root, &c.scope, Some(vec![id]));
        }
    }

    if result.is_ok()
        && matches!(c.cmd, Command::RemoveFile { .. } | Command::AddFile { .. })
        && files::cleanup(&mut db, &root).is_err()
    {
        eprintln!("cleanup_pending");
    }
    result
}

pub fn error_code(e: &anyhow::Error) -> &'static str {
    if let Some(code) = e.downcast_ref::<&'static str>() {
        return code;
    }
    let msg = e.to_string();
    match msg.as_str() {
        "daemon_stopped" => return "daemon_stopped",
        "daemon_not_running" => return "daemon_not_running",
        "daemon_failed" => return "daemon_failed",
        "daemon_start_failed" => return "daemon_start_failed",
        "daemon_closed" => return "daemon_closed",
        "model_unavailable" => return "model_unavailable",
        "model_invalid" => return "model_invalid",
        "input_too_long" => return "input_too_long",
        "empty_input" => return "empty_input",
        "inference_failed" => return "inference_failed",
        "tokenizer_failed" => return "tokenizer_failed",
        "invalid_attr" => return "invalid_attr",
        "invalid_relation" => return "invalid_relation",
        "invalid_time" => return "invalid_time",
        _ => {}
    }
    if let Some(err) = e.downcast_ref::<rusqlite::Error>() {
        use rusqlite::ErrorCode::*;
        return match err.sqlite_error_code() {
            Some(DatabaseBusy | DatabaseLocked) => "busy",
            Some(DiskFull) => "disk_full",
            _ => "storage_error",
        };
    }
    if e.is::<std::io::Error>() {
        return "io_error";
    }
    "invalid_input"
}

fn main() {
    let cli = Cli::parse();
    if matches!(cli.cmd, Command::Skill) {
        print!("{}", flywheel::skill_instructions());
        return;
    }
    if let Command::Mcp { offline } = cli.cmd {
        if mcp::serve(cli, offline).is_err() {
            eprintln!("mcp_failed");
            std::process::exit(1);
        }
        return;
    }
    let no_daemon = cli.no_daemon;
    let result = run(cli, &Compute::new(no_daemon));
    match result {
        Ok(v) => println!("{v}"),
        Err(e) => {
            println!("{}", json!({"error": {"code": error_code(&e)}}));
            std::process::exit(1);
        }
    }
}
