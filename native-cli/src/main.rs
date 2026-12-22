mod args;
mod compute;
mod files;
mod knowledge;
mod mcp;
mod model;
mod retrieval;
mod vault;
use anyhow::{Result, bail, ensure};
use args::{Cli, Command};
use clap::{Parser, ValueEnum};
use compute::Compute;
use rusqlite::{Connection, TransactionBehavior, params, types::ValueRef};
use serde_json::{Value, json};
use std::path::Path;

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
enum Prepared {
    Database(Option<files::Import>),
    Complete(Value),
}

// Keep file reads, model verification and inference outside SQLite's writer lock.
fn prepare(session: &Compute, db: &mut Connection, root: &Path, c: &mut Cli) -> Result<Prepared> {
    let s = &c.scope;
    ensure!(c.sensitivity == "ordinary", "sensitive_unsupported");
    ensure!(
        s == "global"
            || ["project:", "session:"]
                .iter()
                .any(|prefix| s.strip_prefix(prefix).is_some_and(|x| !x.trim().is_empty())),
        "invalid_scope"
    );
    match &mut c.cmd {
        Command::Create(f) | Command::Update { fields: f, .. }
            if !f.literal_body && f.body.as_deref() == Some("-") =>
        {
            f.body = Some(std::io::read_to_string(std::io::stdin().lock())?);
        }
        Command::AddFile { path, reference } => {
            return Ok(Prepared::Database(Some(files::prepare(
                root, path, *reference,
            )?)));
        }
        Command::Search { query, mode } => {
            return retrieval::search(session, db, root, s, query, mode).map(Prepared::Complete);
        }
        Command::Model(args::ModelCommand::Index) => {
            model::check(root)?;
            return retrieval::refresh(db, s, None, root, session).map(Prepared::Complete);
        }
        Command::Model(args::ModelCommand::Download) => {
            return model::download(root).map(Prepared::Complete);
        }
        Command::Vault(action) => return vault::run(db, s, action).map(Prepared::Complete),
        Command::Model(action) => return model::run(root, action, session).map(Prepared::Complete),
        _ => (),
    }
    Ok(Prepared::Database(None))
}
fn execute(
    session: &Compute,
    db: &Connection,
    root: &Path,
    c: &Cli,
    import: Option<files::Import>,
) -> Result<Value> {
    use Command::*;
    let s = &c.scope;
    match &c.cmd {
        Model(_) | Vault(_) | Search { .. } | Mcp { .. } => {
            unreachable!("handled before the write transaction")
        }
        Create(f) => knowledge::save(session, db, s, None, f),
        Update {
            id,
            expected_version,
            fields,
        } => knowledge::save(session, db, s, Some((*id, *expected_version)), fields),
        Get { id, version } => knowledge::get(db, s, *id, *version),
        History { id } => rows(
            db,
            "SELECT version,title,revision.created FROM revision JOIN item USING(id) WHERE scope=? AND id=? ORDER BY version DESC",
            params![s, id],
        ),
        List { archived } => rows(
            db,
            "SELECT id,title,summary,version,state FROM current_item WHERE scope=? AND (? OR state='active') ORDER BY id DESC",
            params![s, archived],
        ),
        Review => rows(
            db,
            "SELECT a,b,e.kind AS reason FROM edge e
            JOIN item x ON e.a=x.id JOIN item y ON e.b=y.id
            WHERE x.scope=?1 AND y.scope=?1 AND x.state='active' AND y.state='active'
            AND e.kind IN ('contradicts','duplicate_candidate')
            UNION SELECT c.id,NULL,f.rating FROM current_item c JOIN feedback f USING(id,version)
            WHERE c.scope=?1 AND c.state='active' AND f.rating!='helpful' ORDER BY 1,2,3",
            [s],
        ),
        Feedback {
            id,
            expected_version,
            rating,
        } => {
            ensure!(
                matches!(rating.as_str(), "helpful" | "misleading" | "outdated"),
                "invalid_rating"
            );
            knowledge::check(db, s, *id, *expected_version)?;
            db.execute("INSERT OR IGNORE INTO actor(name) VALUES(?)", [&c.actor])?;
            db.execute(
                "INSERT INTO feedback SELECT ?1,?2,id,?3 FROM actor WHERE name=?4
                ON CONFLICT(id,version,actor) DO UPDATE SET rating=excluded.rating",
                params![id, expected_version, rating, c.actor],
            )?;
            Ok(json!({"id":id,"rating":rating}))
        }
        Archive { id } | Unarchive { id } => {
            let state = if matches!(c.cmd, Archive { .. }) {
                "archived"
            } else {
                "active"
            };
            ensure!(
                db.execute(
                    "UPDATE item SET state=? WHERE id=? AND scope=?",
                    params![state, id, s]
                )? == 1,
                "not_found"
            );
            Ok(json!({"id":id,"state":state}))
        }
        Delete {
            id,
            expected_version,
        } => {
            knowledge::check(db, s, *id, *expected_version)?;
            db.execute("DELETE FROM search_index WHERE rowid=?", [id])?;
            db.execute("DELETE FROM item WHERE id=?", [id])?;
            Ok(json!({"id":id,"deleted":true}))
        }
        AddFile { .. } => files::add(db, root, s, import.expect("prepared file")),
        File { id } => files::get(db, root, s, *id),
        Files { query } => rows(
            db,
            "SELECT id,name,size,path IS NOT NULL AS external FROM resource WHERE scope=? AND instr(lower(name),lower(?))>0 ORDER BY id",
            params![s, query.as_deref().unwrap_or("")],
        ),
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
            Ok(json!({"changed":db.execute(sql,params![a,b,k])?==1}))
        }
        Related { id } => rows(
            db,
            "SELECT a,b,kind,origin FROM edge JOIN item x ON x.id=a JOIN item y ON y.id=b WHERE x.scope=?1 AND y.scope=?1 AND (a=?2 OR b=?2) ORDER BY a,b,kind",
            params![s, id],
        ),
        Events => rows(
            db,
            "SELECT event.id,ts,name AS actor,op,target,peer,outcome FROM event JOIN actor ON actor.id=event.actor WHERE scope=? ORDER BY event.id DESC",
            [s],
        ),
    }
}
fn library_path(dir: Option<std::path::PathBuf>) -> Result<std::path::PathBuf> {
    Ok(match dir {
        Some(dir) => dir,
        None => std::env::home_dir()
            .ok_or_else(|| anyhow::anyhow!("no_home"))?
            .join(".mnemo-core"),
    })
}
fn run(mut c: Cli, session: &Compute) -> Result<Value> {
    let root = library_path(c.data_dir.clone())?;
    std::fs::create_dir_all(&root)?;
    let root = root.canonicalize()?;
    let mut db = Connection::open(root.join("ordinary.sqlite3"))?;
    db.busy_timeout(std::time::Duration::from_secs(5))?;
    db.pragma_update(None, "foreign_keys", true)?;
    if db.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))? != 2 {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version = tx.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))?;
        if version == 0 {
            tx.execute_batch(include_str!("schema.sql"))?;
        }
        if version < 2 {
            tx.execute_batch(include_str!("migration2.sql"))?;
        }
        if version > 2 {
            bail!("unsupported_schema");
        }
        tx.commit()?;
    }
    let prepared = prepare(session, &mut db, &root, &mut c);
    let mut tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (op, target, peer) = c.cmd.audit();
    let mut save = tx.savepoint()?;
    let result = prepared.and_then(|work| match work {
        Prepared::Database(import) => execute(session, &save, &root, &c, import),
        Prepared::Complete(value) => Ok(value),
    });
    if result.is_ok() {
        save.commit()?
    } else {
        save.rollback()?;
        save.commit()?
    }
    let target = target.or_else(|| result.as_ref().ok()?.get("id")?.as_i64());
    let outcome = match &result {
        Ok(_) => "ok",
        Err(e) => error_code(e),
    };
    tx.execute("INSERT OR IGNORE INTO actor(name) VALUES(?)", [&c.actor])?;
    tx.execute("INSERT INTO event(scope,actor,op,target,peer,outcome) SELECT ?,id,?,?,?,? FROM actor WHERE name=?",params![c.scope,op,target,peer,outcome,c.actor])?;
    tx.commit()?;
    if let (Ok(value), Some(id)) = (&result, target)
        && matches!(
            c.cmd,
            Command::Create(_) | Command::Update { .. } | Command::Unarchive { .. }
        )
        && value["changed"] != false
        && model::is_present(&root)
        && retrieval::refresh(&mut db, &c.scope, Some(id), &root, session).is_err()
    {
        eprintln!("index_pending");
    }
    if result.is_ok()
        && matches!(c.cmd, Command::RemoveFile { .. } | Command::AddFile { .. })
        && files::cleanup(&mut db, &root).is_err()
    {
        eprintln!("cleanup_pending");
    }
    result
}
fn error_code(e: &anyhow::Error) -> &'static str {
    if let Some(code) = e.downcast_ref::<&'static str>() {
        return code;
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
    if let Command::Mcp { offline } = cli.cmd {
        if mcp::serve(cli, offline).is_err() {
            eprintln!("mcp_failed");
            std::process::exit(1)
        }
        return;
    }
    let result = run(cli, &Compute::default());
    match result {
        Ok(v) => println!("{v}"),
        Err(e) => {
            println!("{}", json!({"error":{"code":error_code(&e)}}));
            std::process::exit(1)
        }
    }
}
