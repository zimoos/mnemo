use crate::{one, rows};
use anyhow::{Result, ensure};
use rusqlite::{Connection, TransactionBehavior, params};
use serde_json::{Value, json};
use std::{fs, io::Write, path::Path};

fn text(p: &Path) -> Result<&str> {
    p.to_str().ok_or_else(|| anyhow::anyhow!("invalid_path"))
}
pub struct Import {
    name: String,
    external: Option<String>,
    object: Option<(String, tempfile::NamedTempFile)>,
    size: u64,
}

// Stream the input before taking SQLite's writer lock.
pub fn prepare(root: &Path, path: &Path, reference: bool) -> Result<Import> {
    let path = path.canonicalize()?;
    ensure!(!path.starts_with(root) && path.is_file(), "invalid_path");
    let name = path
        .file_name()
        .and_then(|x| x.to_str())
        .ok_or_else(|| anyhow::anyhow!("invalid_path"))?;
    let (object, external, size) = if reference {
        (None, Some(text(&path)?.to_owned()), path.metadata()?.len())
    } else {
        let dir = root.join("objects");
        fs::create_dir_all(&dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
        let mut input = fs::File::open(&path)?;
        let mut hash = blake3::Hasher::new();
        let mut buf = [0; 65536];
        use std::io::Read;
        loop {
            let n = input.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hash.update(&buf[..n]);
            tmp.write_all(&buf[..n])?;
        }
        let key = hash.finalize().to_hex().to_string();
        let size = tmp.as_file().metadata()?.len();
        tmp.as_file().sync_all()?;
        (Some((key, tmp)), None, size)
    };
    Ok(Import {
        name: name.into(),
        external,
        object,
        size,
    })
}
pub fn add(db: &Connection, root: &Path, s: &str, import: Import) -> Result<Value> {
    let Import {
        name,
        external,
        object,
        size,
    } = import;
    let reference = external.is_some();
    let digest = if let Some((key, tmp)) = object {
        let dest = root.join("objects").join(&key);
        if !dest.try_exists()? {
            tmp.persist_noclobber(dest)?;
        } else {
            ensure!(
                dest.symlink_metadata()?.is_file() && dest.metadata()?.len() == size,
                "invalid_object"
            );
        }
        Some(key)
    } else {
        None
    };
    db.execute(
        "INSERT INTO resource(scope,name,digest,path,size) VALUES(?,?,?,?,?)",
        params![s, name, digest, external, size],
    )?;
    Ok(json!({"id":db.last_insert_rowid(),"name":name,"size":size,"reference":reference}))
}
pub fn get(db: &Connection, root: &Path, s: &str, id: i64) -> Result<Value> {
    let mut v = one(
        db,
        "SELECT id,name,size,digest,path FROM resource WHERE scope=? AND id=?",
        params![s, id],
    )?;
    let key = v.as_object_mut().unwrap().remove("digest").unwrap();
    let p = if let Some(k) = key.as_str() {
        root.join("objects").join(k)
    } else {
        Path::new(v["path"].as_str().unwrap()).to_owned()
    };
    v["available"] = json!(p.is_file());
    v["path"] = json!(text(&p)?);
    Ok(v)
}
pub fn rename(
    compute: &crate::Compute,
    db: &Connection,
    s: &str,
    id: i64,
    name: &str,
) -> Result<Value> {
    ensure!(!name.trim().is_empty(), "invalid_name");
    ensure!(
        db.execute(
            "UPDATE resource SET name=? WHERE scope=? AND id=?",
            params![name, s, id]
        )? == 1,
        "not_found"
    );
    let affected = rows(
        db,
        "SELECT DISTINCT id FROM attachment WHERE resource=?",
        [id],
    )?;
    for row in affected.as_array().unwrap() {
        crate::knowledge::index(compute, db, row["id"].as_i64().unwrap())?;
    }
    Ok(json!({"id":id,"name":name}))
}
pub fn remove(db: &Connection, s: &str, id: i64) -> Result<Value> {
    let changed=db.execute("DELETE FROM resource WHERE scope=? AND id=? AND NOT EXISTS(SELECT 1 FROM attachment WHERE resource=?)",params![s,id,id])?;
    if changed == 0 {
        one(
            db,
            "SELECT id FROM resource WHERE scope=? AND id=?",
            params![s, id],
        )?;
        anyhow::bail!("in_use")
    }
    Ok(json!({"id":id,"deleted":true}))
}
pub fn cleanup(db: &mut Connection, root: &Path) -> Result<()> {
    let dir = root.join("objects");
    if !dir.is_dir() {
        return Ok(());
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let keys = rows(&tx, "SELECT digest FROM pending_delete", [])?;
    for row in keys.as_array().unwrap() {
        let k = row["digest"].as_str().unwrap();
        ensure!(
            k.len() == 64 && k.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid_object"
        );
        if !tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM resource WHERE digest=?)",
            [k],
            |r| r.get::<_, bool>(0),
        )? {
            let path = dir.join(k);
            if path.try_exists()? {
                fs::remove_file(path)?;
            }
        }
        tx.execute("DELETE FROM pending_delete WHERE digest=?", [k])?;
    }
    tx.commit()?;
    Ok(())
}
