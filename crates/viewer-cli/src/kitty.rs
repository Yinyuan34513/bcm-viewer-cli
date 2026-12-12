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
    let mut out = io::stdout();
    let _ = out.write_all(b"\x1b[>1u");
    let _ = out.write_all(b"\x1b[>4u");
    let _ = out.flush();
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

