//! Kitty 图形协议（用 kittage crate）+ 键盘协议。
//!
//! 图片用 Unicode 占位符（U=1）：先通过 kittage 传输一个虚拟 placement
//! （DisplayConfig.create_virtual_placement = true），
//! 再在 Ratatui 文本里输出 U+10EEEE + diacritics + 前景色编码 image id。
//! 这样图片随文本移动，TUI 重绘不会冲掉。

use std::io::{self, Write};
use std::num::NonZeroU32;

use kittage::action::Action;
use kittage::display::{DisplayConfig, DisplayLocation};
use kittage::image::Image;
use kittage::{NumberOrId, PixelFormat};

/// row/column diacritics（Kitty rowcolumn-diacritics.txt 前 16 个）。
pub const DIACRITICS: &[char] = &[
    '\u{0305}', '\u{030D}', '\u{030E}', '\u{0310}', '\u{0312}', '\u{033D}', '\u{033E}',
    '\u{033F}', '\u{0346}', '\u{034A}', '\u{034B}', '\u{034C}', '\u{0350}', '\u{0351}',
    '\u{0352}', '\u{0357}',
];

pub fn enable_keyboard_protocol() {
    // 用 crossterm 的 PushKeyboardEnhancementFlags 开启 kitty 键盘协议。
    // REPORT_ALL_KEYS_AS_ESCAPE_CODES（flag 8）让 kitty 把**所有**按键（含纯文本
    // 字符）以 CSI-u 序列报告——这是 IME 兼容的关键：fcitx/ibus 组合中文时发送
    // 的是 CSI-u 文本编码序列，缺此 flag 时 crossterm 无法解析，中文输入丢失。
    use crossterm::event::{
        PushKeyboardEnhancementFlags, KeyboardEnhancementFlags,
    };
    let mut out = io::stdout();
    let _ = crossterm::execute!(
        io::stdout(),
        PushKeyboardEnhancementFlags(
            KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
                | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS
                | KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES
        )
    );
    // **flag 16（REPORT_ASSOCIATED_TEXT）直接发给 kitty**：crossterm 0.28 的
    // KeyboardEnhancementFlags 未实现 flag 16（源码里被注释掉），且其 CSI-u
    // 解析器丢弃 text-as-codepoints 字段。开启 flag 16 后 kitty 会在按键事件里
    // 附带 `;<text-codepoints>` 字段，由 take_csi_u_text() 自解析（IME 中文文本
    // 的主要来源）。flag 8 已保证普通字符走 KeyCode::Char，二者互补。
    let _ = out.write_all(b"\x1b[>16u");
    let _ = out.flush();
}

/// 解析 kitty flag 16 的 IME 文本 CSI-u 序列（字节版，供单测复用）：
///   `ESC [ <codepoint>:<alt> ; <modifiers> ; <text-codepoints...> u`
/// 其中第三段（text-as-codepoints）是 IME 组合/确认的文本码位列表（空格分隔）。
/// crossterm 0.28 不解析该字段。仅匹配"带第三段且为可打印文本码位"的序列；
/// 普通按键（无第三段）返回 None。
#[cfg(test)]
pub fn take_csi_u_text_bytes(buf: &[u8]) -> Option<String> {
    // 形态：ESC [ ... u，且含两个 ';'（keycode:alt ; modifiers ; text）
    if buf.len() < 5 || buf[0] != 0x1b || buf[1] != b'[' || buf[buf.len() - 1] != b'u' {
        return None;
    }
    let inner = &buf[2..buf.len() - 1];
    let mut parts = inner.split(|b| *b == b';');
    let _keycode = parts.next()?;
    let _modifiers = parts.next()?;
    let text_field = parts.next()?;
    // 还有更多段 => 不是标准 text 序列，放弃
    if parts.next().is_some() { return None; }
    // text 字段：空格分隔的码位列表（每段一个 u32 码位）
    let mut text = String::new();
    for cp in text_field.split(|b| *b == b' ') {
        if cp.is_empty() { continue; }
        let Ok(s) = std::str::from_utf8(cp) else { return None };
        let Ok(code) = s.parse::<u32>() else { return None };
        let Some(c) = char::from_u32(code) else { return None };
        // 只接受可打印文本（排除控制字符），避免误吞特殊键序列
        if !c.is_control() { text.push(c); }
    }
    if text.is_empty() { None } else { Some(text) }
}

pub fn disable_keyboard_protocol() {
    let mut out = io::stdout();
    let _ = out.write_all(b"\x1b[<u");
    let _ = out.flush();
}

pub fn placeholder_char(row: u16, col: u16) -> String {
    let r = DIACRITICS.get((row as usize) % DIACRITICS.len()).copied().unwrap_or(DIACRITICS[0]);
    let c = DIACRITICS.get((col as usize) % DIACRITICS.len()).copied().unwrap_or(DIACRITICS[0]);
    format!("\u{10EEEE}{}{}", r, c)
}

/// 判断一段单元格文本是否是 Kitty 图形协议的占位符（U+10EEEE + 变体选择符）。
/// 这类单元格在终端里渲染为图片而非文字，复制选区时必须排除，否则得到乱码。
pub fn is_placeholder(sym: &str) -> bool {
    // 占位符以 U+10EEEE 开头；容忍尾部携带的 diacritics / 空白。
    sym.starts_with('\u{10EEEE}')
}

/// 用 kittage 传输 PNG 并创建虚拟 placement（Unicode 占位符用）。
pub fn transmit_virtual(id: u32, data: &[u8], cols: u16, rows: u16) -> io::Result<()> {
    let id = NonZeroU32::new(id).unwrap_or(NonZeroU32::MIN);
    let image = Image {
        num_or_id: NumberOrId::Id(id),
        format: PixelFormat::Png(None),
        medium: kittage::medium::Medium::Direct {
            chunk_size: None, // kittage 默认分块 <= 4096
            data: data.into(),
        },
    };
    let config = DisplayConfig {
        location: DisplayLocation {
            columns: cols,
            rows,
            ..Default::default()
        },
        cursor_movement: Default::default(),
        create_virtual_placement: true, // U=1
        parent_id: None,
        parent_placement: None,
    };
    // 静默写转义码到 stdout（不读终端响应，避免阻塞 TUI 输入）。
    // kittage 的 write_transmit_to 是 public，verbosity 用 Quiet。
    let mut out = io::stdout();
    Action::TransmitAndDisplay {
        image,
        config,
        placement_id: None,
    }
    .write_transmit_to(&mut out, kittage::Verbosity::Silent)
    .map_err(|e| io::Error::other(e.to_string()))?;
    out.flush()
}

/// 灯箱：把已缓存的原图用高 z-index 直接显示在光标处（盖在 TUI 文字/遮罩之上）。
pub fn display_lightbox(id: u32, data: &[u8], cols: u16, rows: u16) -> io::Result<()> {
    let idn = NonZeroU32::new(id).unwrap_or(NonZeroU32::MIN);
    let image = Image {
        num_or_id: NumberOrId::Id(idn),
        format: PixelFormat::Png(None),
        medium: kittage::medium::Medium::Direct { chunk_size: None, data: data.into() },
    };
    let config = DisplayConfig {
        location: DisplayLocation {
            columns: cols,
            rows,
            z_index: 10, // 盖在 TUI 文字与遮罩之上
            ..Default::default()
        },
        cursor_movement: Default::default(),
        create_virtual_placement: false, // 真实 placement
        parent_id: None,
        parent_placement: None,
    };
    let mut out = io::stdout();
    Action::TransmitAndDisplay { image, config, placement_id: None }
        .write_transmit_to(&mut out, kittage::Verbosity::Silent)
        .map_err(|e| io::Error::other(e.to_string()))?;
    out.flush()
}

/// 删除指定 image id 的全部图片（关闭灯箱时调用）。
pub fn delete_image(id: u32) -> io::Result<()> {
    let mut out = io::stdout();
    write!(out, "\x1b_Ga=d,d=I,i={},q=2\x1b\\", id)?;
    out.flush()
}

pub fn clear_images() -> io::Result<()> {
    let mut out = io::stdout();
    write!(out, "\x1b_Ga=d,d=A,q=2\x1b\\")?;
    out.flush()
}

/// 检测当前终端是否为 Kitty（本程序依赖 Kitty 图形/键盘协议，非 Kitty 应拒绝启动）。
///
/// 只用**无副作用**的环境信号判定（不发任何转义查询，避免探测序列泄漏到屏幕、
/// 或阻塞 stdin）：
///   1. `KITTY_WINDOW_ID` —— Kitty 必设，最强判据
///   2. `TERM` 含 "kitty"（如 xterm-kitty）—— 弱信号
///   3. `TERM_PROGRAM` 含 "kitty" —— 弱信号
///
/// 返回 (is_kitty, detail)。detail 供启动提示展示。
///
/// 注意：此前版本会发图形查询 `ESC_G i=1,q=2` 探测，但 `i=1` 在 Kitty 协议里是
/// "用占位符显示一张 1x1 图"（会把 `Gi=1,q=2` 打印到屏幕、还可能显示垃圾图），
/// 且查询输出会混入 TUI 渲染流，故已移除。环境信号对 Kitty 已足够可靠。
pub fn detect_kitty() -> (bool, String) {
    // 1) KITTY_WINDOW_ID：Kitty 一定设置，最强判据
    if let Ok(v) = std::env::var("KITTY_WINDOW_ID") {
        if !v.is_empty() {
            return (true, format!("KITTY_WINDOW_ID={}", v));
        }
    }
    // 2) TERM 含 kitty（xterm-kitty 等）
    if let Ok(t) = std::env::var("TERM") {
        if t.contains("kitty") {
            return (true, format!("TERM={}", t));
        }
    }
    // 3) TERM_PROGRAM 含 kitty
    if let Ok(tp) = std::env::var("TERM_PROGRAM") {
        if tp.to_ascii_lowercase().contains("kitty") {
            return (true, format!("TERM_PROGRAM={}", tp));
        }
    }
    let term = std::env::var("TERM").unwrap_or_else(|_| "<unset>".to_string());
    (false, format!("no Kitty signal (no KITTY_WINDOW_ID; TERM={})", term))
}


#[cfg(test)]
mod csi_u_text_tests {
    use super::*;

    #[test]
    fn parses_ime_text_codepoints() {
        // 你=U+4F60=20320, 好=U+597D=22909（十进制码位，空格分隔）
        let seq = b"\x1b[97;1;20320 22909u";
        let text = take_csi_u_text_bytes(seq).unwrap();
        assert_eq!(text, "你好");
    }

    #[test]
    fn plain_key_without_text_field_returns_none() {
        // 普通按键（无第三段 text 字段）不匹配
        let seq = b"\x1b[97;1u";
        assert!(take_csi_u_text_bytes(seq).is_none());
    }

    #[test]
    fn non_printable_codepoints_rejected() {
        // 控制字符码位（如 0x01）被拒绝 => 空文本 => None
        let seq = b"\x1b[97;1;1u";
        assert!(take_csi_u_text_bytes(seq).is_none());
    }

    #[test]
    fn malformed_sequences_return_none() {
        assert!(take_csi_u_text_bytes(b"").is_none());
        assert!(take_csi_u_text_bytes(b"\x1b[97u").is_none()); // 缺分号段
        assert!(take_csi_u_text_bytes(b"\x1b[97;1;20320;9u").is_none()); // 多段
        assert!(take_csi_u_text_bytes(b"\x1b[97;1;abc u").is_none()); // 非数字码位
    }
}
