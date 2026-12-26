// Universal file extraction combining:
// - macOS native frameworks (PDFKit + Vision offline zh/en OCR + AVFoundation + plist + UTType)
// - Pure-Rust `kreuzberg` (Office/Excel/iWork/Email/Archives/HTML/XML/encoding detection)
// - Read-only SQLite schema introspection
// - Direct UTF-8 text / source code reading
// - Graceful metadata fallback for any unknown binary format (never rejects a file).
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::Read,
    path::Path,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractedContent {
    pub media_type: String,
    pub extractor: String,
    pub text: String,
    pub metadata: Value,
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn mnemo_macos_extract(
        path_ptr: *const u8,
        path_len: usize,
        hint_ptr: *const u8,
        hint_len: usize,
    ) -> *mut std::ffi::c_char;
    fn mnemo_macos_free(ptr: *mut std::ffi::c_char);
}

#[cfg(target_os = "macos")]
#[derive(Deserialize)]
struct MacExtractReply {
    media_type: String,
    uttype_description: String,
    extractor: String,
    text: String,
    metadata: BTreeMap<String, String>,
}

#[cfg(target_os = "macos")]
fn macos_extract(path: &Path, hint: &str) -> Option<ExtractedContent> {
    let p = path.to_str()?.as_bytes();
    let h = hint.as_bytes();
    let raw = unsafe { mnemo_macos_extract(p.as_ptr(), p.len(), h.as_ptr(), h.len()) };
    if raw.is_null() {
        return None;
    }
    let slice = unsafe { std::ffi::CStr::from_ptr(raw) };
    let parsed: Option<MacExtractReply> = slice
        .to_str()
        .ok()
        .and_then(|s| serde_json::from_str(s).ok());
    unsafe { mnemo_macos_free(raw) };
    let reply = parsed?;
    let mut meta = serde_json::Map::new();
    meta.insert("uttype_description".into(), json!(reply.uttype_description));
    for (k, v) in reply.metadata {
        meta.insert(k, json!(v));
    }
    Some(ExtractedContent {
        media_type: reply.media_type,
        extractor: reply.extractor,
        text: reply.text,
        metadata: Value::Object(meta),
    })
}

#[cfg(not(target_os = "macos"))]
fn macos_extract(_path: &Path, _hint: &str) -> Option<ExtractedContent> {
    None
}

fn extension_lower(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default()
}

fn is_sqlite_header(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let mut header = [0u8; 16];
    matches!(f.read_exact(&mut header), Ok(())) && &header == b"SQLite format 3\0"
}

fn extract_sqlite(path: &Path) -> Option<ExtractedContent> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    let mut stmt = db
        .prepare("SELECT type, name, sql FROM sqlite_master WHERE type IN ('table','view') AND name NOT LIKE 'sqlite_%' ORDER BY type, name")
        .ok()?;
    let mut lines = Vec::new();
    let mut table_count = 0usize;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })
        .ok()?;
    for row in rows.flatten() {
        let (kind, name, sql) = row;
        table_count += 1;
        let count: Option<i64> = db
            .query_row(
                &format!("SELECT count(*) FROM \"{}\"", name.replace('"', "\"\"")),
                [],
                |r| r.get(0),
            )
            .ok();
        let count_str = count.map(|c| format!(" ({c} rows)")).unwrap_or_default();
        if let Some(ddl) = sql {
            lines.push(format!("{kind} {name}{count_str}:\n{ddl}"));
        } else {
            lines.push(format!("{kind} {name}{count_str}"));
        }
    }
    Some(ExtractedContent {
        media_type: "application/vnd.sqlite3".into(),
        extractor: "sqlite-schema".into(),
        text: lines.join("\n\n"),
        metadata: json!({"objects": table_count}),
    })
}

fn extract_kreuzberg(path: &Path, mime_hint: Option<&str>) -> Option<ExtractedContent> {
    let config = kreuzberg::ExtractionConfig::default();
    let run = || kreuzberg::extract_file_sync(path, mime_hint, &config);
    // Avoid nesting block_on if called from inside a Tokio worker thread.
    let res = if tokio::runtime::Handle::try_current().is_ok() {
        let owned_path = path.to_path_buf();
        let owned_mime = mime_hint.map(str::to_owned);
        std::thread::spawn(move || {
            kreuzberg::extract_file_sync(owned_path, owned_mime.as_deref(), &config)
        })
        .join()
        .ok()?
    } else {
        run()
    };
    let result = res.ok()?;
    let mut text = result.content.trim().to_owned();
    if text.is_empty() && !result.tables.is_empty() {
        let mut table_lines = Vec::new();
        for t in &result.tables {
            if !t.markdown.trim().is_empty() {
                table_lines.push(t.markdown.trim().to_owned());
            }
        }
        text = table_lines.join("\n\n");
    }
    let meta = json!({
        "tables": result.tables.len(),
        "languages": result.detected_languages,
        "title": result.metadata.title,
    });
    Some(ExtractedContent {
        media_type: result.mime_type.to_string(),
        extractor: "kreuzberg".into(),
        text,
        metadata: meta,
    })
}

fn looks_like_text(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let mut sample = [0u8; 8192];
    let n = file.read(&mut sample).ok()?;
    if n == 0 {
        return Some(String::new());
    }
    if sample[..n].contains(&0) {
        return None;
    }
    if std::str::from_utf8(&sample[..n]).is_ok() {
        return fs::read_to_string(path).ok();
    }
    // Check if valid UTF-8 only truncated at a multibyte boundary in sample
    if let Ok(full) = fs::read_to_string(path) {
        return Some(full);
    }
    None
}

fn is_plain_text_ext(ext: &str) -> bool {
    matches!(
        ext,
        "md" | "markdown"
            | "txt"
            | "log"
            | "csv"
            | "tsv"
            | "json"
            | "jsonl"
            | "yaml"
            | "yml"
            | "toml"
            | "ini"
            | "cfg"
            | "conf"
            | "env"
            | "sql"
            | "rs"
            | "py"
            | "js"
            | "mjs"
            | "cjs"
            | "ts"
            | "tsx"
            | "jsx"
            | "go"
            | "swift"
            | "c"
            | "h"
            | "cc"
            | "cpp"
            | "hpp"
            | "java"
            | "kt"
            | "rb"
            | "php"
            | "sh"
            | "zsh"
            | "bash"
            | "css"
            | "scss"
            | "vue"
            | "svelte"
            | "graphql"
            | "proto"
            | "dockerfile"
            | "makefile"
            | "cmake"
            | "diff"
            | "patch"
    )
}

fn is_office_or_container_ext(ext: &str) -> bool {
    matches!(
        ext,
        "docx"
            | "doc"
            | "xlsx"
            | "xls"
            | "xlsm"
            | "xlsb"
            | "ods"
            | "pptx"
            | "ppt"
            | "odp"
            | "odt"
            | "pages"
            | "numbers"
            | "key"
            | "eml"
            | "msg"
            | "pst"
            | "zip"
            | "tar"
            | "gz"
            | "tgz"
            | "bz2"
            | "xz"
            | "7z"
            | "html"
            | "htm"
            | "xhtml"
            | "xml"
            | "svg"
            | "rtf"
            | "epub"
    )
}

fn is_image_ext(ext: &str) -> bool {
    matches!(
        ext,
        "png" | "jpg" | "jpeg" | "heic" | "heif" | "webp" | "tiff" | "tif" | "bmp" | "gif"
    )
}

fn is_av_ext(ext: &str) -> bool {
    matches!(
        ext,
        "mp4" | "mov" | "m4v" | "avi" | "mkv" | "mp3" | "m4a" | "wav" | "aac" | "flac" | "ogg"
    )
}

fn build_fallback(
    path: &Path,
    mime: String,
    mut meta: Value,
    text: String,
    extractor: String,
) -> ExtractedContent {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let size = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    if let Some(obj) = meta.as_object_mut() {
        obj.entry("filename").or_insert_with(|| json!(name));
        obj.entry("size_bytes").or_insert_with(|| json!(size));
    }
    let final_text = if text.trim().is_empty() {
        format!("file: {name}\nmedia_type: {mime}\nsize_bytes: {size}")
    } else {
        text
    };
    ExtractedContent {
        media_type: mime,
        extractor,
        text: final_text,
        metadata: meta,
    }
}

pub fn extract_path(path: &Path) -> ExtractedContent {
    let ext = extension_lower(path);
    let inferred = infer::get_from_path(path).ok().flatten();
    let mime = inferred
        .map(|k| k.mime_type().to_owned())
        .unwrap_or_default();

    // 1. PDF (PDFKit + Vision offline OCR on scanned pages)
    if (mime == "application/pdf" || ext == "pdf")
        && let Some(mut out) = macos_extract(path, "pdf")
    {
        if out.text.trim().is_empty() {
            out = build_fallback(path, out.media_type, out.metadata, out.text, out.extractor);
        }
        return out;
    }

    // 2. Images (Apple Vision offline zh-Hans/zh-Hant/en OCR)
    if (mime.starts_with("image/") || is_image_ext(&ext))
        && let Some(mut out) = macos_extract(path, "image")
    {
        if out.text.trim().is_empty() {
            out = build_fallback(path, out.media_type, out.metadata, out.text, out.extractor);
        }
        return out;
    }

    // 3. SQLite databases (read-only schema & row counts)
    if (matches!(ext.as_str(), "sqlite" | "sqlite3" | "db") || is_sqlite_header(path))
        && let Some(out) = extract_sqlite(path)
    {
        return out;
    }

    // 4. Office / Excel / iWork / Email / Archives / HTML / XML / RTF / EPUB via kreuzberg
    if is_office_or_container_ext(&ext)
        || matches!(
            mime.as_str(),
            "application/zip"
                | "application/x-tar"
                | "application/gzip"
                | "application/x-7z-compressed"
                | "application/msword"
                | "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
                | "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
                | "application/vnd.openxmlformats-officedocument.presentationml.presentation"
                | "application/rtf"
                | "application/epub+zip"
        )
    {
        // For ZIP-based document formats (DOCX/XLSX/PPTX/ODT/EPUB/iWork), let kreuzberg
        // resolve the specific MIME from the extension instead of generic `application/zip`.
        let hint = if mime == "application/zip"
            && matches!(
                ext.as_str(),
                "docx"
                    | "xlsx"
                    | "xlsm"
                    | "xlsb"
                    | "pptx"
                    | "odt"
                    | "ods"
                    | "odp"
                    | "epub"
                    | "pages"
                    | "numbers"
                    | "key"
            ) {
            None
        } else {
            (!mime.is_empty()).then_some(mime.as_str())
        };
        if let Some(mut out) = extract_kreuzberg(path, hint) {
            if !out.text.trim().is_empty() {
                return out;
            }
            // Fallback to macOS NSAttributedString for RTF/DOC/ODT if kreuzberg returned empty
            if matches!(ext.as_str(), "rtf" | "rtfd" | "doc" | "odt" | "webarchive")
                && let Some(mac) = macos_extract(path, "richtext")
                && !mac.text.trim().is_empty()
            {
                return mac;
            }
            out = build_fallback(path, out.media_type, out.metadata, out.text, out.extractor);
            return out;
        }
        if matches!(ext.as_str(), "rtf" | "rtfd" | "doc" | "odt" | "webarchive")
            && let Some(mac) = macos_extract(path, "richtext")
            && !mac.text.trim().is_empty()
        {
            return mac;
        }
    }

    // 5. Binary/XML property lists
    if ext == "plist"
        && let Some(out) = macos_extract(path, "plist")
        && !out.text.trim().is_empty()
    {
        return out;
    }

    // 6. Audio / Video metadata via AVFoundation
    if (mime.starts_with("video/") || mime.starts_with("audio/") || is_av_ext(&ext))
        && let Some(out) = macos_extract(path, "av")
    {
        return build_fallback(path, out.media_type, out.metadata, out.text, out.extractor);
    }

    // 7. Plain text & source code (direct UTF-8 or kreuzberg encoding detection)
    if is_plain_text_ext(&ext) {
        if let Some(text) = looks_like_text(path) {
            let mt = if mime.is_empty() {
                format!("text/{}", if ext.is_empty() { "plain" } else { &ext })
            } else {
                mime
            };
            return ExtractedContent {
                media_type: mt,
                extractor: "text".into(),
                text,
                metadata: json!({"ext": ext}),
            };
        }
        if let Some(out) = extract_kreuzberg(path, None) {
            return out;
        }
    }

    // 8. Sniff unknown extensions as UTF-8 text first
    if let Some(text) = looks_like_text(path) {
        return ExtractedContent {
            media_type: if mime.is_empty() {
                "text/plain".into()
            } else {
                mime
            },
            extractor: "text-sniff".into(),
            text,
            metadata: json!({"ext": ext}),
        };
    }

    // 9. Universal binary fallback via macOS UTType (never fails)
    if let Some(mac) = macos_extract(path, "auto") {
        return build_fallback(path, mac.media_type, mac.metadata, mac.text, mac.extractor);
    }

    let final_mime = if mime.is_empty() {
        "application/octet-stream".into()
    } else {
        mime
    };
    build_fallback(
        path,
        final_mime,
        json!({"ext": ext}),
        String::new(),
        "metadata".into(),
    )
}
