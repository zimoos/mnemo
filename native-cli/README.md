# Mnemo 原生 CLI

Rust + clap + SQLite WAL/FTS5 + `jieba-rs` + `kreuzberg`（纯 Rust 多格式解析）+ macOS 原生 `PDFKit`/`Vision`/`AVFoundation`/`UTType` + `llama.cpp` Metal + `rayon` + `simsimd`。单二进制离线独立运行，无需 Python、Ollama、Java 或外部数据库。

知识库路径按 `--data-dir`、`MNEMO_CORE_DIR`、默认值 `~/.mnemo-core` 的顺序选择。模型按 `<data-dir>/models/` → `MNEMO_MODEL_DIR` 顺序查找（默认 `Qwen3-Embedding-0.6B-Q4_K_M.gguf`）。

**普通库以明文存储。** `--sensitivity` 只接受 `ordinary`，其余值在读取文件和标准输入前拒绝。敏感文件通过独立的 [vault 命令](../mac-delivery/README.md) 存入保险箱。

## 常用命令

```sh
# 知识写入、更新、版本、标签、自定义属性、评论与反馈
mnemo create --title "发布流程" --body "先检查版本" --tags release --claim-type procedure --location 北京 --occurred-at 2026-12-28 --people 小明 --attr env=prod
mnemo update 1 --expected-version 1 --body "先检查版本再跑门禁"
mnemo tag add 1 灰度,上线             # 增量追加（静默去重，不涨版本、不重置向量）
mnemo tag remove 1 灰度
mnemo tag rename 上线 发布
mnemo tags                           # 查看全库标签及计数
mnemo attr add 1 env=prod owner=team # 无限自定义属性（静默去重，不重置向量）
mnemo attr set 1 env staging prod
mnemo attr remove 1 owner
mnemo attrs 1
mnemo comment 1 --body "已在 macOS 15 复核" # 评论自动纳入全文检索
mnemo feedback 1 --expected-version 2 helpful --comment "准确可用"
mnemo feedback-batch 1:2=helpful,2:1=outdated --comment "批量核验"
mnemo get 1
mnemo history 1
mnemo list --limit 20 --tag 发布 --attr env=prod --after 2026-01-01
mnemo archive 1
mnemo unarchive 1
mnemo delete 1 --expected-version 2

# 万物入库（PDF/扫描件 OCR、图片 OCR+EXIF时间/GPS/人脸数、DOCX/XLSX/PPTX/iWork、邮件、压缩包、HTML、SQLite、代码、任意未知二进制）
mnemo ingest ./notes.pdf --tags docs --attr category=spec
mnemo ingest ./project-docs --recursive
mnemo add-file ./raw.bin
mnemo files --query raw
mnemo file 1

# 检索（WAL 快照直读 + 分段向量 SIMD 融合 + 多标签/多属性/时间筛选 + 完整翻页 + 1跳关联线索 + 飞轮任务）
mnemo search "发布前检查" --mode hybrid --limit 10 --offset 0 --include-global --tag 发布 --attr env=prod --after 2026-01-01
mnemo search --tag 杭州 --tag 老婆 --after 2025-01-01 --before 2025-12-31

# 开放式关系图谱（支持任意自定义关系名、权重与备注、删除并永久拉黑误建自动边）与复核
mnemo link 1 2 --kind contradicts --note "新规范替代旧规范"
mnemo link 1 3 --kind depicts --weight 1.0
mnemo unlink 1 2 --kind contradicts
mnemo unlink 1 4 --origin semantic   # 删除并拉黑误建自动边，重算索引不再重连
mnemo related 1 --limit 20
mnemo review
mnemo events --limit 50

# 全局唯一常驻算力与并行建边服务
mnemo daemon start [--idle-secs 0] [--preload] [--model-dir /path]
mnemo daemon status
mnemo daemon unload
mnemo daemon restart
mnemo daemon stop

# Agent 极简接入
mnemo skill
mnemo mcp-config
mnemo mcp
```

- 全局 `--no-daemon`（或 `MNEMO_NO_DAEMON=1`）可绕开常驻服务直跑本进程。
- 全局 `--sync-index` 可在 `create`/`update`/`ingest` 时同步等待并行建索引与建边完成。
- `mnemo daemon stop` 后会记录用户主动停机状态，后续普通 CLI 不会在后台偷偷重启服务（`hybrid` 检索会降级为 `fts` 并返回 `degraded_reason: "daemon_stopped"`），直到再次执行 `mnemo daemon start`。
- 环境变量 `MNEMO_DAEMON_DIR` 可指定独立的常驻服务状态目录（用于隔离测试），默认 `/tmp/mnemo-<uid>`（权限 `0700`）。

## Agent 接入

- **CLI 模式（推荐）**：直接运行 `mnemo skill` 导出标准指令，所有 Agent 零常驻进程、零端口复用同一个 `mnemo daemon`。
- **极简 MCP 模式**：配置仅需一行 `{"mcpServers":{"mnemo":{"command":"mnemo","args":["mcp"]}}}`。每个工具都支持可选 `scope` 参数覆盖，单一 MCP 实例即可跨 `global` 和 `project:*` 工作。

## 构建与验证

```sh
cd native-cli
task verify
# 含真模型端到端测试：
MNEMO_TEST_GGUF="$HOME/Mnemo-Dev/models/Qwen3-Embedding-0.6B-Q4_K_M.gguf" task verify
```
