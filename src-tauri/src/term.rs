//! Built-in terminal: real shells (PowerShell / Command Prompt) on a Windows ConPTY.
//! Output streams to the UI as "term-data" events; "term-exit" fires when a shell ends.

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use serde::Serialize;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, State};

struct Session {
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn Child + Send + Sync>,
}

#[derive(Default)]
pub struct Terms {
    sessions: Mutex<HashMap<u32, Session>>,
    next: AtomicU32,
}

#[derive(Serialize, Clone)]
struct Data {
    id: u32,
    data: String,
}

fn shell_command(shell: &str) -> CommandBuilder {
    match shell {
        "cmd" => CommandBuilder::new("cmd.exe"),
        "pwsh" => {
            let mut c = CommandBuilder::new("pwsh.exe");
            c.arg("-NoLogo");
            c
        }
        _ => {
            let mut c = CommandBuilder::new("powershell.exe");
            c.arg("-NoLogo");
            c
        }
    }
}

#[tauri::command]
pub fn term_open(
    app: AppHandle,
    terms: State<'_, Terms>,
    cwd: String,
    shell: String,
    cols: u16,
    rows: u16,
) -> Result<u32, String> {
    let pair = native_pty_system()
        .openpty(PtySize { rows: rows.max(2), cols: cols.max(10), pixel_width: 0, pixel_height: 0 })
        .map_err(|e| e.to_string())?;
    let mut cmd = shell_command(&shell);
    if std::path::Path::new(&cwd).is_dir() {
        cmd.cwd(&cwd);
    }
    let child = pair.slave.spawn_command(cmd).map_err(|e| e.to_string())?;
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader().map_err(|e| e.to_string())?;
    let writer = pair.master.take_writer().map_err(|e| e.to_string())?;
    let id = terms.next.fetch_add(1, Ordering::Relaxed) + 1;

    std::thread::spawn(move || {
        let mut buf = [0u8; 16 * 1024];
        let mut carry: Vec<u8> = Vec::new();
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    carry.extend_from_slice(&buf[..n]);
                    // Only send complete UTF-8; keep a split character for the next read.
                    let valid = match std::str::from_utf8(&carry) {
                        Ok(_) => carry.len(),
                        Err(e) if e.error_len().is_none() => e.valid_up_to(),
                        Err(_) => carry.len(),
                    };
                    let chunk: Vec<u8> = carry.drain(..valid).collect();
                    let _ = app.emit("term-data", Data { id, data: String::from_utf8_lossy(&chunk).into_owned() });
                }
            }
        }
        let _ = app.emit("term-exit", id);
    });

    terms.sessions.lock().unwrap().insert(id, Session { master: pair.master, writer, child });
    Ok(id)
}

#[tauri::command]
pub fn term_write(terms: State<'_, Terms>, id: u32, data: String) -> Result<(), String> {
    let mut s = terms.sessions.lock().unwrap();
    let sess = s.get_mut(&id).ok_or("terminal closed")?;
    sess.writer.write_all(data.as_bytes()).map_err(|e| e.to_string())?;
    sess.writer.flush().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn term_resize(terms: State<'_, Terms>, id: u32, cols: u16, rows: u16) -> Result<(), String> {
    let s = terms.sessions.lock().unwrap();
    let sess = s.get(&id).ok_or("terminal closed")?;
    sess.master
        .resize(PtySize { rows: rows.max(2), cols: cols.max(10), pixel_width: 0, pixel_height: 0 })
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn term_close(terms: State<'_, Terms>, id: u32) {
    if let Some(mut sess) = terms.sessions.lock().unwrap().remove(&id) {
        let _ = sess.child.kill();
    }
}
