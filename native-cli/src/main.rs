mod args;
mod files;
mod knowledge;
mod model;
use anyhow::{Result, bail, ensure};
use args::{Cli, Command};
use clap::{Parser, ValueEnum};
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
fn prepare(root: &Path, c: &mut Cli) -> Result<Prepared> {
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
            if f.body.as_deref() == Some("-") =>
        {
            f.body = Some(std::io::read_to_string(std::io::stdin().lock())?);
        }
        Command::AddFile { path, reference } => {
            return Ok(Prepared::Database(Some(files::prepare(
                root, path, *reference,
            )?)));
        }
        Command::Model(action) => return model::run(root, action).map(Prepared::Complete),
        _ => (),
    }
    Ok(Prepared::Database(None))
}
fn execute(db: &Connection, root: &Path, c: &Cli, import: Option<files::Import>) -> Result<Value> {
    use Command::*;
    let s = &c.scope;
    match &c.cmd {
        Model(_) => unreachable!("model operations run before the write transaction"),
        Create(f) => knowledge::save(db, s, None, f),
        Update {
            id,
            expected_version,
            fields,
        } => knowledge::save(db, s, Some((*id, *expected_version)), fields),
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
        Search { query, mode } => knowledge::search(db, s, query, mode),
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
        RenameFile { id, name } => files::rename(db, s, *id, name),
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
fn run(mut c: Cli) -> Result<Value> {
    let root = match c.data_dir.clone() {
        Some(dir) => dir,
        None => std::env::home_dir()
            .ok_or_else(|| anyhow::anyhow!("no_home"))?
            .join(".mnemo-core"),
    };
    std::fs::create_dir_all(&root)?;
    let root = root.canonicalize()?;
    let mut db = Connection::open(root.join("ordinary.sqlite3"))?;
    db.busy_timeout(std::time::Duration::from_secs(5))?;
    db.pragma_update(None, "foreign_keys", true)?;
    let prepared = prepare(&root, &mut c);
    let mut tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    match tx.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))? {
        0 => tx.execute_batch(include_str!("schema.sql"))?,
        1 => (),
        _ => bail!("unsupported_schema"),
    }
    let (op, target, peer) = c.cmd.audit();
    let mut save = tx.savepoint()?;
    let result = prepared.and_then(|work| match work {
        Prepared::Database(import) => execute(&save, &root, &c, import),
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
    match run(Cli::parse()) {
        Ok(v) => println!("{v}"),
        Err(e) => {
            println!("{}", json!({"error":{"code":error_code(&e)}}));
            std::process::exit(1)
        }
    }
}
