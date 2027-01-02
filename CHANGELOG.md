# Changelog

[简体中文](CHANGELOG.zh-CN.md) · English

## v0.9.22 — 2027-01-02

- Test update target for signed in-app self-update verification with ordinary-folder owner/ACL relaxation and updated auto-update menu action.

## v0.9.21 — 2027-01-02

- Test update target for signed in-app self-update verification including ordinary-folder owner/ACL relaxation.

## v0.9.20 — 2027-01-02

- Allow automatic updates in ordinary current-user-writable fixed-NTFS folders even when the folder or executable inherits an owner SID from an older installation or migrated volume (for example D:\Tools\Browser), while keeping private staging and system-directory protections strict.

## v0.9.19 — 2027-01-02

- Test update target for signed in-app self-update verification, menu confirmation, read-only trial startup and recovery.

## v0.9.18 — 2027-01-02

- Allow signed in-app updates in ordinary current-user-writable NTFS directories on any fixed drive (including Desktop, Downloads and non-system folders), excluding system directories and unwritable locations. The update menu action is now centered and labeled “Auto-update and restart”.

## v0.9.17 — 2027-01-02

- Test update target for signed in-app self-update verification, confirmation, read-only trial startup and recovery.

## v0.9.16 — 2027-01-02

- Test update target for signed in-app self-update verification, confirmation, read-only trial startup and recovery.

## v0.9.15 — 2027-01-02

- First keyed test release with the embedded application-update public key. Install manually once; later authorized versions can update in place after confirmation.

## v0.9.14 — 2027-01-02

- Test release enabling signed in-app self-update verification and handoff. Version 0.9.13 can check the signed feed, show “Update and restart” after confirmation, keep GitHub/Gitee links, and update to this version after verification.

## v0.9.13 — 2027-01-02

- Added optional signed application self-update support. Updates require explicit user confirmation, verify a signed feed and artifact digest, keep the previous executable for recovery, launch the new version read-only for startup verification, and preserve configuration and managed browsers.

## v0.9.12 — 2026-12-24

- Large GitHub downloads now prefer acceleration routes that transfer a small sample faster, rather than routes that merely respond sooner. Official fallback and download integrity checks are unchanged.
- Removed hard-coded Libportable version ceilings for Firefox, LibreWolf, Floorp, and Zen 1.x. Firefox and LibreWolf still require version 115 or later, Floorp requires 12 or later, and Zen requires 1.23 or later in the 1.x series. Portable setup is still verified before installation completes.
- Browser shortcuts are now created directly through Windows without launching PowerShell.

## v0.9.11 — 2026-12-21

- Fixed SkyKakapo Stable downloads repeatedly failing integrity verification: official release information is now cross-checked with the matching SourceForge version directory for the file name, download URL, and SHA-256 before the verified artifact is downloaded; strict integrity verification remains unchanged.
- Fixed relocating and updating existing flat-root SkyKakapo installations (for example `D:\Program Files\SkyKakapo`) while preserving their existing data directory; fresh installations continue to use the default `App\Profiles` layout.

## v0.9.10 — 2026-12-17

- Updated signature-verification dependencies to address a potential timing side-channel vulnerability (CVE-2023-49092); browser download, integrity verification, and installation behavior remain unchanged.

## v0.9.9 — 2026-12-16

- Fixed the English interface overflowing the compact 560 × 420 window when an upstream update was available: the status label no longer clips or pushes the browser card wider, and the footer status now uses English punctuation (`Chrome upstream version: 159.0.8154.108 (just now)`).
- Shortened English version-comparison labels (`Update available`, `Local is newer`, `Upstream differs`) so version status stays on one line; Chinese interface text and layout are unchanged.

## v0.9.8 — 2026-12-06

- Fixed Brave downloads in v0.9.7 silently falling back to the GitHub package; Brave Stable and Beta now really use Brave's official download source, so automatic route selection can apply to the official installer.
- v0.9.7 is withdrawn; replace it with v0.9.8. Automatic route selection, other supported browsers, and final integrity verification are unchanged.

## v0.9.7 — 2026-12-06 (withdrawn)

- Brave downloads now prefer Brave's official download source. GitHub and acceleration routes are used only when the official source or its metadata is unavailable.
- Large downloads automatically measure the available routes and may switch to a faster one when the current route stays slow, including between Brave's two official download addresses. No new setting is required.
- The official package is usually smaller than the GitHub package, reducing the download size; final integrity verification is unchanged.
- Other supported browsers also compare multiple official addresses automatically when they are available.
- Withdrawn: Brave's official source did not actually take effect and checks fell back to the GitHub package. Fixed in v0.9.8.

## v0.9.6 — 2026-11-16

- Microsoft Edge support has been discontinued; Browser Harbor now manages 14 browsers. The public README and user guide explain why Edge can no longer be made portable reliably.
- If your configuration selected Edge, the next launch opens on Google Chrome instead. No browser files, profiles, or user data are deleted or modified by this change.
- Edge-only launcher, installation and diagnostic handling has been removed, so every remaining browser keeps its own native portable layout without special cases.

## v0.9.5 — 2026-11-16

- Completely eliminated Edge portable's `STATUS_INVALID_IMAGE_HASH` ("Compatibility issue") crashes by replacing the legacy PE import injection (setdll/version.dll) with a native, zero-resident launcher (`Edge.exe`).
- The native `Edge.exe` launcher embeds official full-resolution multi-frame Edge icons (up to 256x256 true color) and automatically binds user data to the portable `Profiles` directory.
- Guaranteed full-scenario data isolation: launching directly, launching via shortcut, or being invoked by external apps (such as when configured as a default browser) always stays within `Profiles` without leaking data to the system C: drive.
- Edge's core browser executable retains its 100% untouched Microsoft Authenticode digital signature, ensuring full compatibility with Windows Code Integrity Guard.
- "Inspect configuration" adds launcher status checks and automatic cleanup of legacy injection DLLs via "Repair portable configuration".

## v0.9.4 — 2026-11-15 (withdrawn)

- Attempted to pass `--disable-features=RendererCodeIntegrity` to Edge; withdrawn because Microsoft Edge version 119+ completely ignores this command-line flag and policy, leaving the PE injection crash unresolved. Superseded by v0.9.5.

## v0.9.3 — 2026-11-13

- Fixed Chrome Beta being incorrectly reported as Stable or showing a channel mismatch after installation; the same correction applies to Edge and Brave.
- Switching the selected channel no longer changes the recorded installed channel. Channel-switch and downgrade confirmations remain separate.
- For Chrome, Edge, or Brave installed with an older Browser Harbor version, reinstall the desired channel once using v0.9.3 to establish its channel record.

## v0.9.2 — 2026-11-08

- When an installation or upgrade is blocked because the browser is still running, the message now lists the detected process names and PIDs (up to three), so you can see exactly what is holding the program files.
- Browser Harbor no longer counts its own process as a running browser, so the tool cannot block itself when it sits inside the browser directory.

## v0.9.1 — 2026-11-06

- The "Source" label on the browser overview page is now a clickable hyperlink to each browser's official website or GitHub Releases page.
- Enhanced file-lock detection before browser installations and updates, safely blocking replacements while browser executables are in use to prevent crashes.
- Added actionable guidance in configuration diagnostics and status tooltips when browser executables are missing or quarantined by antivirus software.

## v0.9.0 — 2026-11-04

- Signed verification info now prefers the project-maintained Gitee mirror before existing GitHub accelerator and direct routes.
- Older signed metadata can no longer replace a newer verified cache, including during manual refresh.

## v0.8.1 — 2026-11-04

- Chrome++ and Libportable updates are now checked by the frequent lightweight metadata probe.
- Release builds use the latest signed metadata snapshot instead of an older copy embedded in the source branch.
- Added advanced controls for automatic verification checks, signed offline fallback, and manual refresh.

## v0.8.0 — 2026-11-04

- Improved download performance by preferring responsive accelerators and switching away from stalled routes.
- Interrupted downloads can resume when the cached data still matches the release and the source supports it. Final size and hash verification remain mandatory.
- Newly published browser versions can become available for installation sooner.

## v0.7.0 — 2026-11-02

- Added Catsxp Beta portable packages, with verified installed-build recognition and channel-switch confirmation. Stable remains the default.
- Fixed Catsxp Stable and Beta failing to use the selected user-data and cache directories.
- Improved recovery when retrying interrupted installations and safer handling of closing the app during an installation.
- Fixed updates that kept old Chrome++ files while reporting the new version, and improved detection of portable layouts.
- Require confirmation before downgrading. Manual checks refresh signed release information and identify cached or embedded results.
- **Choose current release package** is available under **Global settings → Advanced → Use a local package instead of downloading**, off by default. It only accepts the checked release, not arbitrary older versions. Turning it off clears selections without deleting packages.
- Keep failed Chrome++ configuration edits pending for retry, and offer a backup-and-reset action for damaged manager settings.
- Improved cancellation and network error messages, and check portable compatibility before downloading the browser package.

## v0.6.12 — 2026-11-01

- Clarified Vivaldi's official password-migration limitation and the recommendation to use Vivaldi Sync before moving to another PC.
- Made version checks faster and reduced waits on poor connections. Download verification remains unchanged.
- Brave selects an available Windows package in the chosen channel when a newer release is still being uploaded.

## v0.6.11 — 2026-11-01 (withdrawn)

### Added

- Added a bilingual notice when Vivaldi is selected, explaining saved-password migration limits and recommending Vivaldi Sync before moving to another PC. Hover for details.

### Fixed

- Fresh browser installations no longer report an upgrade from a historical Chrome++ version. Upgrade messages use the version detected before replacing files.
- A signed metadata cache missing the selected browser is refreshed, and incomplete mirrors no longer hide a complete fallback. The embedded manifest now includes Vivaldi.
- Edge no longer falls back to obsolete MSI metadata when Microsoft's live lookup fails. Starting a new check clears the previous result; a newer local version is labeled clearly.

## v0.6.10 — 2026-10-31 (withdrawn)

### Fixed

- Fixed Edge 156 Stable installation failing during archive extraction.
- Edge Stable and Beta now use Microsoft's official CDP 7z payload, which contains the complete `MSEDGE.7Z` browser archive.
- Removed obsolete Edge Enterprise MSI entries from signed metadata generation and fallback handling.

## v0.6.9 — 2026-10-31

### Added

- Added Vivaldi (Stable x64) as the 15th supported browser target.
- Controlled two-stage extraction from the official installer without running it.
- Enabled native Standalone mode, with user data beside the program directory under the Browser Root and no third-party DLL injection.
- Automatically strips background `update_notifier.exe` on install and update.
- Updated documentation and architecture specifications across all public and internal references.

## v0.6.8 — 2026-10-30

### Changed

- Refined cross-channel upgrade experience: when the installed browser channel
  differs from the selected channel, the overview displays a clear "Channel mismatch"
  status and the action button clearly states "Install using {Channel} channel"
  (or "Install from local {Channel} package"), eliminating misleading version comparisons.
- Added channel detection for Iceweasel (ESR and Release).
- Forward-expanded Floorp Libportable compatibility gate to v12–v14.

## v0.6.7 — 2026-10-30

### Fixed

- Fixed Libportable version gate blocking Zen browser updates to 1.24b+.
- Improved runtime preparation error reporting with specific error descriptions
  and localization.

## v0.6.6 — 2026-10-29

### Fixed

- Fixed a configuration check false positive where upgraded legacy configs
  drifted between internal profile and user data paths until manually reselected.
- Added actionable guidance for Windows permission barriers when switching to
  portable configuration mode or installing under protected directories like
  C:\ or Program Files.

## v0.6.5 — 2026-10-29

### Changed

- “Load local package” is now “Choose local installer package,” and the
  follow-up action names no longer imply that the browser will be downloaded.
- Local-package selection now shows the selected target, channel, build, and
  path in the footer.
- Mismatched local packages now report the expected browser, version, and file
  name instead of a generic size or digest error.

## v0.6.4 — 2026-10-29

### Changed

- A newer Browser Harbor release now turns the footer version control into a
  highlighted update chip.
- Clicking the version control opens a compact release-site menu with GitHub
  and Gitee. No full URLs or imitation brand icons are shown.

## v0.6.3 — 2026-10-29

### Fixed

- Folder selection no longer hits Windows Shell’s “folder unavailable” error
  when a directory and an archive with the same base name exist side by side.
  The picker opens their parent instead.

## v0.6.2 — 2026-10-29

### Added

- Browser Harbor now checks the latest stable release at startup. When a newer
  version exists, the footer version link gains an `↑` and opens the release page.

### Fixed

- Native folder and file pickers now canonicalize their starting directory and
  fall back to the nearest existing parent, reducing transient Windows Shell
  “folder unavailable” errors.

## v0.6.1 — 2026-10-29

### Fixed

- Daily signed release metadata now refreshes reliably for browsers that require
  Browser Harbor to calculate their artifact hash, including Catsxp.
- If one browser source fails to refresh, Browser Harbor keeps that browser's
  previous signed entry and continues refreshing the rest of the manifest.
- The Browser Root example now names the currently selected browser instead of
  always showing Helium.

## v0.6.0 — 2026-10-29

### Added

- Chrome and Edge now offer Stable and Beta channels.
- Firefox now offers Stable, ESR, and Beta channels.
- Brave now offers Stable and Beta channels, selected by official release names instead of unreliable prerelease flags.
- Installation now detects the channel of the existing local executable and asks before replacing a different channel in the same Browser Root.

### Fixed

- Libportable now accepts tested Firefox 159 and 160 Beta builds while still rejecting untested 161 Nightly.
- The cache-directory input now shows a short “Leave empty to follow Profile” placeholder while retaining the full hover explanation.

## v0.5.4 — 2026-10-29

### Changed

- The manager configuration file is now named `BrowserHarbor.json` in both user and portable modes.
- Existing `manager.json` files are migrated automatically on startup. A conflicting older file is preserved as a numbered backup.

## v0.5.3 — 2026-10-28

### Changed

- Rewrote the cache-directory hint in plain language without exposing a raw path template.
- The configuration dialog now uses the same “Check configuration” name as the button that opens it.

## v0.5.2 — 2026-10-28

### Changed

- The timeout and proxy inputs now share one left edge in global settings.
- The current configuration path uses the full remaining row width and remains visible without a narrow side column.
- Proxy and cache cards now keep equal height; the cache cleanup explanation is available on hover.
- “HTTPS prefix” is renamed to “Accelerator prefix” so its purpose is clear without transport jargon.
- English global settings now fit without scrolling, with complete localized labels for the configuration path.

## v0.5.1 — 2026-10-28

### Changed

- Proxy/timeout settings and download-cache controls now share one two-column row in global settings.
- This reduces vertical scrolling and brings Configuration location into view sooner.

## v0.5.0 — 2026-10-28

### Added

- `manager.json` can now live in the per-user configuration directory or beside the Browser Harbor EXE for portable use.
- Switching configuration locations writes the current settings to the selected location; portable mode requires a writable EXE directory.

### Changed

- Most targets now expose one **User data directory** instead of separate User data and Profile fields. The interface keeps the internal Profile path synchronized automatically.
- The separate **Profile location** field is shown only for Floorp and LibreWolf, where the distribution needs an explicit profile location.
- Configuration diagnostics and relocation previews follow the same visibility rule, avoiding duplicate Profile rows for targets that share one data root.

### Fixed

- “Data directory” and “Profile directory” no longer appear as two equivalent editable fields for browsers that use the same root.

## v0.4.2 — 2026-10-28

### Changed

- Renamed the ambiguous “Data directory” field to “User data directory” and added explanations to every directory label.
- Clarified that Profile is an advanced per-profile subdirectory and that clearing a required derived path restores its default.
- Clarified that the custom cache field is a cache root; Chromium commonly stores HTTP cache under `<cache root>\<Profile>\Cache\Cache_Data`.
- Documented that path changes for an existing browser are applied through **Check configuration** and its portable INI repair.

### Fixed

- The Chrome++ page now explains that browser installation or upgrade downloads and installs Chrome++ automatically.
- The Chrome++ update tooltip now states that a detected version changes only after the confirmed replacement finishes.

## v0.4.1 — 2026-10-28

### Fixed

- A deleted Browser Root or Program Directory is now shown as “Directory missing” instead of reusing the last-install receipt as the current version.
- An existing Program Directory without the expected browser executable is shown as “Installation incomplete”.
- Install paths and the last-install receipt remain preserved, so the user can reinstall in place or reconnect removable storage.
- An uninstalled Chrome++ runtime no longer displays its previous stored version as the current version.
- Truncated footer and Chrome++ version labels show only one tooltip on hover.
- The shortcut toggle now shares the same right edge as the directory fields.

## v0.4.0 — 2026-10-27

### Added

- Chrome++ can now be updated independently from the browser after an explicit update check.
- When a Chrome++ update has been detected, browser upgrades show both browser and Chrome++ version transitions before proceeding.

### Reliability

- Chrome++ update preflight scans every process in the selected target’s program directory, including multiple windows, background processes, and Edge version directories.
- Running other browser brands do not block the selected target, and Browser Harbor never force-closes a browser.
- Chrome++ update stages and backs up files, checks for running instances again before commit, and rolls back on failure.
- One verified Chrome++ artifact is reused by later targets while its SHA-256 cache entry remains available.

## v0.3.1 — 2026-10-27

### Fixed

- The Chrome++ integration and configuration cards now use the same heading rhythm, with the installed Chrome++ version and update action moved into the integration heading row.
- Footer status messages now use all space before the right-side controls; long messages still truncate before the language, appearance, global settings, and version controls.

## v0.3.0 — 2026-10-27

### Changed

- Floorp and LibreWolf now use mandatory Libportable injection instead of package-bundled launchers.
- All Firefox-family targets now remain portable when their browser executable is launched directly.
- Floorp keeps `data/profile/default`; LibreWolf keeps `Profiles/Default`.
- Bundled Floorp/LibreWolf launchers and LibreWolf updater/task scripts are removed to prevent update and launch conflicts.
- Floorp's local version display strips the internal `@<Gecko version>` suffix, so it compares correctly with upstream.

### Reliability

- Existing custom browser and profile paths are preserved when upgrading from older settings.
- Portable setup is only reported as successful after runtime injection is verified.

## v0.2.1 — 2026-10-26

### Fixed

- Browser relocation now rejects a known different browser even when both use the same `chrome.exe` filename. Unknown custom programs require an explicit identity warning during confirmation.
- A saved window position is clamped to the current virtual desktop, preventing the application from opening entirely off-screen after a display change.

### Added

- The Chrome++ page now links to its upstream source and GPL-3.0 license.

### Documentation

- Public documentation now focuses on installation, operation, verification, and troubleshooting.

## v0.2.0 — 2026-10-26

- First stable release with verified downloads.
- Signed release metadata, automatic upstream checks, and verified-result reuse.
- Required integrity verification for browsers, Chrome++, Libportable, and local packages.
- Chinese and English user interface.

## v0.1.0 — 2026-10-26

- Initial public release with 14 browser targets, portable layouts, Chrome++ and Libportable integration, configuration checks, and immediate autosave.

## Current limitations

- Brave, Helium, and Ungoogled Chromium retain an experimental Chrome++ compatibility label.
- The executable is not Authenticode-signed.
- Existing arbitrary browser directories are not imported automatically.
- Default-browser registration, taskbar integration, browser launching, process supervision, and history access are intentionally out of scope.
