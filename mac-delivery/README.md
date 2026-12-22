# Mnemo · macOS 保险箱与文件交付

适用于 macOS 14 及以上。将签名后的 `MnemoDelivery.app` 和 `mnemo` 放在同一目录，保留完整的 app 包。首次使用打开该 app 注册文件提供程序，在系统设置中启用 MnemoDelivery 文件提供程序。用 `mnemo vault init` 检查注册和启用状态，返回 `provider_enabled=true` 后即可申请交付。

## 使用

```sh
mnemo vault init
mnemo vault add --alias "备案材料"
mnemo vault list
mnemo vault request "$ID" --purpose "网站备案"
mnemo vault status
mnemo vault revoke
```

新增时由用户在系统文件选择器中选中一个普通文件。将命令中的 `$ID` 设为返回的标识。申请时由系统执行本人验证，可使用 Touch ID 或系统允许的其他方式。通过后，在原浏览器或应用的文件选择器侧栏打开 Mnemo，选中本次授权的那份文件并确认。无需浏览器扩展。用户仍负责确认网站与上传目标，组件无法验证网站是否收件。

- 同一时间只交付一份材料。新的授权会替换上一次。180 秒后自动撤下，也可手动 revoke。授权期间共享容器包含解密后的临时文件，系统和接收方可能缓存副本。进程意外中断时，已登记的过期授权在下次访问时清理。
- 修改操作为 `vault rename "$ID" --alias "新名称"`、`vault replace "$ID"` 和 `vault remove "$ID"`。均需系统验证。替换重新选文件并生成新密钥，删除后没有回收站。
- 文件使用 Apple Encrypted Archive 流式加密。每个文件一把随机密钥，受本机数据保护钥匙串的 userPresence 约束。普通库只保存库标识和调用事件。加密文件在宿主应用沙盒 Application Support/Vault 中，按库标识和 scope 分开。目录元数据包括别名和扩展名，别名请勿包含证件号。
- 保留原始文件。导入不会删除原件。复制普通库无法迁移保险箱密钥，丢失本机钥匙串或库标识可能导致材料无法取回。
- Agent 通过 MCP 可以查询别名、申请、查看状态和撤销。接口不返回明文、路径和密钥。这里没有提供针对可控制桌面或直接读取已交付文件的 Agent 的操作系统级隔离。用途由申请方填写，请在批准时核实。

## 构建和验证

在本目录运行 `task verify`，需要 Xcode、XcodeGen 和 Task。它执行加解密与篡改拒绝测试，并编译宿主和 File Provider。使用有对应应用标识权限的 Apple 开发者团队运行 `task package TEAM_ID="$TEAM_ID"`，由 Xcode 自动管理开发者描述文件并导出 Developer ID 签名组件到 `../native-cli/dist/`。该步骤会在独立测试组验证单文件替换、撤销、过期清理，用临时密钥确认非交互读取被拒绝，然后删除测试密钥。打包不包含公证、安装或发布。第三方构建需使用自己团队的应用标识和签名配置。

交互验收请先使用无敏感内容的文件，检查拒绝授权、批准后仅出现一份文件、换文件和撤销。旧版 Site 页面仅适用于额外启用 `MNEMO_SAMPLE` 的合成样本构建，默认签名包不处理该页面的请求。
