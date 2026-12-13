//! web_login —— node.js 登录脚本的 portable-pty 拉起器（参考 ~/gc web_login.rs）。
//!
//! 脚本 `bcm_login.mjs` 内嵌于本 crate（include_str!），运行时落位到配置目录，
//! 因此装好的二进制也能找到；`BCM_LOGIN_SCRIPT` 可覆盖路径（开发调试）。
//!
//! 流程（对应内嵌 bcm_login.mjs 的输出协议）：
//! 1. `portable_pty::native_pty_system` 开一个伪终端（跨平台，Windows 亦可用）；
//! 2. 在 PTY 里运行 node.js 脚本（Playwright 有头浏览器打开登录页，人工登录）；
//! 3. 读线程从 master 端持续回读脚本输出（stderr 进度日志透传到本终端）；
//! 4. 脚本登录成功并等 Cookie 稳定后，在 stdout 打印哨兵包裹的 JSON；
//! 5. 解析 JSON，去重、AES-GCM 加密后写入 SQLite（auth.rs `cookie_merge`）。
//!
//! 收口策略（同 gc）：不依赖 EIO 语义，以「子进程已退出 + 读线程结束」收口；
//! master 的 reader 是阻塞流，子进程退出且 slave 全关后 read 自然返回 EOF。

use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use std::io::{Read as _, Write as _};
use std::path::PathBuf;

const BEGIN: &str = "---BCM_COOKIES_BEGIN---";
const END: &str = "---BCM_COOKIES_END---";

/// 内嵌的登录脚本（随二进制发布，装好的 bcm-viewer-cli 也能找到）。
const LOGIN_SCRIPT: &str = include_str!("bcm_login.mjs");

/// 定位登录脚本：BCM_LOGIN_SCRIPT 优先；否则内嵌脚本落位到配置目录。
fn login_script_path() -> Result<PathBuf, String> {
    if let Ok(p) = std::env::var("BCM_LOGIN_SCRIPT") {
        let path = PathBuf::from(p);
        if path.exists() {
            return Ok(path);
        }
        return Err(format!("BCM_LOGIN_SCRIPT 指向的脚本不存在: {}", path.display()));
    }
    let dest = crate::auth::data_dir().join("bcm_login.mjs");
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建 {} 失败: {}", parent.display(), e))?;
    }
    std::fs::write(&dest, LOGIN_SCRIPT).map_err(|e| format!("写入登录脚本 {} 失败: {}", dest.display(), e))?;
    Ok(dest)
}

/// 定位 node 可执行文件：BCM_NODE 环境变量 → PATH 里的 node。
fn pick_node() -> Result<String, String> {
    if let Ok(p) = std::env::var("BCM_NODE") {
        if !p.is_empty() {
            return Ok(p);
        }
    }
    // 常见 nvm 路径兜底（PATH 里通常已有 node）
    if let Ok(home) = std::env::var("HOME") {
        let candidate = format!("{}/.config/nvm/versions/node", home);
        if let Ok(entries) = std::fs::read_dir(&candidate) {
            let mut best: Option<PathBuf> = None;
            for e in entries.flatten() {
                let node = e.path().join("bin").join("node");
                if node.exists() {
                    best = Some(node); // 取最后一个（通常最新）
                }
            }
            if let Some(p) = best {
                return Ok(p.to_string_lossy().to_string());
            }
        }
    }
    Err("找不到 node（设置 BCM_NODE 或安装 Node.js）".to_string())
}

/// PTY 拉起登录脚本并回收 cookie，写入 SQLite。
/// 返回 (脚本退出码, 合并写入条数, 覆盖条数)。
pub fn run_web_login() -> Result<(i32, usize, usize), String> {
    let script = login_script_path()?;
    let node = pick_node()?;
    eprintln!("[bcm-login] 登录脚本已落位: {}", script.display());

    // 1) 开 PTY
    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize { rows: 24, cols: 80, pixel_width: 0, pixel_height: 0 })
        .map_err(|e| format!("openpty 失败: {}", e))?;

    let mut cmd = CommandBuilder::new(&node);
    cmd.arg(&script);
    cmd.env("TERM", "xterm-256color");
    cmd.env("BCM_COOKIES_OUT", "pty"); // 告知脚本输出走 PTY

    let mut child = pair
        .slave
        .spawn_command(cmd)
        .map_err(|e| format!("在 PTY 中启动 node 失败: {}", e))?;
    drop(pair.slave); // 关 slave：子进程退出后 master 读到 EOF

    eprintln!("[bcm-login] PTY 已启动（浏览器窗口会自动弹出，请完成登录）");

    // 2) 读线程回读 master：进度透传 + 收集哨兵段
    let mut reader = pair
        .master
        .try_clone_reader()
        .map_err(|e| format!("clone master reader 失败: {}", e))?;
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        let mut collected: Vec<u8> = Vec::new();
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break, // EOF：子进程退出且 slave 全关
                Ok(n) => {
                    // 进度日志透传到当前终端（stderr 合并流）
                    let _ = std::io::stderr().write_all(&buf[..n]);
                    collected.extend_from_slice(&buf[..n]);
                }
                Err(_) => break,
            }
        }
        let _ = tx.send(collected);
    });

    // 3) 等子进程退出 + 读线程收口
    let status = loop {
        if let Some(st) = child.try_wait().map_err(|e| format!("try_wait 失败: {}", e))? {
            break st;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    let collected = rx.recv().unwrap_or_default();

    // 4) 解析哨兵段并入库
    let text = String::from_utf8_lossy(&collected);
    let payload = extract_payload(&text)
        .ok_or_else(|| format!("未在脚本输出中找到 {}...{} 段（登录未完成？）", BEGIN, END))?;
    let data: serde_json::Value = serde_json::from_str(payload)
        .map_err(|e| format!("哨兵段不是合法 JSON: {}", e))?;
    let cookies = data["cookies"]
        .as_array()
        .cloned()
        .ok_or_else(|| "JSON 里没有 cookies 数组".to_string())?;

    let (written, replaced) = crate::auth::cookie_merge(&cookies)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let _ = crate::auth::set_login_at(&now.to_string());

    eprintln!(
        "[bcm-login] ✓ 完成：脚本回传 {} 条 Cookie，合并写入 SQLite {} 条（覆盖旧值 {} 条）",
        cookies.len(),
        written,
        replaced
    );
    let code = if status.success() { 0 } else { status.exit_code() as i32 };
    Ok((code, written, replaced))
}

/// 从整段 PTY 输出里截取哨兵之间的 JSON 文本。
fn extract_payload(text: &str) -> Option<&str> {
    let start = text.find(BEGIN)? + BEGIN.len();
    let end = text[start..].find(END)? + start;
    Some(text[start..end].trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_payload_finds_sentinel_json() {
        let text = format!("progress log\n{}{{\"cookies\":[]}}\n{}\ntrailing", BEGIN, END);
        let p = extract_payload(&text).unwrap();
        assert_eq!(p, r#"{"cookies":[]}"#);
    }

    #[test]
    fn extract_payload_missing_sentinel_returns_none() {
        assert!(extract_payload("no sentinel here").is_none());
    }

    #[test]
    fn extract_payload_tolerates_crlf() {
        // PTY 把 \n 回显成 \r\n；JSON 允许空白，解析器直接吃
        let text = format!("{}\r\n{{\"cookies\":[{{\"name\":\"a\",\"value\":\"b\"}}]}}\r\n{}", BEGIN, END);
        let p = extract_payload(&text).unwrap();
        let v: serde_json::Value = serde_json::from_str(p).unwrap();
        assert_eq!(v["cookies"][0]["name"], "a");
    }
}
