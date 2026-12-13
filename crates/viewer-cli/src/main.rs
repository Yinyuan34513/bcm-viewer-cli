mod kitty;
mod markdown;
mod auth;
mod web_login;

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
use unicode_width::UnicodeWidthStr;
use std::io::{self, stdout};
use std::time::Duration;
use std::collections::HashMap;

// 编程猫 API 与平台抽象已抽到独立 crate：
//   bcapi    —— 帖子/回复/图片/base64/ESC 过滤（原 main.rs 内联实现）
//   crossopen —— 跨平台 open_url / 剪贴板（Windows 32 API / FreeDesktop / BSD / macOS）
use bcapi::{
    Post, Reply, FetchedImage, FetchedReplies, SearchResults,
    fetch_article, fetch_replies_data, fetch_and_convert_images, fetch_search, post_reply,
    strip_escape_sequences,
};
#[cfg(test)]
use bcapi::{
    parse_json_or_base64, read_image_bytes,
    image_to_png_and_dimensions, image_to_png, extract_images, html_to_text,
};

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

enum WorkerMessage {
    Post(Result<Post, String>),
    Replies(Result<FetchedReplies, String>),
    Images(Vec<FetchedImage>),
    Search(Result<SearchResults, String>),
    ReplyPost(Result<(), String>),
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
    /// 搜索模式：/ 进入，输入查询词复用 input 栏，Enter 确认
    searching: bool,
    /// 当前搜索词（空 = 无搜索）
    search_query: String,
    /// 全站帖子搜索结果（/ 搜 posts；Enter 确认查询后填充）
    search_results: Option<SearchResults>,
    /// 结果列表高亮序号（j/k 或 ↓/↑ 移动，Enter 打开）
    search_sel: usize,
    /// 是否正在搜索加载
    search_loading: bool,
    /// 当前高亮的匹配序号（从 1 开始；0 = 未定位）
    search_match_idx: usize,
    /// 匹配总数（渲染时统计，状态栏显示 "n/m"）
    search_match_total: usize,
    /// 当前焦点窗格内各匹配的逻辑行号（渲染时记录，供 n/N 跳转定位）
    search_match_lines: Option<Vec<usize>>,
    /// 评论输入模式：a 进入，专用评论输入区（右侧评论栏底部）输入，Enter 发送（需登录）
    commenting: bool,
    /// 帖子 ID 输入栏聚焦：i 进入（默认全局模式，光标隐藏、字符键=快捷键）
    input_focused: bool,
    /// 专用评论输入区文本（与顶部 input 栏分离）
    comment_input: String,
    /// 评论输入区在屏幕上的矩形（供鼠标点击聚焦/光标定位）
    comment_input_rect: Rect,
    /// 是否正在发表回复（worker 线程）
    replying: bool,
    client: reqwest::blocking::Client,
    replies_loading: bool,
    marquee_tick: usize,
    cancel_token: std::sync::Arc<std::sync::atomic::AtomicBool>,
    worker_tx: std::sync::mpsc::Sender<WorkerMessage>,
    worker_rx: std::sync::mpsc::Receiver<WorkerMessage>,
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
            searching: false, search_query: String::new(), search_match_idx: 0, search_match_total: 0,
            search_match_lines: None,
            search_results: None, search_sel: 0, search_loading: false,
            commenting: false, comment_input: String::new(), comment_input_rect: Rect::new(0, 0, 0, 0),
            input_focused: false,
            replying: false,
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
        // 有搜索结果时 Enter = 打开高亮的帖子；否则按输入框的 ID/链接读取
        if self.search_results.as_ref().map(|r| !r.items.is_empty()).unwrap_or(false) {
            self.open_search_result();
            return;
        }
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

    /// 发起全站帖子搜索（worker 线程，结果经 WorkerMessage::Search 回主线程）。
    fn run_search(&mut self, keyword: &str) {
        let kw = keyword.trim().to_string();
        if kw.is_empty() { return; }
        self.search_query = kw.clone();
        self.search_loading = true;
        self.search_sel = 0;
        self.status = format!("搜索帖子 \"{}\" ...", kw);
        let client = self.client.clone();
        let tx = self.worker_tx.clone();
        let cancel = self.cancel_token.clone();
        std::thread::spawn(move || {
            if Self::cancelled(&cancel) { return; }
            let result = fetch_search(&client, &kw, 1);
            if Self::cancelled(&cancel) { return; }
            let _ = tx.send(WorkerMessage::Search(result));
        });
    }

    /// 打开当前高亮的搜索结果帖子（把 ID 填入输入框并读取）。
    fn open_search_result(&mut self) {
        let Some(results) = &self.search_results else { return };
        let Some(item) = results.items.get(self.search_sel) else { return };
        let id = item.id.clone();
        self.input = id.clone();
        self.search_results = None; // 打开后收起结果列表
        self.status = format!("打开搜索结果 {} ...", id);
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

    /// 结果列表内移动高亮（delta = ±1，循环）。
    fn move_search_sel(&mut self, delta: isize) {
        let Some(results) = &self.search_results else { return };
        if results.items.is_empty() { return; }
        let n = results.items.len() as isize;
        let cur = self.search_sel as isize;
        self.search_sel = (cur + delta).rem_euclid(n) as usize;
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

    /// 用系统默认程序打开链接（crossopen：Windows rundll32 / FreeDesktop xdg-open / macOS open）。
    /// 仅允许 http(s) 协议，防止把任意字符串当命令注入。成功返回 true。
    fn open_url(&mut self, url: &str) -> bool {
        match crossopen::open_url(url) {
            Ok(cmd) => {
                self.status = format!("已用 {} 打开链接", cmd);
                true
            }
            Err(msg) => {
                self.status = msg;
                false
            }
        }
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
        match crossopen::copy_to_clipboard(text) {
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
                WorkerMessage::Search(Ok(results)) => {
                    self.search_loading = false;
                    let n = results.items.len();
                    let total = results.total;
                    self.search_sel = 0;
                    self.status = format!("搜索 \"{}\"：{} 条结果（共 {}），j/k 选择，Enter 打开，Esc 清除",
                        self.search_query, n, total);
                    self.search_results = Some(results);
                }
                WorkerMessage::Search(Err(e)) => {
                    self.search_loading = false;
                    self.status = format!("搜索失败: {}", strip_escape_sequences(&e));
                }
                WorkerMessage::ReplyPost(Ok(())) => {
                    self.replying = false;
                    self.status = "✓ 评论已发表".into();
                    self.show_notice("✓ 评论已发表", Color::Green, 20);
                }
                WorkerMessage::ReplyPost(Err(e)) => {
                    self.replying = false;
                    self.status = format!("评论失败: {}", strip_escape_sequences(&e));
                    self.show_notice("评论失败", Color::Red, 20);
                }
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

    /// 进入搜索模式：查询词预填当前 input（便于改词），光标语义由渲染层处理。
    fn start_search(&mut self) {
        if self.lightbox.is_some() { return; }
        self.searching = true;
        self.input_focused = false; // 搜索模式接管输入，退出 ID 栏聚焦
        self.input = self.search_query.clone();
        self.status = "搜索：输入关键词，Enter 确认，Esc 取消（n/N 跳转匹配）".into();
    }

    /// 进入评论输入模式：a 触发，专用评论输入区（右侧评论栏底部）输入，Enter 发送。
    /// 需要已加载帖子。未登录时发送会被拒（提示先 --login）。
    fn start_comment(&mut self) {
        if self.lightbox.is_some() || self.post.is_none() { return; }
        self.commenting = true;
        self.input_focused = false; // 评论模式接管输入，退出 ID 栏聚焦
        self.comment_input.clear();
        self.status = "评论：在底部输入区输入，Enter 发送，Esc 取消（需登录；未登录请先 --login）".into();
    }

    /// 退出评论输入模式（Esc / 发送后），不发送。
    fn stop_comment(&mut self) {
        self.commenting = false;
        self.comment_input.clear();
        self.status = "已取消评论".into();
    }

    /// 自动启用评论模式：焦点切到评论栏（Tab / 滚轮命中评论区）时自动进入
    /// 评论输入态，无需再按 a。已在评论态或无帖子时不重复触发。
    fn auto_enable_comment(&mut self) {
        if self.commenting || self.post.is_none() || self.lightbox.is_some() { return; }
        self.start_comment();
        self.status = "评论模式已自动开启（焦点在评论栏）：输入内容，Enter 发送，Esc 取消".into();
    }

    /// 发送评论：把专用评论输入区文本作为回复发到当前帖子。worker 线程执行，
    /// 结果经 WorkerMessage::ReplyPost 回主线程。需登录（client 带 cookie）。
    fn send_comment(&mut self) {
        let content = self.comment_input.trim().to_string();
        self.commenting = false;
        self.comment_input.clear();
        if content.is_empty() {
            self.status = "评论内容为空，未发送".into();
            return;
        }
        let Some(post) = &self.post else {
            self.status = "未加载帖子，无法评论".into();
            return;
        };
        if self.replying {
            self.status = "已有评论在发送中，请稍候".into();
            return;
        }
        // 登录检查：cookie 为空时提示先登录（post_reply 服务端也会拒，这里先行提示）
        let (cookie_count, _) = auth::cookie_status();
        if cookie_count == 0 {
            self.status = "未登录：请先运行 bcm-viewer-cli --login 后再评论".into();
            self.show_notice("未登录，无法评论", Color::Red, 25);
            return;
        }
        let post_id = post.id.clone();
        self.replying = true;
        self.status = format!("正在发表评论到 {} ...", post_id);
        let client = self.client.clone();
        let tx = self.worker_tx.clone();
        let cancel = self.cancel_token.clone();
        std::thread::spawn(move || {
            if Self::cancelled(&cancel) { return; }
            let result = post_reply(&client, &post_id, &content);
            if Self::cancelled(&cancel) { return; }
            let _ = tx.send(WorkerMessage::ReplyPost(result));
        });
    }

    /// 确认搜索：退出搜索模式并发起全站帖子搜索（worker 线程）。
    /// 搜索结果列表显示在正文窗格，j/k 或 ↓/↑ 移动高亮，Enter 打开。
    fn confirm_search(&mut self) {
        let q = self.input.trim().to_string();
        self.searching = false;
        if q.is_empty() {
            self.clear_search();
            return;
        }
        self.run_search(&q);
    }

    /// 清除搜索状态与高亮（含全站搜索结果列表）。
    fn clear_search(&mut self) {
        self.searching = false;
        self.search_query.clear();
        self.search_match_idx = 0;
        self.search_match_total = 0;
        self.search_results = None;
        self.search_sel = 0;
        self.status = "已清除搜索".into();
    }

    /// 在匹配序号间循环跳转（delta = +1 / -1），返回是否还有匹配。
    fn cycle_search_match(&mut self, delta: isize) {
        if self.search_query.is_empty() || self.search_match_total == 0 { return; }
        let n = self.search_match_total as isize;
        let cur = if self.search_match_idx == 0 { 1 } else { self.search_match_idx as isize };
        let next = (cur - 1 + delta).rem_euclid(n) + 1;
        self.search_match_idx = next as usize;
        self.scroll_to_search_match();
        self.status = format!("匹配 {}/{}", self.search_match_idx, self.search_match_total);
    }

    /// 把焦点窗格滚动到第 search_match_idx 个匹配所在行。
    /// 匹配行索引由渲染层记录在 search_match_lines（正文/评论各自的逻辑行号）。
    fn scroll_to_search_match(&mut self) {
        if self.search_match_idx == 0 { return; }
        let (lines, pane) = match &self.search_match_lines {
            Some(v) => (v.clone(), self.focused_pane),
            None => return,
        };
        let idx = self.search_match_idx.saturating_sub(1).min(lines.len().saturating_sub(1));
        let line_no = lines[idx];
        match pane {
            Pane::Article => {
                // 正文逻辑行号含标题/作者/分隔线 3 行偏移，滚动以 markdown 行为准
                let target = line_no.saturating_sub(3);
                self.scroll = target.saturating_sub(2); // 留 2 行上下文
                self.scroll = self.scroll.min(self.article_max_scroll);
            }
            Pane::Comments => {
                self.comment_scroll = line_no.saturating_sub(2);
                self.comment_scroll = self.comment_scroll.min(self.comment_max_scroll);
            }
        }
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
        // 搜索：本帧匹配的 (逻辑行号) 列表，按焦点窗格记录，供 n/N 跳转
        let mut article_match_lines: Vec<usize> = Vec::new();
        let mut comment_match_lines: Vec<usize> = Vec::new();
        let search_q: Option<String> = if self.search_query.is_empty() { None } else { Some(self.search_query.clone()) };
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

            // 输入栏（搜索模式标题变化；帖子 ID 栏仅 input_focused 时显示光标）
            let input_title = if self.searching { " 搜索 (Enter 确认 / Esc 取消) " }
                else if self.commenting { " 评论 (Enter 发送 / Esc 取消，需登录) " }
                else if self.input_focused { " 帖子 ID / 链接 (i 退出输入 / Enter 读取) " }
                else { " 帖子 ID / 链接 (i 输入 / Enter 读取) " };
            let input = Paragraph::new(self.input.as_str())
                .style(Style::default().fg(Color::White))
                .block(Block::default().borders(Borders::ALL).title(input_title)
                    .border_style(Style::default().fg(if self.searching { Color::Magenta } else if self.commenting { Color::Green } else if self.input_focused { Color::Yellow } else { Color::DarkGray })));
            f.render_widget(input, chunks[0]);
            // 光标仅在实际输入态显示：搜索/评论模式，或 ID 栏聚焦。
            // 默认全局模式下隐藏光标（ratatui 默认隐藏，无需显式 hide）。
            if self.searching || self.commenting || self.input_focused {
                let cursor_x = if self.commenting {
                    // 评论模式：光标在底部评论输入区（下面渲染）
                    chunks[0].x + 1
                } else {
                    chunks[0].x + 1 + self.input.chars().count() as u16
                };
                f.set_cursor_position((cursor_x, chunks[0].y + 1));
            }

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
            // 全站搜索结果列表（有结果时占据正文窗格；高亮行黄底）
            if let Some(results) = &self.search_results {
                if !results.items.is_empty() {
                    put!(y, Line::from(vec![Span::styled(
                        format!(" 搜索结果 \"{}\"（{} 条，j/k 选择，Enter 打开）", self.search_query, results.total),
                        Style::default().fg(Color::Magenta).add_modifier(Modifier::BOLD))])); y += 1;
                    put!(y, Line::from("─".repeat(inner.width as usize))); y += 1;
                    let list_visible = inner.height.saturating_sub(2) as usize;
                    // 高亮行滚动到可见区
                    if self.search_sel >= list_visible {
                        // 简单处理：只渲染前 list_visible 条（结果通常一页 10 条，够显示）
                    }
                    for (idx, item) in results.items.iter().enumerate().take(list_visible.min(results.items.len())) {
                        if y >= inner.y + inner.height { break; }
                        let sel = idx == self.search_sel;
                        let marker = if sel { "▶ " } else { "  " };
                        let style = if sel {
                            Style::default().bg(Color::Yellow).fg(Color::Black).add_modifier(Modifier::BOLD)
                        } else {
                            Style::default()
                        };
                        let title_w = (inner.width as usize).saturating_sub(24);
                        let title: String = item.title.chars().take(title_w).collect();
                        let line = Line::from(vec![
                            Span::styled(format!("{}[{}] ", marker, item.id), style),
                            Span::styled(title, style),
                            Span::styled(format!(" — {} · 阅{} · 复{}", item.author, item.views, item.replies_count),
                                if sel { Style::default().bg(Color::Yellow).fg(Color::Black) } else { Style::default().fg(Color::DarkGray) }),
                        ]);
                        f.render_widget(Paragraph::new(line), Rect::new(inner.x, y, inner.width, 1));
                        y += 1;
                    }
                } else if self.search_loading {
                    put!(y, Line::from("搜索中..."));
                }
            } else if let Some(p) = &self.post {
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
                    // 搜索匹配检测：整行文本含查询词则记录逻辑行号
                    if let Some(q) = &search_q {
                        let line_text: String = l.spans.iter().map(|s| s.text.as_str()).collect();
                        if line_text.to_lowercase().contains(&q.to_lowercase()) {
                            article_match_lines.push(i);
                        }
                    }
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
                        render_md_line(f, Rect::new(inner.x, y, inner.width, 1), rendered_line, &mut link_regions, search_q.as_deref());
                        y += 1;
                    }
                }
            } else {
                put!(y, Line::from("尚未读取文章"));
            }

            // 右侧：评论（完整 Markdown + Kitty 图片 + 独立滚动 + 底部评论输入区）
            let replies_area = main_chunks[1];
            let replies_block = Block::default().borders(Borders::ALL)
                .title(format!(" 回复 ({}/{}) ", self.replies.len(), self.reply_total))
                .border_style(Style::default().fg(if self.focused_pane == Pane::Comments { Color::Yellow } else { Color::DarkGray }));
            f.render_widget(replies_block.clone(), replies_area);
            let replies_outer_inner = replies_block.inner(replies_area);
            // 评论输入区：评论模式下在底部占 3 行（边框+文本），否则 0 行
            let comment_h: u16 = if self.commenting { 3 } else { 0 };
            let comment_split = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Min(1), Constraint::Length(comment_h)])
                .split(replies_outer_inner);
            let replies_inner = comment_split[0];
            self.comments_rect = replies_inner;
            let image_keys: Vec<String> = if self.image_mode { self.images.keys().cloned().collect() } else { Vec::new() };
            let output_lines = comment_output_lines(self, &self.replies, &image_keys, &mut image_occurrences);
            let comment_visible = replies_inner.height as usize;
            let comment_max_scroll = output_lines.len().saturating_sub(comment_visible);
            let comment_scroll = self.comment_scroll.min(comment_max_scroll);
            self.comment_scroll = comment_scroll;

            for (relative_y, out) in output_lines.iter().skip(comment_scroll).take(comment_visible).enumerate() {
                let ry = replies_inner.y + relative_y as u16;
                // 搜索匹配检测：整行文本含查询词则记录逻辑行号（评论输出行）
                if let Some(q) = &search_q {
                    let line_text: String = out.line.spans.iter().map(|s| s.text.as_str()).collect();
                    if line_text.to_lowercase().contains(&q.to_lowercase()) {
                        comment_match_lines.push(comment_scroll + relative_y);
                    }
                }
                render_md_line(f, Rect::new(replies_inner.x, ry, replies_inner.width, 1), &out.line, &mut link_regions, search_q.as_deref());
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
            // 专用评论输入区（评论模式下渲染；绿色边框 + 光标）
            if self.commenting {
                let ci_area = comment_split[1];
                self.comment_input_rect = ci_area;
                let ci_block = Block::default().borders(Borders::ALL)
                    .title(" 写评论 (Enter 发送 / Esc 取消) ")
                    .border_style(Style::default().fg(Color::Green));
                f.render_widget(ci_block.clone(), ci_area);
                let ci_inner = ci_block.inner(ci_area);
                // 单行文本 + 光标（评论通常一行；超长时截断显示）
                let max_w = ci_inner.width.saturating_sub(1) as usize;
                let display: String = self.comment_input.chars().take(max_w).collect();
                let para = Paragraph::new(display.as_str())
                    .style(Style::default().fg(Color::White));
                f.render_widget(para, ci_inner);
                let cursor_x = ci_inner.x + 1 + self.comment_input.chars().count().min(max_w) as u16;
                f.set_cursor_position((cursor_x.min(ci_area.right().saturating_sub(1)), ci_inner.y));
            } else {
                self.comment_input_rect = Rect::new(0, 0, 0, 0);
            }
            // 搜索匹配统计：按焦点窗格取对应匹配行集合
            {
                let lines = match self.focused_pane {
                    Pane::Article => &article_match_lines,
                    Pane::Comments => &comment_match_lines,
                };
                self.search_match_total = lines.len();
                self.search_match_lines = if lines.is_empty() { None } else { Some(lines.clone()) };
                // 当前匹配序号夹到有效范围
                if self.search_match_idx > self.search_match_total {
                    self.search_match_idx = if self.search_match_total > 0 { 1 } else { 0 };
                }
            }
            // 快捷键提示
            let help = Paragraph::new(
                "Enter:读取/打开/发送评论  i:输入ID/链接  /:搜全站帖子  a:写评论  j/k:选择  n/N:文内匹配  拖鼠标:框选  y:复制  ↓/↑:滚动  Tab:切换  Ctrl+X:Abort  m:回复  g:图片  Esc:取消/退出"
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
  --login         登录：经 PTY 拉起 node.js 登录脚本（浏览器人工登录，
                  cookie AES-GCM 加密入库 SQLite；需 Node.js + Playwright）

快捷键（运行后）:
  Enter           读取输入框里的 ID/链接；评论模式下发送评论
  i               输入模式：聚焦帖子 ID/链接栏（字符键入 ID；i/Esc 回到全局）
  a               写评论（进入评论输入模式，Enter 发送；需先 --login）
                  Tab/滚轮聚焦评论栏时自动开启评论模式（无需按 a）
  ↑ / ↓           滚动正文
  m               加载更多回复
  鼠标点击图片     打开灯箱（Kitty 高 z-index 大图 + 暗色遮罩）
  灯箱内点击/Esc   关闭灯箱
  g               切换 Kitty 图片模式
  Esc / Ctrl+Q    退出

  默认全局模式：光标隐藏，字符键 = 快捷键（m/g//、a、j/k、n/N 等）。
  仅 i / a / / 进入对应输入态时字符键才键入文本。

示例:
  bcm-viewer-cli --help
  bcm-viewer-cli 546774
  bcm-viewer-cli https://shequ.codemao.cn/community/546774
";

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

#[cfg(test)]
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
        render_md_line(f, Rect::new(rect.x, y, rect.width, 1), rendered_line, link_regions, None);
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

fn render_md_line(f: &mut ratatui::Frame<'_>, rect: Rect, line: &markdown::MdLine, link_regions: &mut Vec<(u16, u16, u16, u16, String)>, search: Option<&str>) {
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
            // 搜索高亮：把 span 切成"匹配段"与"普通段"交替写入，匹配段加黄底黑字
            match search {
                Some(q) if !q.is_empty() => {
                    let mut sx = x;
                    for (seg, is_match) in split_search_runs(&span.text, q) {
                        if seg.is_empty() || sx >= max_x { continue; }
                        let seg_w = display_width(&seg).min(max_x.saturating_sub(sx) as usize);
                        if seg_w == 0 { continue; }
                        let style = if is_match {
                            Style::default().bg(Color::Yellow).fg(Color::Black).add_modifier(Modifier::BOLD)
                        } else {
                            span.style
                        };
                        f.buffer_mut().set_stringn(sx, rect.y, &seg, seg_w, style);
                        sx = sx.saturating_add(seg_w as u16);
                    }
                }
                _ => {
                    f.buffer_mut().set_stringn(x, rect.y, &span.text, remaining, span.style);
                }
            }
        }
        x = x.saturating_add(width as u16);
    }
}

/// 把文本按搜索词（大小写不敏感）切成 (片段, 是否匹配) 交替序列。
/// 无匹配时返回单个 (原文, false)。UTF-8 安全。
fn split_search_runs(text: &str, query: &str) -> Vec<(String, bool)> {
    let q_lower = query.to_lowercase();
    let t_lower = text.to_lowercase();
    if q_lower.is_empty() || !t_lower.contains(&q_lower) {
        return vec![(text.to_string(), false)];
    }
    let mut out = Vec::new();
    let mut rest = text;
    loop {
        let rest_lower = rest.to_lowercase();
        match rest_lower.find(&q_lower) {
            Some(pos) => {
                if pos > 0 { out.push((rest[..pos].to_string(), false)); }
                // 按 lower 串定位字节区间切原 text（lower 后字节长度一致）
                let q_bytes_lower = q_lower.len();
                let end_bytes = pos + q_bytes_lower;
                out.push((rest[pos..end_bytes.min(rest.len())].to_string(), true));
                rest = &rest[end_bytes.min(rest.len())..];
            }
            None => {
                if !rest.is_empty() { out.push((rest.to_string(), false)); }
                break;
            }
        }
    }
    out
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
    // 登录命令：--login 经 portable-pty 拉起 node.js 登录脚本（浏览器人工登录，
    // cookie 加密入库 SQLite）。登录完退出，不进入 TUI。
    if args.iter().any(|a| a == "--login" || a == "login") {
        return run_login_cli();
    }
    // 省略 ID 时用默认 546774（与官方 HTML 版示例帖一致）。
    // 过滤掉 --force-kitty 等选项，避免被当成帖子 ID。
    let initial = args.iter()
        .find(|a| !a.starts_with("--") && !a.starts_with('-'))
        .cloned()
        .unwrap_or_else(|| "546774".into());

    // Kitty 终端检测：本程序依赖 Kitty 图形/键盘协议，非 Kitty 拒绝启动。
    // --force-kitty 可跳过检测（调试用）。
    if !args.iter().any(|a| a == "--force-kitty") {
        let (is_kitty, detail) = kitty::detect_kitty();
        if !is_kitty {
            eprintln!("bcm-viewer-cli: 需要 Kitty 终端（图形/键盘协议依赖）。");
            eprintln!("  检测详情: {}", detail);
            eprintln!("  请在 Kitty 中运行，或用 --force-kitty 跳过检测（图片将不显示）。");
            std::process::exit(1);
        }
    }

    enable_raw_mode()?;
    let mut out = stdout();
    execute!(out, EnterAlternateScreen, EnableMouseCapture)?;
    kitty::enable_keyboard_protocol();
    let backend = CrosstermBackend::new(out);
    let mut terminal = Terminal::new(backend)?;

    let mut app = App::new();
    app.input = initial;
    // auth manager：从 SQLite 加载已登录 cookie（AES-GCM 解密）注入请求头。
    // 未登录时静默跳过（搜索/文章 API 匿名也可用，仅部分功能需登录）。
    if let Ok(header) = auth::cookie_header(".codemao.cn") {
        if !header.is_empty() {
            if let Ok(cv) = reqwest::header::HeaderValue::from_str(&header) {
                app.client = reqwest::blocking::Client::builder()
                    .default_headers(reqwest::header::HeaderMap::from_iter([(
                        reqwest::header::COOKIE,
                        cv,
                    )]))
                    .build()
                    .unwrap_or_else(|_| reqwest::blocking::Client::new());
                let (count, login_at) = auth::cookie_status();
                app.status = format!("已加载登录凭据（{} 条 Cookie，登录于 {}）", count, login_at.unwrap_or_else(|| "?".into()));
            }
        }
    }
    // 启动即载入指定帖子（默认 546774，与官方 HTML 版示例帖一致）。
    app.load();
    // TUI 主体包在闭包里：无论正常退出还是 `?` 错误传播，都走下面的清理，
    // 防止终端留在 alternate screen / raw mode / 鼠标捕获里（fg.txt 泄漏的根因）。
    let result = run_tui(&mut app, &mut terminal);

    // 退出清理：恢复终端状态（忽略清理自身的错误，确保尽量执行）
    let _ = disable_raw_mode();
    let _ = execute!(terminal.backend_mut(), LeaveAlternateScreen, DisableMouseCapture);
    kitty::disable_keyboard_protocol();
    let _ = kitty::clear_images();
    let _ = terminal.show_cursor();

    result
}

/// `--login` 命令：经 portable-pty 拉起 node.js 登录脚本，cookie 加密入库。
/// 登录是人工参与流程（浏览器里扫码/输账号），直接在当前终端透传进度，不进 TUI。
fn run_login_cli() -> Result<(), Box<dyn std::error::Error>> {
    eprintln!("[bcm-viewer-cli] 启动网页登录（需要 Node.js + Playwright + Chromium）...");
    match web_login::run_web_login() {
        Ok((code, written, replaced)) => {
            if code != 0 {
                eprintln!("[bcm-viewer-cli] 登录脚本退出码非 0: {}", code);
                return Err(format!("登录脚本退出码 {}", code).into());
            }
            println!("[bcm-viewer-cli] ✓ 登录完成：写入 {} 条 Cookie（覆盖 {} 条）", written, replaced);
            Ok(())
        }
        Err(e) => {
            eprintln!("[bcm-viewer-cli] 登录失败: {}", e);
            Err(e.into())
        }
    }
}

fn run_tui(app: &mut App, terminal: &mut Terminal<CrosstermBackend<io::Stdout>>) -> Result<(), Box<dyn std::error::Error>> {
    let result = loop {
        app.drain_worker();
        app.render(terminal)?;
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
                                app.auto_enable_comment(); // 滚轮命中评论栏：自动开评论模式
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
                        if app.commenting { app.stop_comment(); }
                        else if app.input_focused { app.input_focused = false; app.status = "已退出输入（全局模式：字符键=快捷键）".into(); }
                        else if app.search_results.is_some() { app.clear_search(); }
                        else if app.searching { app.clear_search(); }
                        else if app.dismissed_notice() { /* 关闭通知，不退出 */ }
                        else if app.selection.is_some() { app.clear_selection(); app.status = "已取消选区".into(); }
                        else if app.lightbox.is_some() { app.close_lightbox(); }
                        else if !app.search_query.is_empty() { app.clear_search(); }
                        else { break Ok(()); }
                    }
                    // 搜索模式：Enter 确认查询词（不触发读取帖子）
                    KeyCode::Enter if app.searching => app.confirm_search(),
                    // 评论模式：Enter 发送评论（需登录）
                    KeyCode::Enter if app.commenting => app.send_comment(),
                    // ID 栏聚焦模式：Enter 读取帖子
                    KeyCode::Enter if app.input_focused => app.load(),
                    KeyCode::Tab if app.lightbox.is_none() && !app.searching && !app.commenting => {
                        let next = match app.focused_pane { Pane::Article => Pane::Comments, Pane::Comments => Pane::Article };
                        app.focused_pane = next;
                        // 自动启用：Tab 切到评论栏时自动进入评论输入态
                        if next == Pane::Comments { app.auto_enable_comment(); }
                    }
                    KeyCode::BackTab if app.lightbox.is_none() && !app.searching && !app.commenting => {
                        let next = match app.focused_pane { Pane::Article => Pane::Comments, Pane::Comments => Pane::Article };
                        app.focused_pane = next;
                        if next == Pane::Comments { app.auto_enable_comment(); }
                    }
                    KeyCode::Enter if !app.searching && !app.commenting && !app.input_focused => app.load(),
                    // 单字符快捷键守卫：输入态（搜索/评论/ID 聚焦）下不触发，
                    // 字符键入路由到下方 Char(c) 臂（键入字符而非执行快捷键）。
                    KeyCode::Char('m') if !app.input_focused && !app.searching && !app.commenting => app.load_replies(),
                    // 搜索：/ 进入搜索模式（非搜索/评论/聚焦态、非灯箱、无选区时）
                    KeyCode::Char('/') if !app.searching && !app.commenting && !app.input_focused && app.lightbox.is_none() && app.selection.is_none() => app.start_search(),
                    // 评论：a 进入评论输入模式（已加载帖子、非搜索/评论/聚焦态、非灯箱时）
                    KeyCode::Char('a') if !app.searching && !app.commenting && !app.input_focused && app.lightbox.is_none() && app.selection.is_none() && !key.modifiers.contains(KeyModifiers::CONTROL) => app.start_comment(),
                    // i：全局模式下聚焦 ID 输入栏；聚焦模式下退出聚焦（回到全局）
                    KeyCode::Char('i') if app.input_focused => { app.input_focused = false; app.status = "已退出输入（全局模式：字符键=快捷键）".into(); }
                    KeyCode::Char('i') if !app.searching && !app.commenting && !key.modifiers.contains(KeyModifiers::CONTROL) => { app.input_focused = true; app.status = "帖子 ID 输入：输入 ID/链接，Enter 读取，i/Esc 退出".into(); }
                    // n / N 跳转下一个 / 上一个匹配（有查询词时、非聚焦/搜索/评论态）
                    KeyCode::Char('n') if !app.searching && !app.commenting && !app.input_focused && app.search_results.is_none() && !app.search_query.is_empty() && !key.modifiers.contains(KeyModifiers::CONTROL) => app.cycle_search_match(1),
                    KeyCode::Char('N') if !app.searching && !app.commenting && !app.input_focused && app.search_results.is_none() && !app.search_query.is_empty() && !key.modifiers.contains(KeyModifiers::CONTROL) => app.cycle_search_match(-1),
                    // 有选区时 y 复制；Esc 取消选区（无选区时 Esc 才退出）
                    KeyCode::Char('y') if app.selection.is_some() && !key.modifiers.contains(KeyModifiers::CONTROL) => {
                        let text = app.selected_text(&app.screen_text);
                        app.copy_selection(&text);
                    }
                    // g 切换 Kitty 图片模式：仅全局模式（非输入态）触发；
                    // 输入态（ID/搜索/评论聚焦）下 g 键入字符（修复"输入 g 误切 KGP"）
                    KeyCode::Char('g') if !app.input_focused && !app.searching && !app.commenting => {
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
                    KeyCode::Char(' ') if app.lightbox.is_some() => { let _ = app.change_lightbox(1); }
                    KeyCode::Char('j') | KeyCode::Char('n') if app.lightbox.is_some() => { let _ = app.change_lightbox(1); }
                    KeyCode::Char('k') | KeyCode::Char('p') if app.lightbox.is_some() => { let _ = app.change_lightbox(-1); }
                    KeyCode::Char('l') if app.lightbox.is_some() => { let _ = app.change_lightbox(1); }
                    KeyCode::Char('h') if app.lightbox.is_some() => { let _ = app.change_lightbox(-1); }
                    // 有搜索结果列表时 j/k 移动高亮（须在 Char(c) 通配臂之前）
                    KeyCode::Char('j') if !app.input_focused && app.search_results.is_some() && !key.modifiers.contains(KeyModifiers::CONTROL) => app.move_search_sel(1),
                    KeyCode::Char('k') if !app.input_focused && app.search_results.is_some() && !key.modifiers.contains(KeyModifiers::CONTROL) => app.move_search_sel(-1),
                    // 评论模式：所有字符键入路由到专用评论输入区（含 a/m/g 等字母）
                    KeyCode::Char(c) if app.commenting => {
                        if key.modifiers.contains(KeyModifiers::CONTROL) { continue; }
                        app.comment_input.push(c);
                    }
                    // ID 栏聚焦模式：字符键入路由到 input（帖子 ID/链接）
                    KeyCode::Char(c) if app.input_focused => {
                        if key.modifiers.contains(KeyModifiers::CONTROL) { continue; }
                        app.input.push(c);
                    }
                    // 搜索模式：字符键入路由到 input（查询词）
                    KeyCode::Char(c) if app.searching => {
                        if key.modifiers.contains(KeyModifiers::CONTROL) { continue; }
                        app.input.push(c);
                    }
                    // 全局模式（默认）：字符键不键入任何输入栏——快捷键已在上方
                    // 各臂处理；未匹配的字符静默忽略，防止"始终聚焦 ID 栏"的 bug。
                    KeyCode::Char(c) => {
                        let _ = c; // 全局模式：忽略（快捷键见上方各臂）
                    }
                    KeyCode::Backspace if app.commenting => { app.comment_input.pop(); }
                    KeyCode::Backspace if app.input_focused || app.searching => { app.input.pop(); }
                    KeyCode::Down if app.lightbox.is_some() => { let _ = app.change_lightbox(1); }
                    KeyCode::Up if app.lightbox.is_some() => { let _ = app.change_lightbox(-1); }
                    KeyCode::Right | KeyCode::PageDown if app.lightbox.is_some() => { let _ = app.change_lightbox(1); }
                    KeyCode::Left | KeyCode::PageUp if app.lightbox.is_some() => { let _ = app.change_lightbox(-1); }
                    KeyCode::Down if !app.input_focused && app.search_results.is_some() => app.move_search_sel(1),
                    KeyCode::Up if !app.input_focused && app.search_results.is_some() => app.move_search_sel(-1),
                    KeyCode::Down if !app.input_focused => app.scroll_focused(if key.modifiers.contains(KeyModifiers::CONTROL) { 1 } else { 3 }),
                    KeyCode::Up if !app.input_focused => app.scroll_focused(if key.modifiers.contains(KeyModifiers::CONTROL) { -1 } else { -3 }),
                    KeyCode::PageDown => app.scroll_focused(20),
                    KeyCode::PageUp => app.scroll_focused(-20),
                    KeyCode::Home => app.scroll_to_start(),
                    KeyCode::End => app.scroll_to_end(),
                    KeyCode::Left if app.lightbox.is_some() => { let _ = app.change_lightbox(-1); }
                    KeyCode::Right if app.lightbox.is_some() => { let _ = app.change_lightbox(1); }
                    _ => {}
                }
            }
            // Bracketed paste：终端/IME 一次性提交的文本（部分 IME 组合确认、
            // 或鼠标粘贴）以 Event::Paste 到达。按输入态路由：
            // 评论模式 -> 评论输入区；ID/搜索聚焦 -> input 栏。全局模式忽略。
            Event::Paste(t) => {
                if app.lightbox.is_some() {
                    // 灯箱模式不接收文本
                } else if app.commenting {
                    app.comment_input.push_str(&t);
                } else if app.input_focused || app.searching {
                    app.input.push_str(&t);
                }
            }
            Event::Resize(cols, rows) => { app.on_resize(cols, rows); terminal.clear()?; }
            _ => {}
        }
    };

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
        // 网络依赖测试：fetch_article 现在由 bcapi 提供。
        let client = reqwest::blocking::Client::new();
        let post = bcapi::fetch_article(&client, "546774");
        // 无网络环境下跳过断言，只保证不 panic。
        if let Ok(p) = post {
            assert_eq!(p.id, "546774");
            assert!(p.content_text.contains("强烈支持官方的新编辑器"), "text={}", p.content_text);
        }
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

#[cfg(test)]
mod search_tests {
    use super::*;

    #[test]
    fn split_search_runs_case_insensitive() {
        let runs = split_search_runs("Hello World, hello again", "hello");
        // 两个匹配段 + 中间/尾部普通段
        let matches: Vec<_> = runs.iter().filter(|(_, m)| *m).collect();
        assert_eq!(matches.len(), 2, "runs={:?}", runs);
        assert_eq!(matches[0].0, "Hello");
        assert_eq!(matches[1].0, "hello");
    }

    #[test]
    fn split_search_runs_utf8_safe() {
        // 中文查询：匹配段与上下文都完整保留，不 panic、不切坏字符
        let runs = split_search_runs("前文搜索词后文", "搜索词");
        let joined: String = runs.iter().map(|(s, _)| s.as_str()).collect();
        assert_eq!(joined, "前文搜索词后文");
        let matches: Vec<_> = runs.iter().filter(|(_, m)| *m).collect();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].0, "搜索词");
    }

    #[test]
    fn split_search_runs_no_match_returns_whole() {
        let runs = split_search_runs("nothing here", "xyz");
        assert_eq!(runs.len(), 1);
        assert!(!runs[0].1);
        assert_eq!(runs[0].0, "nothing here");
    }

    #[test]
    fn split_search_runs_empty_query_returns_whole() {
        let runs = split_search_runs("any text", "");
        assert_eq!(runs.len(), 1);
        assert!(!runs[0].1);
    }
}
