mod kitty;
mod markdown;

use crossterm::event::{
    self, Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
    EnableMouseCapture, DisableMouseCapture,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::Terminal;
use serde_json::Value;
use unicode_width::UnicodeWidthStr;
use std::io::{self, stdout, Write as _};
use std::time::Duration;
use std::collections::HashMap;

const API_BASE: &str = "https://api.codemao.cn";

#[derive(Debug)]
struct Post {
    id: String,
    title: String,
    author: String,
    workshop: String,
    board: String,
    created: i64,
    views: i64,
    replies_count: i64,
    content_html: String,
    content_text: String,
    images: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
struct Reply {
    author: String,
    likes: i64,
    created: i64,
    text: String,
    images: Vec<(String, String)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pane { Article, Comments }

#[derive(Clone, Default)]
struct RenderedOutput {
    line: markdown::MdLine,
    regions: Vec<(u16, u16, u32, u16)>,
}

impl RenderedOutput {
    fn md(line: markdown::MdLine) -> Self { Self { line, regions: Vec::new() } }
    fn plain(spans: Vec<markdown::MdSpan>) -> Self { Self::md(markdown::MdLine { spans }) }
}

#[derive(Clone, Debug)]
struct FetchedImage {
    alt: String,
    png: Vec<u8>,
    width: u32,
    height: u32,
}

#[derive(Clone, Debug, Default)]
struct FetchedReplies {
    items: Vec<Reply>,
    total: i64,
    incoming_images: Vec<(String, String)>,
}

enum WorkerMessage {
    Post(Result<Post, String>),
    Replies(Result<FetchedReplies, String>),
    Images(Vec<FetchedImage>),
}

struct App {
    post: Option<Post>,
    replies: Vec<Reply>,
    reply_total: i64,
    page: u32,
    input: String,
    status: String,
    scroll: usize,
    comment_scroll: usize,
    focused_pane: Pane,
    article_rect: Rect,
    comments_rect: Rect,
    article_max_scroll: usize,
    comment_max_scroll: usize,
    image_mode: bool,
    /// alt 文本 -> (kitty image id, cols, rows)
    images: HashMap<String, (u32, u16, u16)>,
    /// image id -> 原始字节（灯箱用）
    image_data: HashMap<u32, Vec<u8>>,
    /// 可点击区域 (x1,y1,x2,y2,image_id)
    click_regions: Vec<(u16, u16, u16, u16, u32)>,
    /// 可点击链接区域 (x1,y1,x2,y2,url)；点击调 xdg-open 打开
    link_regions: Vec<(u16, u16, u16, u16, String)>,
    /// 鼠标框选（屏幕坐标，含端点）；None = 无选区
    selection: Option<(u16, u16, u16, u16)>,
    /// 选区所属窗格的内部矩形（正文或评论）；选区端点与高亮都夹取到此矩形内，
    /// 避免拖出窗格边框 / 窗口边界。None = 无锚定窗格。
    selection_pane: Option<Rect>,
    /// 拖选时按住 Alt（Alt 拖选 = 松开即复制）
    select_alt: bool,
    /// 最近一帧的单元格文本快照（复制选区用）
    screen_text: Vec<Vec<String>>,
    /// 浮层通知（abort / 已复制等）：(文本, 颜色, 剩余帧数)
    notice: Option<(String, Color, u32)>,
    /// 当前灯箱 image id
    lightbox: Option<u32>,
    /// 灯箱在屏幕上的实际占用区域（含标题/按钮），用于限制遮罩与点击判定
    lightbox_rect: Option<Rect>,
    client: reqwest::blocking::Client,
    replies_loading: bool,
    marquee_tick: usize,
    cancel_token: std::sync::Arc<std::sync::atomic::AtomicBool>,
    worker_tx: std::sync::mpsc::Sender<WorkerMessage>,
    worker_rx: std::sync::mpsc::Receiver<WorkerMessage>,
}

fn attr(tag: &str, name: &str) -> Option<String> {
    let needle = format!("{}=", name);
    let p = tag.find(&needle)? + needle.len();
    let s = &tag[p..];
    let s = s.trim_start_matches(['"', '\'']);
    let end = s.find(|c| c == '"' || c == '\'' || c == ' ' || c == '>').unwrap_or(0);
    let val = &s[..end];
    if val.is_empty() { None } else { Some(val.to_string()) }
}

/// 提取 (alt, url)。alt 就是 html2text 生成 `[alt]` 的文本。
fn extract_images(html: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = html;
    while let Some(pos) = rest.find("<img") {
        let end = rest[pos..].find('>').map(|e| pos + e).unwrap_or(rest.len());
        let tag = &rest[pos..end];
        if let (Some(alt), Some(src)) = (attr(tag, "alt"), attr(tag, "src")) {
            if src.starts_with("http://") || src.starts_with("https://") || base64_data_image(&src).is_some() {
                // alt 会作为图片占位符文本进终端/剪贴板，过滤其中的 ESC 序列防注入
                out.push((strip_escape_sequences(&alt), src.to_string()));
            }
        }
        rest = &rest[end..];
    }
    out
}

/// 移除字符串中所有 ANSI/VT 转义序列（ESC 开头），防止终端注入：
/// - CSI/控制序列：ESC [ ... 中间字节 最终字节(@–~)
/// - OSC 序列：    ESC ] ... ST（BEL 或 ESC \ 结尾），如 OSC 8 超链接、OSC 0 标题
/// - 其他双字节序列：ESC + 单个字符（含 ESC \、ESC P、ESC X 等）
/// 孤立 ESC（后面没有可配对内容）也一并删除。
fn strip_escape_sequences(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\x1b' { out.push(c); continue; }
        // ESC 开头：尝试吃掉整个序列
        match it.peek() {
            None => { /* 孤立 ESC，直接丢弃 */ }
            Some(&'[') => {
                it.next(); // 吃掉 '['
                // 参数/中间字节：0x30–0x3F 参数，0x20–0x2F 中间，0x30–0x7E 最终
                loop {
                    match it.next() {
                        Some(b @ '\x30'..='\x3E') => {} // 参数字节，继续
                        Some(b @ '\x40'..='\x7E') => break, // 最终字节，序列结束
                        Some(_) => break, // 意外字节：停止，避免吞掉正文
                        None => break,
                    }
                }
            }
            Some(&']') => {
                it.next(); // 吃掉 ']'
                // OSC 内容直到 ST：BEL(\x07) 或 ESC \（ST）；换行等异常也终止
                loop {
                    match it.next() {
                        Some('\x07') => break,            // BEL 结尾
                        Some('\x1b') => {
                            // 可能是 ST（ESC \）：吃掉配对的反斜杠；
                            // 若后面不是 '\'，该 ESC 留给外层主循环重新处理。
                            match it.next() {
                                Some('\\') => break,     // 完整 ST，序列结束
                                Some(nxt) => { out.push('\x1b'); out.push(nxt); break; }
                                None => break,
                            }
                        }
                        Some('\n') | Some('\r') => break, // 异常终止
                        Some(_) => {}
                        None => break,
                    }
                }
            }
            Some(_) => { it.next(); } // 其他 ESC + 1 字符序列（ESC \ 等），整体丢弃
        }
    }
    out
}

fn html_to_text(html: &str) -> String {
    // 用 html2text 库解析 HTML（与官方 HTML 版的文本渲染一致：保留段落、
    // 链接、图片 alt 等语义）。
    let mut t = html2text::from_read(html.as_bytes(), 200);
    // 过滤所有 ANSI/VT 转义序列，防止内容里的 ESC 序列注入终端
    t = strip_escape_sequences(&t);
    // 压缩连续空行，避免长文章里大量空白占屏
    let lines: Vec<&str> = t.lines().map(|l| l.trim_end()).collect();
    let mut out: Vec<String> = Vec::new();
    let mut prev_blank = false;
    for l in lines {
        let blank = l.trim().is_empty();
        if blank && prev_blank { continue; }
        out.push(l.to_string());
        prev_blank = blank;
    }
    t = out.join("\n");
    t
}


fn fetch_post(client: &reqwest::blocking::Client, id: &str) -> Result<Value, String> {
    let url = format!("{}/web/forums/posts/{}/details", API_BASE, id);
    let body = client.get(&url).send().map_err(|e| e.to_string())?.text().map_err(|e| e.to_string())?;
    parse_json_or_base64(&body)
}

fn fetch_replies(client: &reqwest::blocking::Client, id: &str, page: u32) -> Result<Value, String> {
    let url = format!(
        "{}/web/forums/posts/{}/replies?page={}&limit=20&sort=-created_at",
        API_BASE, id, page
    );
    let body = client.get(&url).send().map_err(|e| e.to_string())?.text().map_err(|e| e.to_string())?;
    parse_json_or_base64(&body)
}

fn fetch_and_convert_one(alt: String, url: String, client: reqwest::blocking::Client) -> Option<FetchedImage> {
    let downloaded = read_image_bytes(&client, &url).ok()?;
    let (png, width, height) = image_to_png_and_dimensions(&downloaded).ok()?;
    Some(FetchedImage { alt, png, width, height })
}

fn fetch_and_convert_images(client: &reqwest::blocking::Client, images: &[(String, String)]) -> Vec<FetchedImage> {
    // Independent image downloads + CPU conversion run concurrently. Handles
    // are joined in source order, preserving per-alt alias / Kitty id order.
    let mut handles = Vec::with_capacity(images.len());
    for (alt, url) in images {
        let alt = alt.clone();
        let url = url.clone();
        let client = client.clone();
        handles.push(std::thread::spawn(move || fetch_and_convert_one(alt, url, client)));
    }

    let mut out = Vec::new();
    for handle in handles { if let Ok(Some(image)) = handle.join() { out.push(image); } }
    out
}

fn post_from_json(id: &str, v: Value) -> Post {
    let u = v["user"].clone();
    let content_html = v["content"].as_str().unwrap_or("").to_string();
    Post {
        id: id.to_string(),
        title: strip_escape_sequences(v["title"].as_str().unwrap_or("(无标题)")),
        author: strip_escape_sequences(u["nickname"].as_str().unwrap_or("未知")),
        workshop: strip_escape_sequences(u["work_shop_name"].as_str().unwrap_or("")),
        board: v["board_name"].as_str().unwrap_or("").to_string(),
        created: v["created_at"].as_i64().unwrap_or(0),
        views: v["n_views"].as_i64().unwrap_or(0),
        replies_count: v["n_replies"].as_i64().unwrap_or(0),
        content_text: html_to_text(&content_html),
        images: extract_images(&content_html),
        content_html,
    }
}

fn fetch_article(client: &reqwest::blocking::Client, id: &str) -> Result<Post, String> {
    let v = fetch_post(client, id)?;
    Ok(post_from_json(id, v))
}

fn reply_from_json(it: Value) -> Reply {
    let content = it["content"].as_str().unwrap_or("").to_string();
    let reply_images = extract_images(&content);
    // 双重保险：content_html 里可能直接嵌 ESC 序列，html_to_text 已过滤，
    // 这里对最终文本再过一遍，确保任何来源的转义序列都不进终端。
    let text = strip_escape_sequences(&html_to_text(&content));
    Reply {
        author: it["user"]["nickname"].as_str().unwrap_or("未知").to_string(),
        likes: it["n_likes"].as_i64().unwrap_or(0),
        created: it["created_at"].as_i64().unwrap_or(0),
        text,
        images: reply_images,
    }
}

fn fetch_replies_data(client: &reqwest::blocking::Client, id: &str, page: u32) -> Result<FetchedReplies, String> {
    let v = fetch_replies(client, id, page)?;
    let items_json = v["items"].as_array().cloned().unwrap_or_default();
    let mut incoming_images = Vec::new();
    let mut items = Vec::new();
    for it in items_json {
        let reply = reply_from_json(it);
        incoming_images.extend(reply.images.clone());
        items.push(reply);
    }
    let total = v["total"].as_i64().unwrap_or(0);
    Ok(FetchedReplies { items, total, incoming_images })
}

impl App {
    fn new() -> Self {
        let (worker_tx, worker_rx) = std::sync::mpsc::channel();
        App {
            post: None, replies: Vec::new(), reply_total: 0, page: 0,
            input: "546774".into(), status: "默认载入示例帖子 546774（与官方 HTML 版同一篇文章）".into(),
            scroll: 0, comment_scroll: 0, focused_pane: Pane::Article,
            article_rect: Rect::new(0, 0, 0, 0), comments_rect: Rect::new(0, 0, 0, 0),
            article_max_scroll: 0, comment_max_scroll: 0, image_mode: true, images: HashMap::new(),
            image_data: HashMap::new(), click_regions: Vec::new(), link_regions: Vec::new(), lightbox: None, lightbox_rect: None,
            selection: None, selection_pane: None, select_alt: false, screen_text: Vec::new(), notice: None,
            client: reqwest::blocking::Client::new(),
            replies_loading: false,
            marquee_tick: 0,
            cancel_token: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            worker_tx, worker_rx,
        }
    }

    fn extract_id(s: &str) -> Option<String> {
        let s = s.trim();
        if !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()) { return Some(s.to_string()); }
        if let Some(i) = s.find("/community/") {
            let t = &s[i + 11..];
            let num: String = t.chars().take_while(|c| c.is_ascii_digit()).collect();
            if !num.is_empty() { return Some(num); }
        }
        None
    }

    fn load(&mut self) {
        let id = match Self::extract_id(&self.input) {
            Some(x) => x,
            None => { self.status = "无法识别帖子 ID".into(); return; }
        };
        self.status = format!("正在读取 {} ...", id);
        let client = self.client.clone();
        let tx = self.worker_tx.clone();
        let cancel = self.cancel_token.clone();
        std::thread::spawn(move || {
            if Self::cancelled(&cancel) { return; }
            let result = fetch_article(&client, &id);
            if Self::cancelled(&cancel) { return; }
            let _ = tx.send(WorkerMessage::Post(result));
        });
    }

    fn abort_loading(&mut self) {
        let token = &self.cancel_token;
        token.store(true, std::sync::atomic::Ordering::SeqCst);
        // Swap in a fresh token for future work; currently-running workers hold
        // the old token and will see `cancelled` before doing expensive output.
        self.cancel_token = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.replies_loading = false;
        // 丢弃在途结果：abort 之后 drain_worker 收到的旧任务直接跳过
        self.status = "已中止当前加载 / 下载（已加载内容保留，Enter 重新读取）".into();
        self.show_notice("⏹ 已 Abort 当前加载", Color::Red, 25);
    }

    /// 弹出一条居中浮层通知（约 120ms/帧，frames 帧后自动消失）。
    fn show_notice(&mut self, text: &str, color: Color, frames: u32) {
        self.notice = Some((text.to_string(), color, frames));
    }

    fn dismissed_notice(&mut self) -> bool {
        if self.notice.take().is_some() { true } else { false }
    }

    fn cancelled(token: &std::sync::atomic::AtomicBool) -> bool { token.load(std::sync::atomic::Ordering::SeqCst) }

    fn apply_post(&mut self, post: Post) {
        let post_images = post.images.clone();
        // 下载图片并用 Kitty Unicode 占位符协议建立虚拟 placement
        self.images.clear();
        self.image_data.clear();
        let _ = kitty::clear_images();
        if self.image_mode { self.load_images(&post_images); }
        set_terminal_title(&post.title); // OSC 0
        self.post = Some(post);
        self.replies.clear();
        self.page = 0;
        self.reply_total = 0;
        self.scroll = 0;
        self.comment_scroll = 0;
        self.replies_loading = false;
        self.status = "文章已读取，正在读取回复...".into();
        self.load_replies();
    }

    fn load_replies(&mut self) {
        if self.replies_loading { return; }
        let id = match &self.post { Some(p) => p.id.clone(), None => return };
        let page = self.page + 1;
        self.replies_loading = true;
        let client = self.client.clone();
        let tx = self.worker_tx.clone();
        let cancel = self.cancel_token.clone();
        std::thread::spawn(move || {
            if Self::cancelled(&cancel) { return; }
            let result = fetch_replies_data(&client, &id, page);
            if Self::cancelled(&cancel) { return; }
            let _ = tx.send(WorkerMessage::Replies(result));
        });
    }

    fn apply_replies(&mut self, fetched: FetchedReplies) {
        self.replies_loading = false;
        let incoming_images = fetched.incoming_images;
        self.replies.extend(fetched.items);
        if self.image_mode && !incoming_images.is_empty() { self.add_images(&incoming_images); }
        self.reply_total = fetched.total;
        self.page += 1;
        self.status = format!("已加载 {} / {} 条回复", self.replies.len(), self.reply_total);
    }

    /// 为每个 (alt,url) 下载图片并传输虚拟 placement；alt alias -> (id, cols, rows)。
    fn load_images(&mut self, images: &[(String, String)]) {
        self.images.clear();
        self.image_data.clear();
        let _ = kitty::clear_images();
        self.add_images(images);
        self.status = "Kitty 图片模式：图片后台加载中...".into();
    }

    /// 把新的文章/评论图片追加到 Kitty；不会覆盖已有正文和灯箱 id。
    /// 下载 + PNG 转码在 `std::thread` 后台；Kitty 输出 / map 更新回主线程。
    fn add_images(&mut self, images: &[(String, String)]) {
        if images.is_empty() { return; }
        let client = self.client.clone();
        let tx = self.worker_tx.clone();
        let images = images.to_vec();
        let cancel = self.cancel_token.clone();
        std::thread::spawn(move || {
            if Self::cancelled(&cancel) { return; }
            let fetched = fetch_and_convert_images(&client, &images);
            if Self::cancelled(&cancel) { return; }
            let _ = tx.send(WorkerMessage::Images(fetched));
        });
    }

    fn apply_images(&mut self, fetched: Vec<FetchedImage>) -> usize {
        let mut ok = 0usize;
        let mut id = self.image_data.keys().max().copied().unwrap_or(0).saturating_add(1);
        let mut alt_counts = self.current_alt_counts();

        for image in fetched {
            let (max_cols, max_rows) = self.clamped_inline_limits(&image.alt);
            let (cols, rows) = image_display_cells(image.width, image.height, max_cols, max_rows);
            if kitty::transmit_virtual(id, &image.png, cols, rows).is_err() { continue; }
            let n = alt_counts.entry(image.alt.clone()).or_insert(0);
            *n += 1;
            let key = image_alias(&image.alt, *n);
            self.images.insert(key, (id, cols, rows));
            self.image_data.insert(id, image.png);
            id = id.saturating_add(1);
            ok += 1;
        }
        self.status = format!("Kitty 图片模式：已加载 {} 张（点击图片放大）", self.image_data.len());
        ok
    }

    fn current_alt_counts(&self) -> HashMap<String, usize> {
        let mut counts = HashMap::new();
        for key in self.images.keys() {
            if let Some(pos) = key.rfind("__bcm_img_") {
                if let Ok(n) = key[pos + "__bcm_img_".len()..].parse::<usize>() {
                    let alt = key[..pos].to_string();
                    let slot = counts.entry(alt).or_insert(0);
                    *slot = (*slot).max(n);
                }
            }
        }
        counts
    }

    /// 命中测试：鼠标点击坐标是否落在某张图片的占位符区域。
    fn hit_test(&self, col: u16, row: u16) -> Option<u32> {
        for &(x0, y0, x1, y1, id) in &self.click_regions {
            if row >= y0 && row <= y1 && col >= x0 && col <= x1 { return Some(id); }
        }
        None
    }

    /// 命中测试：鼠标点击坐标是否落在某个链接区域，返回其 URL。
    fn link_hit_test(&self, col: u16, row: u16) -> Option<String> {
        for (x0, y0, x1, y1, url) in &self.link_regions {
            if row >= *y0 && row <= *y1 && col >= *x0 && col <= *x1 { return Some(url.clone()); }
        }
        None
    }

    /// 用系统默认程序打开链接（xdg-open / open）。仅允许 http(s) 协议，
    /// 防止把任意字符串当命令注入。成功返回 true。
    fn open_url(&mut self, url: &str) -> bool {
        // 先剥掉 URL 里可能携带的 ESC 序列，再判断协议与回显，防止状态栏被注入
        let url = strip_escape_sequences(url).trim().to_string();
        // 只放行 http/https，避免 xdg-open 处理 file:// 等危险协议
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            self.status = format!("忽略非 http(s) 链接: {}", url);
            return false;
        }
        let candidates: [(&str, &str); 2] = [("xdg-open", url.as_str()), ("open", url.as_str())];
        for (cmd, arg) in candidates {
            match std::process::Command::new(cmd)
                .arg(arg)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                Ok(_) => {
                    self.status = format!("已用 {} 打开链接", cmd);
                    return true;
                }
                Err(_) => continue,
            }
        }
        self.status = "未找到 xdg-open/open，无法打开链接".into();
        false
    }

    /// 清除选区。
    fn clear_selection(&mut self) {
        self.selection = None;
        self.selection_pane = None;
        self.select_alt = false;
    }

    /// 返回包含 (col,row) 的窗格内部矩形；不在任何窗格内返回 None。
    fn pane_at(&self, col: u16, row: u16) -> Option<Rect> {
        if rect_contains(self.article_rect, col, row) { return Some(self.article_rect); }
        if rect_contains(self.comments_rect, col, row) { return Some(self.comments_rect); }
        None
    }

    /// 鼠标按下开始框选（仅正文/评论窗格内）。
    /// 命中图片占位符时不开始框选（交给灯箱），避免选区高亮盖到灯箱上。
    /// 选区锚定到按下所在窗格，后续端点与高亮都夹取到该窗格内部矩形。
    fn begin_select(&mut self, col: u16, row: u16, alt: bool) -> bool {
        if self.lightbox.is_some() { return false; }
        // 图片点击优先：命中占位符则不框选，由调用方打开灯箱
        if self.hit_test(col, row).is_some() { return false; }
        let pane = match self.pane_at(col, row) { Some(p) => p, None => return false };
        // 已有选区时，新按下覆盖为新选区（而非叠加），并重锚到新窗格
        self.selection = Some((col, row, col, row));
        self.selection_pane = Some(pane);
        self.select_alt = alt;
        true
    }

    /// 拖拽扩展选区：selection 的第一端点是按下的位置，更新第二端点。
    /// 端点夹取到锚定窗格内部矩形，防止拖出边框 / 窗口。
    fn extend_select(&mut self, col: u16, row: u16) {
        let pane = match self.selection_pane { Some(p) => p, None => return };
        let col = col.clamp(pane.x, pane.x.saturating_add(pane.width).saturating_sub(1));
        let row = row.clamp(pane.y, pane.y.saturating_add(pane.height).saturating_sub(1));
        if let Some(sel) = self.selection.as_mut() {
            sel.2 = col;
            sel.3 = row;
        }
    }

    /// 归一化选区为 (x0,y0,x1,y1)（左上 -> 右下），并夹取到锚定窗格内部矩形。
    fn selection_bounds(&self) -> Option<(u16, u16, u16, u16)> {
        let (a, b, c, d) = self.selection?;
        let pane = self.selection_pane?;
        let x0 = a.min(c).max(pane.x);
        let y0 = b.min(d).max(pane.y);
        let x1 = a.max(c).min(pane.x.saturating_add(pane.width).saturating_sub(1));
        let y1 = b.max(d).min(pane.y.saturating_add(pane.height).saturating_sub(1));
        if x0 > x1 || y0 > y1 { return None; }
        Some((x0, y0, x1, y1))
    }

    /// 从屏幕单元格文本提取选区内容（按行拼接，行尾去空格）。
    /// `screen_text[y][x]` 是渲染时记录的帧单元格符号（空格记为空串）。
    fn selected_text(&self, screen_text: &[Vec<String>]) -> String {
        let Some((x0, y0, x1, y1)) = self.selection_bounds() else { return String::new(); };
        let mut out = String::new();
        for y in y0..=y1 {
            if y > y0 { out.push('\n'); }
            let Some(row) = screen_text.get(y as usize) else { continue };
            let mut line = String::new();
            for x in x0..=x1 {
                if let Some(sym) = row.get(x as usize) {
                    // 跳过 Kitty 图形协议占位符（U+10EEEE...）：终端里是图片不是文字，
                    // 复制进去会变乱码。
                    if !sym.is_empty() && !kitty::is_placeholder(sym) {
                        // 过滤单元格 symbol 里可能残留的 ESC 转义序列（如 OSC 8 超链接），
                        // 防止复制结果带控制字符。
                        line.push_str(&strip_escape_sequences(sym));
                    }
                }
            }
            out.push_str(line.trim_end());
        }
        // 整体再过一遍，兜底任何跨单元格的残留序列
        strip_escape_sequences(&out).trim().to_string()
    }

    /// 复制选区文本到系统剪贴板（OSC 52；外部工具仅作补充）。
    fn copy_selection(&mut self, text: &str) {
        if text.is_empty() {
            self.status = "选区为空，未复制".into();
            self.show_notice("选区为空，未复制", Color::DarkGray, 15);
            return;
        }
        let n = text.chars().count();
        match copy_to_clipboard(text) {
            Ok(()) => {
                self.status = format!("已复制 {} 字符到剪贴板", n);
                self.show_notice(&format!("✓ 已复制 {} 字符到剪贴板", n), Color::Green, 25);
            }
            Err(e) => {
                // 错误来自系统命令，可能含 ESC 序列，回显前过滤
                let e = strip_escape_sequences(&e);
                self.status = format!("复制失败: {}", e);
                self.show_notice(&format!("✗ 复制失败: {}", e), Color::Red, 25);
            }
        }
        self.clear_selection();
    }

    fn open_lightbox(&mut self, id: u32) -> io::Result<()> {
        let data = match self.image_data.get(&id) { Some(d) => d.clone(), None => return Ok(()) };
        let size = crossterm::terminal::size().unwrap_or((80, 24));
        // 灯箱：真实照片宽高 + 可用终端区域动态计算；尽量大但留边距
        let max_cols = size.0.saturating_sub(8).max(1);
        let max_rows = size.1.saturating_sub(6).max(1);
        let (cols, rows) = match image::load_from_memory(&data) {
            Ok(image) => image_display_cells(image.width(), image.height(), max_cols, max_rows),
            Err(_) => (max_cols, max_rows),
        };
        let bx = size.0.saturating_sub(cols) / 2;
        let by = size.1.saturating_sub(rows) / 2;
        execute!(io::stdout(), crossterm::cursor::MoveTo(bx, by))?;
        // 用独立 id（1000+）显示灯箱，避免覆盖正文的虚拟 placement
        let lightbox_id = LIGHTBOX_ID_OFFSET + id;
        kitty::display_lightbox(lightbox_id, &data, cols, rows)?;
        // 记录灯箱在屏幕上的实际占用区域（含标题行与关闭按钮），供遮罩/点击判定使用
        let lw = cols.max(display_width(LIGHTBOX_CLOSE_LABEL) as u16 + 2).min(size.0);
        let lh = (rows + 2).min(size.1); // 图片 rows + 标题行 + 底部余量
        self.lightbox_rect = Some(Rect::new(bx.saturating_sub(1), by.saturating_sub(1), lw, lh));
        self.lightbox = Some(lightbox_id);
        self.status = format!("灯箱：image {}（滚动切换图片；点击/Esc 关闭）", id);
        Ok(())
    }

    /// 基础内嵌上限：表情 4x2，普通图 32x12。这是"期望尺寸"，实际还会被
    /// 窗格真实可用区域二次夹取（见 `clamped_inline_limits`），避免溢出 TUI 边框。
    fn inline_image_limits(alt: &str) -> (u16, u16) { if alt.starts_with("emotion") { (4, 2) } else { (32, 12) } }

    /// 当前两个内容窗格中较大者的内部尺寸（宽、高），作为内嵌图片的硬上限。
    /// 窗格矩形在 render 时更新；启动前为 0x0，此时回退到终端尺寸。
    fn pane_max_size(&self) -> (u16, u16) {
        let aw = self.article_rect.width.saturating_sub(1);
        let ah = self.article_rect.height.saturating_sub(1);
        let cw = self.comments_rect.width.saturating_sub(1);
        let ch = self.comments_rect.height.saturating_sub(1);
        let (mut w, mut h) = if aw >= cw { (aw, ah) } else { (cw, ch) };
        if w == 0 || h == 0 {
            let (tw, th) = crossterm::terminal::size().unwrap_or((80, 24));
            w = w.max(tw.saturating_sub(2));
            h = h.max(th.saturating_sub(4));
        }
        (w, h)
    }

    /// 把基础内嵌上限夹到窗格真实可用区域内，保证图片不越过 TUI 窗口边界。
    fn clamped_inline_limits(&self, alt: &str) -> (u16, u16) {
        let (base_cols, base_rows) = Self::inline_image_limits(alt);
        let (pane_w, pane_h) = self.pane_max_size();
        // 宽不超过窗格宽，高不超过窗格高；各留 1 列/行余量给边框与光标。
        let max_cols = base_cols.min(pane_w.saturating_sub(1)).max(1);
        let max_rows = base_rows.min(pane_h.saturating_sub(1)).max(1);
        (max_cols, max_rows)
    }

    /// Re-emit Kitty virtual placements for existing cached photos when PTY
    /// cell pixels or terminal dimensions change. Source image bytes stay cached;
    /// only `cols` / `rows` are recalculated from real pixel width + height.
    fn relayout_images(&mut self) {
        if !self.image_mode { return; }
        let snapshot: Vec<(String, u32, u16, u16)> = self.images.iter()
            .map(|(key, &(id, cols, rows))| (key.clone(), id, cols, rows)).collect();

        for (key, id, old_cols, old_rows) in snapshot {
            let data = match self.image_data.get(&id).cloned() { Some(data) => data, None => continue };
            let source = match image::load_from_memory(&data) { Ok(source) => source, Err(_) => continue };
            let (max_cols, max_rows) = self.clamped_inline_limits(&key);
            let (cols, rows) = image_display_cells(source.width(), source.height(), max_cols, max_rows);
            if cols == old_cols && rows == old_rows { continue; }
            if kitty::transmit_virtual(id, &data, cols, rows).is_err() { continue; }
            self.images.insert(key, (id, cols, rows));
        }
    }

    fn relayout_lightbox(&mut self) {
        let Some(output_id) = self.lightbox else { return; };
        let source_id = output_id.saturating_sub(LIGHTBOX_ID_OFFSET);
        self.close_lightbox();
        let _ = self.open_lightbox(source_id);
    }

    fn on_resize(&mut self, _cols: u16, _rows: u16) {
        self.relayout_images();
        self.relayout_lightbox();
    }

    fn drain_worker(&mut self) {
        while let Ok(message) = self.worker_rx.try_recv() {
            match message {
                WorkerMessage::Post(Ok(post)) => self.apply_post(post),
                // 错误字符串来自服务器/系统，可能含 ESC 序列，回显前过滤
                WorkerMessage::Post(Err(e)) => self.status = format!("读取失败: {}", strip_escape_sequences(&e)),
                WorkerMessage::Replies(Ok(fetched)) => self.apply_replies(fetched),
                WorkerMessage::Replies(Err(e)) => {
                    self.replies_loading = false;
                    self.status = format!("回复读取失败: {}", strip_escape_sequences(&e));
                }
                WorkerMessage::Images(fetched) => { let _ = self.apply_images(fetched); }
            }
        }
    }

    fn reload_all_images(&mut self) {
        let mut all_images = self.post.as_ref().map(|p| p.images.clone()).unwrap_or_default();
        for reply in &self.replies { all_images.extend(reply.images.clone()); }
        self.load_images(&all_images);
    }

    fn image_ids(&self) -> Vec<u32> {
        let mut ids: Vec<u32> = self.image_data.keys().copied().collect();
        ids.sort_unstable();
        ids
    }

    /// 在灯箱中滚动 / 按键切换到上一张或下一张，并自动循环。
    fn change_lightbox(&mut self, delta: isize) -> io::Result<()> {
        let current_output_id = match self.lightbox { Some(id) => id, None => return Ok(()) };
        let ids = self.image_ids();
        if ids.len() <= 1 { return Ok(()); }

        let current_source_id = current_output_id.saturating_sub(LIGHTBOX_ID_OFFSET);
        let current_index = ids.iter().position(|id| *id == current_source_id).unwrap_or(0);
        let next_index = cycle_index(current_index, delta, ids.len());
        let next_source_id = ids[next_index];

        // 只删除灯箱副本 id，不删除正文原图 id。
        kitty::delete_image(current_output_id)?;
        self.lightbox = None;
        self.open_lightbox(next_source_id)
    }

    fn close_lightbox(&mut self) {
        if let Some(id) = self.lightbox.take() {
            let _ = kitty::delete_image(id);
        }
        self.lightbox_rect = None;
        self.status = "已关闭灯箱".into();
    }

    fn comments_remaining(&self) -> bool { (self.replies.len() as i64) < self.reply_total }

    fn maybe_load_replies(&mut self) -> bool {
        if !self.comments_remaining() || self.replies_loading { return false; }
        // One page per trigger; already-rendered/downloaded comments stay cached.
        // Repeat scroll-to-end / reaching bottom to load following parts until
        // `replies.len() == reply_total`. Network runs on a worker thread.
        self.load_replies();
        true
    }

    fn scroll_article(&mut self, delta: isize) {
        if delta < 0 {
            self.scroll = self.scroll.saturating_sub((-delta) as usize);
        } else {
            let next = self.scroll.saturating_add(delta as usize);
            self.scroll = if self.article_max_scroll > 0 { next.min(self.article_max_scroll) } else { next };
        }
    }

    fn scroll_comments(&mut self, delta: isize) {
        if delta < 0 {
            self.comment_scroll = self.comment_scroll.saturating_sub((-delta) as usize);
        } else {
            self.comment_scroll = self.comment_scroll.saturating_add(delta as usize);
            if self.comment_max_scroll > 0 { self.comment_scroll = self.comment_scroll.min(self.comment_max_scroll); }
            let reached_bottom = self.comment_scroll >= self.comment_max_scroll;
            if reached_bottom && self.maybe_load_replies() { self.comment_scroll = usize::MAX; }
        }
    }

    fn scroll_focused(&mut self, delta: isize) {
        match self.focused_pane {
            Pane::Article => self.scroll_article(delta),
            Pane::Comments => self.scroll_comments(delta),
        }
    }

    fn scroll_to_start(&mut self) {
        match self.focused_pane { Pane::Article => self.scroll = 0, Pane::Comments => self.comment_scroll = 0 }
    }

    fn scroll_to_end(&mut self) {
        // Scroll both panes to their currently rendered bottom; comments may
        // need one more cached page loaded. `render()` clamps to new maxima.
        self.scroll = self.article_max_scroll;
        self.comment_scroll = self.comment_max_scroll;
        let _ = self.maybe_load_replies();
        self.comment_scroll = usize::MAX;
    }

    fn apply_kitty_lines(&self, line: &markdown::MdLine) -> (Vec<markdown::MdLine>, Vec<(u16, u16, u32, u16)>) {
        if !self.image_mode || self.images.is_empty() { return (vec![line.clone()], Vec::new()); }

        let mut first = markdown::MdLine::default();
        let mut extra_lines: Vec<markdown::MdLine> = Vec::new();
        let mut extra_cols: Vec<u16> = Vec::new();
        let mut regions: Vec<(u16, u16, u32, u16)> = Vec::new();
        let mut current_col: u16 = 0;

        for span in &line.spans {
            let mut rest = span.text.as_str();
            while let Some(pos) = rest.find('[') {
                if pos > 0 {
                    let seg = &rest[..pos];
                    current_col = current_col.saturating_add(display_width(seg) as u16);
                    first.spans.push(markdown::MdSpan { text: seg.to_string(), style: span.style, link: span.link.clone() });
                }
                let after = &rest[pos + 1..];
                if let Some(end) = after.find(']') {
                    let key = &after[..end];
                    if let Some(&(id, cols, rows)) = self.images.get(key) {
                        let mut img_style = span.style;
                        img_style.fg = Some(Color::Indexed((id.min(255)) as u8));
                        let start = current_col;

                        for c in 0..cols {
                            first.spans.push(markdown::MdSpan {
                                text: kitty::placeholder_char(0, c),
                                style: img_style,
                                link: None,
                            });
                        }
                        current_col = current_col.saturating_add(cols);

                        // Kitty Unicode placeholders require a full cols x rows grid.
                        for r in 1..rows {
                            let idx = (r - 1) as usize;
                            if extra_lines.len() <= idx {
                                extra_lines.push(markdown::MdLine::default());
                                extra_cols.push(0);
                            }
                            let printed = extra_cols[idx];
                            let pad = start.saturating_sub(printed);
                            if pad > 0 {
                                extra_lines[idx].spans.push(markdown::MdSpan {
                                    text: " ".repeat(pad as usize),
                                    style: span.style,
                                    link: None,
                                });
                                extra_cols[idx] = extra_cols[idx].saturating_add(pad);
                            }
                            for c in 0..cols {
                                extra_lines[idx].spans.push(markdown::MdSpan {
                                    text: kitty::placeholder_char(r, c),
                                    style: img_style,
                                    link: None,
                                });
                            }
                            extra_cols[idx] = extra_cols[idx].saturating_add(cols);
                        }

                        regions.push((start, current_col.saturating_sub(1), id, rows));
                        rest = &after[end + 1..];
                        continue;
                    }
                }
                first.spans.push(markdown::MdSpan { text: "[".to_string(), style: span.style, link: span.link.clone() });
                current_col = current_col.saturating_add(1);
                rest = after;
            }
            if !rest.is_empty() {
                current_col = current_col.saturating_add(display_width(rest) as u16);
                first.spans.push(markdown::MdSpan { text: rest.to_string(), style: span.style, link: span.link.clone() });
            }
        }

        let mut output = vec![first];
        output.extend(extra_lines);
        (output, regions)
    }

    fn render(&mut self, terminal: &mut Terminal<CrosstermBackend<io::Stdout>>) -> Result<(), io::Error> {
        let mut click_regions: Vec<(u16, u16, u16, u16, u32)> = Vec::new();
        let mut link_regions: Vec<(u16, u16, u16, u16, String)> = Vec::new();
        // 渲染时的帧单元格文本快照（供复制选区时提取可见文本）
        let mut screen_text: Vec<Vec<String>> = Vec::new();
        terminal.draw(|f| {
            let size = f.area();
            let mut image_occurrences: HashMap<String, usize> = HashMap::new();
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(3),
                    Constraint::Length(3),
                    Constraint::Min(5),
                    Constraint::Length(1),
                ])
                .split(size);

            // 输入栏
            let input = Paragraph::new(self.input.as_str())
                .style(Style::default().fg(Color::White))
                .block(Block::default().borders(Borders::ALL).title(" 帖子 ID / 链接 (Enter 读取) ")
                    .border_style(Style::default().fg(Color::Yellow)));
            f.render_widget(input, chunks[0]);
            f.set_cursor_position((chunks[0].x + 1 + self.input.chars().count() as u16, chunks[0].y + 1));

            // 状态栏 + Marquee：长状态自动横向滚动
            let status_width = chunks[1].width.saturating_sub(4) as usize;
            let status_text = marquee(&self.status, status_width, self.marquee_tick);
            let status = Paragraph::new(status_text)
                .style(Style::default().fg(Color::Cyan))
                .block(Block::default().borders(Borders::ALL).title(" 状态 "));
            f.render_widget(status, chunks[1]);

            // 主内容
            let main_chunks = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Percentage(45), Constraint::Percentage(55)])
                .split(chunks[2]);

            // 左侧：正文（逐行绘制，便于计算图片点击区域）
            let area = main_chunks[0];
            let block = Block::default().borders(Borders::ALL).title(" 正文（点击图片放大） ");
            f.render_widget(block.clone(), area);
            let inner = block.inner(area);
            self.article_rect = inner;
            let mut y = inner.y;
            // 用内联渲染代替闭包，避免生命周期问题
            macro_rules! put {
                ($y:expr, $line:expr) => {
                    if $y < inner.y + inner.height {
                        f.render_widget(Paragraph::new($line), Rect::new(inner.x, $y, inner.width, 1));
                    }
                };
            }
            if let Some(p) = &self.post {
                put!(y, Line::from(vec![Span::styled(&p.title,
                    Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD))])); y += 1;
                put!(y, Line::from(vec![Span::raw(&p.author),
                    Span::styled(format!("  [{}] ", p.board), Style::default().fg(Color::Magenta)),
                    Span::raw(format!("浏览量 {} · 回复 {}", p.views, p.replies_count))])); y += 1;
                put!(y, Line::from("─".repeat(inner.width as usize))); y += 1;
                let article_visible = inner.height.saturating_sub(3) as usize;
                let image_keys: Vec<String> = if self.image_mode { self.images.keys().cloned().collect() } else { Vec::new() };
                let kitty_source = if self.image_mode { expand_image_aliases_with_counts(&p.content_text, &self.images, &mut image_occurrences) } else { p.content_text.clone() };
                let markdown_lines = markdown::render_markdown(&kitty_source, &image_keys);
                let article_max_scroll = markdown_lines.len().saturating_sub(article_visible);
                let article_scroll = self.scroll.min(article_max_scroll);
                let max = article_scroll.saturating_add(article_visible);
                self.article_max_scroll = article_max_scroll;
                self.scroll = article_scroll;
                for (i, l) in markdown_lines.iter().enumerate() {
                    if i < article_scroll || i >= max || y >= inner.y + inner.height { continue; }
                    let (rendered_lines, regions) = self.apply_kitty_lines(l);
                    // 记录点击区域（占位符列的屏幕坐标；center_image 覆盖完整 rows×cols 网格）
                    for (x0, x1, id, image_rows) in regions {
                        click_regions.push((
                            inner.x + x0,
                            y,
                            inner.x + x1,
                            y + image_rows.saturating_sub(1),
                            id,
                        ));
                    }
                    for rendered_line in &rendered_lines {
                        if y >= inner.y + inner.height { break; }
                        render_md_line(f, Rect::new(inner.x, y, inner.width, 1), rendered_line, &mut link_regions);
                        y += 1;
                    }
                }
            } else {
                put!(y, Line::from("尚未读取文章"));
            }

            // 右侧：评论（完整 Markdown + Kitty 图片 + 独立滚动）
            let replies_area = main_chunks[1];
            let replies_block = Block::default().borders(Borders::ALL)
                .title(format!(" 回复 ({}/{}) ", self.replies.len(), self.reply_total))
                .border_style(Style::default().fg(if self.focused_pane == Pane::Comments { Color::Yellow } else { Color::DarkGray }));
            f.render_widget(replies_block.clone(), replies_area);
            let replies_inner = replies_block.inner(replies_area);
            self.comments_rect = replies_inner;
            let image_keys: Vec<String> = if self.image_mode { self.images.keys().cloned().collect() } else { Vec::new() };
            let output_lines = comment_output_lines(self, &self.replies, &image_keys, &mut image_occurrences);
            let comment_visible = replies_inner.height as usize;
            let comment_max_scroll = output_lines.len().saturating_sub(comment_visible);
            let comment_scroll = self.comment_scroll.min(comment_max_scroll);
            self.comment_scroll = comment_scroll;

            for (relative_y, out) in output_lines.iter().skip(comment_scroll).take(comment_visible).enumerate() {
                let ry = replies_inner.y + relative_y as u16;
                render_md_line(f, Rect::new(replies_inner.x, ry, replies_inner.width, 1), &out.line, &mut link_regions);
                for (x0, x1, id, image_rows) in &out.regions {
                    click_regions.push((
                        replies_inner.x + x0,
                        ry,
                        replies_inner.x + x1,
                        ry + image_rows.saturating_sub(1),
                        *id,
                    ));
                }
            }
            self.comment_max_scroll = comment_max_scroll;
            // 快捷键提示
            let help = Paragraph::new(
                "Enter:读取  拖鼠标:框选  y:复制  ↓/↑:滚动  Tab:切换  End:加载  Ctrl+X:Abort  m:回复  g:图片  Esc:取消/退出"
            ).style(Style::default().fg(Color::DarkGray));
            f.render_widget(help, chunks[3]);

            // 灯箱：暗色遮罩 + 明确的关闭按钮（图片由 Kitty 高 z-index 画在其上）
            if self.lightbox.is_some() { render_lightbox(f, size); }
            // 浮层通知（abort / 已复制等）：居中带边框小窗，盖在内容之上
            if let Some((text, color, _)) = &self.notice {
                let tw = (display_width(text) as u16).saturating_add(4).max(10).min(size.width.saturating_sub(2));
                let th = 3u16;
                let nx = size.x + size.width.saturating_sub(tw) / 2;
                let ny = size.y + size.height.saturating_sub(th) / 2;
                let area = Rect::new(nx, ny, tw, th);
                f.render_widget(Clear, area);
                let para = Paragraph::new(Line::from(Span::styled(
                    format!(" {} ", text),
                    Style::default().fg(*color).add_modifier(Modifier::BOLD),
                ))).alignment(ratatui::layout::Alignment::Center)
                 .block(Block::default().borders(Borders::ALL)
                     .border_style(Style::default().fg(*color)));
                f.render_widget(para, area);
            }
            // 选区高亮：内容绘制完成后覆盖选区单元格背景（在 draw 闭包内可写 buffer）
            if self.lightbox.is_none() {
                let sel = self.selection_bounds();
                apply_selection_highlight(f, sel);
            }
            // 记录帧单元格文本快照（供复制选区提取可见文本；空格记为空串）
            {
                let area = f.area();
                // 先在可变借用下收集符号，避免与下面的高亮写借用冲突
                let mut symbols: Vec<String> = Vec::with_capacity((area.width * area.height) as usize);
                {
                    let buf = f.buffer_mut();
                    for y in 0..area.height {
                        for x in 0..area.width {
                            let sym = buf.cell((x, y)).map(|c| c.symbol().to_string()).unwrap_or_default();
                            symbols.push(if sym == " " { String::new() } else { sym });
                        }
                    }
                }
                screen_text = symbols
                    .chunks(area.width.max(1) as usize)
                    .map(|row| row.to_vec())
                    .collect();
            }
        })?;
        self.screen_text = screen_text;
        self.click_regions = click_regions;
        self.link_regions = link_regions;
        self.marquee_tick = self.marquee_tick.wrapping_add(1);
        // 通知倒计时：每帧（约 120ms）减一，归零自动消失
        if let Some((_, _, ref mut frames)) = self.notice {
            if *frames > 0 { *frames -= 1; }
            if *frames == 0 { self.notice = None; }
        }
        Ok(())
    }
}

const HELP: &str = "\
bcm-viewer-cli — 编程猫社区文章查看器（TUI + Kitty 图形/键盘协议）

用法:
  bcm-viewer-cli [选项] [帖子ID或链接]

参数:
  <id>            帖子 ID（如 546774）或链接（如 https://shequ.codemao.cn/community/546774）
                  省略时默认打开 546774

选项:
  -h, --help      显示本帮助并退出
  -V, --version   显示版本

快捷键（运行后）:
  Enter           读取输入框里的 ID/链接
  ↑ / ↓           滚动正文
  m               加载更多回复
  鼠标点击图片     打开灯箱（Kitty 高 z-index 大图 + 暗色遮罩）
  灯箱内点击/Esc   关闭灯箱
  g               切换 Kitty 图片模式
  Esc / Ctrl+Q    退出

示例:
  bcm-viewer-cli --help
  bcm-viewer-cli 546774
  bcm-viewer-cli https://shequ.codemao.cn/community/546774
";

#[cfg(test)]
fn image_to_png(bytes: &[u8]) -> Result<Vec<u8>, String> { Ok(image_to_png_and_dimensions(bytes)?.0) }

fn decode_base64(input: &str) -> Option<Vec<u8>> {
    use base64::Engine as _;
    let trimmed = input.trim();
    let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.is_empty() { return None; }

    base64::engine::general_purpose::STANDARD.decode(&compact).ok()
        .or_else(|| base64::engine::general_purpose::STANDARD_NO_PAD.decode(compact.trim_end_matches('=')).ok())
        .or_else(|| base64::engine::general_purpose::URL_SAFE.decode(&compact).ok())
        .or_else(|| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(compact.trim_end_matches('=')).ok())
}

fn base64_data_image(url: &str) -> Option<Vec<u8>> {
    let url = url.trim();
    if let Some(payload) = url.strip_prefix("base64,").or_else(|| url.strip_prefix("base64;")).or_else(|| url.strip_prefix("base64:")) {
        return decode_base64(payload.strip_prefix(',').unwrap_or(payload));
    }

    let rest = url.strip_prefix("data:")?;
    let comma = rest.find(',')?;
    let meta = rest[..comma].to_ascii_lowercase();
    if !meta.split(';').any(|part| part == "base64") { return None; }
    decode_base64(&rest[comma + 1..])
}

pub fn parse_json_or_base64(body: &str) -> Result<Value, String> {
    let trimmed = body.trim();
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) { return Ok(value); }

    let payload = trimmed.strip_prefix("base64,")
        .or_else(|| trimmed.strip_prefix("base64(replay)"))
        .or_else(|| trimmed.strip_prefix("base64(reply)"))
        .or_else(|| trimmed.strip_prefix("base64:"))
        .unwrap_or(trimmed);
    let decoded = decode_base64(payload.strip_prefix(',').unwrap_or(payload)).ok_or_else(|| "not JSON or base64 JSON".to_string())?;
    let text = String::from_utf8(decoded).map_err(|e| e.to_string())?;
    serde_json::from_str::<Value>(text.trim()).map_err(|e| e.to_string())
}

fn read_image_bytes(client: &reqwest::blocking::Client, url: &str) -> Result<Vec<u8>, String> {
    if let Some(bytes) = base64_data_image(url) { return Ok(bytes); }
    client.get(url).send().map_err(|e| e.to_string())?
        .bytes().map_err(|e| e.to_string()).map(|b| b.to_vec())
}

fn image_to_png_and_dimensions(bytes: &[u8]) -> Result<(Vec<u8>, u32, u32), String> {
    const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    let already_png = bytes.starts_with(PNG_MAGIC);
    let image = image::load_from_memory(bytes).map_err(|e| e.to_string())?;
    let width = image.width();
    let height = image.height();

    let png = if already_png {
        bytes.to_vec()
    } else {
        let mut out = std::io::Cursor::new(Vec::new());
        image.write_to(&mut out, image::ImageFormat::Png).map_err(|e| e.to_string())?;
        out.into_inner()
    };
    Ok((png, width, height))
}

fn terminal_cell_pixels() -> (f32, f32) {
    if let Ok(size) = crossterm::terminal::window_size() {
        let cell_w = if size.columns > 0 && size.width > 0 { size.width as f32 / size.columns as f32 } else { 8.0 };
        let cell_h = if size.rows > 0 && size.height > 0 { size.height as f32 / size.rows as f32 } else { 16.0 };
        if cell_w.is_finite() && cell_h.is_finite() && cell_w > 0.0 && cell_h > 0.0 { return (cell_w, cell_h); }
    }
    (8.0, 16.0)
}

/// Fit actual source pixels into `max_cols × max_rows`, preserving aspect ratio
/// and terminal cell pixel proportions. Nothing uses the old fixed photo size.
pub fn image_display_cells(image_width: u32, image_height: u32, max_cols: u16, max_rows: u16) -> (u16, u16) {
    let (cell_w, cell_h) = terminal_cell_pixels();
    image_display_cells_with_cell_pixels(image_width, image_height, max_cols, max_rows, cell_w, cell_h)
}

pub fn image_display_cells_with_cell_pixels(
    image_width: u32,
    image_height: u32,
    max_cols: u16,
    max_rows: u16,
    cell_w: f32,
    cell_h: f32,
) -> (u16, u16) {
    let max_cols = max_cols.max(1);
    let max_rows = max_rows.max(1);
    let image_width = image_width.max(1) as f32;
    let image_height = image_height.max(1) as f32;
    let cell_w = if cell_w.is_finite() && cell_w > 0.0 { cell_w } else { 8.0 };
    let cell_h = if cell_h.is_finite() && cell_h > 0.0 { cell_h } else { 16.0 };

    let image_aspect = image_width / image_height;
    let cell_aspect = cell_w / cell_h;
    let output_cells_aspect = image_aspect / cell_aspect; // cols / rows

    let scale = ((max_cols as f32) / output_cells_aspect).min(max_rows as f32);
    let mut cols = (output_cells_aspect * scale).round().clamp(1.0, max_cols as f32) as u16;
    let mut rows = scale.round().clamp(1.0, max_rows as f32) as u16;

    // Extremely wide/tall sources may require clamping; Kitty letterboxes any
    // remaining inner-box space without stretching the photo.
    if cols == 0 { cols = 1; }
    if rows == 0 { rows = 1; }
    (cols, rows)
}

pub fn image_alias(alt: &str, n: usize) -> String { format!("{}__bcm_img_{}", alt, n) }

/// Expand repeated `[alt]` image placeholders to per-occurrence aliases when
/// `load_images` inserted `alt__bcm_img_N` entries for each downloaded photo.
pub fn expand_image_aliases(
    source: &str,
    images: &HashMap<String, (u32, u16, u16)>,
) -> String {
    let mut counts = HashMap::new();
    expand_image_aliases_with_counts(source, images, &mut counts)
}

/// Like [`expand_image_aliases`], but shares per-alt occurrence numbering across
/// article + comments (or several Markdown fragments rendered in one frame).
pub fn expand_image_aliases_with_counts(
    source: &str,
    images: &HashMap<String, (u32, u16, u16)>,
    counts: &mut HashMap<String, usize>,
) -> String {
    let mut out = String::with_capacity(source.len());
    let mut rest = source;

    while let Some(pos) = rest.find('[') {
        let before = &rest[..pos];
        out.push_str(before);
        let after = &rest[pos + 1..];
        let already_image = out.ends_with('!');
        if let Some(end) = after.find(']') {
            let key = &after[..end];
            if !already_image && !key.is_empty() {
                let n = counts.entry(key.to_string()).or_insert(0);
                let next = *n + 1;
                let alias = image_alias(key, next);
                if images.contains_key(&alias) {
                    *n += 1;
                    out.push('[');
                    out.push_str(&alias);
                    out.push(']');
                    rest = &after[end + 1..];
                    continue;
                }
                if images.contains_key(key) {
                    out.push('[');
                    out.push_str(key);
                    out.push(']');
                    rest = &after[end + 1..];
                    continue;
                }
            }
        }
        out.push('[');
        rest = after;
    }
    out.push_str(rest);
    out
}

pub fn set_terminal_title(title: &str) {
    let title = markdown::sanitize_osc0_title(title);
    let _ = execute!(io::stdout(), crossterm::terminal::SetTitle(title));
}

fn md_span(text: String, style: Style, link: Option<String>) -> markdown::MdSpan { markdown::MdSpan { text, style, link } }

fn comment_output_lines(
    app: &App,
    replies: &[Reply],
    image_keys: &[String],
    image_occurrences: &mut HashMap<String, usize>,
) -> Vec<RenderedOutput> {
    let mut output = Vec::new();
    for r in replies {
        output.push(RenderedOutput::plain(vec![
            md_span(r.author.clone(), Style::default().fg(Color::Green).add_modifier(Modifier::BOLD), None),
            md_span(format!("  赞 {}", r.likes), Style::default().fg(Color::DarkGray), None),
        ]));

        let kitty_source = if app.image_mode {
            expand_image_aliases_with_counts(&r.text, &app.images, image_occurrences)
        } else { r.text.clone() };
        let comment_markdown = markdown::render_markdown(&kitty_source, image_keys);
        for md_line in &comment_markdown {
            let (rendered_lines, regions) = app.apply_kitty_lines(md_line);
            let output_start = output.len();
            for rendered_line in rendered_lines { output.push(RenderedOutput::md(rendered_line)); }
            if let Some(first) = output.get_mut(output_start) { first.regions = regions; }
        }
        output.push(RenderedOutput::md(markdown::MdLine::default())); // separation
    }
    output
}

fn render_kitty_line(
    app: &App,
    f: &mut ratatui::Frame<'_>,
    rect: Rect,
    line: &markdown::MdLine,
    click_regions: &mut Vec<(u16, u16, u16, u16, u32)>,
    link_regions: &mut Vec<(u16, u16, u16, u16, String)>,
) -> u16 {
    let (rendered_lines, regions) = app.apply_kitty_lines(line);
    for (x0, x1, id, image_rows) in regions {
        click_regions.push((
            rect.x + x0,
            rect.y,
            rect.x + x1,
            rect.y + image_rows.saturating_sub(1),
            id,
        ));
    }
    let mut rendered_count = 0u16;
    for rendered_line in &rendered_lines {
        let y = rect.y.saturating_add(rendered_count);
        render_md_line(f, Rect::new(rect.x, y, rect.width, 1), rendered_line, link_regions);
        rendered_count += 1;
    }
    rendered_count
}

pub fn rect_contains(rect: Rect, col: u16, row: u16) -> bool {
    col >= rect.x && col < rect.x.saturating_add(rect.width)
        && row >= rect.y && row < rect.y.saturating_add(rect.height)
}

pub fn marquee(text: &str, width: usize, tick: usize) -> String {
    if width == 0 { return String::new(); }
    let text = text.trim();
    if text.is_empty() { return String::new(); }
    let chars_len = text.chars().count();
    if chars_len <= width { return text.to_string(); }

    let mut cycle: Vec<char> = text.chars().collect();
    cycle.extend("   ".chars());
    let len = cycle.len();
    let start = tick % len;
    let mut out = String::with_capacity(width * 4);
    for i in 0..width { out.push(cycle[(start + i) % len]); }
    out
}

pub fn display_width(s: &str) -> usize { UnicodeWidthStr::width(s) }

/// 把选区矩形内的单元格样式覆盖为"选中"外观（仅改 bg，保留前景/修饰符）。
fn apply_selection_highlight(f: &mut ratatui::Frame<'_>, sel: Option<(u16, u16, u16, u16)>) {
    let Some((x0, y0, x1, y1)) = sel else { return };
    let hl = Style::default().bg(Color::DarkGray);
    for y in y0..=y1 {
        for x in x0..=x1 {
            if let Some(cell) = f.buffer_mut().cell_mut((x, y)) {
                cell.set_style(hl);
            }
        }
    }
}

/// 复制文本到系统剪贴板：OSC 52（Kitty/iTerm/WezTerm 等原生支持），
/// 失败时回退 xclip / xsel / wl-copy。
fn copy_to_clipboard(text: &str) -> Result<(), String> {
    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    // OSC 52：大部分终端允许写入剪贴板（响应被丢弃，无法探测成败，
    // 所以再尝试外部工具做双保险；外部工具失败也算成功，因为 OSC 52 已发出）。
    let osc52 = format!("\x1b]52;c;{}\x07", encoded);
    // 分块（部分终端对单条 OSC 长度有限制，8k 足够）
    for chunk in osc52.as_bytes().chunks(8192) {
        let _ = io::stdout().write_all(chunk);
    }
    let _ = io::stdout().flush();
    // 外部工具回退（无工具时静默失败，不影响 OSC 52 结果）
    let mut ok_external = false;
    for (cmd, args) in [
        ("xclip", vec!["-selection", "clipboard"]),
        ("xsel", vec!["--clipboard", "--input"]),
        ("wl-copy", Vec::new()),
    ] {
        if let Ok(mut child) = std::process::Command::new(cmd)
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            if let Some(stdin) = child.stdin.as_mut() {
                let _ = stdin.write_all(text.as_bytes());
            }
            if child.wait().map(|s| s.success()).unwrap_or(false) { ok_external = true; break; }
        }
    }
    if ok_external { return Ok(()); }
    // 外部工具都不存在：OSC 52 已发出，视为成功（终端支持即可用）
    Ok(())
}

fn render_md_line(f: &mut ratatui::Frame<'_>, rect: Rect, line: &markdown::MdLine, link_regions: &mut Vec<(u16, u16, u16, u16, String)>) {
    if rect.width == 0 || rect.height == 0 { return; }
    let max_x = rect.x.saturating_add(rect.width);
    let mut x = rect.x;

    for span in &line.spans {
        if span.text.is_empty() || x >= max_x { continue; }
        let remaining = max_x.saturating_sub(x) as usize;
        let width = display_width(&span.text).min(remaining);
        if width == 0 { continue; }
        let run_area = Rect::new(x, rect.y, width as u16, 1);
        if let Some(url) = &span.link {
            render_hyperlink_run(f, run_area, &span.text, url, span.style, remaining);
            // 记录链接可点击区域（整行 run 的屏幕坐标）
            link_regions.push((run_area.x, run_area.y,
                run_area.x.saturating_add(run_area.width.saturating_sub(1)), run_area.y,
                url.clone()));
        } else {
            f.buffer_mut().set_stringn(x, rect.y, &span.text, remaining, span.style);
        }
        x = x.saturating_add(width as u16);
    }
}

fn render_hyperlink_run(
    f: &mut ratatui::Frame<'_>,
    rect: Rect,
    text: &str,
    url: &str,
    style: Style,
    _max_width: usize,
) {
    let safe_url = markdown::sanitize_osc8_url(url);
    if safe_url.is_empty() {
        f.buffer_mut().set_stringn(rect.x, rect.y, text, rect.width as usize, style);
        return;
    }

    // Ratatui 0.29 has no native OSC 8 cell attribute. Use the known hacky
    // workaround: render original cells, then overwrite them with OSC 8-wrapped
    // two-character chunks, compensating Ratatui's width calculation (#902).
    f.render_widget(Paragraph::new(Span::styled(text.to_string(), style)), rect);

    let mut chunks: Vec<String> = Vec::new();
    let mut chars = text.chars();
    loop {
        let mut chunk = String::new();
        if let Some(c) = chars.next() { chunk.push(c); } else { break; }
        if let Some(c) = chars.next() { chunk.push(c); }
        chunks.push(chunk);
    }

    let open = markdown::osc8_open(&safe_url);
    let close = markdown::osc8_close();
    let buffer = f.buffer_mut();
    for (i, chunk) in chunks.iter().enumerate() {
        let target_x = rect.x.saturating_add((i as u16).saturating_mul(2));
        if target_x >= rect.x.saturating_add(rect.width) { break; }
        let hyperlink = format!("{}{}{}", open, chunk, close);
        if let Some(cell) = buffer.cell_mut((target_x, rect.y)) {
            cell.set_symbol(&hyperlink);
            cell.set_style(style);
        }
    }
}

pub const LIGHTBOX_ID_OFFSET: u32 = 1000;

pub fn cycle_index(current: usize, delta: isize, len: usize) -> usize {
    if len == 0 { return 0; }
    let current = current.min(len - 1) as isize;
    (current + delta).rem_euclid(len as isize) as usize
}

pub const LIGHTBOX_CLOSE_LABEL: &str = "  [ X Close ]  ";

pub fn lightbox_close_button_area(size: Rect) -> Rect {
    let width = (display_width(LIGHTBOX_CLOSE_LABEL) as u16).min(size.width);
    let height = 1u16.min(size.height.saturating_sub(1));
    Rect::new(
        size.x.saturating_add(size.width.saturating_sub(width.saturating_add(1))),
        size.y.saturating_add(1),
        width,
        height,
    )
}

pub fn render_lightbox(f: &mut ratatui::Frame<'_>, size: Rect) {
    f.render_widget(Clear, size);
    f.render_widget(Block::default().style(Style::default().bg(Color::Black).fg(Color::White)), size);

    let title = Paragraph::new(" 灯箱 — 滚动/方向键切换图片；点击、[X] 或 Esc 关闭 ")
        .style(Style::default().fg(Color::White).bg(Color::Black).add_modifier(Modifier::BOLD));
    if size.height > 0 {
        f.render_widget(title, Rect::new(size.x, size.y, size.width, 1));
    }

    let button_area = lightbox_close_button_area(size);
    if button_area.width > 0 && button_area.height > 0 {
        let button = Paragraph::new(LIGHTBOX_CLOSE_LABEL)
            .style(Style::default().fg(Color::Black).bg(Color::Red).add_modifier(Modifier::BOLD));
        f.render_widget(button, button_area);
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 命令行参数解析（在进入 TUI 之前）
    let args: Vec<String> = std::env::args().skip(1).collect();
    for a in &args {
        match a.as_str() {
            "-h" | "--help" => { print!("{}", HELP); return Ok(()); }
            "-V" | "--version" => { println!("bcm-viewer-cli {}", env!("CARGO_PKG_VERSION")); return Ok(()); }
            _ => {}
        }
    }
    // 省略 ID 时用默认 546774（与官方 HTML 版示例帖一致）
    let initial = args.first().cloned().unwrap_or_else(|| "546774".into());

    enable_raw_mode()?;
    let mut out = stdout();
    execute!(out, EnterAlternateScreen, EnableMouseCapture)?;
    kitty::enable_keyboard_protocol();
    let backend = CrosstermBackend::new(out);
    let mut terminal = Terminal::new(backend)?;

    let mut app = App::new();
    app.input = initial;
    // 启动即载入指定帖子（默认 546774，与官方 HTML 版示例帖一致）。
    app.load();
    let result = loop {
        app.drain_worker();
        app.render(&mut terminal)?;
        if !event::poll(Duration::from_millis(120))? { continue; }
        // 重要：每次 poll 只 read 一个事件，用 match 分发。
        // （不能连读两次 event::read()：第一次会消费并丢弃不匹配的事件。）
        let ev = event::read()?;
        match ev {
            Event::Mouse(m) => {
                if app.lightbox.is_some() {
                    match m.kind {
                        MouseEventKind::ScrollUp | MouseEventKind::ScrollLeft => { let _ = app.change_lightbox(-1); }
                        MouseEventKind::ScrollDown | MouseEventKind::ScrollRight => { let _ = app.change_lightbox(1); }
                        MouseEventKind::Down(MouseButton::Left) => app.close_lightbox(),
                        _ => {}
                    }
                } else {
                    match m.kind {
                        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                            let delta = if m.kind == MouseEventKind::ScrollUp { -3 } else { 3 };
                            if rect_contains(app.comments_rect, m.column, m.row) {
                                app.scroll_comments(delta);
                                app.focused_pane = Pane::Comments;
                            } else if rect_contains(app.article_rect, m.column, m.row) {
                                app.scroll_article(delta);
                                app.focused_pane = Pane::Article;
                            } else {
                                app.scroll_focused(delta);
                            }
                        }
                        // 鼠标框选：按下开始（Alt 按下 = 松开即复制），拖拽扩展，松开结束。
                        // 优先级：点链接 -> xdg-open；点图片占位符 -> 灯箱；点窗格内空白 -> 框选；其他 -> 保留选区。
                        MouseEventKind::Down(MouseButton::Left) => {
                            if let Some(url) = app.link_hit_test(m.column, m.row) {
                                app.clear_selection(); // 开链接前先清除可能存在的选区
                                app.open_url(&url);
                            } else if let Some(id) = app.hit_test(m.column, m.row) {
                                app.clear_selection(); // 开灯箱前先清除可能存在的选区
                                let _ = app.open_lightbox(id);
                            } else {
                                app.begin_select(m.column, m.row, m.modifiers.contains(KeyModifiers::ALT));
                            }
                        }
                        MouseEventKind::Drag(MouseButton::Left) => {
                            if app.selection.is_some() { app.extend_select(m.column, m.row); }
                        }
                        MouseEventKind::Up(MouseButton::Left) => {
                            if app.selection.is_some() {
                                if app.select_alt {
                                    let text = app.selected_text(&app.screen_text);
                                    app.copy_selection(&text);
                                } else {
                                    // 普通松开：保留选区，按 y 复制（或再 Alt 拖选）
                                    app.status = "已选中：按 y 复制，Esc 取消".into();
                                }
                                app.select_alt = false;
                            }
                        }
                        _ => {}
                    }
                }
            }
            Event::Key(key) => {
                if key.kind == KeyEventKind::Release { continue; }
                match key.code {
                    KeyCode::Char('q') if key.modifiers.contains(KeyModifiers::CONTROL) => break Ok(()),
                    KeyCode::Char('x') if key.modifiers.contains(KeyModifiers::CONTROL) => app.abort_loading(),
                    KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => break Ok(()),
                    KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => app.load(),
                    KeyCode::Char('l') if key.modifiers.contains(KeyModifiers::CONTROL) => app.load(),
                    KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        if app.lightbox.is_some() { app.close_lightbox(); }
                    }
                    KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        if app.lightbox.is_some() { let _ = app.change_lightbox(1); } else { app.scroll_focused(3); }
                    }
                    KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        if app.lightbox.is_some() { let _ = app.change_lightbox(-1); } else { app.scroll_focused(-3); }
                    }
                    KeyCode::Char('f') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        if app.lightbox.is_some() { let _ = app.change_lightbox(1); } else { app.scroll_focused(20); }
                    }
                    KeyCode::Char('b') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        if app.lightbox.is_some() { let _ = app.change_lightbox(-1); } else { app.scroll_focused(-20); }
                    }
                    KeyCode::Char('e') if key.modifiers.contains(KeyModifiers::CONTROL) => app.scroll_focused(3),
                    KeyCode::Char('y') if key.modifiers.contains(KeyModifiers::CONTROL) => app.scroll_focused(-3),
                    KeyCode::Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        if app.lightbox.is_some() { let _ = app.change_lightbox(1); } else { app.scroll_focused(3); }
                    }
                    KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        if app.lightbox.is_some() { let _ = app.change_lightbox(-1); } else { app.scroll_focused(-3); }
                    }
                    KeyCode::Char(' ') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        if app.lightbox.is_some() { let _ = app.change_lightbox(1); } else { app.scroll_focused(1); }
                    }
                    KeyCode::Char('-') if key.modifiers.contains(KeyModifiers::CONTROL) => app.scroll_focused(-1),
                    KeyCode::Char('_') if key.modifiers.contains(KeyModifiers::CONTROL) => app.scroll_focused(-1),
                    KeyCode::Char('+') if key.modifiers.contains(KeyModifiers::CONTROL) => app.scroll_focused(1),
                    KeyCode::Char('=') if key.modifiers.contains(KeyModifiers::CONTROL) => app.scroll_focused(1),
                    KeyCode::Esc => {
                        if app.dismissed_notice() { /* 关闭通知，不退出 */ }
                        else if app.selection.is_some() { app.clear_selection(); app.status = "已取消选区".into(); }
                        else if app.lightbox.is_some() { app.close_lightbox(); }
                        else { break Ok(()); }
                    }
                    KeyCode::Tab if app.lightbox.is_none() => {
                        app.focused_pane = match app.focused_pane { Pane::Article => Pane::Comments, Pane::Comments => Pane::Article };
                    }
                    KeyCode::BackTab if app.lightbox.is_none() => {
                        app.focused_pane = match app.focused_pane { Pane::Article => Pane::Comments, Pane::Comments => Pane::Article };
                    }
                    KeyCode::Enter => app.load(),
                    KeyCode::Char('m') => app.load_replies(),
                    // 有选区时 y 复制；Esc 取消选区（无选区时 Esc 才退出）
                    KeyCode::Char('y') if app.selection.is_some() && !key.modifiers.contains(KeyModifiers::CONTROL) => {
                        let text = app.selected_text(&app.screen_text);
                        app.copy_selection(&text);
                    }
                    KeyCode::Char('g') => {
                        app.image_mode = !app.image_mode;
                        if app.image_mode {
                            if app.post.is_some() {
                                app.reload_all_images(); // 文章 + 已加载评论图片
                            } else {
                                app.status = "Kitty 图片模式: 开（读取文章后生效）".into();
                            }
                        } else {
                            let _ = kitty::clear_images();
                            app.status = "Kitty 图片模式: 关".into();
                        }
                    }
                    KeyCode::Char('i') => {
                        if app.image_mode { app.status = "图片会随正文里的占位符自动显示（g 切换）".into(); }
                        else { app.status = "按 g 开启 Kitty 图片模式".into(); }
                    }
                    KeyCode::Char(' ') if app.lightbox.is_some() => { let _ = app.change_lightbox(1); }
                    KeyCode::Char('j') | KeyCode::Char('n') if app.lightbox.is_some() => { let _ = app.change_lightbox(1); }
                    KeyCode::Char('k') | KeyCode::Char('p') if app.lightbox.is_some() => { let _ = app.change_lightbox(-1); }
                    KeyCode::Char('l') if app.lightbox.is_some() => { let _ = app.change_lightbox(1); }
                    KeyCode::Char('h') if app.lightbox.is_some() => { let _ = app.change_lightbox(-1); }
                    KeyCode::Char(c) => {
                        if key.modifiers.contains(KeyModifiers::CONTROL) { continue; }
                        app.input.push(c);
                    }
                    KeyCode::Backspace if app.lightbox.is_none() => { app.input.pop(); }
                    KeyCode::Down if app.lightbox.is_some() => { let _ = app.change_lightbox(1); }
                    KeyCode::Up if app.lightbox.is_some() => { let _ = app.change_lightbox(-1); }
                    KeyCode::Right | KeyCode::PageDown if app.lightbox.is_some() => { let _ = app.change_lightbox(1); }
                    KeyCode::Left | KeyCode::PageUp if app.lightbox.is_some() => { let _ = app.change_lightbox(-1); }
                    KeyCode::Down => app.scroll_focused(if key.modifiers.contains(KeyModifiers::CONTROL) { 1 } else { 3 }),
                    KeyCode::Up => app.scroll_focused(if key.modifiers.contains(KeyModifiers::CONTROL) { -1 } else { -3 }),
                    KeyCode::PageDown => app.scroll_focused(20),
                    KeyCode::PageUp => app.scroll_focused(-20),
                    KeyCode::Home => app.scroll_to_start(),
                    KeyCode::End => app.scroll_to_end(),
                    KeyCode::Left if app.lightbox.is_some() => { let _ = app.change_lightbox(-1); }
                    KeyCode::Right if app.lightbox.is_some() => { let _ = app.change_lightbox(1); }
                    _ => {}
                }
            }
            Event::Resize(cols, rows) => { app.on_resize(cols, rows); terminal.clear()?; }
            _ => {}
        }
    };

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen, DisableMouseCapture)?;
    kitty::disable_keyboard_protocol();
    let _ = kitty::clear_images();
    terminal.show_cursor()?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_strip_escape_sequences_removes_all_esc_seqs() {
        // CSI：颜色、光标移动等
        assert_eq!(strip_escape_sequences("\x1b[31mred\x1b[0m"), "red");
        assert_eq!(strip_escape_sequences("a\x1b[2Jb"), "ab");
        // OSC 8 超链接（BEL 结尾）
        let osc8 = "\x1b]8;;https://example.com\x07link\x1b]8;;\x07";
        assert_eq!(strip_escape_sequences(osc8), "link");
        // OSC 0 标题（ST = ESC \ 结尾）
        let osc0 = "\x1b]0;title\x1b\\rest";
        assert_eq!(strip_escape_sequences(osc0), "rest");
        // 其他 ESC + 单字符序列（ESC P / ESC X 等 DCS/SOS）
        assert_eq!(strip_escape_sequences("x\x1bPy\x1bZ"), "xy");
        // 孤立 ESC 被丢弃
        assert_eq!(strip_escape_sequences("abc\x1b"), "abc");
        // 普通文本不受影响
        assert_eq!(strip_escape_sequences("你好 world 123"), "你好 world 123");
        // 混入正文的序列全部剥掉
        assert_eq!(strip_escape_sequences("前\x1b[1m粗\x1b[m后"), "前粗后");
    }

    #[test]
    fn test_html2text_strips_injected_escape_sequences() {
        // html2text 可能把 HTML 里的原始 ESC 序列带进文本，必须被过滤
        let html = "<p>安全文本\x1b[31m注入\x1b[0m继续</p>";
        let text = html_to_text(html);
        assert!(!text.contains('\x1b'), "仍含 ESC: {:?}", text);
        assert!(text.contains("安全文本"), "text={}", text);
        assert!(text.contains("继续"), "text={}", text);
    }

    #[test]
    fn test_html2text_matches_official_content() {
        let html = "<p><span style='font-size: xx-large;'>强烈支持官方的新编辑器</span></p>\
                    <p>在此我将网页链接<strong>搬</strong>了过来</p>\
                    <p><img src='https://example.com/a.gif' alt='emotion'></p>";
        let text = html_to_text(html);
        assert!(text.contains("强烈支持官方的新编辑器"), "text={}", text);
        assert!(text.contains("搬"), "text={}", text);
        println!("rendered:\n{}", text);
    }

    #[test]
    fn test_default_homepost_fetches() {
        let client = reqwest::blocking::Client::new();
        let v = fetch_post(&client, "546774").unwrap();
        assert_eq!(v["id"], "546774");
        let text = html_to_text(v["content"].as_str().unwrap_or(""));
        assert!(text.contains("强烈支持官方的新编辑器"), "text={}", text);
        println!("default post title={} text_len={}", v["title"], text.len());
    }
}

#[cfg(test)]
mod placeholder_tests {
    use super::*;

    #[test]
    fn test_placeholder_encoding() {
        let p = kitty::placeholder_char(0, 0);
        assert!(p.starts_with('\u{10EEEE}'));
        assert!(p.contains('\u{0305}')); // row 0 -> 0305
        let p2 = kitty::placeholder_char(0, 1);
        assert!(p2.contains('\u{030D}')); // col 1 -> 030D
        println!("(0,0)={} (0,1)={}", p, p2);
    }

    #[test]
    fn test_is_placeholder_recognizes_kitty_cells_only() {
        // Kitty 图形占位符应被识别（复制时排除，避免乱码）
        assert!(kitty::is_placeholder(&kitty::placeholder_char(0, 0)));
        assert!(kitty::is_placeholder(&kitty::placeholder_char(3, 5)));
        // 普通文本 / 空白不应被识别为占位符
        assert!(!kitty::is_placeholder(""));
        assert!(!kitty::is_placeholder(" "));
        assert!(!kitty::is_placeholder("你好"));
        assert!(!kitty::is_placeholder("https://example.com"));
        // 以 10EEEE 开头即视为占位符（容忍尾部 diacritics）
        assert!(kitty::is_placeholder("\u{10EEEE}\u{0305}\u{030D}"));
    }

    #[test]
    fn test_img_alt_matches_html2text() {
        let html = "<p><img alt=\"emotion_编程猫_厉害了\" src=\"https://x/a.gif\"></p>\
                    <p><img alt=\"center_image\" src=\"https://x/b.png\"></p>";
        let imgs = extract_images(html);
        assert_eq!(imgs[0].0, "emotion_编程猫_厉害了");
        assert_eq!(imgs[1].0, "center_image");
        let text = html_to_text(html);
        assert!(text.contains("[emotion_编程猫_厉害了]"), "{}", text);
        assert!(text.contains("[center_image]"), "{}", text);
    }
}

#[cfg(test)]
mod markdown_terminal_tests {
    use super::*;
    use ratatui::backend::TestBackend;

    #[test]
    fn hyperlink_run_emits_osc8_cells() {
        let mut terminal = Terminal::new(TestBackend::new(60, 5)).unwrap();
        terminal.draw(|f| {
            render_hyperlink_run(f, Rect::new(0, 0, 30, 1), "Codemao", "https://example.com", Style::default(), 30);
        }).unwrap();
        let buf = terminal.backend().buffer();
        let symbols: Vec<&str> = buf.content().iter().map(|c| c.symbol()).collect();
        let dump = symbols.join("");
        let individual: Vec<String> = symbols.iter().map(|s| s.to_string()).collect();
        assert!(individual.iter().any(|s| s.contains("\x1b]8;;https://example.com\x07")), "{:?}", individual);
        assert!(individual.iter().any(|s| s.contains("\x1b]8;;\x07")), "{:?}", individual);
        assert!(dump.contains("C") || individual.iter().any(|s| s.contains("C")));
    }

    #[test]
    fn osc0_title_sanitizes_terminal_injection() {
        let seq = markdown::osc0_title_sequence("标题\x1b]0;evil\x07\nnext");
        let inside = &seq["\x1b]0;".len()..seq.len() - 1];
        assert!(!inside.contains('\x1b'));
        assert!(!inside.contains('\x07'));
        assert!(!inside.contains('\n'));
    }
}

#[cfg(test)]
mod image_conversion_tests {
    use super::*;

    #[test]
    fn gif_is_reencoded_as_png() {
        let mut gif = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(1, 1)
            .write_to(&mut gif, image::ImageFormat::Gif)
            .unwrap();
        let png = image_to_png(&gif.into_inner()).unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
    }

    #[test]
    fn png_is_passed_through() {
        let mut png_in = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(1, 1)
            .write_to(&mut png_in, image::ImageFormat::Png)
            .unwrap();
        let png = png_in.into_inner();
        assert_eq!(image_to_png(&png).unwrap(), png);
    }
}

#[cfg(test)]
mod lightbox_tests {
    use super::*;
    use ratatui::backend::TestBackend;

    #[test]
    fn close_button_is_rendered() {
        let size = Rect::new(0, 0, 80, 24);
        let area = lightbox_close_button_area(size);
        assert!(area.width > 0 && area.height > 0);
        assert!(area.x + area.width <= size.width);
        assert!(area.y + area.height <= size.height);

        let mut terminal = Terminal::new(TestBackend::new(size.width, size.height)).unwrap();
        terminal.draw(|f| render_lightbox(f, size)).unwrap();
        let buf = terminal.backend().buffer();
        let mut button_text = String::new();
        for x in area.x..area.right() { button_text.push_str(buf.cell((x, area.y)).unwrap().symbol()); }
        assert!(button_text.contains("Close"), "button={:?}", button_text);
        assert!(button_text.contains('X'));
        assert!(button_text.contains('['));
        assert!(button_text.contains(']'));
    }

    #[test]
    fn close_button_area_does_not_panic_on_tiny_terminal() {
        let _ = lightbox_close_button_area(Rect::new(0, 0, 1, 1));
        let _ = lightbox_close_button_area(Rect::new(0, 0, 0, 0));
    }
}

#[cfg(test)]
mod kitty_layout_tests {
    use super::*;

    #[test]
    fn center_image_expands_to_full_unicode_placeholder_grid() {
        let mut app = App::new();
        app.image_mode = true;
        app.images.insert("center_image".to_string(), (7, 8, 4));

        let source = markdown::MdLine { spans: vec![markdown::MdSpan { text: "[center_image]".into(), style: Style::default(), link: None }] };
        let (lines, regions) = app.apply_kitty_lines(&source);
        assert_eq!(lines.len(), 4);
        assert_eq!(regions, vec![(0, 7, 7, 4)]);

        for (row, line) in lines.iter().enumerate() {
            let rendered = line.to_plain_string();
            let expected: String = (0..8).map(|col| kitty::placeholder_char(row as u16, col)).collect();
            assert_eq!(rendered, expected, "row={}", row);
            assert_eq!(display_width(&rendered), 8);
        }
    }
}

#[cfg(test)]
mod lightbox_scroll_tests {
    use super::*;

    #[test]
    fn scrolling_cycles_forward_and_backward_with_wraparound() {
        assert_eq!(cycle_index(0, 1, 4), 1);
        assert_eq!(cycle_index(0, -1, 4), 3);
        assert_eq!(cycle_index(3, 1, 4), 0);
        assert_eq!(cycle_index(0, 1, 1), 0);
        assert_eq!(cycle_index(0, -1, 1), 0);
    }

    #[test]
    fn lightbox_image_ids_are_sorted_by_article_image_id() {
        let mut app = App::new();
        app.image_data.insert(3, vec![]);
        app.image_data.insert(1, vec![]);
        app.image_data.insert(2, vec![]);
        assert_eq!(app.image_ids(), vec![1, 2, 3]);
    }
}


#[cfg(test)]
mod repeated_image_tests {
    use super::*;

    #[test]
    fn repeated_alt_tokens_bind_to_distinct_image_ids_in_occurrence_order() {
        let mut images = HashMap::new();
        images.insert(image_alias("emotion_编程猫_厉害了", 1), (1, 2, 1));
        images.insert(image_alias("emotion_编程猫_厉害了", 2), (2, 2, 1));
        images.insert(image_alias("center_image", 1), (3, 8, 4));
        images.insert(image_alias("center_image", 2), (4, 8, 4));

        let source = "[emotion_编程猫_厉害了][emotion_编程猫_厉害了][center_image][center_image]";
        let expanded = expand_image_aliases(source, &images);
        let image_keys: Vec<String> = images.keys().cloned().collect();
        let md = markdown::render_markdown(&expanded, &image_keys);
        let mut app = App::new();
        app.image_mode = true;
        app.images = images;

        let mut used_ids = Vec::new();
        for line in &md {
            let (_, regions) = app.apply_kitty_lines(line);
            for (_, _, id, _) in regions { used_ids.push(id); }
        }
        used_ids.sort_unstable();
        assert_eq!(used_ids, vec![1, 2, 3, 4], "expanded={}", expanded);
    }
}

#[cfg(test)]
mod dynamic_image_size_tests {
    use super::*;

    #[test]
    fn photo_cells_use_actual_width_and_height() {
        let square = image_display_cells_with_cell_pixels(100, 100, 8, 4, 8.0, 16.0);
        let wide = image_display_cells_with_cell_pixels(200, 100, 8, 4, 8.0, 16.0);
        let tall = image_display_cells_with_cell_pixels(100, 200, 8, 4, 8.0, 16.0);
        assert_eq!(square, (8, 4));
        assert_eq!(wide, (8, 2));
        assert_eq!(tall, (4, 4));
        assert_ne!(square, wide);
        assert_ne!(square, tall);
    }

    #[test]
    fn photo_cells_fit_within_limits_and_support_small_bounds() {
        let wide = image_display_cells_with_cell_pixels(4000, 100, 4, 1, 8.0, 16.0);
        assert!(wide.0 <= 4 && wide.1 <= 1);
        assert!(wide.0 >= 1 && wide.1 >= 1);
        let square_emotion = image_display_cells_with_cell_pixels(100, 100, 2, 1, 8.0, 16.0);
        assert!(square_emotion.0 <= 2 && square_emotion.1 <= 1);
        let invalid = image_display_cells_with_cell_pixels(100, 100, 8, 4, 0.0, f32::NAN);
        assert!(invalid.0 >= 1 && invalid.1 >= 1);
    }

    #[test]
    fn image_dimensions_are_read_before_reencoding() {
        let mut png_in = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(17, 23)
            .write_to(&mut png_in, image::ImageFormat::Png)
            .unwrap();
        let (png, width, height) = image_to_png_and_dimensions(&png_in.into_inner()).unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!((width, height), (17, 23));
    }
}

#[cfg(test)]
mod comment_markdown_image_tests {
    use super::*;
    use ratatui::backend::TestBackend;

    #[test]
    fn comment_markdown_and_photos_share_per_alt_aliases() {
        let mut images = HashMap::new();
        images.insert(image_alias("center_image", 1), (1, 8, 4));
        images.insert(image_alias("center_image", 2), (2, 8, 4));
        images.insert(image_alias("emotion_编程猫_厉害了", 1), (3, 2, 1));

        let mut counts = HashMap::new();
        let article = expand_image_aliases_with_counts("[center_image]", &images, &mut counts);
        let comment = expand_image_aliases_with_counts(
            "**加粗评论**\n\n[center_image]\n\n[emotion_编程猫_厉害了]",
            &images,
            &mut counts,
        );
        assert!(article.contains(&image_alias("center_image", 1)));
        assert!(comment.contains("**加粗评论**"));
        assert!(comment.contains(&image_alias("center_image", 2)));
        assert!(comment.contains(&image_alias("emotion_编程猫_厉害了", 1)));
    }

    #[test]
    fn comment_markdown_renders_styles_and_kitty_image() {
        let mut app = App::new();
        app.image_mode = true;
        app.images.insert(image_alias("center_image", 1), (7, 8, 4));

        let keys: Vec<String> = app.images.keys().cloned().collect();
        let md = markdown::render_markdown("**hello** [center_image__bcm_img_1]", &keys);
        // Use source rewriting, as render() does for comments.
        let source = expand_image_aliases_with_counts("**hello** [center_image]", &app.images, &mut HashMap::new());
        let md_from_comment = markdown::render_markdown(&source, &keys);
        assert!(md.iter().chain(md_from_comment.iter()).count() >= 1);

        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        let mut clicks = Vec::new();
        let mut rendered_source_lines = 0usize;
        terminal.draw(|f| {
            let mut link_regions: Vec<(u16, u16, u16, u16, String)> = Vec::new();
            for line in &md_from_comment {
                rendered_source_lines += render_kitty_line(&app, f, Rect::new(0, 0, 120, 30), line, &mut clicks, &mut link_regions) as usize;
            }
        }).unwrap();

        let dump: String = terminal.backend().buffer().content().iter().map(|c| c.symbol()).collect();
        assert!(dump.contains("hello"), "{}", dump);
        assert!(dump.contains('\u{10EEEE}'), "{}", dump);
        assert!(clicks.iter().any(|(_, _, _, _, id)| *id == 7), "{:?}", clicks);
        assert!(rendered_source_lines >= 1);
        // Bold span was rendered through markdown parser, not shown as ** markers.
        assert!(!dump.contains("**hello**"), "{}", dump);
    }

    #[test]
    fn current_alt_counts_reads_existing_aliases() {
        let mut app = App::new();
        app.images.insert(image_alias("center_image", 1), (1, 8, 4));
        app.images.insert(image_alias("center_image", 3), (2, 8, 4));
        app.images.insert(image_alias("emotion_x", 1), (3, 2, 1));
        let counts = app.current_alt_counts();
        assert_eq!(counts.get("center_image"), Some(&3));
        assert_eq!(counts.get("emotion_x"), Some(&1));
    }
}

#[cfg(test)]
mod dual_pane_scroll_tests {
    use super::*;

    #[test]
    fn article_and_comments_have_independent_scroll_offsets() {
        let mut app = App::new();
        app.article_max_scroll = 50;
        app.comment_max_scroll = 40;
        app.scroll = 0;
        app.comment_scroll = 0;

        app.focused_pane = Pane::Article;
        app.scroll_focused(3);
        assert_eq!(app.scroll, 3);
        assert_eq!(app.comment_scroll, 0);

        app.focused_pane = Pane::Comments;
        app.scroll_focused(3);
        assert_eq!(app.scroll, 3);
        assert_eq!(app.comment_scroll, 3);

        app.scroll_focused(-1);
        assert_eq!(app.scroll, 3);
        assert_eq!(app.comment_scroll, 2);
    }

    #[test]
    fn scrolling_clamps_at_top_and_bottom() {
        let mut app = App::new();
        app.focused_pane = Pane::Comments;
        app.comment_max_scroll = 4;
        app.scroll_comments(100);
        assert_eq!(app.comment_scroll, 4);
        app.scroll_comments(-100);
        assert_eq!(app.comment_scroll, 0);
        app.scroll_comments(-1);
        assert_eq!(app.comment_scroll, 0);
    }

    #[test]
    fn hit_regions_distinguish_article_and_comments() {
        let article = Rect::new(0, 3, 40, 20);
        let comments = Rect::new(41, 3, 39, 20);
        assert!(rect_contains(article, 5, 5));
        assert!(!rect_contains(article, 45, 5));
        assert!(rect_contains(comments, 45, 5));
        assert!(!rect_contains(comments, 45, 25));
    }
}

#[cfg(test)]
mod progressive_comment_tests {
    use super::*;

    fn reply(text: &str) -> Reply {
        Reply { author: "test".into(), likes: 0, created: 0, text: text.into(), images: vec![] }
    }

    #[test]
    fn comments_remaining_tracks_total_and_cached_len() {
        let mut app = App::new();
        assert!(!app.comments_remaining());
        app.reply_total = 3;
        app.replies.push(reply("1"));
        assert!(app.comments_remaining());
        app.replies.push(reply("2"));
        app.replies.push(reply("3"));
        assert!(!app.comments_remaining());
    }

    #[test]
    fn scroll_to_end_targets_both_panes_and_last_comment() {
        let mut app = App::new();
        app.article_max_scroll = 12;
        app.comment_max_scroll = 34;
        app.scroll = 0;
        app.comment_scroll = 0;
        app.scroll_to_end();
        assert_eq!(app.scroll, 12);
        // render() clamps `usize::MAX` to current/new `comment_max_scroll`,
        // which is `comment_scroll = last rendered output` after no page load.
        assert_eq!(app.comment_scroll, usize::MAX);
    }
}

#[cfg(test)]
mod resize_dynamic_image_tests {
    use super::*;

    #[test]
    fn cell_pixel_changes_change_photo_display_width_and_height() {
        let normal = image_display_cells_with_cell_pixels(100, 100, 32, 12, 8.0, 16.0);
        let shrunk_cells = image_display_cells_with_cell_pixels(100, 100, 32, 12, 4.0, 4.0);
        let taller_cells = image_display_cells_with_cell_pixels(100, 100, 32, 12, 8.0, 32.0);
        assert_ne!(normal, shrunk_cells);
        assert_ne!(normal, taller_cells);
    }

    #[test]
    fn photo_display_width_and_height_recalculate_for_source_dimensions() {
        let small = image_display_cells_with_cell_pixels(100, 100, 32, 12, 8.0, 16.0);
        let wide = image_display_cells_with_cell_pixels(400, 100, 32, 12, 8.0, 16.0);
        let tall = image_display_cells_with_cell_pixels(100, 400, 32, 12, 8.0, 16.0);
        assert_ne!(small, wide);
        assert_ne!(small, tall);
        assert_ne!(wide, tall);
    }

    #[test]
    fn inline_limits_cover_article_comment_emotion_and_photos() {
        assert_eq!(App::inline_image_limits("emotion_编程猫_厉害了__bcm_img_1"), (4, 2));
        assert_eq!(App::inline_image_limits("center_image__bcm_img_1"), (32, 12));
    }

    #[test]
    fn relayout_is_noop_when_images_are_disabled() {
        let mut app = App::new();
        app.image_mode = false;
        app.images.insert(image_alias("center_image", 1), (1, 8, 4));
        app.relayout_images();
        assert_eq!(app.images[&image_alias("center_image", 1)], (1, 8, 4));
    }
}

#[cfg(test)]
mod async_base64_tests {
    use super::*;
    use base64::Engine as _;

    #[test]
    fn base64_data_images_are_extracted_and_decoded() {
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(1, 1).write_to(&mut png, image::ImageFormat::Png).unwrap();
        let png = png.into_inner();
        let encoded = base64::engine::general_purpose::STANDARD.encode(&png);
        let url = format!("data:image/png;base64,{}", encoded);
        let html = format!("<img alt=\"x\" src=\"{}\">", url);

        let extracted = extract_images(&html);
        assert_eq!(extracted.len(), 1);
        let client = reqwest::blocking::Client::new();
        let bytes = read_image_bytes(&client, &url).unwrap();
        assert_eq!(bytes, png);
    }

    #[test]
    fn raw_base64_image_source_is_supported() {
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(1, 1).write_to(&mut png, image::ImageFormat::Png).unwrap();
        let encoded = base64::engine::general_purpose::STANDARD.encode(png.into_inner());
        let source = format!("base64,{}", encoded);
        let html = format!("<img alt=\"x\" src=\"{}\">", source);
        assert_eq!(extract_images(&html).len(), 1);
    }

    #[test]
    fn base64_json_replay_and_reply_aliases() {
        let json = r#"{"items":[],"total":0}"#;
        let encoded = base64::engine::general_purpose::STANDARD.encode(json);
        let replay = parse_json_or_base64(&format!("base64(replay),{}", encoded)).unwrap();
        let reply = parse_json_or_base64(&format!("base64(reply),{}", encoded)).unwrap();
        let plain = parse_json_or_base64(&encoded).unwrap();
        assert_eq!(replay["total"], 0);
        assert_eq!(reply["total"], 0);
        assert_eq!(plain["total"], 0);
    }

    #[test]
    fn article_and_comment_loading_spawn_workers_without_blocking() {
        // `apply_post` + `apply_replies` are separate main-thread application
        // steps; `load`, `load_replies`, `add_images` only send worker requests.
        let mut app = App::new();
        app.replies_loading = true;
        app.load_replies(); // no post id; returns before spawning; no panic
        app.replies_loading = false;
    }
}
