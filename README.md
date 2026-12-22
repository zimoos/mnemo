# Mnemo

Mnemo 是一个面向用户和 Agent 的本地知识库。通过命令行管理文本和任意格式的附件，按版本查看修改，手动建立关系，或用正文中的 `[[标题]]` 自动关联已有条目。调用记录只保留操作、标识和结果等简短信息。

## 使用 CLI

Mnemo 仅支持 macOS。源码构建需要 Rust、Xcode 命令行工具和 CMake。编译后的 CLI 可独立使用，无需 Python、Ollama 或外部数据库。

```sh
cd native-cli
task verify
./dist/mnemo --help
```

使用 [Task](https://taskfile.dev/) 完成检查、测试和构建，自动清理临时产物，保留 `dist/mnemo`。也可直接运行 `cargo build --locked --release`，产物在 `target/release/`，需自行清理。

[CLI 使用说明](native-cli/README.md) · [MIT 许可证](LICENSE)

## 存储与检索

Rust 和 clap 提供命令行接口，内嵌 SQLite FTS5 配合 jieba-rs 实现中文全文检索。llama.cpp 和 Metal 在本机生成 1024 维向量。搜索默认融合关键词与语义排名。缺少模型时照常使用全文检索，并在结果中标明原因。

将 [Qwen3-Embedding-0.6B-Q4_K_M.gguf](https://cdn.zimoos.com/mnemo/models/Qwen3-Embedding-0.6B-Q4_K_M.gguf) 放入所选知识库的 `models/` 目录。`mnemo model status` 会自动识别已放好的文件，无需导入或登记。详见[本地推理](native-cli/README.md#本地推理)。

也可以运行 `mnemo model download` 从自有 CDN 断点续传，随后用 `mnemo model index` 为当前范围补建索引。系统按内容相似度建立关系，疑似重复、已标记的冲突和负面反馈可用 `mnemo review` 查看，由使用者决定如何处理。

普通库明文存储，默认目录为 `~/.mnemo-core`。请勿把密钥、真实证件或其他敏感材料写入普通库。

## Agent 接入

为同一个 Mac 用户的多个客户端指定同一份 `mnemo` 可执行文件，即可共享 Qwen 推理和中文分词。空闲 60 秒后释放模型与词典。负责计算的客户端退出后，其他客户端会按需接手。详见[多 Agent 运行机制](native-cli/README.md#多个-agent-同时使用)。

`mnemo mcp --offline` 以标准输入输出提供 [MCP 工具](native-cli/README.md#agent-接入)，可挂接多个客户端。每个进程固定知识库、作用域和调用者。去掉 `--offline` 后，首次缺少模型时会在后台下载约 639 MB 的权重。普通 CLI 命令仅在显式执行 `model download` 时联网下载。

## Bench · 向量模型选型

**为什么选 Qwen3-Embedding-0.6B？** Mnemo 希望用户换一种说法也能找到原来的知识。在口语、近义表达等 15 个意图用例中，Qwen 通过了 14 个，比另外两款模型多 1 个。选型时也考虑了它对长文本和可变向量维度的支持。它的短板是结果排序，在 440 次常规查询中，BGE-M3 有 415 次能把目标排进前三，Qwen 有 384 次。

| 模型 | 意图用例通过率 | Top-3 命中率 | Top-20 命中率 | 单条向量化 P95 | 模型大小（约） |
|---|---:|---:|---:|---:|---:|
| Qwen3-Embedding-0.6B | **93.3%（14/15）** | 87.3%（384/440） | 97.0%（427/440） | 94.5 ms | 639 MB |
| EmbeddingGemma-300M | 86.7%（13/15） | 92.0%（405/440） | **98.9%（435/440）** | **85.3 ms** | 621 MB |
| BGE-M3 | 86.7%（13/15） | **94.3%（415/440）** | 98.6%（434/440） | 102.4 ms | 1.2 GB |

### 测试方法与范围

2026 年 4 月 19 日，Mnemo 在 Apple Silicon Mac 上使用 Ollama 0.21.0 对 733 条知识进行评测。三款模型均成功生成全部向量。上表指标来自当时的 M0 选型记录与三份原始评测报告，当前 Rust CLI 尚未复测。

- **常规查询**：将标题、摘要和正文拼接后生成向量，按余弦相似度排序。前 3 条或前 20 条中出现任一预期标题即算命中。未使用关键词融合或重排。
- **意图用例**：独立检查前 20 条结果是否包含预期标题或指定标签。16 个用例中，1 个探索性错别字用例不计分。样本较小，单个用例就会改变约 6.7 个百分点。
- **P95**：约 95% 的单条知识向量化请求在该时间内完成。计时范围不含查询检索和结果排序。

## macOS 单文件交付

[保险箱组件](mac-delivery/README.md) 用 Apple Encrypted Archive 加密文件，由系统钥匙串管理每份文件的密钥。用户通过 Mac 本机验证后，File Provider 在文件选择器中提供本次申请的一份材料，授权期 180 秒。Agent 工具只返回别名、标识和状态，具备桌面或文件系统访问权的其他程序仍可能看到已授权的文件。
