---
title: macOS Chromium `code_sign_clone` growth (74.93 GiB Chrome + 2.45 GiB Aside) and browser cache safety
hostname: jeffreys-macbook-pro
date: 2026-12-28
status: active
paths:
  - /private/var/folders/j0/byd1z6px50v88lf679bgt0h00000gn/X/com.google.Chrome.code_sign_clone
  - /private/var/folders/j0/byd1z6px50v88lf679bgt0h00000gn/X/at.studio.AsideBrowser.code_sign_clone
  - ~/Library/Caches/Aside
  - ~/Library/Caches/Google
  - ~/Library/Caches/ms-playwright
safety_rule: do not expect real disk recovery from same-version `code_sign_clone` dirs; never delete `~/Library/Application Support/{Google,Aside}` (profile/auth state)
companions:
  - 2026-08-25-code-sign-clone-attribution.md
  - 2026-08-25-codesign-clone-killswitch-side-effects.md
  - 2026-10-17-codesign-clone-du-is-phantom-when-versions-match.md
---

# macOS Chromium `code_sign_clone` growth and browser cache safety

**Research date:** 2026-12-28 (PST; live capture `2026-12-29T02:01Z` / `2026-12-28 18:01 PST`).
**Method:** Fresh web search against primary sources (Chromium source, Chromium issue tracker references, Apple `clonefile(2)` / `copyfile(3)` documentation, Playwright docs) + read-only live Mac inspection + review of prior repo notes.

## Executive verdict

1. **`com.google.Chrome.code_sign_clone` (51 clones, `78,573,596 KiB` / `74.93 GiB` apparent `du`) is ≈ 0 GiB real disk today.** Every single clone holds version `159.0.8154.113`, identical to `/Applications/Google Chrome.app` (`159.0.8154.113`), and hard-links the exact same main executable inode (`dev=16777235 ino=3106905290 nlink=52`). Deleting them while versions match frees virtually zero physical APFS bytes.
2. **`at.studio.AsideBrowser.code_sign_clone` (2 clones, `2,565,096 KiB` / `2.45 GiB` apparent `du`) is version-mismatched vs `Info.plist`, yet still shares framework extents right now.** Both clones are `2.0.2651.161` (matching running `pid 22207`) while `/Applications/Aside.app/Contents/Info.plist` is `2.0.2653.51` (`nlink=1`, `ino=3150002763`, updated `2026-12-29 00:48:04`). However, `/Applications/Aside.app/Contents/Frameworks/Aside Framework.framework/Versions/` still contains **both** `2.0.2651.161` and `2.0.2653.51` (`Current -> 2.0.2653.51`), so the framework extents remain co-resident with `/Applications/Aside.app` until Aside restarts and prunes the old version directory. The only unshared inode is the `53,888`-byte main executable `Aside` (`ino=3084103892`, `nlink=2`).
3. **Why 51 Chrome clones accumulated on Dec 28, 2026:** Boot time was `Sat Dec 26 10:54:02 2026`. Only 3 clones predate Dec 28 (1 on Dec 26, 2 on Dec 27). **48 clones were created on Dec 28 in repetitive bursts of 5 launches spaced ~11–19 seconds apart** (`08:37`, `08:53`, `09:04`, `10:07`, `10:18`, `10:29`, `10:42`, `12:31`, plus 2 at `13:xx` and 6 at `14:xx`). Because each clone is left behind when Chromium exits ungracefully or is killed (`SIGKILL`) without running `--type=code-sign-clone-cleanup`, repeated automated launches accumulated 51 orphaned dirs. Notably, the currently running headless Chrome (`pid 83506`, started `17:59:47 PST`) passes `--disable-features=MacAppCodeSignClone` and created **no** new clone (newest clone on disk is `14:56:58 PST`).
4. **Browser cache safety:** `~/Library/Caches/Aside` (`3.2 GiB`, verified `Cache/` and `Code Cache/` inside `Default/`) and `~/Library/Caches/Google` (`63 MiB`) are rebuildable HTTP/script caches safe to clear when the browser is quit. `~/Library/Caches/ms-playwright` (`520 MiB`) holds **downloaded browser binaries** (`chromium-1208`, `chromium_headless_shell-1208`, `ffmpeg-1011`), not HTTP cache — safe to delete only if you accept re-downloading them, and avoid while Playwright processes (`pid 98961`) are active. `~/Library/Application Support/Google` (`6.0 GiB`) and `~/Library/Application Support/Aside` (`5.5 GiB`) hold **profiles, cookies, auth, extensions, and local state** — never clear blindly.

---

## 1. Primary-source mechanism & APFS semantics

| Component | Primary source | Current verified behavior |
| --- | --- | --- |
| `CodeSignCloneManager` (`kMacAppCodeSignClone`) | Chromium source: [`chrome/browser/mac/code_sign_clone_manager.h`](https://chromium.googlesource.com/chromium/src/+/refs/heads/main/chrome/browser/mac/code_sign_clone_manager.h) and [`.mm`](https://chromium.googlesource.com/chromium/src/+/refs/heads/main/chrome/browser/mac/code_sign_clone_manager.mm) (copyright 2024+, M125+) | On launch on macOS 11+, queries private `_dirhelper` with `DIRHELPER_USER_LOCAL_TRANSLOCATION` (`/private/var/folders/.../X/`), creates `<bundle_id>.code_sign_clone/code_sign_clone.XXXXXX/`, APFS-clones the `.app` bundle via `clonefile(2)`, validates/removes quarantine attributes, and replaces the main executable with a **hard link** to the source app's main executable. Exists so a running browser's static and dynamic code signatures stay valid across background staged updates. |
| Cleanup helper | Chromium source: `chrome/browser/mac/code_sign_clone_manager.mm` (`--type=code-sign-clone-cleanup`) | During graceful shutdown, spawns `--type=code-sign-clone-cleanup`, which polls `getppid() != 1` and deletes the temporary clone. On `SIGKILL`, crashes, or automation exits that skip graceful close (`browser.close()`), the helper does not run and the directory persists until reboot (which clears `/var/folders/.../X/`). |
| Kill-switch | Chromium feature flag `MacAppCodeSignClone` (`--disable-features=MacAppCodeSignClone`); Chromium bug tracker notes on *Chrome for Testing* | Passing `--disable-features=MacAppCodeSignClone` prevents clone creation entirely. Official *Chrome for Testing* builds omit this feature because they do not self-update. |
| APFS `clonefile(2)` / `copyfile(3)` | Apple `clonefile(2)` and `copyfile(3)` (`COPYFILE_CLONE`) man pages (macOS 10.12+ / APFS) | `clonefile()` creates a copy-on-write clone whose data blocks/extents are **shared** with the source file; only metadata/attributes/ACLs/xattrs are independent. New physical blocks are allocated only when bytes are modified. `du(1)` sums allocated blocks per directory entry without deduplicating shared APFS extents, so it over-reports N clones of the same file by N×. |
| Playwright browser cache | [Playwright docs](https://playwright.dev/docs/browsers) (`PLAYWRIGHT_BROWSERS_PATH`) | On macOS, Playwright installs browser binaries into `~/Library/Caches/ms-playwright` by default (Linux: `~/.cache/ms-playwright`). Deleting it requires re-downloading binaries on next use. |
| Chromium macOS paths | Chromium docs (`user_data_dir` on macOS) | Profile/user data (history, cookies, bookmarks, extensions, auth) lives in `~/Library/Application Support/Google/Chrome/`. Transient cache lives in `~/Library/Caches/Google/Chrome/` (and `~/Library/Caches/Aside/` for Chromium-based Aside). |

**Disclosure on primary-source access:** Fresh `search_web` calls succeeded against Chromium source indexes, `chromium.org`, Apple man-page mirrors, GitHub issue threads, and `playwright.dev`. Direct unauthenticated access to `issues.chromium.org` issue bodies (e.g., `340836884` cited in historical notes) remains behind Google sign-in, so issue-body status claims are treated as secondary/historical rather than freshly verified.

---

## 2. Live Mac state (2026-12-28 18:01 PST / 2026-12-29 02:01 UTC)

### Disk & boot baseline
- `kern.boottime`: `Sat Dec 26 10:54:02 2026`
- `df -h /System/Volumes/Data`: `926Gi` total, `704Gi` used, `107Gi` avail (`87%` capacity)
- Top of `/private/var/folders/j0/byd1z6px50v88lf679bgt0h00000gn/X/`: only two dirs (`at.studio.AsideBrowser.code_sign_clone` and `com.google.Chrome.code_sign_clone`).
- Active `--type=code-sign-clone-cleanup` processes: `0`.

### Chrome (`com.google.Chrome.code_sign_clone`) — PHANTOM `du`
- Installed `/Applications/Google Chrome.app`: `CFBundleShortVersionString = 159.0.8154.113`, `du -sh = 1.5G`.
- Installed framework `Versions/`: `159.0.8154.110`, `159.0.8154.113`, `Current -> 159.0.8154.113`.
- Directory entries: `52` subdirectories total = **51 `code_sign_clone.*` dirs** + 1 empty `.dm-quarantine` dir (created `Dec 27 22:01`).
- `du`: `78,573,596 KiB` (`74.93 GiB`; `1.5G` per clone).
- Version histogram across all 51 clones: **`51 × 159.0.8154.113`** (100% match with installed Chrome).
- Hard-link inode check:
  - `/Applications/Google Chrome.app/Contents/MacOS/Google Chrome`: `dev=16777235 ino=3106905290 nlink=52 size=349152`
  - Sampled clones (`3dtbnJ`, `6I3IKu`, `7fqTb7`): exact same `dev=16777235 ino=3106905290 nlink=52 size=349152`.
- `lsof +D` false-positive confirmed: running headless Chrome `pid 83506` (`--user-data-dir=/Users/jleechan/.config/dot-headless-chrome-test`, started `Mon Dec 28 17:59:47 2026`, passes `--disable-features=MacAppCodeSignClone`) shows up on `code_sign_clone.3dtbnJ/.../Google Chrome` solely because all 51 clones + `/Applications/Google Chrome.app` share inode `3106905290`.

### Aside (`at.studio.AsideBrowser.code_sign_clone`) — Version-mismatched `Info.plist`, framework still co-resident
- Installed `/Applications/Aside.app`: `CFBundleShortVersionString = 2.0.2653.51`, `du -sh = 1.2G`.
- Installed framework `Versions/`: **both** `2.0.2651.161` (`Dec 18 12:23`) and `2.0.2653.51` (`Dec 28 16:29`, `Current -> 2.0.2653.51`).
- Clone dirs: `2` dirs (`code_sign_clone.4xQWma` from `Dec 26 10:56:53`, `code_sign_clone.EK3A11` from `Dec 27 16:17:36`).
- `du`: `2,565,096 KiB` (`2.45 GiB`; `1.2G` each).
- Version histogram: **`2 × 2.0.2651.161`** (matches running Aside `pid 22207`, started `Sun Dec 27 16:17:35 2026`).
- Hard-link inode check:
  - `/Applications/Aside.app/Contents/MacOS/Aside`: `ino=3150002763 nlink=1 size=53888 mtime=2026-12-29 00:48:04` (new version).
  - Both clones: `ino=3084103892 nlink=2 size=53888 mtime=2026-12-18 20:34:38` (old version, held open by `pid 22207`).
- Disk impact: While `2.0.2651.161` remains inside `/Applications/Aside.app/Contents/Frameworks/Aside Framework.framework/Versions/`, the two clones share those framework extents with the app bundle rather than duplicating `2.45 GiB`. Only the `53,888`-byte main executable inode is definitely unshared with the new `2.0.2653.51` app.

### Why 51 Chrome clones accumulated on Dec 28, 2026
Timestamp distribution of the 51 `code_sign_clone.*` directories (since boot `Dec 26 10:54`):
- `2026-12-26 13:xx`: 1
- `2026-12-27 15:xx`: 1
- `2026-12-27 21:xx`: 1
- `2026-12-28 08:xx`: 10 (burst of 5 at `08:37:12–08:38:05`, burst of 5 at `08:53:00–08:53:51`)
- `2026-12-28 09:xx`: 5 (burst of 5 at `09:04:31–09:05:24`)
- `2026-12-28 10:xx`: 20 (four bursts of 5 at `10:07`, `10:18`, `10:29`, `10:42`)
- `2026-12-28 12:xx`: 5 (burst of 5 at `12:31:50–12:32:43`)
- `2026-12-28 13:xx`: 2 (`13:09:16`, `13:11:37`)
- `2026-12-28 14:xx`: 6 (burst at `14:20:25–14:24:25`, plus `14:56:58`)

**Pattern:** 8 distinct bursts of **exactly 5 launches**, each separated by `11–19s`, strongly indicates an automated retry/test harness launching `/Applications/Google Chrome.app` without `--disable-features=MacAppCodeSignClone` (or killing Chrome before graceful exit) on Dec 28. By contrast, `pid 83506` (`17:59:47 PST`) includes `--disable-features=MacAppCodeSignClone` and did **not** add a 52nd clone.

---

## 3. Browser / app cache safety matrix (live measured)

| Path | Live `du` | Contents | Safe to clear? | Notes |
| --- | --- | --- | --- | --- |
| `~/Library/Caches/Aside` | `3.2G` (`Default` `1.5G`, `Profile 2` `706M`, `Profile 3` `686M`, `Profile 5` `333M`) | Verified `Default/` contains only `Cache/` and `Code Cache/` | **Yes** (quit Aside first) | Rebuildable HTTP/script cache; clearing does not remove profiles or logins. |
| `~/Library/Caches/Google` | `63M` (`Chrome` `57M`, `Chrome-headless` `5.9M`) | Chrome HTTP/script cache | **Yes** (quit Chrome first) | Rebuildable; tiny payoff today. |
| `~/Library/Caches/ms-playwright` | `520M` (`chromium-1208` `330M`, `chromium_headless_shell-1208` `187M`, `ffmpeg-1011` `2.5M`) | Downloaded Playwright browser binaries | **Conditional** (do not delete while Playwright `pid 98961` runs) | Not transient cache; next Playwright run will re-download if removed. |
| `~/Library/Application Support/Google` | `6.0G` (`Chrome` `4.7G`, `GoogleUpdater` `810M`, `Chrome-headless` `500M`, `Chrome for Testing` `9.3M`) | **Profiles, cookies, auth, extensions, history, updater state** | **No** | Never bulk-delete. |
| `~/Library/Application Support/Aside` | `5.5G` (`Default` `2.7G`, `Profile 3` `870M`, `Profile 2` `400M`, `AsideDaemon` `355M`, `AsideUpdater` `299M`, `component_crx_cache` `252M`, `SODALanguagePacks` `194M`, `AsideAgentManager` `122M`) | **Profiles, cookies, auth, extensions, daemon/updater state** | **No** | Never bulk-delete. |

---

## 4. Historical context vs current verified findings

- **2026-08-25 (`2026-08-25-code-sign-clone-attribution.md`):** Documented 48 Chrome clones (`66 GiB` `du`, mixed builds `.140/.173/.174`) + 1 Aside clone (`2.0 GiB`). Root cause remains the same Chromium `MacAppCodeSignClone` feature.
- **2026-08-25 (`2026-08-25-codesign-clone-killswitch-side-effects.md`):** Documented `--disable-features=MacAppCodeSignClone` as safe for Chrome/automation and confirmed Electron/packaged Aside does not expose an external `ELECTRON_*` env var to disable it. Note that the live `pid 83506` today **is** passing `--disable-features=MacAppCodeSignClone` directly on the Chrome command line.
- **2026-10-17 (`2026-10-17-codesign-clone-du-is-phantom-when-versions-match.md`):** Found `50 × 155.0.8059.80` (`66.17 GiB` `du`, `≈ 0 GiB` real) and the `lsof +D` shared-inode trap. Both findings **reproduced identically** on 2026-12-28 with `51 × 159.0.8154.113` (`74.93 GiB` `du`, `nlink=52`).
- **New on 2026-12-28:** (a) Quantified the exact 5-launch burst signature (`11–19s` spacing, 48 clones on Dec 28 alone) pointing to automated launches without the kill-switch/graceful close; (b) observed Aside's pending update (`2.0.2651.161` running vs `2.0.2653.51` installed, both frameworks still present on disk); (c) measured exact live sizes for `~/Library/Caches/{Aside,Google,ms-playwright}` and `~/Library/Application Support/{Google,Aside}`.
