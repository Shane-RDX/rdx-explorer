//! Updates from the GitHub releases of this repo (Customise → About).
//!
//! `update_check` asks the GitHub API for the latest release and compares its tag with this
//! build. `update_install` downloads that release's setup exe to %TEMP% and runs it in passive
//! mode (progress bar, no questions); the installer's hooks close this app, keep the "Replace
//! File Explorer" switches, and the installed copy is started again afterwards.
//!
//! HTTP goes through WinHTTP (system proxy, Windows certificate store, no extra crates).
//! The repo is private at the moment, so the API needs a token: a fine-grained personal access
//! token with read-only Contents on this repo, pasted into Customise → About. Once the repo is
//! public no token is needed.

use serde::Serialize;
use std::path::PathBuf;
use tauri::{AppHandle, Emitter};

pub const REPO: &str = "Shane-RDX/rdx-explorer";

#[derive(Serialize, Clone, Default, Debug)]
pub struct UpdateInfo {
    pub current: String,
    pub latest: String,
    /// `latest` is newer than `current`.
    pub available: bool,
    pub name: String,
    pub notes: String,
    pub published: String,
    /// The release page.
    pub url: String,
    /// The setup exe attached to the release, if there is one.
    pub asset_name: String,
    pub asset_size: u64,
    /// API URL of that asset (works for private repos with a token; redirects to the file).
    pub asset_url: String,
}

#[derive(Serialize, Clone)]
struct Progress {
    done: u64,
    total: u64,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn last_error(what: &str) -> String {
    let code = unsafe { windows_sys::Win32::Foundation::GetLastError() };
    format!("{what} failed (WinHTTP error {code})")
}

/// "https://host[:port]/path" → (host, port, path)
fn split_url(url: &str) -> Result<(String, u16, String), String> {
    let rest = url.strip_prefix("https://").ok_or_else(|| format!("Not an https URL: {url}"))?;
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse::<u16>().map_err(|_| format!("Bad port in {url}"))?),
        None => (hostport.to_string(), 443),
    };
    if host.is_empty() {
        return Err(format!("No host in {url}"));
    }
    Ok((host, port, path.to_string()))
}

struct Handle(*mut core::ffi::c_void);
impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { windows_sys::Win32::Networking::WinHttp::WinHttpCloseHandle(self.0) };
        }
    }
}

/// One request without following redirects. Returns (status, Location header if any).
/// The body streams into `sink(chunk, content_length)`.
fn request(
    url: &str,
    token: Option<&str>,
    accept: &str,
    sink: &mut dyn FnMut(&[u8], Option<u64>),
) -> Result<(u32, Option<String>), String> {
    use windows_sys::Win32::Networking::WinHttp::*;
    let (host, port, path) = split_url(url)?;
    let agent = wide(&format!("RDX-Explorer/{}", env!("CARGO_PKG_VERSION")));
    unsafe {
        let session = Handle(WinHttpOpen(agent.as_ptr(), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, std::ptr::null(), std::ptr::null(), 0));
        if session.0.is_null() {
            return Err(last_error("Opening a connection"));
        }
        let conn = Handle(WinHttpConnect(session.0, wide(&host).as_ptr(), port, 0));
        if conn.0.is_null() {
            return Err(last_error(&format!("Connecting to {host}")));
        }
        let req = Handle(WinHttpOpenRequest(
            conn.0,
            wide("GET").as_ptr(),
            wide(&path).as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        ));
        if req.0.is_null() {
            return Err(last_error("Creating the request"));
        }
        // Redirects are followed by hand so a token is never sent to another host.
        let never: u32 = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
        WinHttpSetOption(req.0, WINHTTP_OPTION_REDIRECT_POLICY, &never as *const u32 as *const _, 4);
        let mut headers = format!("Accept: {accept}\r\nX-GitHub-Api-Version: 2022-11-28\r\n");
        if let Some(t) = token.filter(|t| !t.trim().is_empty()) {
            headers.push_str(&format!("Authorization: Bearer {}\r\n", t.trim()));
        }
        if WinHttpAddRequestHeaders(req.0, wide(&headers).as_ptr(), u32::MAX, WINHTTP_ADDREQ_FLAG_ADD | WINHTTP_ADDREQ_FLAG_REPLACE) == 0 {
            return Err(last_error("Setting headers"));
        }
        if WinHttpSendRequest(req.0, std::ptr::null(), 0, std::ptr::null(), 0, 0, 0) == 0 {
            return Err(last_error(&format!("Reaching {host}")));
        }
        if WinHttpReceiveResponse(req.0, std::ptr::null_mut()) == 0 {
            return Err(last_error(&format!("Reading the reply from {host}")));
        }
        let mut status = 0u32;
        let mut len = 4u32;
        if WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            std::ptr::null(),
            &mut status as *mut u32 as *mut _,
            &mut len,
            std::ptr::null_mut(),
        ) == 0
        {
            return Err(last_error("Reading the status"));
        }
        let mut location = None;
        if (300..400).contains(&status) {
            let mut buf = [0u16; 4096];
            let mut blen = (buf.len() * 2) as u32;
            if WinHttpQueryHeaders(req.0, WINHTTP_QUERY_LOCATION, std::ptr::null(), buf.as_mut_ptr() as *mut _, &mut blen, std::ptr::null_mut()) != 0 {
                let n = (blen as usize / 2).min(buf.len());
                location = Some(String::from_utf16_lossy(&buf[..n]).trim_end_matches('\0').to_string());
            }
        }
        let mut total: u32 = 0;
        let mut tlen = 4u32;
        let content_length = if WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_CONTENT_LENGTH | WINHTTP_QUERY_FLAG_NUMBER,
            std::ptr::null(),
            &mut total as *mut u32 as *mut _,
            &mut tlen,
            std::ptr::null_mut(),
        ) != 0
        {
            Some(total as u64)
        } else {
            None
        };
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let mut avail = 0u32;
            if WinHttpQueryDataAvailable(req.0, &mut avail) == 0 {
                return Err(last_error("Downloading"));
            }
            if avail == 0 {
                break;
            }
            let want = (avail as usize).min(buf.len()) as u32;
            let mut read = 0u32;
            if WinHttpReadData(req.0, buf.as_mut_ptr() as *mut _, want, &mut read) == 0 {
                return Err(last_error("Downloading"));
            }
            if read == 0 {
                break;
            }
            sink(&buf[..read as usize], content_length);
        }
        Ok((status, location))
    }
}

/// GET with up to five redirects. The token only goes to the first host (GitHub hands asset
/// downloads to a signed URL on another host that must not see it).
fn get(url: &str, token: Option<&str>, accept: &str, sink: &mut dyn FnMut(&[u8], Option<u64>)) -> Result<u32, String> {
    let first_host = split_url(url)?.0;
    let mut url = url.to_string();
    for _ in 0..6 {
        let same_host = split_url(&url)?.0.eq_ignore_ascii_case(&first_host);
        let (status, location) = request(&url, if same_host { token } else { None }, accept, sink)?;
        match (status, location) {
            (301 | 302 | 303 | 307 | 308, Some(next)) if !next.is_empty() => url = next,
            _ => return Ok(status),
        }
    }
    Err("Too many redirects".into())
}

fn get_text(url: &str, token: Option<&str>, accept: &str) -> Result<(u32, String), String> {
    let mut body = Vec::new();
    let status = get(url, token, accept, &mut |chunk, _| body.extend_from_slice(chunk))?;
    Ok((status, String::from_utf8_lossy(&body).into_owned()))
}

/// "v1.2.3" / "1.2.3-beta" → (1, 2, 3)
pub fn parse_version(s: &str) -> (u64, u64, u64) {
    let core = s.trim().trim_start_matches(['v', 'V']);
    let core = core.split(['-', '+', ' ']).next().unwrap_or("");
    let mut it = core.split('.').map(|p| p.trim().parse::<u64>().unwrap_or(0));
    (it.next().unwrap_or(0), it.next().unwrap_or(0), it.next().unwrap_or(0))
}

fn explain(status: u32, body: &str) -> String {
    let msg = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("message").and_then(|m| m.as_str()).map(String::from))
        .unwrap_or_default();
    match status {
        404 => "GitHub couldn't find the releases (HTTP 404). While the repository is private, a GitHub token is needed: add one under About.".into(),
        401 => "GitHub rejected the token (HTTP 401). Check it under About.".into(),
        403 | 429 => format!("GitHub refused the request (HTTP {status}): {}", if msg.is_empty() { "rate limit or missing permission".into() } else { msg }),
        _ => format!("GitHub answered HTTP {status}{}", if msg.is_empty() { String::new() } else { format!(": {msg}") }),
    }
}

/// The latest release of `repo` compared with this build.
pub fn latest_release(repo: &str, token: Option<&str>) -> Result<UpdateInfo, String> {
    let (status, body) = get_text(&format!("https://api.github.com/repos/{repo}/releases/latest"), token, "application/vnd.github+json")?;
    if status != 200 {
        return Err(explain(status, &body));
    }
    let v: serde_json::Value = serde_json::from_str(&body).map_err(|e| format!("Unexpected reply from GitHub: {e}"))?;
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    let current = env!("CARGO_PKG_VERSION").to_string();
    let latest = s("tag_name");
    let asset = v
        .get("assets")
        .and_then(|a| a.as_array())
        .and_then(|a| a.iter().find(|x| x.get("name").and_then(|n| n.as_str()).map(|n| n.to_lowercase().ends_with("-setup.exe")).unwrap_or(false)));
    let a = |k: &str| asset.and_then(|x| x.get(k)).and_then(|x| x.as_str()).unwrap_or("").to_string();
    Ok(UpdateInfo {
        available: parse_version(&latest) > parse_version(&current),
        current,
        latest: latest.trim_start_matches('v').to_string(),
        name: s("name"),
        notes: s("body"),
        published: s("published_at"),
        url: s("html_url"),
        asset_name: a("name"),
        asset_size: asset.and_then(|x| x.get("size")).and_then(|x| x.as_u64()).unwrap_or(0),
        asset_url: a("url"),
    })
}

#[tauri::command]
pub async fn update_check(token: Option<String>) -> Result<UpdateInfo, String> {
    tauri::async_runtime::spawn_blocking(move || latest_release(REPO, token.as_deref()))
        .await
        .map_err(|e| e.to_string())?
}

/// Where the installed copy lives after the installer has run (per-user install).
fn installed_exe() -> PathBuf {
    crate::defexp::installed_copy().unwrap_or_else(|| {
        let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_default();
        base.join("RDX Explorer").join("rdx-explorer.exe")
    })
}

/// Download the setup exe to %TEMP% (progress as "update-progress" events), then run it in
/// passive mode and start the installed copy once it's done. This app closes itself straight after.
#[tauri::command]
pub async fn update_install(app: AppHandle, token: Option<String>, asset_url: String, name: String, size: u64) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        if !name.to_lowercase().ends_with(".exe") || name.contains(['\\', '/']) {
            return Err(format!("Unexpected installer name: {name}"));
        }
        let dir = std::env::temp_dir().join("rdx-explorer-update");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let path = dir.join(&name);
        let mut file = std::fs::File::create(&path).map_err(|e| e.to_string())?;
        let mut done = 0u64;
        let mut last = std::time::Instant::now() - std::time::Duration::from_secs(1);
        let mut write_err: Option<String> = None;
        let status = get(&asset_url, token.as_deref(), "application/octet-stream", &mut |chunk, len| {
            use std::io::Write;
            if write_err.is_none() {
                if let Err(e) = file.write_all(chunk) {
                    write_err = Some(e.to_string());
                }
            }
            done += chunk.len() as u64;
            if last.elapsed().as_millis() >= 100 {
                last = std::time::Instant::now();
                let _ = app.emit("update-progress", Progress { done, total: len.filter(|&l| l > 0).unwrap_or(size) });
            }
        })?;
        if let Some(e) = write_err {
            return Err(format!("Couldn't save the installer: {e}"));
        }
        drop(file);
        if status != 200 {
            return Err(format!("The download failed (HTTP {status})"));
        }
        if size > 0 && done != size {
            return Err(format!("The download is incomplete ({done} of {size} bytes)"));
        }
        let _ = app.emit("update-progress", Progress { done, total: done });
        // cmd waits for the installer, then starts the installed copy (a second start just focuses it).
        let setup = path.to_string_lossy().into_owned();
        let exe = installed_exe().to_string_lossy().into_owned();
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::process::Command::new("cmd.exe")
            .raw_arg(format!("/C \"\"{setup}\" /P && start \"\" \"{exe}\"\""))
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("Couldn't start the installer: {e}"))?;
        // Close this window ourselves rather than leave it to the installer, which can't always.
        let app2 = app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(1500));
            app2.exit(0);
        });
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// The installer renames the old exe to "rdx-explorer.old-<n>.exe" before writing the new one
/// (see windows/hooks.nsh). Delete any it couldn't, now that they are no longer running.
pub fn remove_old_copies() {
    let Some(dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf())) else { return };
    let Ok(rd) = std::fs::read_dir(&dir) else { return };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_lowercase();
        if name.starts_with("rdx-explorer.old-") && name.ends_with(".exe") {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare() {
        assert_eq!(parse_version("v1.0.6"), (1, 0, 6));
        assert_eq!(parse_version("1.2.3-beta+5"), (1, 2, 3));
        assert_eq!(parse_version("v2"), (2, 0, 0));
        assert!(parse_version("v1.0.10") > parse_version("1.0.9"));
        assert!(parse_version("1.0.6") == parse_version("v1.0.6"));
    }

    #[test]
    fn splits_urls() {
        assert_eq!(split_url("https://api.github.com/repos/x/y").unwrap(), ("api.github.com".into(), 443, "/repos/x/y".into()));
        assert_eq!(split_url("https://h:8443").unwrap(), ("h".into(), 8443, "/".into()));
        assert!(split_url("http://plain").is_err());
    }

    /// Needs internet: `cargo test -- --ignored`. Uses a public repo, so no token.
    #[test]
    #[ignore]
    fn reads_a_public_release() {
        let r = latest_release("tauri-apps/tauri", None).unwrap();
        assert!(!r.latest.is_empty(), "{r:?}");
        assert!(!r.url.is_empty());
        // Follows GitHub's redirect to the asset host without a token.
        let mut n = 0usize;
        let status = get("https://github.com/tauri-apps/tauri/releases/latest", None, "text/html", &mut |c, _| n += c.len()).unwrap();
        assert_eq!(status, 200);
        assert!(n > 1000);
    }
}
