use crate::{extract, one, rows};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};

fn text(p: &Path) -> Result<&str> {
    p.to_str().ok_or_else(|| anyhow::anyhow!("invalid_path"))
}

pub struct Import {
    name: String,
    external: Option<String>,
    source_path: PathBuf,
    object: Option<(String, tempfile::NamedTempFile)>,
    size: u64,
    extracted: Option<extract::ExtractedContent>,
}

pub fn prepare_with_dedup(
    db: &Connection,
    root: &Path,
    path: &Path,
    reference: bool,
) -> Result<Import> {
    let path = path.canonicalize()?;
    ensure!(!path.starts_with(root) && path.is_file(), "invalid_path");
    let name = path
        .file_name()
        .and_then(|x| x.to_str())
        .ok_or_else(|| anyhow::anyhow!("invalid_path"))?;
    let (object, external, digest_hex, size) = if reference {
        (
            None,
            Some(text(&path)?.to_owned()),
            None,
            path.metadata()?.len(),
        )
    } else {
        let dir = root.join("objects");
        fs::create_dir_all(&dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
        let mut input = fs::File::open(&path)?;
        let mut hash = blake3::Hasher::new();
        let mut buf = [0; 65536];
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
        (Some((key.clone(), tmp)), None, Some(key), size)
    };

    // Reuse cached extraction if an identical BLAKE3 digest was already parsed/OCR'd.
    let cached: Option<extract::ExtractedContent> = if let Some(ref d) = digest_hex {
        db.query_row(
            "SELECT rx.media_type, rx.extractor, rx.extracted_text, rx.metadata_json
             FROM resource r JOIN resource_extract rx ON rx.resource_id=r.id
             WHERE r.digest=? LIMIT 1",
            [d],
            |r| {
                let meta_str: String = r.get(3)?;
                Ok(extract::ExtractedContent {
                    media_type: r.get(0)?,
                    extractor: r.get(1)?,
                    text: r.get(2)?,
                    metadata: serde_json::from_str(&meta_str).unwrap_or(json!({})),
                })
            },
        )
        .optional()?
    } else {
        None
    };

    let extracted = Some(cached.unwrap_or_else(|| extract::extract_path(&path)));
    Ok(Import {
        name: name.into(),
        external,
        source_path: path,
        object,
        size,
        extracted,
    })
}

pub fn add(db: &Connection, root: &Path, s: &str, import: Import) -> Result<Value> {
    let Import {
        name,
        external,
        source_path: _,
        object,
        size,
        extracted,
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
    let res_id = db.last_insert_rowid();
    let mut media_type = "application/octet-stream".to_owned();
    let mut extracted_chars = 0usize;
    if let Some(ex) = extracted {
        media_type = ex.media_type.clone();
        extracted_chars = ex.text.chars().count();
        db.execute(
            "INSERT OR REPLACE INTO resource_extract(resource_id,media_type,extractor,extracted_text,metadata_json)
             VALUES(?,?,?,?,?)",
            params![
                res_id,
                ex.media_type,
                ex.extractor,
                ex.text,
                serde_json::to_string(&ex.metadata).unwrap_or_else(|_| "{}".into())
            ],
        )?;
    }
    Ok(json!({
        "id": res_id,
        "name": name,
        "size": size,
        "reference": reference,
        "media_type": media_type,
        "extracted_chars": extracted_chars
    }))
}

/// Insert a resource or reuse an existing matching resource in the same scope (used by `ingest`).
pub fn add_or_reuse(db: &Connection, root: &Path, s: &str, import: Import) -> Result<Value> {
    if let Some((ref key, _)) = import.object {
        let existing: Option<i64> = db
            .query_row(
                "SELECT id FROM resource WHERE scope=?1 AND name=?2 AND digest=?3 ORDER BY id DESC LIMIT 1",
                params![s, import.name, key],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(res_id) = existing
            && root.join("objects").join(key).is_file()
        {
            let mut media_type = "application/octet-stream".to_owned();
            let mut extracted_chars = 0usize;
            if let Some(ex) = import.extracted {
                media_type = ex.media_type.clone();
                extracted_chars = ex.text.chars().count();
                db.execute(
                    "INSERT OR REPLACE INTO resource_extract(resource_id,media_type,extractor,extracted_text,metadata_json)
                     VALUES(?,?,?,?,?)",
                    params![
                        res_id,
                        ex.media_type,
                        ex.extractor,
                        ex.text,
                        serde_json::to_string(&ex.metadata).unwrap_or_else(|_| "{}".into())
                    ],
                )?;
            }
            return Ok(json!({
                "id": res_id,
                "name": import.name,
                "size": import.size,
                "reference": false,
                "media_type": media_type,
                "extracted_chars": extracted_chars,
                "reused": true
            }));
        }
    } else if let Some(ref ext_path) = import.external {
        let existing: Option<i64> = db
            .query_row(
                "SELECT id FROM resource WHERE scope=?1 AND path=?2 ORDER BY id DESC LIMIT 1",
                params![s, ext_path],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(res_id) = existing {
            db.execute(
                "UPDATE resource SET size=?, name=? WHERE id=?",
                params![import.size, import.name, res_id],
            )?;
            let mut media_type = "application/octet-stream".to_owned();
            let mut extracted_chars = 0usize;
            if let Some(ex) = import.extracted {
                media_type = ex.media_type.clone();
                extracted_chars = ex.text.chars().count();
                db.execute(
                    "INSERT OR REPLACE INTO resource_extract(resource_id,media_type,extractor,extracted_text,metadata_json)
                     VALUES(?,?,?,?,?)",
                    params![
                        res_id,
                        ex.media_type,
                        ex.extractor,
                        ex.text,
                        serde_json::to_string(&ex.metadata).unwrap_or_else(|_| "{}".into())
                    ],
                )?;
            }
            return Ok(json!({
                "id": res_id,
                "name": import.name,
                "size": import.size,
                "reference": true,
                "media_type": media_type,
                "extracted_chars": extracted_chars,
                "reused": true
            }));
        }
    }
    add(db, root, s, import)
}

pub fn import_meta(import: &Import) -> (String, String, String, String, Value) {
    let name = import.name.clone();
    let src = import.source_path.display().to_string();
    let (mt, text, meta) = match &import.extracted {
        Some(e) => (e.media_type.clone(), e.text.clone(), e.metadata.clone()),
        None => ("application/octet-stream".into(), String::new(), json!({})),
    };
    (name, src, mt, text, meta)
}

pub fn get(db: &Connection, root: &Path, s: &str, id: i64) -> Result<Value> {
    let mut v = one(
        db,
        "SELECT r.id, r.name, r.size, r.digest, r.path,
                rx.media_type, rx.extractor, length(rx.extracted_text) AS extracted_chars
         FROM resource r
         LEFT JOIN resource_extract rx ON rx.resource_id=r.id
         WHERE r.scope=? AND r.id=?",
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
    Ok(json!({"id": id, "name": name}))
}

pub fn remove(db: &Connection, s: &str, id: i64) -> Result<Value> {
    let changed = db.execute(
        "DELETE FROM resource WHERE scope=? AND id=? AND NOT EXISTS(SELECT 1 FROM attachment WHERE resource=?)",
        params![s, id, id],
    )?;
    if changed == 0 {
        one(
            db,
            "SELECT id FROM resource WHERE scope=? AND id=?",
            params![s, id],
        )?;
        anyhow::bail!("in_use")
    }
    Ok(json!({"id": id, "deleted": true}))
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

/// Collect regular files from a file or directory path for `mnemo ingest`.
pub fn collect_ingest_paths(root: &Path, target: &Path, recursive: bool) -> Result<Vec<PathBuf>> {
    let target = target.canonicalize()?;
    ensure!(!target.starts_with(root), "invalid_path");
    if target.is_file() {
        return Ok(vec![target]);
    }
    ensure!(target.is_dir(), "invalid_path");
    let mut files = Vec::new();
    walk_dir(root, &target, recursive, &mut files)?;
    files.sort();
    Ok(files)
}

fn walk_dir(root: &Path, dir: &Path, recursive: bool, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if matches!(
            name.as_ref(),
            ".git" | "node_modules" | "target" | ".DS_Store" | ".build" | "dist"
        ) {
            continue;
        }
        let meta = entry.file_type()?;
        if meta.is_symlink() {
            continue;
        }
        let canon = match path.canonicalize() {
            Ok(c) => c,
            Err(_) => continue,
        };
        if canon.starts_with(root) {
            continue;
        }
        if meta.is_file() {
            out.push(canon);
        } else if recursive && meta.is_dir() {
            walk_dir(root, &canon, true, out)?;
        }
    }
    Ok(())
}
