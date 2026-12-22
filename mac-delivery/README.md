# Mnemo · macOS 单文件交付体验

仅用于验证合成样本经 Touch ID、File Provider、系统文件选择器到达本机网页的流程。没有接入普通知识库或真实证件，不能用作生产保险库。没有安装浏览器扩展，也无需新建浏览器配置。

## 体验

打开 http://127.0.0.1:18463/ 。首次使用按页面指引在系统设置启用 MnemoDelivery 文件提供程序。返回页面，选择材料并申请，用 Touch ID 确认。点击选择文件，在访达侧栏 Mnemo 位置选中唯一一份 PNG，点击「打开」。若未看到侧栏位置，在文件选择窗口按 ⇧⌘G 输入 ~/Library/CloudStorage/MnemoDelivery-Mnemo 。

网页把文件原始字节上传给本机 Node 服务。服务只接受与原生组件本次生成的样本摘要相同的文件，收到后通知组件清空交付目录。未上传时，授权从生成样本起 180 秒后结束。不同材料每次单独申请，新的申请替换上一次。系统可能缓存文件，授权结束只表示撤下目录项目。

## 开发与复验

需 macOS、Xcode、XcodeGen 和匹配的 Developer ID。将 project.yml、Share.swift、Provider.entitlements、Host.entitlements 中的 YOURTEAMID 统一替换为自己的 Apple 团队 ID。用 xcodegen generate 生成工程，构建 MnemoDelivery scheme。把签名后的 MnemoDelivery.app 安装至 ~/Applications，启动一次注册域。Site/server.mjs 使用本机 Node 标准库，仅绑定 IPv4 回环端口 18463。

在 mac-delivery 目录运行 `node Site/server.mjs` 启动网页服务，按 Ctrl+C 停止。

在页面打开时，也可从本机命令行发起样本申请。请求不需要文件路径，identity 和 company 分别代表两个样本。授权和选择由用户完成。

~~~sh
curl -X POST -H 'Origin: http://127.0.0.1:18463' -H 'X-Mnemo: upload' http://127.0.0.1:18463/request/identity
curl http://127.0.0.1:18463/state
~~~

验收时分别检查拒绝指纹、同一时间只有一项、选错文件不予收件、正确文件的字节数和摘要、收件后目录清空、切换样本及超时撤下。页面状态来自组件回调，不是对 Finder 当前画面的检测。普通本地进程仍可读取用户可访问的文件，本体验没有为外部 Agent 提供系统级隔离。
