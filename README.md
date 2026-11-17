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
- `bundle/msi/…` — MSI installer

## Build on GitHub (no local tools needed)

- **Test build:** Actions → **Build Windows** → **Run workflow**. When it finishes, download **rdx-explorer-windows** from the run's Artifacts (kept 90 days).
- **Release:** bump `version` in `src-tauri/tauri.conf.json` and `package.json`, commit, then tag and push:
  ```
  git tag v0.1.0
  git push origin v0.1.0
  ```
  The exe and installers are attached to a new release on the **Releases** page.

The exe isn't code-signed, so Windows SmartScreen will warn on first run — click **More info → Run anyway**.

You can also open `src/index.html` straight in a browser to try the UI in demo mode (sample files, no real drives).

## Layout

| Path | Contents |
|---|---|
| `src/index.html` | The whole frontend (UI, themes, layout, settings) |
| `src/vendor/` | xterm.js for the built-in terminal |
| `src/assets/` | RDX logos |
| `src-tauri/src/main.rs` | File system, drives, network, copy/move, watcher |
| `src-tauri/src/shell.rs` | Windows right-click menu and Properties |
| `src-tauri/src/term.rs` | Built-in terminal (ConPTY) |
| `src-tauri/src/defexp.rs` | "Replace File Explorer" (Win+E and folder opening) |

## Syncing between computers

```
git pull                 # before you start work
git add -A
git commit -m "What changed"
git push                 # when you're done
```
