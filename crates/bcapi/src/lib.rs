//! bcapi — 编程猫 (codemao.cn) 社区 API 客户端。
//!
//! 封装帖子/回复获取、图片下载与 base64 传输解码、HTML 转文本、
//! ESC 序列防注入过滤。viewer 等前端只依赖本 crate 的数据类型与 fetch 函数。

use serde_json::Value;

pub const API_BASE: &str = "https://api.codemao.cn";

#[derive(Debug, Clone)]
pub struct Post {
    pub id: String,
    pub title: String,
    pub author: String,
    pub workshop: String,
    pub board: String,
    pub created: i64,
    pub views: i64,
    pub replies_count: i64,
    pub content_html: String,
    pub content_text: String,
    /// (alt, src) 列表
    pub images: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub struct Reply {
    pub author: String,
    pub likes: i64,
    pub created: i64,
    pub text: String,
    pub images: Vec<(String, String)>,
}

#[derive(Clone, Debug)]
pub struct FetchedImage {
    pub alt: String,
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, Default)]
pub struct FetchedReplies {
    pub items: Vec<Reply>,
    pub total: i64,
    pub incoming_images: Vec<(String, String)>,
}

/// 移除字符串中所有 ANSI/VT 转义序列（ESC 开头），防止终端注入。
pub fn strip_escape_sequences(s: &str) -> String {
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

fn attr(tag: &str, name: &str) -> Option<String> {
    let needle = format!("{}=", name);
    let p = tag.find(&needle)? + needle.len();
    let s = &tag[p..];
    let s = s.trim_start_matches(['"', '\'']);
    let end = s.find(|c| c == '"' || c == '\'' || c == ' ' || c == '>').unwrap_or(0);
    let val = &s[..end];
    if val.is_empty() { None } else { Some(val.to_string()) }
}

/// 提取 (alt, src)。alt 会作为图片占位符文本进终端/剪贴板，过滤 ESC 序列。
pub fn extract_images(html: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = html;
    while let Some(pos) = rest.find("<img") {
        let end = rest[pos..].find('>').map(|e| pos + e).unwrap_or(rest.len());
        let tag = &rest[pos..end];
        if let (Some(alt), Some(src)) = (attr(tag, "alt"), attr(tag, "src")) {
            if src.starts_with("http://") || src.starts_with("https://") || base64_data_image(&src).is_some() {
                out.push((strip_escape_sequences(&alt), src.to_string()));
            }
        }
        rest = &rest[end..];
    }
    out
}

/// HTML -> 纯文本（html2text + ESC 过滤 + 压缩空行 + base64 截断）。
pub fn html_to_text(html: &str) -> String {
    let mut t = html2text::from_read(html.as_bytes(), 200);
    t = strip_escape_sequences(&t);
    // 截断正文里的超长 base64 数据块，防止淹没终端（某些文章内嵌大量
    // data:...;base64, 或裸 base64 串）。图片本体已由 extract_images 单独
    // 提取走 Kitty 协议显示，这里的截断只影响文本占位。
    t = truncate_base64_blobs(&t);
    let lines: Vec<&str> = t.lines().map(|l| l.trim_end()).collect();
    let mut out: Vec<String> = Vec::new();
    let mut prev_blank = false;
    for l in lines {
        let blank = l.trim().is_empty();
        if blank && prev_blank { continue; }
        out.push(l.to_string());
        prev_blank = blank;
    }
    out.join("\n")
}

/// base64 数据块保留阈值：超过此长度的连续 base64 字符段被截断为
/// `[base64 数据已截断 N 字符]`。图片走 Kitty 协议显示，正文文本无需完整 base64。
const BASE64_KEEP: usize = 120;

/// 把文本里的超长连续 base64 字符段（[A-Za-z0-9+/=] 及 data URL 前缀）截断。
/// 只处理"看起来是 base64 数据"的长串，普通中英文/代码不受影响。
/// UTF-8 安全：单遍按 char 推进，多字节字符（中文等）原样保留。
fn truncate_base64_blobs(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;

    while !rest.is_empty() {
        // 1) data URL 前缀（data:<mime>;base64,）：保留前缀，截断 payload
        if let Some(prefix) = data_url_base64_prefix(rest) {
            out.push_str(prefix);
            let payload = &rest[prefix.len()..];
            let payload_end = payload.find(|c: char| !is_b64_char(c as u8)).unwrap_or(payload.len());
            let (kept, tail) = payload.split_at(payload_end);
            if kept.chars().count() > BASE64_KEEP {
                out.push_str(&format!("[base64 数据已截断 {} 字符]", kept.chars().count()));
            } else {
                out.push_str(kept);
            }
            rest = tail;
            continue;
        }

        // 2) 单遍扫描：把 rest 切成"base64 串"与"其他"交替的 token，逐个处理
        let mut run_end = 0usize; // 当前 token 起点
        let mut in_run = is_b64_char(rest.as_bytes()[0]);
        for (i, c) in rest.char_indices() {
            let cur = is_b64_char(c as u8);
            if cur != in_run {
                // token 边界：结算 [run_end, i)
                emit_token(&mut out, &rest[run_end..i], in_run);
                run_end = i;
                in_run = cur;
            }
        }
        // 结算最后一个 token
        emit_token(&mut out, &rest[run_end..], in_run);
        return out;
    }
    out
}

/// 结算一个 token：base64 串且超长 -> 截断占位；否则原样保留。
fn emit_token(out: &mut String, token: &str, is_b64: bool) {
    if is_b64 && token.chars().count() > BASE64_KEEP {
        out.push_str(&format!("[base64 数据已截断 {} 字符]", token.chars().count()));
    } else {
        out.push_str(token);
    }
}

/// 若 s 以 data URL 的 base64 前缀开头（如 "data:image/png;base64,"），
/// 返回该前缀（含逗号）；否则 None。
fn data_url_base64_prefix(s: &str) -> Option<&str> {
    let lower = s.to_ascii_lowercase();
    if !lower.starts_with("data:") { return None; }
    // 找逗号：data:<mime>;base64,<payload>
    let comma = lower.find(',')?;
    let meta = &lower[..comma];
    if !meta.contains(";base64") { return None; }
    Some(&s[..comma + 1])
}

/// 是否为 base64 字符集（含 padding 与 URL-safe 变体）。
fn is_b64_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'=' || b == b'-' || b == b'_'
}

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

/// 解析 base64 图片 data URL / 裸 base64，返回原始字节。
pub fn base64_data_image(url: &str) -> Option<Vec<u8>> {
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

/// 响应体可能是 JSON，也可能是 base64 编码的 JSON（base64,/base64(replay)/base64(reply)/base64:）。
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

/// 读图片字节：base64 data URL 直接解码，否则 HTTP 下载。
pub fn read_image_bytes(client: &reqwest::blocking::Client, url: &str) -> Result<Vec<u8>, String> {
    if let Some(bytes) = base64_data_image(url) { return Ok(bytes); }
    client.get(url).send().map_err(|e| e.to_string())?
        .bytes().map_err(|e| e.to_string()).map(|b| b.to_vec())
}

/// 图片字节 -> (PNG 字节, 宽, 高)。已是 PNG 则原样返回。
pub fn image_to_png_and_dimensions(bytes: &[u8]) -> Result<(Vec<u8>, u32, u32), String> {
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

pub fn image_to_png(bytes: &[u8]) -> Result<Vec<u8>, String> { Ok(image_to_png_and_dimensions(bytes)?.0) }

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

/// 并发下载 + 转 PNG。按源顺序 join，保持 per-alt alias / Kitty id 顺序。
pub fn fetch_and_convert_images(client: &reqwest::blocking::Client, images: &[(String, String)]) -> Vec<FetchedImage> {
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

/// 获取文章。
pub fn fetch_article(client: &reqwest::blocking::Client, id: &str) -> Result<Post, String> {
    let v = fetch_post(client, id)?;
    Ok(post_from_json(id, v))
}

fn reply_from_json(it: Value) -> Reply {
    let content = it["content"].as_str().unwrap_or("").to_string();
    let reply_images = extract_images(&content);
    let text = strip_escape_sequences(&html_to_text(&content));
    Reply {
        author: it["user"]["nickname"].as_str().unwrap_or("未知").to_string(),
        likes: it["n_likes"].as_i64().unwrap_or(0),
        created: it["created_at"].as_i64().unwrap_or(0),
        text,
        images: reply_images,
    }
}

/// 获取一页回复。
pub fn fetch_replies_data(client: &reqwest::blocking::Client, id: &str, page: u32) -> Result<FetchedReplies, String> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;

    #[test]
    fn truncate_base64_raw_text_blob() {
        // 真实淹没路径：正文文本里直接内嵌的超长 base64 串（非 <img src>，
        // html2text 会把 <img src> 转成 [alt] 占位符，src 不进文本）。
        let long = "A".repeat(500);
        let text = truncate_base64_blobs(&format!("前文 {} 后文", long));
        assert!(text.contains("[base64 数据已截断 500 字符]"), "truncated: {}", text);
        assert!(text.contains("前文"), "context kept: {}", text);
        assert!(text.contains("后文"), "context kept: {}", text);
        assert!(!text.contains(&long), "raw blob removed: {}", text);
    }

    #[test]
    fn truncate_base64_data_url_in_text() {
        // data URL 若出现在文本节点（而非 img src），前缀保留、payload 截断
        let long = "A".repeat(300);
        let text = truncate_base64_blobs(&format!("data:image/png;base64,{} end", long));
        assert!(text.starts_with("data:image/png;base64,"), "prefix kept: {}", text);
        assert!(text.contains("[base64 数据已截断 300 字符]"), "payload truncated: {}", text);
        assert!(text.ends_with(" end"), "tail kept: {}", text);
    }

    #[test]
    fn truncate_base64_short_stays_intact() {
        // 短 base64 串（<120）不截断，避免误伤普通文本
        let short = "QUJD";
        let text = truncate_base64_blobs(&format!("token {}", short));
        assert!(text.contains(short), "short kept: {}", text);
        assert!(!text.contains("截断"), "not truncated: {}", text);
    }

    #[test]
    fn truncate_base64_plain_text_unaffected() {
        // 普通中英文/代码不含超长 base64 串，原样保留
        let plain = "你好 world，function foo() { return 1; } 这是一段普通中文文本。";
        assert_eq!(truncate_base64_blobs(plain), plain);
    }

    #[test]
    fn strip_escape_removes_injected_seqs() {
        assert!(!strip_escape_sequences("安全\x1b[31m注入\x1b[0m继续").contains('\x1b'));
        assert_eq!(strip_escape_sequences("你好 world"), "你好 world");
    }

    #[test]
    fn extract_images_filters_esc_in_alt() {
        let html = "<p><img src='https://x/a.gif' alt='emo\x1b[31mject'></p>";
        let imgs = extract_images(html);
        assert_eq!(imgs.len(), 1);
        assert!(!imgs[0].0.contains('\x1b'));
    }

    #[test]
    fn base64_data_image_decodes() {
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(1, 1).write_to(&mut png, image::ImageFormat::Png).unwrap();
        let png = png.into_inner();
        let encoded = base64::engine::general_purpose::STANDARD.encode(&png);
        let url = format!("data:image/png;base64,{}", encoded);
        let bytes = base64_data_image(&url).unwrap();
        assert_eq!(bytes, png);
    }

    #[test]
    fn parse_json_or_base64_aliases() {
        let json = r#"{"items":[],"total":0}"#;
        let encoded = base64::engine::general_purpose::STANDARD.encode(json);
        assert_eq!(parse_json_or_base64(&format!("base64(replay),{}", encoded)).unwrap()["total"], 0);
        assert_eq!(parse_json_or_base64(&format!("base64(reply),{}", encoded)).unwrap()["total"], 0);
        assert_eq!(parse_json_or_base64(json).unwrap()["total"], 0);
    }
}
