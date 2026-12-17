<p align="center"><img src="assets/PulseDesk.svg" width="88" alt="PulseDesk"></p>

# PulseDesk

**独立运行 · 多订阅同时使用 · 1 主 2 热备自动无感切换 · Codex 专项优化**

PulseDesk 是一款用 Rust 编写的 Windows 代理客户端。你可以把多个订阅的节点放在同一个列表里测速和选用。主节点超时或断线时，客户端会复验热备，自动为新连接切换出口，本地代理端口保持不变。

**[下载 v0.6.0 Windows x64 客户端](https://github.com/daewaf/PulseDesk/releases/download/v0.6.0/PulseDesk-0.6.0-Windows-x64.exe)**　·　[含说明的 ZIP](https://github.com/daewaf/PulseDesk/releases/download/v0.6.0/PulseDesk-0.6.0-Windows-x64.zip)　·　[SHA-256 校验值](https://github.com/daewaf/PulseDesk/releases/download/v0.6.0/SHA256SUMS.txt)　·　[发布说明](https://github.com/daewaf/PulseDesk/releases/tag/v0.6.0)

**无需安装 v2rayN。** 运行环境为 Windows x64 和 WebView2 Runtime。首次打开会自动下载约 50 MB 的官方内核和地理数据。准备一个自己的 HTTPS 订阅即可开始。发布包不附带订阅、节点或第三方内核。

## v0.6.0 亮点

| 功能 | 如何使用 |
| --- | --- |
| **独立启动** | 首次运行自动准备 Xray 和 sing-box。粘贴订阅后，客户端并发探测节点并优选可用线路。 |
| **在线更新内核** | 打开「设置 → 检查并更新内核」。新版本通过校验、自检和当前节点试连后生效。 |
| **多订阅同时使用** | 在「订阅」中勾选多组，点「应用选择」。可按来源搜索、统一测速、跨订阅切换。各订阅独立更新，选择会自动保存。 |
| **1 主 2 热备自动无感切换** | 打开「智能无感」。平时由一个主节点转发流量，两个独立热备持续接受检查。优先补齐可用热备，再尝试分散到不同服务器和订阅。 |
| **Codex 专项优化** | 开启「Codex 智能保护」。新热备必须通过 Codex HTTP 和 Responses WebSocket 握手验证，网页能打开仍不足以判定 Codex 可用。 |

### 热备怎么选

- 每批最多并行初筛 16 个候选，结合近期连通记录、Codex 验证结果、延迟、稳定性和订阅来源排序。切换订阅后仍能复用相同节点的历史成绩。
- 最多保留 8 个初筛候选供后续补位。失败节点单独冷却，其他候选可继续验证。只有独立连接验证通过的热备才能接管流量。
- 「订阅」页显示从本轮筛选开始到第一个热备就绪、两个热备同时就绪的时间。「连接」页显示实时就绪数量。实际耗时取决于节点和网络状态。

### Codex 什么时候切换

| 场景 | 处理方式 |
| --- | --- |
| 网页能打开，Codex 却连不上 | 连续两次完整诊断确认连接故障，且热备通过复验后切换。 |
| Codex 正在思考或连接空闲 | 空闲不计时。等待回复达到静默阈值时仅触发复查，默认阈值为 10 秒。网络正常就继续等待。 |
| 单条连接持续写入阻塞 | 持续写入阻塞且无回包达到阈值时复验热备。切换时只让仍阻塞的连接重试，保留其他健康连接。 |

「无感」指无需手动选择节点或修改代理地址。已有 TCP 会话无法迁移，正在生成的回复仍可能短暂重连。

## 快速开始

1. 运行 EXE，或解压 ZIP 后启动 `PulseDesk.exe`。升级前请先完全退出旧版。已有配置和完整内核会继续使用。
2. 首次使用时等待内核就绪，填写订阅名称并粘贴 HTTPS 地址，点击「添加订阅并优选节点」。也可以展开「已有 v2rayN 配置」导入。
3. 在「订阅」中勾选需要的订阅并点「应用选择」。点「单独使用」可切回一个订阅。
4. 确认节点可用后退出原代理客户端，在「连接」页核对监听端口，按需开启「系统代理」和「智能无感」。
5. 使用 Codex 时，请先安装并登录 Windows 版 Codex，再打开「Codex 智能保护」。检查「2 / 2 就绪」和「WebSocket 已验证」。只有实际经过 PulseDesk 的连接受保护。

## 内核下载与更新

- 首次安装使用 [版本清单](assets/cores.lock) 中固定的 [Xray v26.11.9](https://github.com/XTLS/Xray-core/releases/tag/v26.11.9) 和 [sing-box v1.14.9](https://github.com/SagerNet/sing-box/releases/tag/v1.14.9)。内核和地理数据安装在 `%LOCALAPPDATA%\PulseDesk\runtime`，文件齐全时启动无需联网检查版本。
- 如果 Windows 已设置本机 HTTP 代理，首次下载会尝试使用它。下载失败可切换直连后重试。若无法访问 GitHub，可在能联网的设备上从上述官方页面下载 `Xray-windows-64.zip` 和 `sing-box-1.14.9-windows-amd64.zip`，原样放进 `%LOCALAPPDATA%\PulseDesk\downloads`，再点「重新准备内核」。本地文件同样要通过大小与 SHA-256 校验。
- 在「设置」中查看版本并手动检查更新。默认走当前节点，也可选择「Windows 本机代理」或「直连下载」。下载和自检时当前线路继续工作。新内核独立安装，试连失败时保留旧版本。GitHub 限流时可能暂时无法确认最新版本。
- 在「订阅」页可以再次导入 v2rayN。确认后将覆盖 PulseDesk 本地订阅、节点、分流和 DNS，请先检查是否有需要保留的配置。

## 主要功能

- **节点与测速**　切换节点，批量测试连接延迟，按延迟筛选后测速或全量测速。
- **订阅与分流**　管理 HTTPS 订阅、分流规则、DNS 和 Windows 用户代理。切换分组时首选节点连接失败，会尝试组内其他线路，验证通过后再切换。
- **流量监控**　显示当前出口的上下行速率、累计流量及最近 60 秒曲线。

## 支持的订阅

打开「订阅」并添加 HTTPS 链接，支持逐行分享链接和整份 Base64 编码。移除正在使用的订阅前，请先取消勾选并应用。只增加订阅且保留当前主节点时，无需重连。

启动图形客户端时可选用 `--all-subscriptions` 启用所有包含节点的订阅，或用 `--system-proxy` 在验证当前节点后接管 Windows 系统代理。两者均需显式指定，订阅选择会在本机保存。

| 协议 | 支持范围 |
| --- | --- |
| Trojan | 默认使用 TLS，支持 TCP、WebSocket、gRPC 和 HTTPUpgrade |
| Shadowsocks（SS） | SIP002、旧式 Base64 链接、常用 AEAD 和 SS2022。暂不加载外部插件 |
| VMess | Base64 JSON 和 UUID 分享链接，使用 AEAD（alterId 为 0），支持 TCP、WebSocket、gRPC 和 HTTPUpgrade |
| VLESS | TCP + REALITY、WebSocket + TLS |
| Hysteria2 | 支持 hy2 和 hysteria2 链接 |

部分链接无法解析时，订阅卡片会列出跳过数量和主要原因。对于返回网页、Clash YAML、JSON、无效凭据或限流的订阅源，请根据提示更换订阅格式、核对地址或稍后重试。订阅导入保留证书校验，要求忽略证书错误的节点可能无法连接。

## 从源码运行

PulseDesk 使用 Rust、Tao、Wry 和 WebView2 构建。编译需要 Windows x64、Rust MSVC 工具链、Visual Studio C++ 生成工具、Windows SDK 和 WebView2 Runtime。建议使用 Rust 1.91.1 或更高版本。

```powershell
.\build.ps1
.\PulseDesk.exe
```

可选迁移方式为首次运行时指定 `PulseDesk.exe --root "C:\Apps\v2rayN"`。程序只读导入 `guiConfigs` 中的配置和数据库。无需复制 v2rayN 的 `bin` 文件夹。

支持从 v2rayN 7.x 导入上表中的协议。导入后配置独立保存，不会与 v2rayN 双向同步。暂未支持 TUN、PAC 和完整的 Clash 配置导入。

如果要接管 Windows 用户代理，请先退出原代理客户端，在「连接」页确认实际端口和节点状态，再开启「系统代理」。正常关闭时程序会尝试恢复原设置。仅使用本地代理时可保持开关关闭。

## 命令行测速

请先在图形界面完成内核安装和订阅添加或配置导入。

```powershell
.\PulseDesk.exe --mode latency --out .\latency.json | Out-String
.\PulseDesk.exe --mode smart --remember | Out-String
.\PulseDesk.exe --mode full --out .\batch.json | Out-String
```

测速会使用当前订阅的流量。智能模式优先测试低延迟节点，全量模式会对更多可用节点发起下载请求。

## 验证

```powershell
cargo fmt --check
cargo clippy --locked --release --all-targets -- -D warnings
cargo test --locked --release
cargo build --locked --release
```

常规单元测试不要求真实订阅。已安装本机 Xray 运行环境时，可用 `cargo test --locked --release protocol_loopback -- --ignored` 测试 Trojan、Shadowsocks 和 VMess 双端通信。标有 `#[ignore]` 的联网测试需在隔离环境中按需执行。可使用 `./tests/verify-codex.ps1 -Case stall` 复测长等待和写入阻塞。该脚本需要已有的本机智能无感配置、可用的 Codex CLI 和 Python 3，会临时复制加密配置并发起网络诊断。

Windows 图标已随构建嵌入。只在修改 SVG 原稿后需要安装 Node.js、`playwright-core` 和 Edge，然后执行 `node assets/export-icon.cjs`。

有关本地存储、网络请求和发布检查，参见[安全与隐私说明](SECURITY.md)。
