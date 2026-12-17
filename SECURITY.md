# 安全与隐私说明

## 本地数据

- 默认数据目录为 `%LOCALAPPDATA%\PulseDesk`。主配置和系统代理恢复快照使用 Windows DPAPI 加密。同一 Windows 用户下运行的程序仍可能读取这些数据。
- 本地代理、内核端口及指标端口仅绑定回环地址。能够访问本机回环端口的其他进程也可能使用它们。
- 内核配置通过标准输入传递。导入前请自行核验 v2rayN 目录中内核二进制文件的来源，程序会启动这些文件。
- 测速缓存和导出报告可能包含时间、线路索引和性能信息。请勿将本地数据目录、日志、截图或备份提交到仓库。

## 外部请求

测速与可用性探测会访问 Google、Gstatic、Cloudflare 和 CacheFly 的公共端点。订阅更新会访问用户提供的 HTTPS 地址。开启 Codex 保护后，会访问 ChatGPT 服务并调用本机的 `codex doctor --network-only`。客户端通过进程归属和字节传输进度判断连接状态，不解密 Codex TLS 流量。

## 发布检查

首次发布仅包含源码、构建文件、测试程序、应用图标及通用说明。单元测试中使用的示例账号、节点链接和网段均为虚构数据。

建议在每次发布前针对最终提交重复运行以下检查，并人工复核配置、截图、二进制文件和提交署名。

```powershell
git ls-files
git log --format="%h %an <%ae>"
gitleaks git . --redact
cargo audit
cargo tree --locked --target x86_64-pc-windows-msvc
```

依赖核查使用 [RustSec 公告库](https://rustsec.org/)，密钥检测使用 [Gitleaks](https://github.com/gitleaks/gitleaks)。依赖锁文件可能包含其他平台使用的包。核对公告时要检查实际构建目标和版本。静态检查无法覆盖所有运行时行为，外部内核和用户提供的配置需要独立评估。

如需反馈安全问题，请使用脱敏的最小复现信息。请勿贴出完整订阅链接、鉴权信息、节点密钥、账号信息或真实配置文件。
