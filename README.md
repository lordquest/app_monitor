# App Monitor · 跨平台软件追踪下载器

<img src="assets/icon.png" width="72" align="right" alt="App Monitor 图标">

**简体中文** · [English](README.en.md)

![release](https://img.shields.io/github/v/release/lordquest/app_monitor?label=release)
![build](https://img.shields.io/github/actions/workflow/status/lordquest/app_monitor/release.yml?label=build)
![license](https://img.shields.io/github/license/lordquest/app_monitor)

用 Rust + GPUI 写的桌面小工具：**给它一堆「网站 / 仓库 + 软件名」，它替你盯着最新版本**，把版本号、发布时间、更新说明和下载直链整理到一张卡片上，你决定要不要下，它负责下（断点续传 + SHA-256 校验）。

![概览](docs/screenshot-overview.png)

```
┌───────────────┬──────────────────────────────────────────────────────┐
│ App Monitor   │ 跨平台软件追踪下载器 · 9 个追踪项 · 队列 1           │
├───────────────┼──────────────────────────────────────────────────────┤
│ 追踪列表    9 │ nyaterm                       已是最新               │
│ GitHub 项目 3 │ GitHub 项目 · nyakang/nyaterm · GitHub Releases      │
│  deepxcode    │ 概览 │ 更新说明 │ 历史版本                           │
│  █████░░░░░░  │ ┌──────────────────────────────────────────────────┐ │
│  nyaterm      │ │ 最新版本  1.3.0       ⚠ 另有预发布 2.0.0-preview │ │
│  strata       │ │ 更新摘要 …                                       │ │
│ 软件站      4 │ │ 下载文件 17 个：windows_x64.msi · 24.8 MB · sha… │ │
│               │ └──────────────────────────────────────────────────┘ │
└───────────────┴──────────────────────────────────────────────────────┘
```

下载进度只出现在左侧对应条目下面那条细进度条上；想知道已下载多少、多快，把鼠标停上去
就浮出详情卡。底部队列默认收起，点顶栏的「下载队列 N」才展开。

![下载中：列表里一条进度条，悬停看明细](docs/screenshot-download.png)
![下载队列：点顶栏按钮才展开](docs/screenshot-queue.png)
![添加追踪](docs/screenshot-add.png)
![设置：语言与界面缩放](docs/screenshot-settings.png)
![英文界面](docs/screenshot-en.png)
![日文界面](docs/screenshot-ja.png)
![拖选正文即可复制](docs/screenshot-select.png)
![右键菜单：复制 / 全选 / 取消选择](docs/screenshot-context-menu.png)
![有更新可以标为已读](docs/screenshot-updates.png)

## 下载（预编译）

从 [Releases](https://github.com/lordquest/app_monitor/releases) 直接下载，解压即用：

| 平台 | 文件 |
| --- | --- |
| Windows x64 | `app-monitor-v0.2.8-windows-x64.zip`（`app-monitor.exe`，需要 Windows 10 及以上） |
| Linux x64 | `app-monitor-v0.2.8-linux-x64.tar.gz`（需 X11/Wayland + Vulkan 驱动） |
| macOS arm64（Apple Silicon） | `app-monitor-v0.2.8-macos-arm64.tar.gz`（未签名，首次运行如被拦截执行 `xattr -d com.apple.quarantine ./app-monitor`） |

Windows 版可执行文件已在 Windows 上自测；Linux / macOS 二进制来自 GitHub Actions 同一份源码构建。版本号见 tag，本仓库目前对应 `0.2.8`。

## 特性

- **智能解析粘贴内容**：一行一个「地址 或 软件名」，自动判断是 GitHub 仓库、软件站首页下的产品名、还是具体文章页；重复项自动去重。
- **多来源解析**
  - GitHub：`releases.atom` + `releases/expanded_assets/<tag>` 解析（不消耗 REST API 配额），REST API 作为私有库/异常回退。
  - 软件站（WordPress/ZBlog 系）：站内搜索 `?s=<关键词>` → 结果打分 → 抓文章正文 → 抽出下载链接、版本号、更新说明。
  - 单篇文章：直接解析该页面。
- **版本看得懂**：优先稳定版；同仓库里混杂的 sub-crate 发布（`ignore-0.4.33`）会被降权。
- **多版本候选标签**：一个仓库同时存在多条发布线时（如 nyaterm 的稳定 `1.3.0` 与预览 `2.0.0-preview.7`），详情页版本卡片右下角会列出最多 3 个候选标签，点一下就切换成该版本的文件清单与更新说明，预览版用橙色标出；每天自动出包的项目（`nightly-20261031`）同样并列一条，标签直接写 `Nightly`。
- **有更新可以标为已读**：新版本比「上次看过的版本」新时，列表里是橙色 `↑ 新版本 x.y.z`、顶栏是 `N 项有更新`。看过之后可以点详情页的「标为已读」，或者用顶栏的「全部标为已读」一次清完；标记只改「看到哪一版」，详情页仍显示最新版，等下一次上游真的发新版才会重新提醒。
- **下载器**：`Range` 断点续传、`.part` 临时文件、暂停/继续/取消/重试、并发上限、完成后 SHA-256 校验（GitHub 会公布每个附件摘要）。
- **大文件分片并发 + GitHub 自动选最快的源**：4 MiB 以上且支持 `Range` 的文件拆成 4–8 片并行下载；GitHub Release 资产在开始前会并发测速（官方 + 镜像候选），只接受 `206`、文件大小相同、开头字节摘要一致的那个源，选当前最快的；某片走镜像失败时立即切回官方地址续上，完成后统一做 SHA-256 校验。只有带官方摘要的 GitHub 资产才允许走镜像（防止第三方篡改）。`AM_NO_MIRROR=1` 可关闭镜像（官方多连接仍保留）。
- **每个能带走的东西都有按钮**：附件行的「直链 / 页面」标签本身就是动作（点了就下载 / 开浏览器），旁边还有「复制」拿链接；版本卡片可以「复制版本」「复制链接」，「更新说明」可以「复制全文」——版本号、文件名这类小字仍然只能靠按钮（正文本身能拖选，见两条之后）。
- **中 / 英 / 日 / 韩 四种界面 + 界面缩放**：顶栏最右侧是一颗语言下拉按钮，按钮上写着当前语言自己的名字，点开才列出「跟随系统 / 中文 / English / 日本語 / 한국어」；选了立刻生效并写进 `config.json`。语言只会越加越多，一排平铺的小格迟早把顶栏撑满，所以收成下拉。`lang` 留空则跟随系统语言（第一次启动就是这样，Windows 认中文、日文、韩文，其余英文）。字号可在 80%–180% 之间按 10% 调整，高 DPI 屏上不再费眼（默认字号也比 v0.1 大一号）。
- **浅色 / 深色 / 跟随系统**：设置里「外观」三选一，点了立刻换色并写进 `config.json` 的 `theme`（`light` / `dark` / 留空）。留空即跟随系统：Windows 看系统「应用模式」，macOS 看系统外观，系统一切换界面立刻跟上，不用重启。深色是同一组语义槽位的深色取值（底 `#0E1116` / 卡片 `#161A21`），状态色亮一档，对比度按 WCAG 逐对校验；Windows 原生标题栏也跟着应用主题走（系统浅、应用深时不会留一条白边）。
- **概览正文可以拖选复制**：GPUI 没有文本选中能力，这里用它的排版结果自己实现了高亮与命中（见下文），拖完松手就直接进剪贴板；想显式一点就在选区上右键，菜单里有「复制 / 全选 / 取消选择」，复制后选区还留着，可以接着再选。
- **历史与进度**：下载中的条目在左侧列表里自带一条细进度条，鼠标停上去浮出已下载量 / 速度 / 状态；完整队列（暂停、继续、取消、重试、打开文件或目录）收在顶栏「下载队列 N」后面，点开才占地方，再点收起；另有历史记录页（成功/失败、校验结果、打开文件/目录）。
- **便携**：数据默认写在 exe 同级的 `app_monitor_data/`，整个目录拷走即迁移。

## 快速开始

```bash
cargo run            # 开发运行（Windows 需要 10 及以上；界面走 D3D11）
cargo run --release  # 发布运行
```

Windows 上如果 `cargo build --release` 报 `cl.exe exit code 2`（MSVC 环境探测被策略拦截），用自带包装脚本：

```bat
build-release.cmd
```

产物：`target/release/app-monitor.exe`，数据在 `target/release/app_monitor_data/`。

Windows 版通过 `.cargo/config.toml` 里的 `-C target-feature=+crt-static` 静态链接 MSVC 运行库（`/MT`），
二进制不依赖 `VCRUNTIME140.dll` / `api-ms-win-crt-*.dll`，在没装 VC++ 运行库的机器上也能直接双击运行，
代价是体积增加约 200KB。Linux / macOS 构建不受该配置影响。

### 自动发布（GitHub Actions）

`.github/workflows/release.yml` 在三个 runner 上并行 `cargo build --release`（Windows x64 / Linux x64 / macOS arm64），并把产物打包上传：

```bash
git tag -a v0.2.8 -m "app-monitor v0.2.8"   # 打 tag 即触发构建 + 发布 Release
git push origin v0.2.8
```

- 打 `v*` tag → 构建完成后自动创建 Release 并挂上三平台附件（含 `README.md` / `LICENSE`）。
- 在 Actions 页面手动 `Run workflow` → 只构建并保留 artifact（14 天），不发布，方便先验证。
- 构建使用 `Swatinem/rust-cache`，Linux 侧自动安装 GPUI 需要的 X11 / Wayland / fontconfig /
  freetype / Vulkan 开发包。
- 公开仓库的 Actions 分钟数不额外计费；release 附件按仓库流量计算。

首次启动会用内置的默认清单播种（就是本项目的示例清单），按 `Ctrl+N` 可以粘贴自己的清单。

## 支持的输入语法

粘贴框里一行一条，混着写也行：

```
https://github.com/itmisx/deepx-code  deepxcode          # 仓库 + 昵称
https://github.com/hooke007/mpv_PlayKit/releases  mpv-lazy @scene#54:"日常开发"
                                                          # @scene#N:"分组名" 给上面这条打分组
https://www.423down.com/                                  # 站点根，开启「站内搜索」上下文
CrystalDiskInfo                                           # ↓ 之后每行都是该站的搜索关键词
微信电脑版
7-Zip
https://masuit.org/                                       # 懒得勤快的博客（站内搜索 /search?wd=）
HWiNFO
https://www.pc528.net/
Windows11 26H2  不忘初心游戏版
https://www.423down.com/5228.html 7-Zip                    # 具体文章页
```

规则：

- 含 URL 的行会切换「当前上下文」；紧随其后的裸文本行都归属这个站点。
- `@scene#54:"日常开发"` / `@scene#7:工具` 引号可省；单独成行时，作用于**下一行**。
- 以 `#` 或 `//` 开头的行是注释。

## 各来源的解析策略

| 来源 | 做法 | 说明 |
| --- | --- | --- |
| GitHub 仓库 | `releases.atom` → 最新条目 → `releases/expanded_assets/<tag>` | 附件大小、上传日期、`sha256:` 摘要都在片段里；跳过 `.json/.blockmap/.yml` 之类的更新清单 |
| 软件站 | `?s=<关键词>` 搜索 → 标题打分 → 文章正文 | 打分含中文 bigram、同义词（电脑版→pc版）、惩罚词（补丁/插件/注册机/旧版…），避免抓成「XX 补丁」 |
| 423down | 同上；`/go.php?url=<base64>` 自行解码成真实网盘地址 | |
| pc528 | 同上；首次 403 + `Set-Cookie` 挑战会自动重试一次 | 下载区需登录，卡片上会提示 |
| masuit.org | 站内搜索走 `/search?wd=<关键词>`，结果为 `article-card` 卡片（无 `<h2>`） | 只给蓝奏云链接，下载需在浏览器打开 |
| 通用 | 文章正文按 `entry-content` 等容器切片，锚点分类为 直链 / 网页 / 网盘 | 直链按「当前系统 > 未知 > 其它系统」排序，附件摘要类文件排在后面 |

## 多版本候选（版本线）

![版本候选](docs/screenshot-versions-preview.png)

同一仓库的不同发布线会被收进「版本候选」，最多 3 个标签，避免把预览版只写在一行警告里：

| 例子 | 候选 | 说明 |
| --- | --- | --- |
| `nyaterm` | `1.3.0 稳定` / `2.0.0-preview.7 预览` / `1.2.12 稳定` | 稳定版仍为「最新版本」，预览版以橙色标签并列 |
| `ARMSX2` | `2.9.1 稳定` / `nightly 20261031` / `2.8.4 稳定` | 每晚一个 `nightly-YYYYMMDD`，整条夜构建线只占一个标签，取最新那一晚 |
| `mpv_PlayKit` | 只有 1 个 | 日期式 tag（`20260510`）属于同一条线，不会一天一个标签 |
| `deepx-code` | 只有 1 个 | `0.2.x` 是同一 line，旧版本只在「历史版本」里看 |

规则：按 `主版本.次版本` 归并同一条线（`2.0.0-preview.7` → `2.0`），每条线只保留最新一条；稳定版排第一，其次是预览线，再是其它线。切换标签只影响显示与下载目标，`seen_version`（更新提示）始终以稳定版为准。

### 滚动构建（nightly / snapshot）

![夜构建作为候选版本](docs/screenshot-nightly.png)

每天自动出包的项目，tag 不是版本号而是「频道 + 日期」：`nightly-20261031`、`snapshot-2026.10`。这类 tag 按**频道**归并，不按日期：

- 频道名打头（`nightly-…`、`snapshot-…`、`canary-…`），或前缀后面紧跟日期（`build-20261031`）的 tag，算作滚动构建；`ignore-0.4.33`（子 crate 版本）、`mpv-lazy-20241013`（日期不在连字符后）不会被误判。
- 它们**不再**被当作「别的 crate 的发布」降权踢出候选——之前正是这条规则让 ARMSX2 的夜构建只剩一行「另有更新的预发布版本」的提示。
- 同一频道只留最新一条（否则一天一个标签），排在稳定版之后，橙色标签直接写频道名 `Nightly`。
- 「历史版本」里不列滚动构建：八条全是夜构建会把真正的版本埋掉；只发夜构建的仓库例外。
- 版本串按 `nightly 20261031` 显示，前面的 `v` 只加给数字版本号。

## 下载行为

- 直链（`.exe/.zip/.msi/.7z/.dmg/.tar.gz`…）排队下载到 `<下载目录>/<软件名>/<版本>/`，重名自动加 ` (1)`。
- 网盘链接、网页跳转链接不会偷偷下，只在浏览器打开（`打开链接`）。
- 下载请求会带上来源页 `Referer` 与站内 Cookie（部分站点防盗链）。
- **大文件不设总时限**：下载客户端只有 15s 连接超时 + 30s「读停顿」检测，传输本身不限时长（174MB 在 2MB/s 下要 90s，卡总时限会把正常下载掐断）。页面解析仍保留 55s 总时限。
- **断流自动续传**：中途读超时、对端提前关闭连接时，任务内部带 `Range` 自动接着下（连续 3 次毫无进展或累计 20 次才判定失败），不需要手点「继续」。
- **分片并发**：4 MiB 以上、服务端对 `Range` 返回 `206` 且总大小可信的文件，按 4–8 个连接分段下载（16 MiB 以上 6 个，64 MiB 以上 8 个，其余 4 个），在同一个 `.part` 里按偏移写。断点元数据升级到 v2，记录每片已完成字节：暂停或中断后继续时只补各片未完成的部分；旧版单流断点仍按原方式从文件末尾续传。任何一步探测失败都会原样退回单流下载（如服务端忽略 `Range`）。
- **GitHub 自动选源**：下载 GitHub Release 资产时，先用 `Range: bytes=0-131071` 在一小段数据上并发测速：官方与一组镜像（`gh-proxy.org`、`gh-proxy.com`、`ghproxy.imciel.com` 等）同时跑，3 秒内拿到的样本里挑吞吐最高的；官方与最快镜像差距在 10% 以内时优先官方。镜像必须和官方同大小、开头 128 KiB 摘要一致才可用；官方探测不通时（有 SHA-256 兜底）也可直接走镜像。某个分片从镜像拿不到正确响应会立刻改用官方地址续下这一片；最终文件仍以 GitHub 公布的 SHA-256 为准，不一致直接删除。
- 已完成任务可 `打开文件` / `打开目录`；失败任务可 `重试`；已结束任务可一键清空。

## 数据文件

`app_monitor_data/`（exe 同级；不可写时回退到系统数据目录）：

| 文件 | 内容 |
| --- | --- |
| `config.json` | 下载目录、GitHub Token、代理、并发数、自动检查开关/间隔 |
| `tracks.json` | 追踪清单与最近一次的解析结果（离线也能看到上次数据） |
| `history.json` | 下载历史（最多 500 条） |

**文件读不动时不会静默清空**：`config.json` / `tracks.json` / `history.json` 只要是非法 JSON（手工改错、被别的程序写坏）或零字节（写到一半断电），程序会先把它改名成 `<原名>.<UTC 时间>Z.corrupt` 留在同目录，再用默认内容启动，并在窗口顶部显示一条横幅说明是哪个文件、备份叫什么。旧版本在这种情况下会直接拿默认清单顶上，下一次保存就把原文件盖掉了——自建的追踪项、Token 会连痕迹都不剩。

配置项（设置窗口 `Ctrl+,`）：

- **下载目录**：默认 `<系统下载目录>/AppMonitor`，可改成任意路径（当前实例已指向工程内 `downloads/`）；文件按 `<软件名>/<版本>/` 归档。
- **GitHub Token（可选）**：只在回退到 REST API 时使用，平时走 atom 不消耗配额。
- **代理**：留空则直连；也遵循 `HTTPS_PROXY` 环境变量。
- **同时下载数 / 自动检查间隔（分钟）**。

## 下载链路的安全取舍

- **拒绝 https → http 降级跳转**：HTTPS 一旦跳回明文，链路上任意一跳（公共 WiFi、运营商注入、透明代理）都能把安装包换掉，而这个程序下载完是准备双击运行的。GitHub 之外的附件基本没有 SHA-256 可比，事后发现不了。链长上限 12 跳。
- **不拦「本来就是 http」的链接**：那是站点的既有事实，硬拦会让一大批只提供 http 的国内站点整个失效。这类链接在下载列表里以红色 `· 明文 http` 标出，由你自己判断。
- **没有摘要就直说**：非 GitHub 附件通常没有官方 SHA-256，列表里写 `· 无官方摘要，下载后无法校验`，而不是让人误以为校验过了。

真实站点偶尔不守规矩（https 页面跳到 http 的 CDN），这时可以开逃生阀——**只放宽下载，解析仍严格**（页面内容决定版本号和下一个下载地址，被换掉等于整套判断被人接管）：

```bash
AM_ALLOW_DOWNGRADE=1 app-monitor    # Windows: set AM_ALLOW_DOWNGRADE=1 && app-monitor.exe
```

打开后启动日志会打一条 warn，提示包体可能被中途替换。

## 快捷键

| 键 | 作用 |
| --- | --- |
| `Ctrl+1 / 2 / 3` | 概览 / 更新说明 / 历史版本 |
| `Ctrl+N` | 添加追踪 |
| `Ctrl+F` | 聚焦侧栏筛选框 |
| `Ctrl+H` | 下载历史 |
| `Ctrl+,` | 设置 |
| `Esc` | 关闭弹窗 |

输入框里还有一套右键菜单（剪切 / 复制 / 粘贴 / 全选），以及 `Ctrl+C` / `Ctrl+X` —— 没有选区时
复制与剪切是空操作，先用 `Ctrl+A` 或右键「全选」选起来。

## 命令行自测

```bash
app-monitor --check            # 解析全部追踪项，打印版本 / 摘要 / 附件 / 警告
app-monitor --check HWiNFO     # 只跑名字里含 HWiNFO 的条目
app-monitor --check --verbose  # 额外打印正文开头与长度，排查站点解析
app-monitor --fetch <url> [--save out.html]   # 用应用自己的 HTTP 栈抓一个页面，看状态码/标题
app-monitor --download-test    # 真下载第一个 GitHub 项的 Windows 附件并校验 SHA-256 到 ./.selftest
app-monitor --download Netcatty --asset win-x64.zip   # 下载指定条目的指定附件（大文件/续传问题复现用）
app-monitor --select nyaterm              # 打开 GUI 并直接定位到某个条目
app-monitor --select nyaterm --cand 1     # 再指定打开第 2 个版本候选（截图/复现用）
```

`--check` 不需要图形环境，适合放进定时任务里做巡检。

## 界面层（GPUI）

界面用 [GPUI](https://www.gpui.rs/)（Zed 的 GPU UI 框架）实现，只有这一套 UI，没有并存分支。
换掉 egui 的理由：

- 渲染路径统一，不需要自己维护「DX12 → WARP → glow」的后端选择与失败兜底：
  Windows 走 Direct3D 11 + DirectComposition，macOS 走 Metal，Linux 走 Vulkan/blade。
- 依赖树小得多（不再带 eframe / egui / wgpu / naga / glow）：`Cargo.lock` 里的包从 833 个降到
  724 个，少 109 个 crate、约 1.3k 行锁文件。

代价是**只支持 Windows 10 及以上**：D3D11 + DirectComposition 在更早的系统上不完整。
Win7/8 用户请留在 [v0.1.2](https://github.com/lordquest/app_monitor/releases/tag/v0.1.2)
（最后一个 egui 版本）。

```bash
AM_LOG=1 app-monitor              # 打开调试日志
AM_ALLOW_DOWNGRADE=1 app-monitor  # 下载允许 https → http 降级（逃生阀，见上一节）
AM_START_DIALOG=settings app-monitor   # 启动即打开弹窗：add / settings / history（截图与复现用）
AM_LOG_MOUSE=1 app-monitor        # 把鼠标按下事件与缩放因子打到 stderr，排查「点了没反应」
AM_LOG_KEY=1 app-monitor          # 把到达输入框的按键打到 stderr，排查「敲不进去」
AM_LANG=en app-monitor            # 临时切界面语言：zh / en / ja / ko（不写 config.json）
AM_UI_SCALE=1.3 app-monitor       # 临时按 130% 缩放界面（不写 config.json）
AM_THEME=dark app-monitor         # 临时指定主题：light / dark / auto（不写 config.json）
AM_SYSTEM_DARK=1 app-monitor      # 把系统「假扮」成深色，验证「跟随系统」的深色分支（不改 Windows 设置）
AM_NO_MIRROR=1 app-monitor        # 关闭 GitHub 镜像测速（仍走官方分片并发下载）
AM_GPUI_FAKE_DL=1 app-monitor     # 塞一条假的「进行中」任务：不发请求、不写历史，只看进度条与悬停详情的排版
```

### 自绘输入框

GPUI 0.2 没有内置文本控件，所以「添加追踪 / 设置 / 筛选」三处的输入框是自己实现的：

- 支持可打印字符（含空格）、退格、Delete、左右 / Home / End、**Ctrl+V 粘贴**、Ctrl+C 复制、
  Ctrl+X 剪切、Ctrl+A 全选后再输入即替换；
- **鼠标能拖选**：按下即定位光标，拖多远选多远，拖出输入框（哪怕拖到窗口另一头）也照样接着选；
  按住 Shift + 方向键 / Home / End 同样可以拉选区。选中之后退格只删选中的那一段；
- **右键有菜单**：剪切 / 复制 / 粘贴 / 全选。没有选区时前两项置灰，与系统文本框一致；
  选中那段会画浅蓝高亮（Token 这类用圆点渲染的框不画高亮，但复制出来的仍是原文）；
- **光标会闪**：500ms 亮、500ms 灭，打字或移动光标就重新计时（刚敲完的字不会被半秒后的暗场吃掉）。
  「灭」是把这个字符的绘制调成全透明，不是把它删掉——删掉会让后面整行文字往左跳一格；
- **不走输入法（IME）**：这三处填的是 URL、目录、Token、代理地址，全是 ASCII；粘进来也不受
  键盘布局影响。追踪项的名称由 URL 推导，不需要手工键入中文。
- 编辑逻辑抽成了 `EditState`（纯字符串、不碰窗口），因此 UTF-8 边界、CRLF 归一这些容易出错的
  地方都有单测覆盖。

### 快捷键的两个坑

- `Window::on_action` 只能在 dispatch 树构建期间（也就是元素渲染时）注册，窗口刚建好就注册会
  在 `key_dispatch.rs` 里 `unwrap()` 到 `None` 直接 panic。所以 action 监听挂在根元素的
  `.on_action(...)` 上。
- 一个可聚焦元素都没有时，按键派发的 `active_node` 为空，同样会 panic。根元素因此也
  `track_focus`；打开弹窗把焦点交给输入框，关掉弹窗再把焦点收回根节点。这一步**只在关弹窗
  那一刻做**（`refocus_root`）—— 早先写成「根节点没有焦点就抢回来」，而任何输入框聚焦时
  根节点本来就没有焦点，于是主界面的筛选框敲一个字就被抢走焦点。

### 布局：换行文本必须给确定宽度

GPUI 把尺寸计算交给 taffy。**自动宽度的换行文本**（`whitespace_normal()`）在量高度时用的是
min-content 宽度（最长单词的宽度），于是渲染出来看着换行正常，卡片下半截却多出几百像素的空白；
更糟的是，宽度撑不住时整行文字会顶出窗口右边缘、把右边的按钮挤到看不见（早期版本里 nyaterm
的「下载」按钮就是这样消失的）。两条规矩：

- 排成一行的兄弟元素，文本那格要 `min_w_0()` + `text_ellipsis()`，按钮要 `flex_shrink_0()`；
- 需要换行的长文本，用 `render()` 里按窗口宽度算出的确定宽度（`main_panel` 收到的 `text_w`）。

### 字号、界面缩放与四种语言

**缩放不是 DPI 系数**。GPUI 的逻辑像素已经按系统缩放换算成物理像素了（150% 时 1 逻辑像素 =
1.5 物理像素），所以再乘一遍 DPI 只会把界面放大两次。真正的问题是「11 逻辑像素在 4K 屏上照样
小」（Windows 默认界面字号是 9pt ≈ 12 逻辑像素），因此这里给的是一个用户可调的 `ui_scale`
（0.8–1.8，存进 `config.json`），默认值 1.0 对应的字号已经比 v0.1 大一档。

- 所有字号、行高、输入框高度、侧栏宽度都走 `sp(n)`（设计值 × `ui_scale`）。`badge()` / `chip()`
  这类自由函数没有 `self`，所以系数放在进程级静态量里 —— 界面只有一个窗口，缩放本来就是全局的。
- 换行文本的宽度（`render()` 里的 370 那个常数）也要跟着缩放，否则放大字号后卡片会窄一截。

**本地化**分两层：中文与英文用 `i18n::t(中文, English)` 就地写在调用处（它们是最主要的两种
语言，也是文案改动时最先动的两行）；日文与韩文放在 `i18n.rs` 末尾的 `TR` 表里，**以英文串
为索引**。这样 140 多处调用点不必为了多两种语言变成四行，改中文时也不会碰到日韩。

- **漏翻是在测试里失败的，不靠人把每种语言点一遍**：`translations_cover_sources` 扫源码，
  把每一处 `t(中文, 英文)` / `tf!(…, …)` 的英文抠出来，任何一条不在表里就报错；
  `translation_table_is_sorted_and_unique` 守住二分查表的前提（升序、无重复、日韩都不为空）。
  表里查不到时回退英文 —— 界面不会空一块，但测试会先叫。
- 带变量的整句用 `tf!("上次检查 {}", "checked {}", secs)`：语序各语言不同，`{}` 排在哪里写在
  每种语言自己的句子里，而不是在调用处拼拼贴贴。只有英文分单复数，所以「N 个追踪项」这类
  计数走 `count_text()`，中/日/韩共用一套量词。
- **语言只有一个控件，放了两处**：顶栏最右侧和设置里是同一颗下拉按钮（显示当前语言名，点开是
  跟随系统 / 中文 / English / 日本語 / 한국어）。放顶栏是因为「界面全是外语，我找不到哪儿改语言」
  是个死胡同 —— 那几颗字用户本来就不认识；写成下拉而不是一排小格，是因为语言只会越加越多。
- `config.json` 的 `lang` 留空表示**跟随系统**，启动时判一次（Windows 看 `GetUserDefaultUILanguage`
  的主语言 ID：0x04 中文、0x11 日文、0x12 韩文，其余英文）。检测结果不写回文件：用户临时改了
  系统语言，下次启动还能跟上。
- `history.json` 里的状态存**中文常量**（`完成` / `失败` / `已取消`），显示时才翻译 —— 历史文件
  是跨语言共用的，存 `done` 再切回中文就翻不回来了。
- 窗口标题跟着语言变：`&mut Window` 只有绘制阶段拿得到，所以在 `render` 里按需设一次。
- **字体按语言选**：中文雅黑、英文 Segoe UI、日文 Yu Gothic UI、韩文 Malgun Gothic —— 后两个
  也是 Win10 自带，不用打包字体文件。谚文落在雅黑上会是一排豆腐块，所以这一步不能省。
- 侧栏分组名也存在数据里（`@scene#54:"日常开发"` 可以自定义），所以只翻内置的四个，用户自己
  起的名字原样显示。

### 深色模式：颜色只在一个模块里

原来那 16 个调色板常量散在 `ui.rs` 顶部，加上二十多处内联的 `0xF2F4F8` / `0xFFFFFF` / `0xDDE3EE`，
换主题就得挨个改、还容易漏。现在全部收进 `src/theme.rs`：

- `Palette` 是一组语义槽位（`bg` / `card` / `text` / `accent` / `chip` / `track` / `overlay` …），
  `LIGHT` 与 `DARK` 各一份；`pal::text()` 这类访问器在渲染时现取当前主题的值，没有缓存 ——
  切换主题不需要清任何状态，下一次绘制自然就是新颜色。
- 颜色仍是进程级静态量（原因和 `SCALE` / `i18n` 一样：`badge()` / `chip()` / `status_color()`
  拿不到 `App`），单个 `AtomicBool` 记「现在是不是深色」。
- **深色里 `accent` 与 `accent_bg` 是两个值**：`accent`（`#6BA8FF`）是文字、链接、选中态前景，
  要在深底上 ≥4.5:1；`accent_bg`（`#2F6FE8`）是主按钮底，要撑得住白字 ≥4.5:1。浅色里两者同色
  （`#2563EB`），拆开只是为了深色 —— 同一个亮蓝没法同时满足这两条。
- **对比度是测试守着的**：`theme::tests::palettes_keep_contrast` 按 WCAG 相对亮度公式逐对校验
  （正文 ≥7、次要文字与状态色 ≥4.5、`faint` ≥2.2），以后调色改坏了会直接红。
- **跟随系统**：`config.json` 的 `theme` 留空（或 `auto`）就跟随系统。Windows 上 GPUI 已经处理
  `WM_SETTINGCHANGE` 的 `ImmersiveColorSet`，并把新的 `WindowAppearance` 交给
  `observe_window_appearance` 的回调；我们在 `render` 第一次绘制时挂上这个订阅，回调里
  `notify()` 一下，下一帧按 `window.appearance()` 重算即可 —— 系统切深浅色时界面立刻跟上。
  macOS / Linux 走 GPUI 自己的外观事件，同一套代码。配置里留空而不写死检测结果，和语言同理：
  用户临时改了系统外观，下次启动还能跟上。
- **Windows 原生标题栏**：GPUI 只在系统外观变化时调 `DwmSetWindowAttribute`，管不到「系统浅色、
  应用手动深色」。所以 `sync_native_titlebar()` 通过 `raw-window-handle` 从 `Window` 拿到 HWND，
  按实际主题再设一次（属性 20，旧版 Win10 回退 19），`titlebar_dark` 记账，省掉每帧一次 DWM 调用。
- 文本选区高亮（`select_text.rs` 自己画的矩形）由 `theme::apply()` 同步一个 `AtomicU32`；输入框
  里的选区则直接读同一个调色板槽位。

### 概览正文的拖选：没有改 GPUI，用它的排版结果自己画

GPUI 0.2.2 没有文本选中：`Text` / `StyledText` 只负责把字画出来，不认拖选，也没有选区这个概念
（`grep -ri selectable` 只能查到输入框和剪贴板）。但排版结果 `WrappedLine` 里每个字形的 x 坐标
都留着，`closest_index_for_position` 能把鼠标位置换回字节索引 —— 所以选中不必 fork GPUI：

1. `select_text::prepare()` 用与 `Text` 同一个 `shape_text` 排一次版，拿到行、段和总高度；
2. `select_text::paint()` 先画选区矩形（`window.paint_quad`），再逐行 `WrappedLine::paint` 画字；
3. 鼠标事件挂在外面那层 div 上，命中走 `Prepared::index_at`，选区状态放在 `App` 里。

几个必须踩对的地方：

- **段与段的偏移要补 `\n`**：`shape_text` 返回的每个 `WrappedLine` 对应一个 `\n` 分段，`len()`
  不含换行符，累加偏移时漏掉这 1 个字节，后面所有命中都会错位。
- **折行边界是「上一行最后一个字形的字节位置」**，下一行从 `+1` 开始 —— 这与
  `position_for_index` 内部的分行判断一致，直接用 `+1` 之外的切法会在换行处错半个字。
- 高亮的 x 要用 `x_for_index(i) - x_for_index(行首)`：中英混排会换字体，绝对坐标对不上。
- 命中给的字节索引理论上都落在字符边界，但 `+1` 之后可能掉进多字节字符中间，复制前统一过一遍
  `snap_to_char`，否则 `&str[a..b]` 直接 panic。
- **松手即复制**：GPUI 的 Ctrl+C 要走焦点与 action，还得跟输入框抢这个快捷键；这段文字的唯一用途
  就是被带走，所以拖完直接进剪贴板，回执里报字数。
- **右键菜单自己画**：GPUI 0.2.2 没有上下文菜单，`ctx_layer` 用一个整窗透明遮罩接「点别处关掉」，
  菜单是绝对定位的白卡片。两条硬要求：菜单项必须在**按下**时行动（`on_mouse_down` 而非 `on_click`），
  并且在遮罩与菜单项上都要 `cx.stop_propagation()` —— 菜单浮在正文之上，事件继续往下走的话正文会
  收到这次按下，把刚选好的选区改成空选区，于是「复制」晚一步执行就只剩「没有选中文字」。
- 代价是这段文本不再走 GPUI 的文本元素，字号、行高、颜色都得自己给（`selectable_body` 里一次给全），
  否则字会跳一下。

**弹窗的高度**有个坑：`max_h` 只把卡片外框裁短，里面的 flex 布局拿不到「有界的高度」，内容
会顶出卡片再被 `overflow_hidden` 切掉（设置项一多，底部的「保存」就点不到了）。所以内容区自己
还要再限一次高并 `overflow_y_scroll()`，滚动条才会真的出现。

### 下载进度放在哪儿：列表里一条线，队列按钮后面才是全部

底部队列一开始是常驻的，还带「有任务就自动展开」。结果是只要在下载，页面底部就常年
被占掉一截——用户的原话是「把页面下方遮住了」。现在的分工是：

* **进行中只在左侧列表里画一条 3px 进度条**，替掉那条版本/状态文字。列表里要回答的
  只有「这条在动吗」，已下载多少、多快、什么状态都属于细节。一个条目同时下多个文件
  （Windows 版 + Linux 版）时，这条画的是**按字节合计**的进度，而不是最后点的那一个；
  否则列表里的条会随任务切换来回跳，看着像退回去了。
* **细节靠悬停**：鼠标停在这一条上，浮出每个文件的 `已下载 / 总量 · 百分比`、速度和状态
  （多文件时标题右侧标「N 个文件」，逐条列出）。卡片挂在根节点上绝对定位，不能画在行里
  ——侧栏是滚动容器，超出行宽的部分会被裁掉。横向贴侧栏右沿、纵向跟着悬停那一行，
  锚点只在进入时取一次，鼠标在同一条里移动不再重算，否则每移一像素就整窗重绘一次。
* **下完之后悬停看「下过哪几版」**：没有下载在跑、但这一项历史上成功下过文件的，悬停会浮出
  一张版本清单（版本号 + 大小，最近完成的在前，最多 8 行），点任意一行直接用文件管理器打开
  那个版本目录。数据来自 `history.json`，同一版本重复下过只留最后一次。**只列目录还在的**：
  记录只说明「下过」，不说明「现在还在」，手工删掉的旧版本不该继续占一行（一条都不剩就不浮卡片）。
  目录在悬停那一刻查一次，不做缓存——删完再悬停看到的就是新的。这张卡片是**可以点的**，
  所以离开行之后不立刻收：留 220ms 宽限，鼠标挪进卡片就取消，离开卡片再重新计时。
* **右键整条追踪项**：重新检查 / 复制地址 / 从列表删除。删除移除的是追踪项本身，
  磁盘上已经下好的文件一个不动（菜单里写着「不动文件」就是在说这件事）。这个入口原先
  只有详情页那颗「删除」按钮，想清掉一条得先点开、再找到按钮、再确认一次。
* **整套队列收进顶栏一颗按钮**（`下载队列 N`），点开才展开、再点收起，面板最高占窗口
  三成，再多在里面自己滚。清空已结束的任务时顺手把面板收起，免得下一次下载它自己弹回来。

浮层的关闭只能靠 `on_hover` 的结束事件：`on_mouse_move` 只在鼠标还压在元素上时才触发，
移出去以后一次都不会再来，只靠它的话卡片会一直挂在那儿。

不管是这条布局还是更早的版本，中间那行内容区都必须有 `min_h_0`：`flex_1()` 只是
「有剩余空间就分给它」，而 flex 子项默认 `min-height: auto`——内容比可视区高时它会按
内容撑开，把整个中间行顶出窗口，后面的兄弟节点（面板、消息条）就画在溢出的内容上，
看起来像「被盖住了」。

消息条则是**浮层**：`absolute` 定位的节点不参与 flex 布局，出现和消失都不会
让页面跳一下，也不会把底部队列往上顶。位置挑在页签行右侧那块空白——不遮标题、
不遮主内容，也不压队列。另外它自己带了个 4 秒定时器：

```rust
cx.spawn(move |this, cx| async move { /* 4.2s 后清掉这条 toast */ }).detach();
```

因为渲染时那句 `elapsed < 4s` 只在**重绘**时才会被求值，没有下载在跑的时候
界面根本不重绘，消息就会一直挂在屏幕上。定时器负责把最后一帧叫醒。

### 「有新版本」这个提示怎么收尾

橙色提醒的判据只有一条：`release.version != seen_version`（`Track::has_update`）。
`seen_version` 因此就是「用户看到过哪一版」，默认在**第一次解析到时**被写成当时的
版本——否则第一次启动会把九条全标成「新版本」，提醒立刻变成噪音。

提醒要有出口，所以：详情页在 `has_update()` 为真时多一个「标为已读」，顶栏的
`N 项有更新` 旁边多一个「全部标为已读」。两者都走 `Track::mark_seen()`：

- 只改 `seen_version`，**不动** `release`——详情页照旧显示最新版。标为已读是
  「这个提醒我看过了」，不是「我不关心这一版」。
- 返回 `bool`（有没有真的变），调用方拿它决定要不要 `write_tracks`，连点两次
  不会多写一次盘。

`has_update()` 与 `mark_seen()` 都有单元测试（`src/model.rs` 末尾）：版本相同不算
更新、标记后幂等、版本为空时不动 `seen_version`。

### exe 图标：必须编进资源段，不能运行时设置

第一版发出去的 exe 在资源管理器、任务栏、Alt-Tab 里都是 Windows 那个空白默认图标——因为
项目里根本没有图标资源，也没人告诉链接器要带一个。

- 图标来自 PE 里的 `RT_GROUP_ICON`，运行时调用 `SetClassLongPtr` 只能改已经被创建出来的
  窗口，改不了「这个 exe 长什么样」。
- GPUI 的 Windows 后端在 `load_icon()` 里是这么取的：
  `LoadImageW(GetModuleHandleW(None), PCWSTR(1 as _), IMAGE_ICON, ..)`——**资源 ID 写死为 1**，
  所以 `.rc` 里那行必须是 `1 ICON "assets/app.ico"`（ID 换成别的，窗口类就拿不到图标）。
- `build.rs` 用 `embed-resource` 把资源编成 `.lib` 交给链接器；非 Windows 目标整段跳过。
  没装 Windows SDK、找不到 `rc.exe` 时只 `cargo:warning`，不让构建失败。

图标本身在仓库里是成品（`assets/app.ico`），要改颜色/形状就改脚本重生成：

```powershell
powershell -File tools/build-icon.ps1   # 按 16/20/24/32/40/48/64/128/256 逐尺寸直接绘制
python tools/pack_ico.py                # 拼成 ICO：≤64 用 32bpp DIB，128/256 用 PNG
```

逐尺寸绘制而不是「画一张大图再缩」，是因为 16px 缩下去箭头会糊成一团；小尺寸那边单独把
箭头和托盘加粗了一档。打包脚本不用 Pillow（机器上没有），ICO 容器就是
`ICONDIR + 目录项 + 各尺寸数据`，自己拼比装依赖省事。

**别往 `.rc` 里塞 manifest。** `gpui.lib` 里已经带了一份 `RT_MANIFEST`（声明
`PerMonitorV2` + Common-Controls），再放一份同 ID 的资源会让 `CVTRES` 直接报
「资源重复 (CVT1100)」、链接失败；换成 `/MANIFESTINPUT` 合并也一样，因为冲突的是资源本身
而不是链接器生成的那份。顺带说明：DPI 感知一直是有的，界面在高分屏上不是靠系统拉伸的。

Windows 会缓存 exe 图标：换新版本后如果资源管理器还显示旧图标，`ie4uinit.exe -show`
或重启一次 `explorer.exe` 就好。

## 已知限制

- **HWiNFO** 已改由 masuit.org（懒得勤快的博客）追踪——423down 未收录这个软件。该站有 Cloudflare 人机验证，偶尔会超时，重试即可；被挡住时卡片会提示改用浏览器打开。
- pc528 的下载区需要登录/回复可见，卡片会标注，需点「打开来源页面」。
- 网盘（夸克/百度/蓝奏/123）只能在浏览器打开，不参与自动下载。
- 自绘输入框不支持中文输入法；这几处不填中文，需要中文标题时靠粘贴。
- **能拖选的是正文与输入框**：概览、「更新说明」的正文，加上「添加追踪 / 设置 / 筛选」三处输入框；版本号、文件名这类小字仍然靠按钮复制（附件「复制」、版本卡片「复制版本 / 复制链接」、「复制全文」）。
- **英文界面只翻界面文案**：条目名、分组名、release 正文都来自上游数据，保持原文（很多仓库的更新说明本来就只有中文）。
- 界面要求 Windows 10 及以上；Win7/8 只能用 v0.1.2。
- 软件站解析依赖站内搜索的 HTML 结构，站点改版可能导致匹配失败——`--check --verbose` 可快速定位。
- 若下载返回 403，多为代理/防火墙拦截或站点防盗链，可先用 `打开来源页面` 在浏览器里确认。

## 目录结构

```
src/
  main.rs          入口、崩溃弹窗、--check / --download / --download-test / --fetch
  ui.rs            界面：状态与消息泵、顶栏 / 侧栏 / 详情 / 队列、自绘输入框与弹窗
  engine.rs        后台任务通道（tokio runtime + mpsc）
  download.rs      断点续传下载器 + SHA-256
  http.rs          HTTP 客户端、per-host cookie、错误中文化
  html.rs          轻量 HTML 工具（实体解码、标签剥离、锚点、正文切片）
  parse.rs         粘贴内容 → 追踪项
  provider/        github.rs / site.rs / mod.rs（调度与附件排序）
  model.rs         数据结构、平台判定
  store.rs         数据目录与 JSON 读写（tmp + rename，坏文件先隔离再重建）
  util.rs          版本比较、标题打分、字节/时间格式化
```

## 许可证

MIT
