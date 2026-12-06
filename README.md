# RDX Explorer

A multi-pane file explorer for Windows, built with [Tauri](https://tauri.app) (Rust backend, single-page HTML/JS frontend).

## Set up on a new computer

1. Install the tools (one time):
   - [Node.js](https://nodejs.org) LTS
   - [Rust](https://rustup.rs) (`rustup` — default options)
   - Visual Studio Build Tools with **Desktop development with C++** (Rust needs the MSVC linker)
2. Get the code and its packages:
   ```
   git clone https://github.com/Shane-RDX/rdx-explorer.git
   cd rdx-explorer
   npm install
   ```

## Run and build

| Command | What it does |
|---|---|
| `npm run dev` | Runs the app with live reload while editing |
| `npm run build` | Builds the app and installers |
| `npm run icons` | Regenerates the app icons from `app-icon.svg` |

The build lands in `src-tauri/target/release/`:
- `rdx-explorer.exe` — portable app
- `bundle/nsis/RDX Explorer_<version>_x64-setup.exe` — installer

## Build on GitHub (no local tools needed)

- **Test build:** Actions → **Build Windows** → **Run workflow**. When it finishes, download **rdx-explorer-windows** from the run's Artifacts (kept 90 days).
- **Release:** bump `version` in `package.json`, `src-tauri/tauri.conf.json` and `src-tauri/Cargo.toml` (the app shows the Cargo one), commit and push to `main`. GitHub sees the new version, builds it and publishes release `v<version>` by itself. A push that doesn't change the version builds nothing.
  - Creating a release by hand on the **Releases** page, or pushing a `v*` tag, still works too.

The exe and installers are attached to a new release on the **Releases** page.

The exe isn't code-signed, so Windows SmartScreen will warn on first run — click **More info → Run anyway**.

You can also open `src/index.html` straight in a browser to try the UI in demo mode (sample files, no real drives).

## Layout

| Path | Contents |
|---|---|
| `src/index.html` | The whole frontend (UI, themes, layout, settings) |
| `src/vendor/` | xterm.js for the built-in terminal |
| `src/assets/` | RDX logos |
| `src-tauri/src/main.rs` | File system, drives, network, watcher |
| `src-tauri/src/transfers.rs` | Copy/move with progress, pause/resume and cancel (unit-tested) |
| `src-tauri/src/compare.rs` | Folder compare for Compare → Update / Mirror (unit-tested) |
| `src-tauri/src/search.rs` | Search with filters (unit-tested) |
| `src-tauri/src/shell.rs` | Windows right-click menu and Properties |
| `src-tauri/src/term.rs` | Built-in terminal (ConPTY) |
| `src-tauri/src/defexp.rs` | "Replace File Explorer" (Win+E and folder opening) |

## Updating

Customise → About shows the version and a **Check for updates** button. It asks GitHub for the latest release; if there is a newer one, **Download and install** fetches the setup exe and runs it quietly — RDX Explorer closes, updates, and reopens, keeping the Replace File Explorer switches. The installer renames the old exe out of the way before writing the new one, so a copy it can't close (for example one running as administrator) no longer stops the update; the old file is deleted afterwards. The app also checks once a day when it starts and shows a small notice if something newer is out (switch off under About).

While the repository is private, GitHub needs a token for this: create a fine-grained personal access token with read-only **Contents** on rdx-explorer and paste it under About → GitHub token. Once the repository is public no token is needed.

## Search with filters

**Ctrl F**, the sliders button beside a pane's Filter box, or the command palette opens Search for the pane's folder. It looks in subfolders too (untick **Include subfolders** for just this folder), and every filter you set must match:

- **Name**: words that must all be in the name (`bracket m8`), or a pattern with `*` and `?` matched against the whole name (`BG2-1*.sldprt`).
- **Type**: anything, files only or folders only.
- **Kind of file**: CAD, Documents, Pictures, Video, Audio, Archives, Code (hover a chip for its extensions), plus any other extensions typed in (`nc, ipt`).
- **Size** (at least / at most), **Date modified** (today, last 7 or 30 days, this year, more than a year ago, or between two dates), and **Containing text** (reads files up to 50 MB; slower).

Results stop at 5,000. Double-click one to open it, or use its arrow button to show it in the pane. Tick results (**Select all** or Ctrl A ticks every one, then untick any you don't want; ticking none uses all of them) and **Copy to…** or **Move to…** a folder open in a pane, a favourite, or a typed path. Same-named items go through the usual Replace / Keep both / Skip question; results from different folders that share a name are always kept as "name (2)" rather than replacing each other.

## Compare folders

The **Compare** button on the pane strip (or the command palette) compares the folders in the two panes, or two folders selected in one pane, including subfolders. Files match when size and date agree (within 2 s, for FAT drives and NAS boxes); tick **Check contents** to compare equal-size files byte for byte instead.

- **Update** copies what's only on, or newer on, one side to the other. Nothing is deleted and conflicts are left alone.
- **Mirror** makes the other side match exactly: it also replaces files that are newer there and deletes what the source doesn't have.
- Tick rows to copy or delete just those.

Every Update, Mirror or delete shows what it will do and asks first. Copies use the normal progress card (Pause / Cancel). Replaced files and deleted items go to the Recycle Bin, except on network drives, which have none: there they are gone for good, and the confirm box says so. Folders that can't be read are left out, so they are never deleted as "missing".

## Replace File Explorer

Customise → Windows has two switches: **Open folders and drives in RDX Explorer**, and **Also take over Win+E** (off by default, needs the first one). They can only be turned on from an **installed** copy (the setup exe), never a portable or OneDrive copy, because Windows breaks if the registered exe is moved or deleted.

Safety nets: every start repairs a registration that points at a missing exe; the uninstaller undoes the takeover; and `rdx-explorer.exe --unregister-default` undoes it from a command line without opening a window.

## If folders won't open

If double-clicking folders, drives or Win+E shows **"Application not found"** or File Explorer hangs on "Working on it…", double-click **[tools/restore-file-explorer.reg](tools/restore-file-explorer.reg)** and accept the prompt. It puts folders, drives and Win+E back to the normal File Explorer with no app, admin or install needed. (It also clears any default another app such as OneCommander had saved; turn that app's setting on again afterwards.)

## Syncing between computers

```
git pull                 # before you start work
git add -A
git commit -m "What changed"
git push                 # when you're done
```
