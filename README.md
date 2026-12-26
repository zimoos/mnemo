# Mnemo

Mnemo 是一个面向用户和 Agent 的 macOS 本地知识库。通过命令行或极简一行 MCP 管理任意格式的文本、文档、图片（离线中英文 OCR）、表格、代码、数据库与压缩包，按版本记录修改与评论，手动或自动建立关系。调用日志只保留操作、标识和结果等简短信息。

## 核心特性

1. **搜得快、搜得准**：SQLite WAL 模式实现读写真并发；`jieba-rs` + FTS5 停用词降噪（严格 `AND` 优先）+ `text-splitter` 语义切块 + 本地 Metal `Qwen3-Embedding-0.6B` 多段向量 RRF 融合 + `rayon` & `simsimd`（ARM NEON）多核并行余弦建边。
2. **万物皆知识库**：纯 Rust `kreuzberg`（Office/Excel/iWork/邮件/HTML/压缩包等）+ macOS 原生 `PDFKit`/`Vision`（文字与扫描件 PDF、图片离线中英 OCR）+ `AVFoundation` + 只读 SQLite schema + 任意未知二进制兜底。
3. **全局唯一可控常驻服务**：`mnemo daemon start / status / stop / unload / restart`，每用户严格仅 1 个后台进程（`fd-lock` 互斥 + Unix Socket JSON-RPC，0 TCP 端口）；单份 639MB 权重双通道隔离（高优查询 Context + 多序列合批 Batch Context），想开就开、想卸模型就卸、想关就彻底关干净（无孤儿进程）。
4. **知识自进化飞轮**：每次 `search` 命中或 `get` 返回时，同步下发：
   - **必选小任务（`agent_tasks.required_task`）**：提示 Agent 对已采信知识按 `(id, version)` 打分（`helpful` / `misleading` / `outdated`）；
   - **可选反哺任务（`agent_tasks.optional_tasks`）**：提示 Agent 修正（`update`）、评论（`comment`）、建边（`link`）或新增/入库（`create` / `ingest`）。
5. **CLI 优先 + 极简一行 MCP**：所有 Agent 可直接调 `mnemo` CLI（0 MCP 进程、0 端口），也可通过 `{"command":"mnemo","args":["mcp"]}` 一行接入。

## 快速上手

```sh
cd native-cli
task verify
./dist/mnemo --help
```

使用 [Task](https://taskfile.dev/) 完成检查、测试和构建，自动清理临时产物，保留 `dist/mnemo`。

```sh
# 1. 启动/查看/关闭全局唯一常驻服务
mnemo daemon start
mnemo daemon status
mnemo daemon unload   # 释放模型内存但保持服务在线
mnemo daemon stop     # 彻底关闭（不会在后台偷偷重启）

# 2. 万物入库（文件或目录）
mnemo ingest ./docs --tags "team"
mnemo ingest ./screenshot.png

# 3. 混合检索（含必选打分任务 + 可选反哺任务）
mnemo search "每月订阅费用" --limit 10 --include-global

# 4. 完成飞轮闭环
mnemo feedback-batch 1:1=helpful,2:1=outdated --comment "已实测核对"
mnemo comment 1 --body "补充边界条件"
mnemo link 1 2 --kind refines

# 5. 一键输出 Agent 接入规则或极简 MCP 配置
mnemo skill
mnemo mcp-config
```

[CLI 使用说明](native-cli/README.md) · [macOS 保险箱交付](mac-delivery/README.md) · [MIT 许可证](LICENSE)

## 权限与安全边界

普通库明文存储，默认目录为 `~/.mnemo-core`。请勿把密钥、真实证件或其他敏感材料写入普通库。敏感文件请使用独立的 [保险箱组件](mac-delivery/README.md)（Apple Encrypted Archive 加密 + Keychain 本机验证 + File Provider 180 秒单文件限时交付）。
