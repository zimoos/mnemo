# Mnemo 原生 CLI

Rust + clap，内嵌 SQLite FTS5 与 jieba-rs 词典。普通库可离线独立运行。知识库路径按 `--data-dir`、`MNEMO_CORE_DIR`、默认值 `~/.mnemo-core` 的顺序选择。

**只存普通数据。** 普通库以明文存储。--sensitivity 只接受 ordinary，其余值在读取文件和标准输入前拒绝。系统无法识别被当成普通数据提交的证件或密钥。不要把秘密放在参数、路径、作用域或调用者标识中。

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

- 所有命令输出 JSON。业务错误返回 error.code 和退出码 1。参数解析错误由 clap 处理。--body - 从标准输入读取正文。
- --scope 默认 global，也可指定 project:名称 或 session:标识。所有查询和连接都限定为同一范围。这只是数据分组，不能阻止拥有本机文件权限的程序读库。--actor 是调用者自报的短标识。
- create、update、get、list、history、archive、unarchive、delete 使用稳定 ID。更新和删除校验 --expected-version。重复标题包含归档条目，返回 duplicate_title，避免隐式覆盖。内容完全相同的更新不新增版本。delete 删除全部版本和关系，资源独立保留。
- add-file 接受任意格式的普通文件，按内容去重。--reference 只记录现有路径。files --query 按名称查询，file 取路径与可用状态，rename-file 修改显示名，remove-file 删除未被任何版本使用的资源。修改文件内容时导入新资源再更新 --attach，--clear-files 清空当前附件。托管对象应只读使用，外部引用的内容可随原文件变化。
- link、unlink、related 管理手工关系。正文中的双括号链接在保存时关联同范围已有活跃标题，更新会重算正文关系。附件关系由附件表表达，不再复制一条图谱边。尚未实现语义推断或共同访问建边。
- search 按标题、摘要、正文、标签和附件名全文检索。hybrid 明示降级，vector 返回 model_unavailable。不会执行、解析或转码附件。
- events 展示此前已提交的业务调用，包含失败和拒绝。一次调用一条，记录时间、范围、调用者编号、操作、目标编号、对端编号及结果码。命令行解析失败、库打不开和事务无法提交时无法写入库内日志。访问返回路径后的操作不在 CLI 观测范围。
- 在 native-cli 目录运行 cargo test --locked。测试只用临时目录。


## 本地推理

首次执行以下命令会在所选知识库下创建 `models/`，并返回模型的目标路径。

```sh
export MNEMO_CORE_DIR="$HOME/Mnemo-Dev"
mnemo model status
```

把 `Qwen3-Embedding-0.6B-Q4_K_M.gguf` 放入该目录，保留文件名。再次查询或直接推理即可，无需重启。切换知识库时只查新目录。CLI 不会自动下载或覆盖已有文件。

```sh
mnemo model status
printf '%s' '每月订阅费用是多少？' | mnemo model embed
```

| 状态 | 含义 |
|---|---|
| `missing` | 目标文件不存在。其他文件和下载中的 `.part` 文件会被忽略。 |
| `invalid` | 目标不是普通文件，或大小、SHA-256 与指定版本不符。 |
| `ready` | 模型文件完整。实际加载和推理发生在 `model embed`。 |

模型状态直接取自文件，每次模型命令都会重新检查。普通读写和全文检索不扫描权重。推理模块使用内嵌 llama.cpp，优先使用 Metal。每次从标准输入读取一份 UTF-8 文本，取最后一个 token 的向量，按 L2 范数归一化后返回 1024 个数值。超出模型上下文时报 `input_too_long`。每个 CLI 进程独立加载并释放模型，没有常驻服务。推理在 SQLite 写事务外执行，事件表只记录调用信息和结果码。

## 本机开发与自动清理

在 macOS 的 native-cli 目录使用 [Task](https://taskfile.dev/docs/installation/)（已验证 go-task 3.55.0）执行构建。运行 Mnemo 二进制本身不需要 Task。

| 命令 | 工作 |
|---|---|
| task check | 格式检查、Clippy |
| task test | 运行测试 |
| task build | 构建并保留 dist/mnemo |
| task verify | 在一次临时构建中完成以上步骤，推荐使用 |

每次调用使用独立的临时目录。成功、编译错误或测试失败时都执行清理，保留交付文件、依赖下载缓存及其他任务目录。下一次构建会重新编译依赖。直接运行 cargo 命令不触发该清理。强制杀进程或断电后可能残留 .mnemo-build.*，需核对活动进程后再清理。
