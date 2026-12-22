# Mnemo

Mnemo 是一个面向用户和 Agent 的本地知识库。通过命令行管理文本和任意格式的附件，按版本查看修改，手动建立关系，或用正文中的 `[[标题]]` 自动关联已有条目。调用记录只保留操作、标识和结果等简短信息。

## 使用 CLI

在 Windows、macOS 或 Linux 上，安装 Rust 工具链后即可从源码构建。编译后的 CLI 可独立使用，无需 Python 或外部数据库。

```sh
cd native-cli
cargo build --locked --release
./target/release/mnemo --help
```

Windows 下运行 `target\release\mnemo.exe --help`。macOS 开发者也可用 `task verify` 完成检查、测试和构建，自动清理临时产物，保留 `dist/mnemo`。

[CLI 使用说明](native-cli/README.md) · [MIT 许可证](LICENSE)

## 存储与检索

Rust 和 clap 提供命令行接口，内嵌 SQLite FTS5 配合 jieba-rs 实现中文全文检索。Qwen3-Embedding-0.6B 是后续向量检索的候选模型，当前版本未接入推理，也不包含模型权重。

普通库明文存储，默认目录为 `~/.mnemo-core`。请勿存入密钥、真实证件或其他敏感材料。

## macOS 单文件交付

[独立的 macOS 示例](mac-delivery/README.md) 使用 Touch ID 和 File Provider，让用户在系统文件选择器中看到本次申请的一份合成样本。示例与普通库分开运行，尚未实现加密保险库或 Agent 进程隔离。
