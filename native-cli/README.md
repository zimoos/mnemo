# Mnemo 原生 CLI

Rust + clap，内嵌 SQLite FTS5 与 jieba-rs 词典。普通库可离线独立运行。知识库路径按 `--data-dir`、`MNEMO_CORE_DIR`、默认值 `~/.mnemo-core` 的顺序选择。

**普通库以明文存储。** --sensitivity 只接受 ordinary，其余值在读取文件和标准输入前拒绝。系统无法识别被当成普通数据提交的证件或密钥。敏感文件通过独立的 [vault 命令](../mac-delivery/README.md) 存入保险箱。不要把秘密放在参数、路径、别名、作用域或调用者标识中。

## 最小用法

下例使用全新目录，示例 ID 以实际返回为准。文件路径应指向已有的普通文件。

~~~sh
mnemo create --title "发布流程" --body "先检查版本"
mnemo add-file ./notes.pdf
mnemo create --title "交付记录" --body "遵循 [[发布流程]]" --attach 1
mnemo search 发布
mnemo get 2
mnemo file 1
mnemo related 2
mnemo update 2 --expected-version 1 --summary "保留交付记录"
mnemo history 2
mnemo events
~~~

- CLI 业务命令输出 JSON。业务错误返回 error.code 和退出码 1。参数解析错误由 clap 处理。--body - 从标准输入读取正文。
- --scope 默认 global，也可指定 project:名称 或 session:标识。所有查询和连接都限定为同一范围。这只是数据分组，不能阻止拥有本机文件权限的程序读库。--actor 是调用者自报的短标识。
- create、update、get、list、history、archive、unarchive、delete 使用稳定 ID。更新和删除校验 --expected-version。重复标题包含归档条目，返回 duplicate_title，避免隐式覆盖。内容完全相同的更新不新增版本。delete 删除全部版本和关系，资源独立保留。
- add-file 接受任意格式的普通文件，按内容去重。--reference 只记录现有路径。files --query 按名称查询，file 取路径与可用状态，rename-file 修改显示名，remove-file 删除未被任何版本使用的资源。修改文件内容时导入新资源再更新 --attach，--clear-files 清空当前附件。托管对象应只读使用，外部引用的内容可随原文件变化。
- link、unlink、related 管理手工关系。正文中的双括号链接在保存时关联同范围已有活跃标题，更新会重算正文关系。附件关系由附件表表达。向量更新会重算语义关系，保留手工关系。
- search 默认使用 hybrid。fts 按标题、摘要、正文、标签和附件名全文检索。vector 仅检索文本向量。不会执行、解析或转码附件。
- events 展示此前已提交的业务调用，包含失败和拒绝。一次调用一条，记录时间、范围、调用者编号、操作、目标编号、对端编号及结果码。命令行解析失败、库打不开和事务无法提交时无法写入库内日志。访问返回路径后的操作不在 CLI 观测范围。


## 本地推理

首次执行以下命令会在所选知识库下创建 `models/`，并返回模型的目标路径。

```sh
export MNEMO_CORE_DIR="$HOME/Mnemo-Dev"
mnemo model status
```

把 `Qwen3-Embedding-0.6B-Q4_K_M.gguf` 放入该目录，保留文件名。再次查询或直接推理即可，无需重启。没有文件时可用 `mnemo model download` 从 cdn.zimoos.com 下载，支持断点续传。已校验通过的文件直接复用，同名无效文件会在新文件校验通过后被替换。

```sh
mnemo model status
mnemo model index
mnemo search "每月订阅费用是多少？" --mode hybrid
printf '%s' '每月订阅费用是多少？' | mnemo model embed
```

| 状态 | 含义 |
|---|---|
| `missing` | 目标文件不存在。其他文件和下载中的 `.part` 文件会被忽略。 |
| `invalid` | 目标不是普通文件，或大小、SHA-256 与指定版本不符。 |
| `ready` | 文件大小和 SHA-256 匹配。首次推理时加载模型。 |

同一 macOS 用户使用同一份可执行文件时，CLI 和 MCP 共享推理与分词资源。每个库仍须有自己的有效模型文件，文件变动时重新检测。`model embed` 从标准输入读取一份 UTF-8 文本，取最后一个 token 的向量，归一化后返回 1024 个数值。超出模型上下文时报 `input_too_long`。

首次打开 v1 库时自动升级。保存知识后在写事务外向量化，长文分段后按长度加权。只保留活跃版本的向量。模型缺失或推理失败不影响已提交的知识，下一次语义搜索或 `model index` 会补齐当前范围的缺项。大库首次检索可提前执行索引命令。

向量检索在当前范围逐条计算余弦相似度。hybrid 用倒数排名融合全文和语义结果，过滤低于 0.45 的语义候选。推理不可用时返回 `effective_mode=fts` 及 `degraded_reason`。指定 vector 时直接报错。纯全文检索不加载模型。

## 关系和反馈

语义相似度达到 0.82 时建立关联，达到 0.95 时标为疑似重复。这些启发式阈值只用于筛选，系统不会自动合并或判断两个说法互相矛盾。可手动标记冲突，核实后用 unlink 解除。

```sh
mnemo link 1 2 --kind contradicts
mnemo feedback 2 --expected-version 2 outdated
mnemo review
mnemo unlink 1 2 --kind contradicts
```

每位调用者对同一版本保留一次反馈，支持 helpful、misleading 和 outdated。反馈影响排序的幅度最多为 10%。新版本不继承旧评分。review 汇总当前活跃条目的负面反馈、疑似重复和显式冲突。

## Agent 接入

支持 stdio MCP。以下配置适用于使用 mcpServers 的客户端，替换为实际绝对路径。不同客户端可共用目录和范围，分别指定 actor。去掉 `--offline` 后，缺少模型时 MCP 会启动后台下载。下载期间可用全文检索。

```json
{
  "mcpServers": {
    "mnemo": {
      "command": "/absolute/path/to/mnemo",
      "args": ["--data-dir", "/absolute/path/to/library", "--scope", "project:notes", "--actor", "editor", "mcp", "--offline"]
    }
  }
}
```

工具包括 search、get_knowledge、create_knowledge、update_knowledge、history、related、link、feedback_knowledge、review、files、file，以及 vault_list、vault_request、vault_status、vault_revoke。MCP 给 Agent 提供先检索、再按版本保存已确认事实的指引。是否调用由客户端和 Agent 决定。Mnemo 不监听对话，不自动修改任何客户端配置。

### 多个 Agent 同时使用

把所有客户端的 command 指向同一份二进制文件。各自复制安装的二进制文件、不同系统用户和无法访问同一临时目录的沙盒不共享计算。每个 stdio 连接仍有一个进程，调用者、作用域、数据库与操作留痕分别处理。

- 先使用某项计算的进程负责该项工作，其他进程通过用户私有目录内的 Unix 套接字发送普通文本。推理和分词分别排队，连续相同查询复用向量，检索结果每次根据当前库重新计算。同一库的索引补建任务会依次检查缺项。
- 空闲 60 秒后释放权重、查询向量和词典，保留等待连接的线程。进程退出后下一次请求自动接手。只允许在连接中断时重试纯计算。知识写入和保险箱操作不经过这条通道。
- 关闭输入管道后 MCP 退出。如果启动器退出但其他进程仍持有输入管道，MCP 每 3 秒检查一次父进程变化，结束运行时最多再等待 2 秒。启动器仍负责回收自己的直接子进程。
- 避免将不同信任级别的任务放在同一个系统用户下。共享计算的进程可以接触收到的普通文本，scope 只对知识分组。敏感内容使用独立保险箱。

## 本机开发与自动清理

在 macOS 的 native-cli 目录使用 [Task](https://taskfile.dev/docs/installation/)（已验证 go-task 3.55.0）执行构建。运行 Mnemo 二进制本身不需要 Task。

| 命令 | 工作 |
|---|---|
| task check | 格式检查、Clippy |
| task test | 运行测试 |
| task build | 构建并保留 dist/mnemo |
| task verify | 在一次临时构建中完成以上步骤，推荐使用 |

测试使用独立临时库，覆盖反复连接、关闭与父进程异常退出。设置 `MNEMO_TEST_GGUF` 为本地模型的绝对路径，再运行 `task verify` 会额外执行真实推理、语义索引生命周期和多进程故障接手测试。

每次调用使用独立的临时目录。成功、编译错误或测试失败时都执行清理，保留交付文件、依赖下载缓存及其他任务目录。下一次构建会重新编译依赖。直接运行 cargo 命令不触发该清理。强制杀进程或断电后可能残留 .mnemo-build.*，需核对活动进程后再清理。
