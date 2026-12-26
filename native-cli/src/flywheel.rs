// Knowledge flywheel micro-task payloads returned alongside retrieved items
// so every consuming Agent is instructed to rate used items (required) and
// opportunistically improve the knowledge base (optional).
use anyhow::{Result, ensure};
use serde_json::{Value, json};

pub struct TargetRef {
    pub id: i64,
    pub version: i64,
    pub title: String,
}

pub fn build_optional_tasks(has_hits: bool) -> Value {
    let instruction = if has_hits {
        "可选反哺任务：使用完知识后，请根据本次实战结论顺手反哺知识库（严禁写入密钥与隐私）："
    } else {
        "未命中已有知识：若你在本次任务中解决了问题或沉淀了新结论/关键文档，建议顺手写入知识库供后续 Agent 复用（严禁写入密钥与隐私）："
    };

    let mut actions = Vec::new();
    if has_hits {
        actions.push(json!({
            "action": "amend",
            "when": "发现知识过时、有错漏或方案已演进时，直接修正更新版本",
            "cli": "mnemo update <id> --expected-version <version> --body \"...\" --summary \"...\"",
            "mcp_tool": "update_knowledge"
        }));
        actions.push(json!({
            "action": "comment",
            "when": "有补充上下文、边界条件、踩坑提醒或核验备注时，留下评论批注",
            "cli": "mnemo comment <id> --body \"...\"",
            "mcp_tool": "comment_knowledge"
        }));
        actions.push(json!({
            "action": "link",
            "when": "发现知识之间存在依赖、细化、证据支撑或相互矛盾时，建立关系边",
            "cli": "mnemo link <from_id> <to_id> --kind related|contradicts|depends_on|refines|derived_from|alternative_to|example_of|evidence",
            "mcp_tool": "link"
        }));
    }
    actions.push(json!({
        "action": "create_or_ingest",
        "when": "本次沉淀出库内尚无的新结论、排障经验或重要文档/图片/表格时，新增入库",
        "cli": "mnemo create --title \"...\" --body \"...\"  或  mnemo ingest <file_or_dir>",
        "mcp_tool": "create_knowledge / ingest_file"
    }));

    json!({
        "instruction": instruction,
        "actions": actions
    })
}

pub fn build_agent_tasks(targets: &[TargetRef]) -> Value {
    if targets.is_empty() {
        return json!({
            "required_task": Value::Null,
            "optional_tasks": build_optional_tasks(false)
        });
    }

    let first = &targets[0];
    let batch_spec = targets
        .iter()
        .map(|t| format!("{}:{}=helpful", t.id, t.version))
        .collect::<Vec<_>>()
        .join(",");
    let target_json: Vec<Value> = targets
        .iter()
        .map(|t| json!({"id": t.id, "version": t.version, "title": t.title}))
        .collect();

    json!({
        "required_task": {
            "type": "rate_used_knowledge",
            "mandatory": true,
            "ratings": ["helpful", "misleading", "outdated"],
            "instruction": "必选任务：若你在本次回答或执行中使用、采信或核验了以下任一知识，结束任务前必须对其打分（helpful=有用, misleading=误导, outdated=过时）。",
            "targets": target_json,
            "cli_command_template": format!("mnemo feedback {} --expected-version {} helpful", first.id, first.version),
            "cli_batch_template": format!("mnemo feedback-batch {batch_spec}"),
            "mcp_tool": "feedback_knowledge"
        },
        "optional_tasks": build_optional_tasks(true)
    })
}

pub fn targets_from_hits(hits: &[Value]) -> Vec<TargetRef> {
    hits.iter()
        .filter_map(|h| {
            Some(TargetRef {
                id: h.get("id")?.as_i64()?,
                version: h.get("version")?.as_i64()?,
                title: h.get("title")?.as_str().unwrap_or_default().to_owned(),
            })
        })
        .collect()
}

/// Parse batch feedback specification such as `1:2=helpful,3:1=outdated`.
pub fn parse_feedback_batch(spec: &str) -> Result<Vec<(i64, i64, String)>> {
    let trimmed = spec.trim();
    ensure!(!trimmed.is_empty(), "invalid_input");
    let mut items = Vec::new();
    for part in trimmed.split(',') {
        let entry = part.trim();
        if entry.is_empty() {
            continue;
        }
        let (pair, rating) = entry
            .split_once('=')
            .ok_or_else(|| anyhow::anyhow!("invalid_input"))?;
        let (id_str, ver_str) = pair
            .split_once(':')
            .ok_or_else(|| anyhow::anyhow!("invalid_input"))?;
        let id: i64 = id_str
            .trim()
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid_input"))?;
        let ver: i64 = ver_str
            .trim()
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid_input"))?;
        let rating = rating.trim().to_owned();
        ensure!(
            matches!(rating.as_str(), "helpful" | "misleading" | "outdated"),
            "invalid_rating"
        );
        items.push((id, ver, rating));
    }
    ensure!(!items.is_empty(), "invalid_input");
    Ok(items)
}

pub fn skill_instructions() -> &'static str {
    r#"---
name: mnemo
description: Local high-speed knowledge base for people and Agents (CLI-first, zero MCP overhead). Search before answering, ingest any file format, rate used knowledge, and feed improvements back.
---

# Mnemo Local Knowledge Base (CLI-First Workflow)

Use the local `mnemo` CLI directly — no MCP server process or TCP port required. All Agents share one resident `mnemo daemon` model automatically.

## 1. Search Before Answering
```sh
mnemo search "<query>" --limit 10 --include-global
mnemo get <id>
```
Pass `--scope project:<name>` when working inside a specific project (`global` is default).

## 2. Mandatory Post-Use Task (required_task)
Every non-empty `search` / `get` response includes `agent_tasks.required_task`.
Whenever you use, cite, or verify any retrieved item, you MUST rate it before finishing:
```sh
mnemo feedback <id> --expected-version <v> helpful|misleading|outdated --comment "brief reason"
# Or rate multiple items in one call:
mnemo feedback-batch 1:2=helpful,3:1=outdated
```

## 3. Optional Flywheel Tasks (optional_tasks)
After completing work, keep the knowledge base sharper (NEVER store secrets, keys, or personal IDs):
- **Amend stale facts**: `mnemo update <id> --expected-version <v> --body "..." --summary "..."`
- **Add caveats / notes**: `mnemo comment <id> --body "..."`
- **Link relationships**: `mnemo link <from> <to> --kind contradicts|depends_on|refines|evidence|related`
- **Create or ingest anything (PDF, scanned image OCR, DOCX, XLSX, code, SQLite, ZIP, audio/video, unknown binary)**:
  `mnemo create --title "..." --body "..." --source "..."`
  `mnemo ingest <file_or_dir> --tags "..."`

## 4. Daemon Control (Optional)
```sh
mnemo daemon status
mnemo daemon start
mnemo daemon unload   # release model RAM while keeping daemon alive
mnemo daemon stop     # stop cleanly with zero orphan processes
```
"#
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_feedback_batch() {
        let items = parse_feedback_batch("1:2=helpful, 3:1=outdated").unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0], (1, 2, "helpful".into()));
        assert_eq!(items[1], (3, 1, "outdated".into()));
        assert!(parse_feedback_batch("1:2=bad").is_err());
        assert!(parse_feedback_batch("1=helpful").is_err());
        assert!(parse_feedback_batch("").is_err());
    }

    #[test]
    fn builds_required_and_optional_tasks() {
        let empty = build_agent_tasks(&[]);
        assert!(empty["required_task"].is_null());
        assert!(
            !empty["optional_tasks"]["actions"]
                .as_array()
                .unwrap()
                .is_empty()
        );

        let targets = vec![TargetRef {
            id: 7,
            version: 3,
            title: "缓存策略".into(),
        }];
        let full = build_agent_tasks(&targets);
        assert_eq!(full["required_task"]["mandatory"], true);
        assert_eq!(full["required_task"]["targets"][0]["id"], 7);
        assert_eq!(full["required_task"]["targets"][0]["version"], 3);
        assert_eq!(
            full["optional_tasks"]["actions"].as_array().unwrap().len(),
            4
        );
    }
}
