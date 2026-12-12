//! crossopen — 跨平台桌面打开链接 / 剪贴板抽象。
//!
//! - `open_url(url)`：用系统默认程序打开 URL。
//!   - Windows：`rundll32 url.dll,FileProtocolHandler <url>`（Win32 Shell API 语义）
//!   - FreeDesktop/Linux/BSD：`xdg-open <url>`
//!   - macOS：`open <url>`
//!   仅放行 http/https，防止 file:// 等危险协议注入。
//! - `copy_to_clipboard(text)`：写系统剪贴板。
//!   - Windows：Win32 API（OpenClipboard + CF_UNICODETEXT，windows-sys）
//!   - FreeDesktop/Wayland：`wl-copy` / `xclip` / `xsel`
//!   - 通用回退：OSC 52 终端转义序列（Kitty/iTerm/WezTerm 等原生支持）

use std::process::{Command, Stdio};
use std::io::Write;

/// 用系统默认程序打开 URL。仅放行 http/https。
/// 返回 Err(String) 表示没有可用打开方式或协议被拒。
pub fn open_url(url: &str) -> Result<String, String> {
    // 剥掉可能的 ESC 序列残留，再判断协议
    let url = strip_escape_sequences(url).trim().to_string();
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(format!("忽略非 http(s) 链接: {}", url));
    }
    open_url_inner(&url)
}

#[cfg(target_os = "windows")]
fn open_url_inner(url: &str) -> Result<String, String> {
    // Windows：rundll32 调 Shell 的 URL 协议处理（等价 FileProtocolHandler）
    Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", url])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("rundll32 打开失败: {}", e))?;
    Ok("windows".to_string())
}

#[cfg(target_os = "macos")]
fn open_url_inner(url: &str) -> Result<String, String> {
    Command::new("open")
        .arg(url)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("open 打开失败: {}", e))?;
    Ok("open".to_string())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn open_url_inner(url: &str) -> Result<String, String> {
    // FreeDesktop / Linux / BSD：xdg-open
    for (cmd, arg) in [("xdg-open", url), ("open", url)] {
        if Command::new(cmd)
            .arg(arg)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok()
        {
            return Ok(cmd.to_string());
        }
    }
    Err("未找到 xdg-open/open，无法打开链接".to_string())
}

/// 写文本到系统剪贴板。
/// Windows 用 Win32 API；Unix 用外部工具；最后都补一个 OSC 52 终端回退。
pub fn copy_to_clipboard(text: &str) -> Result<(), String> {
    // 平台原生后端尽力而为；OSC 52 终端回退始终发出（终端支持即可用）。
    let native: Result<(), String> = {
        #[cfg(target_os = "windows")]
        { win_clipboard(text) }
        #[cfg(unix)]
        { unix_clipboard(text) }
        #[cfg(not(any(target_os = "windows", unix)))]
        { Err("no clipboard backend for this platform".to_string()) }
    };
    osc52_to_terminal(text);
    // 原生后端成功直接返回；失败时 OSC 52 已发出，视为尽力而为成功。
    if native.is_ok() { return Ok(()); }
    Ok(())
}

#[cfg(unix)]
fn unix_clipboard(text: &str) -> Result<(), String> {
    for (cmd, args) in [
        ("wl-copy", vec![] as Vec<&str>),
        ("xclip", vec!["-selection", "clipboard"]),
        ("xsel", vec!["--clipboard", "--input"]),
    ] {
        if let Ok(mut child) = Command::new(cmd)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(stdin) = child.stdin.as_mut() {
                let _ = stdin.write_all(text.as_bytes());
            }
            if child.wait().map(|s| s.success()).unwrap_or(false) {
                return Ok(());
            }
        }
    }
    Err("no unix clipboard tool (wl-copy/xclip/xsel)".to_string())
}

/// OSC 52：把文本 base64 后写终端转义序列（分块 8k）。
fn osc52_to_terminal(text: &str) {
    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    let osc52 = format!("\x1b]52;c;{}\x07", encoded);
    let mut out = std::io::stdout();
    for chunk in osc52.as_bytes().chunks(8192) {
        let _ = out.write_all(chunk);
    }
    let _ = out.flush();
}

/// 移除字符串中所有 ANSI/VT 转义序列（ESC 开头），防止终端注入。
fn strip_escape_sequences(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\x1b' { out.push(c); continue; }
        match it.peek() {
            None => {}
            Some(&'[') => {
                it.next();
                loop {
                    match it.next() {
                        Some(c) if ('\x30'..='\x3E').contains(&c) => {}
                        Some(c) if ('\x40'..='\x7E').contains(&c) => break,
                        Some(_) => break,
                        None => break,
                    }
                }
            }
            Some(&']') => {
                it.next();
                loop {
                    match it.next() {
                        Some('\x07') => break,
                        Some('\x1b') => {
                            match it.next() {
                                Some('\\') => break,
                                Some(nxt) => { out.push('\x1b'); out.push(nxt); break; }
                                None => break,
                            }
                        }
                        Some('\n') | Some('\r') => break,
                        Some(_) => {}
                        None => break,
                    }
                }
            }
            Some(_) => { it.next(); }
        }
    }
    out
}

// ---- Windows Win32 剪贴板 ----
#[cfg(target_os = "windows")]
fn win_clipboard(text: &str) -> Result<(), String> {
    use windows_sys::Win32::Foundation::{HWND, FALSE, TRUE};
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::Ole::{RegisterClipboardFormatW, CF_UNICODETEXT};

    // UTF-16 转换
    let mut utf16: Vec<u16> = text.encode_utf16().collect();
    utf16.push(0); // NUL 终止

    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == FALSE {
            return Err("OpenClipboard failed".to_string());
        }
        EmptyClipboard();
        let heap = windows_sys::Win32::System::Com::GlobalAlloc(
            windows_sys::Win32::System::Com::GMEM_MOVEABLE,
            (utf16.len() * 2) as usize,
        );
        if heap == std::ptr::null_mut() {
            CloseClipboard();
            return Err("GlobalAlloc failed".to_string());
        }
        let ptr = windows_sys::Win32::System::Com::GlobalLock(heap) as *mut u16;
        if ptr.is_null() {
            windows_sys::Win32::System::Com::GlobalFree(heap);
            CloseClipboard();
            return Err("GlobalLock failed".to_string());
        }
        std::ptr::copy_nonoverlapping(utf16.as_ptr(), ptr, utf16.len());
        windows_sys::Win32::System::Com::GlobalUnlock(heap);
        if SetClipboardData(CF_UNICODETEXT, heap) == std::ptr::null_mut() {
            windows_sys::Win32::System::Com::GlobalFree(heap);
            CloseClipboard();
            return Err("SetClipboardData failed".to_string());
        }
        CloseClipboard();
    }
    let _ = (HWND::default(), TRUE, RegisterClipboardFormatW);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_escape_removes_csi_and_osc() {
        assert_eq!(strip_escape_sequences("\x1b[31mred\x1b[0m"), "red");
        assert_eq!(strip_escape_sequences("\x1b]8;;https://x\x07link\x1b]8;;\x07"), "link");
        assert_eq!(strip_escape_sequences("plain"), "plain");
    }

    #[test]
    fn open_url_rejects_non_http() {
        assert!(open_url("file:///etc/passwd").is_err());
        assert!(open_url("javascript:alert(1)").is_err());
    }
}
