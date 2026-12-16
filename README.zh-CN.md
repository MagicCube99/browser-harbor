<p align="center">
  <img src="assets/app-icon.png" width="112" height="112" alt="Browser Harbor 程序图标">
</p>

<h1 align="center">Browser Harbor（浏览器港湾）</h1>

<p align="center">
  <b>便携浏览器，少折腾一点。</b><br>
  一个 560 × 420 的小型原生 Windows 工具：下载、校验、安装、更新并配置
  14 款 Chromium 系与 Firefox 系浏览器，让它们真正便携。
</p>

<p align="center">
  自动选择更快的下载线路，校验签名与哈希，自动配置 Chrome++ / Libportable。<br>
  不需要安装器、管理员权限、后台服务或 WebView2。
</p>

<p align="center">
  <a href="https://github.com/MagicCube99/browser-harbor/releases/latest"><img src="https://img.shields.io/github/v/release/MagicCube99/browser-harbor?label=download" alt="最新发布版本"></a>
  <img src="https://img.shields.io/badge/Windows-10%20%7C%2011-0078D4" alt="Windows 10 与 11">
  <img src="https://img.shields.io/badge/x64-64--bit-blue" alt="x64">
  <img src="https://img.shields.io/badge/Rust-native-orange" alt="Rust 原生程序">
  <a href="LICENSE-MIT"><img src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-green" alt="MIT OR Apache-2.0"></a>
</p>

<p align="center">
  <a href="README.md">English</a> ·
  <a href="docs/USER_GUIDE.zh-CN.md">用户指南</a> ·
  <a href="CHANGELOG.zh-CN.md">更新记录</a> ·
  <a href="https://gitee.com/MagicCube99/browser-harbor">Gitee 镜像</a>
</p>

<p align="center">
  <img src="assets/screenshots/browser-zh.png" width="49%" alt="浏览器下拉菜单：全部 14 款受支持浏览器">
  <img src="assets/screenshots/chromeplus-zh.png" width="49%" alt="Chrome++ 集成与配置">
</p>

<p align="center"><sub>截取自 v0.9.8 · 全部 14 款受支持浏览器 · Chrome++ 配置 · 图中程序与浏览器版本均为示例。</sub></p>

---

## 🙏 致谢

**没有下面两位作者的工作，就没有这些浏览器的便携化，也就没有 Browser Harbor（浏览器港湾）：**

- **[Bush2021](https://github.com/Bush2021)** —— **[Chrome++](https://github.com/Bush2021/chrome_plus)** 的作者。
  Chrome++ 是这里所有 Chromium 系浏览器实现真正便携的核心：`version.dll` 重定向、
  数据与缓存目录便携化以及 INI 配置能力，让 Chromium 系浏览器真正做到“带走即用”。
- **[adonais](https://github.com/adonais)** —— **[Libportable](https://github.com/adonais/libportable)** 的作者。
  Libportable 为 Firefox 系带来同样直接的便携能力：Firefox、Floorp、LibreWolf 和 Zen
  都依赖它实现直接便携。

**再次感谢 Bush2021 和 adonais。** 两个项目仍适用各自的许可证
（Chrome++：GPL-3.0-only；Libportable：BSD-3-Clause），详见[第三方声明](THIRD_PARTY_NOTICES.md)。

## ✨ 核心特色

- **14 款浏览器，一个便携 EXE。** 8 款 Chromium 系 + 6 款 Firefox 系，原生 Rust
  单文件程序，放进任意可写目录即可运行。
- **自动选择更快的下载线路。** 自动偏好响应更快的官方线路与加速入口，线路停滞时快速切换，
  中断后可续传；所有下载仍执行相同的完整性校验，无需用户额外调参。
- **校验后才放行。** 官方元数据、Ed25519 签名发布清单与已验签离线快照；每次下载都做
  SHA-256 校验，LibreWolf 还会额外检查 OpenPGP 签名。
- **便携运行时自动搞定。** 自动下载、校验、安装并配置 Chrome++ 与 Libportable，
  包括可视化编辑 INI、备份、更新以及清理多余的官方启动器。
- **更新时保护正在运行的浏览器。** 进程扫描与 Windows 内核文件锁探测会阻止不安全的目录替换；
  “检查配置”只读，修复前先确认。
- **国内网络与离线也可用。** Gitee 镜像、已验签离线快照、可复用的本地安装包，
  以及只清理可重建缓存的清理功能。

## 为什么需要它

把浏览器做成真正能带走的便携版，实际做起来往往很麻烦。

浏览器安装包通常默认装入系统目录，升级时还可能更换版本文件夹；用户数据、缓存和便携配置也经常散在不同位置，最后只能手工整理。很多所谓“便携版”，只是把文件都放在一个目录里；能拷走，不代表能正常用。

**Browser Harbor 把这些步骤收拢到一个窗口里：** 下载、校验、解压、整理目录、保留数据。下次升级时也不用重新配置一遍。

## ⚡ 功能

### 下载与校验

- **来源明确且直达。** 下载地址来自厂商官方接口、Release API、签名元数据或允许的加速站；概览面板内提供官方网站与项目发布页的直达超链接，论坛附件不算来源。
- **下载少等、中断可续。** 自动优先响应更快的可用线路与官方 CDN 备选，线路停滞时快速切换，下载中断后可继续。“全局设置”可管理内置下载加速、自定义加速站前缀、系统或自定义代理、请求超时和自动检查校验信息；加速站只改变传输路径，不改变版本、长度或摘要校验。
- **校验后才放行。** 浏览器、Chrome++、Libportable 和本地安装包都要匹配可信的校验信息；LibreWolf 还会检查 OpenPGP 签名。
- **国内镜像优先与离线回退。** 签名校验信息优先从项目维护的 Gitee 国内镜像获取，网络受限时自动使用最近一次已验证签名快照；使用缓存绝不跳过签名、大小或摘要校验。
- **复用当前版本安装包。** 可在“全局设置 → 高级”开启“使用本地包替代下载”。仅支持本次检查到的官方发布版本，不支持导入其他版本。

### 便携运行时与目录

- **Chrome++ 集成。** Chrome++ 可独立于浏览器检查和更新；在界面中编辑 Chrome++ 的全部公开配置，支持从 INI 载入、备份和恢复默认值，并让便携路径在同一磁盘卷内保持相对程序目录。
- **Firefox 系全部直接便携。** Firefox、Floorp、LibreWolf 和 Zen 使用 Libportable，Iceweasel 与 SkyKakapo 保留各自原生运行时；多余的 Floorp/LibreWolf 启动器会被删除。
- **目录互不打扰，重定位先核对。** 程序、数据、Profile、可选缓存和自动创建的快捷方式都有固定位置；同一版本只下载一次，并可在多个目标间复用；其他浏览器继续运行不会误阻止当前目标。选择新的 Browser Root 后再映射路径；已知属于其他浏览器的 `chrome.exe` 会被拒绝，未知自定义构建会先给出警告。
- **窗口不会留在屏幕外。** 保存的坐标会限制在当前虚拟桌面内。

### 安全更新与维护

- **更新替换安全锁定。** 目录替换前执行进程扫描与内核级文件排他写锁探测，浏览器正在运行或文件被系统占用时自动阻止替换，防止目录重命名引发程序崩溃。
- **检查只读，诊断排查。** “检查配置”不会修改文件；若检测到主程序缺失，会自动提示排查杀毒软件（如 ESET、Windows Defender）误报隔离；修复路径前需要确认、关闭浏览器并备份 INI。
- **只清理可重建内容。** 清理下载缓存不会动已安装程序、Profile、书签或登录状态。

### 界面与日常使用

- **外观和语言可调。** 支持跟随系统、浅色、深色，以及中英文界面。
- **编辑立即保存。** 管理器配置默认保存在用户目录，也可把 `BrowserHarbor.json`
  放到 EXE 旁，随程序一起带走；旧 `manager.json` 会自动迁移。
- **能发现自身更新。** 有新稳定版时，底栏版本号会突出显示；点击后可选择 GitHub 或 Gitee 发布页。

## 支持的浏览器

| 系列 | 浏览器 |
|---|---|
| **Chromium** | Brave、Catsxp、Chrome、Helium、Thorium、Turbo、Ungoogled Chromium、Vivaldi |
| **Firefox** | Firefox、Floorp、Iceweasel、LibreWolf、SkyKakapo、Zen |

Chrome、Brave 和 Catsxp 提供 Stable 与 Beta；
Firefox 提供 Stable、ESR 与 Beta；Iceweasel 提供 ESR 与 Release。
Thorium 提供面向 SSE3、SSE4、AVX、AVX2 和 AVX512 的 CPU 构建。

Chromium 系目标通过 **Chrome++** 实现便携化；Firefox、Floorp、LibreWolf 和 Zen 使用
**Libportable**；Iceweasel 与 SkyKakapo 保留各自原生便携运行时。

## 开始使用

1. 从 [GitHub Releases](https://github.com/MagicCube99/browser-harbor/releases/latest)
   下载 `BrowserHarbor-<版本号>-x64.exe`。
   无法访问 GitHub 时，可从 [Gitee 镜像](https://gitee.com/MagicCube99/browser-harbor/releases)下载。
2. 放进任意可写目录，直接运行。
3. 选择浏览器，确认 Browser Root 和数据路径。
4. 已有安装先用 **检查配置**；全新安装选择 **下载并安装/升级**。

普通使用只需 EXE。Release 中另附的清单、签名和公钥用于独立验证，可选下载。
需要核对时，可以与发布说明中的 SHA-256 比较。

## 当前限制

- **杀毒软件误报隔离排查：** 便携运行时注入（Chrome++ 的 `version.dll` 或 Libportable）采用了本地 DLL 重定向技术，可能会被部分杀毒软件（如 ESET Security、Windows Defender、360 等）的启发式实时防护引擎误报拦截（例如 `@Object.Suspicious`），造成主程序被强制退出甚至 EXE 文件被隔离。若发现程序突然失踪或无法启动，请检查杀毒软件日志并建议将浏览器总目录（如 `D:\Tools\Browser\`）添加至杀软排除项（白名单）。
- **Vivaldi 官方限制：** 原生 Standalone 模式不支持仅靠复制目录把密码和扩展迁移到另一台电脑。建议提前使用 Vivaldi Sync；部分网站和扩展可能仍需重新登录。选中 Vivaldi 时，程序也会显示这一限制。
- **远程桌面兼容性：** 部分显卡驱动与远程会话组合可能导致程序无法启动，请尝试在本地桌面运行。
- **三个实验性目标：** Brave、Helium 和 Ungoogled Chromium 可以使用，但完整 Chrome++ 兼容性仍标记为实验性。
- **可能被 SmartScreen 拦截：** EXE 尚未做 Authenticode 签名，出现提示属于预期情况。
- **已有目录不会自动导入：** 选择目标后，使用 **检查配置** 或 **重新定位…**。
- **仅支持 Windows x64：** 系统要求为 Windows 10 22H2 或 Windows 11。

## 关于已终止支持的浏览器（Microsoft Edge）

本项目已移除对 **Microsoft Edge** 浏览器的支持（受支持浏览器总数调整为 14 款）。说明如下：

1. **内核级代码完整性保护（CIG）拦截**：Microsoft Edge 119+ 在沙盒渲染子进程（`--type=renderer`）上强制启用了内核级代码完整性保护（`BLOCK_NON_MICROSOFT_BINARIES_ALWAYS_ON`），非微软签名的第三方便携 DLL 均会被 Windows 内核拦截，导致标签页报 `0xC0000428 (STATUS_INVALID_IMAGE_HASH)` 崩溃。
2. **官方防护开关失效**：Chromium 的 `--disable-features=RendererCodeIntegrity` 启动开关及相关组策略在现代 Edge 中已被微软官方废弃且忽略。
3. **架构一致性**：由于 Edge 缺乏官方便携参数支持，且频繁变更版本子目录内部布局，维护外部包装启动器存在持续的脆弱性。为保持项目整体架构的纯粹与稳定，决定彻底停止对 Edge 的支持。

## 不在功能范围内

- 不启动，也不监管浏览器进程。
- 不注册默认浏览器，不固定任务栏。
- 不读取浏览历史。
- 不把下载的安装器当作安装向导执行。
- 不把传输加速站当作信任根。

它只负责下载和管理浏览器，不会常驻托盘，也不会顺手改掉系统里的其他设置。

## AI 参与与许可证

代码、测试、解析器和发布流程中有相当一部分由 AI 起草。人负责提出约束、用真实浏览器测试、否掉那些“虽然能编译但不该存在”的主意，并对最终结果负责。

代码能不能通过由编译器把关，Clippy 则负责挑出不够干净的地方。默认浏览器注册表不在讨论范围内——这个项目没有相关代码。

项目采用 [MIT](LICENSE-MIT) 或 [Apache-2.0](LICENSE-APACHE) 双许可证，SPDX 标识为 `MIT OR Apache-2.0`，下游可以任选其一。第三方浏览器和运行时组件仍适用各自的许可证、声明和签名要求。

---

继续阅读：

- [用户指南](docs/USER_GUIDE.zh-CN.md) / [English](docs/USER_GUIDE.md)
- [更新记录](CHANGELOG.zh-CN.md) / [Changelog](CHANGELOG.md)
- [安全说明](SECURITY.zh-CN.md) / [隐私说明](PRIVACY.zh-CN.md)
- [第三方声明](THIRD_PARTY_NOTICES.md)
- [参与贡献](CONTRIBUTING.zh-CN.md)
