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
use args::{Cli, Command, Fields};
use clap::{Parser, ValueEnum};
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
    if version == 3 {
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
    if v > 3 {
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
            claim_type,
        } => retrieval::search(
            session,
            db,
            root,
            &retrieval::SearchOptions {
                scope: s,
                query,
                mode,
                limit: *limit,
                offset: *offset,
                include_global: *include_global,
                tag: tag.as_deref(),
                claim_type: claim_type.as_deref(),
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
        } => {
            let lim = if *limit == 0 { -1 } else { *limit as i64 };
            rows(
                db,
                "SELECT id,title,summary,kind,tags,version,state FROM current_item
                 WHERE scope=? AND (? OR state='active')
                 ORDER BY id DESC LIMIT ? OFFSET ?",
                params![s, archived, lim, *offset as i64],
            )
        }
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
        Related { id } => rows(
            db,
            "SELECT a,b,kind,origin FROM edge
             JOIN item x ON x.id=a JOIN item y ON y.id=b
             WHERE x.scope=?1 AND y.scope=?1 AND (a=?2 OR b=?2)
             ORDER BY a,b,kind",
            params![s, id],
        ),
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
        let (file_name, src_path, media_type, extracted_text) = files::import_meta(&import);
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

        // Check if this canonical source path already maps to an existing item in this scope.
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
            };
            let res = knowledge::save(session, &tx, &c.scope, Some((id, ver)), &fields)?;
            if res["changed"] == false {
                unchanged += 1;
                (id, ver, "unchanged")
            } else {
                updated += 1;
                touched_ids.push(id);
                (id, res["version"].as_i64().unwrap_or(ver + 1), "updated")
            }
        } else {
            // Avoid duplicate title collisions across distinct paths.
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
            };
            let res = knowledge::save(session, &tx, &c.scope, None, &fields)?;
            let id = res["id"].as_i64().unwrap();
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
        Create(f) => knowledge::save(session, db, s, None, f),
        Update {
            id,
            expected_version,
            fields,
        } => knowledge::save(session, db, s, Some((*id, *expected_version)), fields),
        Comment { id, body, version } => {
            knowledge::add_comment(db, s, &c.actor, *id, *version, body)
        }
        Feedback {
            id,
            expected_version,
            rating,
            comment,
        } => knowledge::save_feedback(
            db,
            s,
            &c.actor,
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
                    db,
                    s,
                    &c.actor,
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
        Link(l) | Unlink(l) => {
            let kind = l.kind.to_possible_value().unwrap();
            let k = kind.get_name();
            ensure!(l.from != l.to, "self_link");
            let n: i64 = db.query_row(
                "SELECT count(*) FROM item WHERE scope=? AND id IN (?,?)",
                params![s, l.from, l.to],
                |r| r.get(0),
            )?;
            ensure!(n == 2, "not_found");
            let (a, b) = if matches!(k, "related" | "contradicts") && l.from > l.to {
                (l.to, l.from)
            } else {
                (l.from, l.to)
            };
            let sql = if matches!(c.cmd, Link(_)) {
                if matches!(k, "related" | "contradicts") {
                    db.execute(
                        "DELETE FROM edge WHERE a=? AND b=? AND origin='semantic'",
                        params![a, b],
                    )?;
                }
                "INSERT OR IGNORE INTO edge VALUES(?,?,?,'manual')"
            } else {
                "DELETE FROM edge WHERE a=? AND b=? AND kind=? AND origin='manual'"
            };
            Ok(json!({"changed": db.execute(sql, params![a, b, k])? == 1}))
        }
        _ => unreachable!("handled before execute_write"),
    }
}

pub fn run(mut c: Cli, session: &Compute) -> Result<Value> {
    // Pure utility commands don't touch a knowledge DB.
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

    // Read stdin body before taking any write transaction.
    if let Command::Create(f) | Command::Update { fields: f, .. } = &mut c.cmd
        && !f.literal_body
        && f.body.as_deref() == Some("-")
    {
        f.body = Some(std::io::read_to_string(std::io::stdin().lock())?);
    }

    // Special paths that handle their own external I/O or multi-file commits.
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

    // Read-only fast path: zero exclusive write lock held during search/get/list!
    if c.cmd.is_read_only() {
        let result = execute_read(session, &db, &root, &c);
        let outcome = match &result {
            Ok(_) => "ok",
            Err(e) => error_code(e),
        };
        record_event(&db, &c.scope, &c.actor, op, target, peer, outcome);
        return result;
    }

    // Prepare file import (streaming hash + content extraction/OCR) outside writer lock.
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

    // Post-commit non-blocking vector indexing & parallel edge discovery.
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
