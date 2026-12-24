<p align="center">
  <img src="assets/app-icon.png" width="112" height="112" alt="Browser Harbor">
</p>

<h1 align="center">Browser Harbor 🚢</h1>

<p align="center">
  <b>Portable browsers without the ritual sacrifice.</b><br>
  A compact 560 × 420 native Windows app that downloads, verifies, installs, updates and
  configures 14 Chromium- and Firefox-family browsers — and makes them genuinely portable.
</p>

<p align="center">
  Automatically picks the fastest download route, checks signatures and hashes, and configures
  Chrome++ / Libportable for you.<br>
  No installer. No administrator rights. No background service. No WebView2.
</p>

<p align="center">
  <a href="https://github.com/MagicCube99/browser-harbor/releases/latest"><img src="https://img.shields.io/github/v/release/MagicCube99/browser-harbor?label=download" alt="Latest release"></a>
  <img src="https://img.shields.io/badge/Windows-10%20%7C%2011-0078D4" alt="Windows 10 and 11">
  <img src="https://img.shields.io/badge/x64-64--bit-blue" alt="x64">
  <img src="https://img.shields.io/badge/Rust-native-orange" alt="Native Rust application">
  <a href="LICENSE-MIT"><img src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-green" alt="MIT OR Apache-2.0"></a>
</p>

<p align="center">
  <a href="README.zh-CN.md">简体中文</a> ·
  <a href="docs/USER_GUIDE.md">User guide</a> ·
  <a href="CHANGELOG.md">Changelog</a> ·
  <a href="https://gitee.com/MagicCube99/browser-harbor">Gitee mirror</a>
</p>

<p align="center">
  <img src="assets/screenshots/browser-en.png" width="49%" alt="Browser selector listing all 14 supported browsers">
  <img src="assets/screenshots/chromeplus-en.png" width="49%" alt="Chrome++ integration and configuration">
</p>

<p align="center"><sub>Captured on v0.9.8 · Browser selector with all 14 supported browsers · Chrome++ configuration · App and browser versions shown are examples.</sub></p>

---

## 🙏 Credits

**Browser Harbor would not exist without the people who made browser portability work:**

- **[Bush2021](https://github.com/Bush2021)** — author of **[Chrome++](https://github.com/Bush2021/chrome_plus)**.
  Chrome++ is the portable runtime behind every Chromium-family browser here: its
  `version.dll` redirection, portable data and cache paths, and INI configuration are what
  turn Chromium-family browsers into genuinely portable ones.
- **[adonais](https://github.com/adonais)** — author of **[Libportable](https://github.com/adonais/libportable)**.
  Libportable brings the same direct portability to the Firefox family: Firefox, Floorp,
  LibreWolf and Zen all rely on it here.

**Without Bush2021 and adonais, there would be no portable versions of these browsers for
Browser Harbor to set up.** Thank you both. Their projects remain under their own licenses
(Chrome++: GPL-3.0-only; Libportable: BSD-3-Clause); see
[Third-party notices](THIRD_PARTY_NOTICES.md).

## ✨ Highlights

- **14 browsers in one tiny portable EXE.** Eight Chromium-family and six Firefox-family
  targets in a single native Rust application — run the EXE and go.
- **Faster download routes, chosen automatically.** Ranks accelerator routes for large
  GitHub downloads by sampled transfer speed, keeps the original source as a fallback,
  and can switch routes or resume an interrupted transfer. Integrity checks still apply.
- **Verified before anything is used.** Official metadata, Ed25519-signed release manifests
  and signed offline snapshots, SHA-256 checks on every download, plus an OpenPGP signature
  check for LibreWolf.
- **Portability handled for you.** Chrome++ and Libportable are downloaded, verified,
  installed and configured automatically, including INI editing, backups, updates and
  removal of redundant launchers.
- **Updates that respect running browsers.** Process checks and Windows file-lock probing
  block unsafe replacements; diagnostics are read-only and repairs ask first.
- **Ready for mainland China and offline use.** Gitee release mirror, signed offline
  metadata fallback, reusable local packages, and cache cleanup that never touches profiles.

## 😵‍💫 Why does this exist?

Portable browser setup is mostly manual file management with extra steps.

The installer expects system-wide access. The versioned folder changes with the
next update. The profile ends up somewhere you did not choose. Then there are
`version.dll` and the INI files to sort out. Calling that "portable" is generous.

**Browser Harbor handles that work:** download, verify, extract, arrange, and
preserve. The next update does not require rediscovering the layout.

Windows also remembers monitors that were unplugged in 2022. Fixing that is an
exorcism for another day; Browser Harbor settles for keeping its own window on
the current desktop.

## ⚡ Features

### Downloads and verification

- **Declared sources with direct links.** Official vendor endpoints, release APIs,
  signed metadata, and approved mirrors. The browser overview panel provides
  clickable hyperlinks to each browser's official website or GitHub Releases page.
  No mystery `.exe` from page four of a forum thread.
- **Spends less time waiting on slow routes.** Automatically prefers responsive
  accelerators and official CDN alternatives, switches away from stalled ones, and
  resumes interrupted downloads. Global settings let you manage the built-in
  accelerator, optional custom accelerator prefixes, system or custom proxy, request
  timeout, and automatic metadata checks. Accelerators only change the transport
  path — never the version, length, or digest checks.
- **Trusts bytes only after checking them.** Browsers, Chrome++, Libportable, and
  local packages require trusted integrity data; LibreWolf additionally gets an
  OpenPGP signature check.
- **Domestic Gitee mirror & signed offline verification.** Verification metadata
  prefers the project-maintained Gitee mirror for fast access in mainland China,
  with signed offline snapshot fallback. Cached fallback never bypasses signature,
  size, or digest checks.
- **Reuses a matching local package.** Enable **Use a local package instead of
  downloading** under **Global settings → Advanced**. The package must match the
  checked release; importing other versions is not supported.

### Portable runtime and layout

- **Chrome++ integration.** Install and update Chrome++ independently of the
  browser, edit every public Chrome++ setting in the UI, load and back up INI files,
  and keep portable paths relative to the program directory.
- **Makes every Firefox-family target directly portable.** Firefox, Floorp,
  LibreWolf, and Zen use Libportable; Iceweasel and SkyKakapo keep their native
  runtimes. Redundant Floorp/LibreWolf launchers are removed.
- **Keeps the layout sane.** Program, data, profile, optional cache, and
  auto-created shortcuts have predictable places. One verified download can be
  reused across targets, and other running browsers stay out of the way.
- **Relocates without guessing.** Choose the new Browser Root and Browser Harbor
  remaps the paths. A known different browser is rejected even when its executable
  is also named `chrome.exe`; an unknown custom build gets an explicit warning first.
- **Keeps the window on a screen that exists.** Saved coordinates are clamped to
  the current virtual desktop.

### Safe updates and maintenance

- **Safe replacements with file-lock protection.** Inspects running processes and
  Windows kernel file write locks before directory replacements; safely blocks
  replacements while browser executables or libraries are in use to prevent crashes.
- **Checks before it repairs, with security guidance.** Diagnostics are read-only.
  Actionable guidance helps diagnose whether antivirus software (e.g. ESET,
  Windows Defender) quarantined missing executables. Path fixes require confirmation,
  a closed browser, and an INI backup.
- **Deletes only rebuildable downloads.** Cache cleanup leaves programs, profiles,
  bookmarks, and logins alone.

### Everyday comfort

- **Saves immediately.** Every valid edit is persisted. Keep manager state in the
  per-user configuration directory or move `BrowserHarbor.json` beside the EXE for a
  portable setup. Existing `manager.json` files are migrated automatically.
- **Looks at home on Windows.** Follow the system theme or choose light/dark; switch
  between Chinese and English when required.
- **Notices its own updates.** The footer quietly marks a newer stable Browser Harbor
  release and opens a compact menu for the GitHub or Gitee release page.

## 🌐 Supported browsers

| Family | Browsers |
|---|---|
| **Chromium** | Brave, Catsxp, Chrome, Helium, Thorium, Turbo, Ungoogled Chromium, Vivaldi |
| **Firefox** | Firefox, Floorp, Iceweasel, LibreWolf, SkyKakapo, Zen |

Chrome, Brave, and Catsxp support Stable and Beta; Firefox supports Stable, ESR, and
Beta. Iceweasel supports ESR and Release. Thorium provides CPU-specific builds for
SSE3, SSE4, AVX, AVX2, and AVX512.

Chromium-family targets are made portable with **Chrome++**; Firefox, Floorp,
LibreWolf, and Zen use **Libportable**; Iceweasel and SkyKakapo keep their native
portable runtimes.

## 🚀 Quick start

1. Download the `BrowserHarbor-<version>-x64.exe` file from
   [GitHub Releases](https://github.com/MagicCube99/browser-harbor/releases/latest).
   If GitHub is unreachable, use the [Gitee mirror](https://gitee.com/MagicCube99/browser-harbor/releases).
2. Put it in any writable folder and run it.
3. Select a browser and confirm its Browser Root and data paths.
4. Use **Check configuration** for an existing setup, or
   **Download and install/upgrade** for a clean install.

The EXE is enough for normal use. The separately attached manifest, signature,
and public key are optional for independent verification. Compare the EXE with
the SHA-256 in the release notes if you prefer to know exactly what you are
running.

## 🧨 Known rough edges

- **Antivirus heuristic false positives:** Portable runtime DLL redirection (Chrome++'s `version.dll` or Libportable) can trigger heuristic detection (e.g. `@Object.Suspicious`) in security software such as ESET Security, Windows Defender, or third-party suites, potentially terminating running browser processes or quarantining executables. If an installed browser executable unexpectedly disappears, check your antivirus logs and consider adding the browser directory (e.g., `D:\Tools\Browser\`) to your antivirus exclusions.
- **Moving Vivaldi to another PC:** Vivaldi's official Standalone mode does not support moving saved passwords and extensions just by copying the folder. Use Vivaldi Sync beforehand; websites and extensions may still require a fresh sign-in. The app also shows this limitation when Vivaldi is selected.
- **Remote Desktop:** Some graphics-driver and remote-session combinations may prevent the app from opening. Try the local desktop.
- **Experimental labels:** Brave, Helium, and Ungoogled Chromium are usable, but
  their deeper Chrome++ compatibility remains experimental.
- **SmartScreen warnings:** The binary is not Authenticode-signed yet. A warning
  is expected.
- **Manual orientation required:** Existing folders do not import themselves.
  Select the target, then use **Check configuration** or **Relocate…**.
- **Windows x64 only:** Windows 10 22H2 or Windows 11. Older systems are not
  supported.

## ⚠️ Unsupported Browsers: Microsoft Edge

Support for **Microsoft Edge** has been removed (supported browser count is now 14). Rationale:

1. **Kernel-level Code Integrity Guard (CIG) Rejection**: Microsoft Edge 119+ enforces hardcoded Code Integrity Guard (`BLOCK_NON_MICROSOFT_BINARIES_ALWAYS_ON`) on all sandboxed renderer processes. Non-Microsoft-signed portable DLLs are blocked by the Windows kernel, causing web renderers to crash with `0xC0000428 (STATUS_INVALID_IMAGE_HASH)`.
2. **Bypass Switches Deprecated**: The Chromium `--disable-features=RendererCodeIntegrity` flag and related policies have been deprecated and ignored by Microsoft in modern Edge releases.
3. **Architectural Parity**: Edge lacks native portable parameter support and frequently alters internal version directory layouts, making wrapper launchers fragile against upstream updates. To preserve a clean and reliable codebase, Edge support has been discontinued.

## 🙅 What it deliberately does not do

- It does not launch or supervise browsers.
- It does not register a default browser or create taskbar pins.
- It does not read browser history.
- It does not execute downloaded installers as setup programs.
- It does not treat a download mirror as proof of authenticity.

You get a browser downloader and manager—not another tray resident that develops
opinions.

## 🤖 AI disclosure & license

AI drafted a large share of the code, tests, parsers, and release plumbing. A
human supplied the constraints, tested real browsers, rejected ideas that
compiled but should not have existed, and remains responsible for the result.

The compiler held veto power. Clippy offered persistent feedback. Neither was
allowed near the default-browser registry, which conveniently does not exist
here.

The project is available under either the [MIT License](LICENSE-MIT) or the
[Apache License 2.0](LICENSE-APACHE), at your option (`MIT OR Apache-2.0`).
Third-party browsers and runtime components retain their own licenses, notices,
and signing requirements.

---

More reading:

- [User guide](docs/USER_GUIDE.md) / [中文用户指南](docs/USER_GUIDE.zh-CN.md)
- [Changelog](CHANGELOG.md) / [中文更新记录](CHANGELOG.zh-CN.md)
- [Security](SECURITY.md) / [Privacy](PRIVACY.md)
- [Third-party notices](THIRD_PARTY_NOTICES.md)
- [Contributing](CONTRIBUTING.md)
