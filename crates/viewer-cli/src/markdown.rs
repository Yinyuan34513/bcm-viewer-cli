//! Markdown → terminal rendering helpers.
//!
//! Converts CommonMark/GFM-ish Markdown into styled lines. Hyperlinks are kept
//! as `link: Some(url)` on spans; the caller emits OSC 8 escape sequences.

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MdSpan {
    pub text: String,
    pub style: Style,
    pub link: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MdLine {
    pub spans: Vec<MdSpan>,
}

impl MdLine {
    #[cfg(test)]
    pub fn to_plain_string(&self) -> String {
        self.spans.iter().map(|s| s.text.as_str()).collect()
    }

    fn has_content(&self) -> bool {
        self.spans.iter().any(|s| !s.text.is_empty())
    }
}

#[derive(Clone)]
struct ListFrame {
    ordered: bool,
    next: u64,
}

pub fn render_markdown(markdown: &str, protected_image_tokens: &[String]) -> Vec<MdLine> {
    let (source, restorations) = protect_tokens(markdown, protected_image_tokens);
    let mut renderer = Renderer::new();
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);
    options.insert(Options::ENABLE_FOOTNOTES);
    options.insert(Options::ENABLE_GFM);

    for event in Parser::new_ext(&source, options) {
        renderer.event(event);
    }
    let mut lines = renderer.finish();

    // Restore protected Kitty image tokens such as `[emotion_编程猫_厉害了]`.
    for line in &mut lines {
        for span in &mut line.spans {
            for (sentinel, original) in &restorations {
                if span.text.contains(sentinel) {
                    span.text = span.text.replace(sentinel, original);
                }
            }
        }
    }
    lines
}

fn protect_tokens(markdown: &str, keys: &[String]) -> (String, Vec<(String, String)>) {
    let mut protected = markdown.to_string();
    let mut restorations = Vec::new();
    let mut keys: Vec<&String> = keys.iter().collect();
    keys.sort_by_key(|k| std::cmp::Reverse(k.len()));

    for (idx, key) in keys.into_iter().enumerate() {
        if key.is_empty() || key.contains('[') || key.contains(']') { continue; }
        let original = format!("[{}]", key);
        let sentinel = format!("\u{E000}bcmkitty{}z\u{E000}", idx);
        let replaced = replace_literal_outside_images(&protected, &original, &sentinel);
        if replaced != protected {
            restorations.push((sentinel, original));
            protected = replaced;
        }
    }
    (protected, restorations)
}

fn replace_literal_outside_images(source: &str, token: &str, replacement: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut rest = source;
    let mut offset = 0usize;
    while let Some(pos) = rest.find(token) {
        let absolute = offset + pos;
        let before = &source[..absolute];
        out.push_str(&rest[..pos]);
        if before.ends_with('!') {
            out.push_str(token);
        } else {
            out.push_str(replacement);
        }
        rest = &rest[pos + token.len()..];
        offset = absolute + token.len();
    }
    out.push_str(rest);
    out
}

#[derive(Default)]
struct Renderer {
    lines: Vec<MdLine>,
    current: Vec<MdSpan>,
    style: Style,
    style_stack: Vec<Style>,
    link: Option<String>,
    link_stack: Vec<Option<String>>,
    list_stack: Vec<ListFrame>,
    quote_depth: usize,
    in_code_block: bool,
    code_buffer: String,
    in_image: bool,
    image_alt: String,
    in_table_head: bool,
}

impl Renderer {
    fn new() -> Self { Self::default() }

    fn event<'a>(&mut self, event: Event<'a>) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(text) => {
                if self.in_code_block { self.code_buffer.push_str(&text); }
                else if self.in_image { self.image_alt.push_str(&text); }
                else { self.push_text(&text); }
            }
            Event::Code(text) => {
                if self.in_image { self.image_alt.push_str(&text); return; }
                let style = self.style.fg(Color::Yellow).bg(Color::DarkGray);
                self.push_span(&text, style, self.link.clone());
            }
            Event::InlineMath(text) | Event::DisplayMath(text) => self.push_text(&text),
            Event::Html(text) => self.push_multiline(&text),
            Event::InlineHtml(text) => self.push_text(&text),
            Event::FootnoteReference(label) => self.push_text(&format!("[^{}]", label)),
            Event::SoftBreak | Event::HardBreak => self.flush_line(),
            Event::Rule => {
                self.flush_line();
                self.push_span("────────────────────────────────", self.style.fg(Color::DarkGray), None);
                self.flush_line();
            }
            Event::TaskListMarker(checked) => {
                let marker = if checked { "[x] " } else { "[ ] " };
                self.push_span(marker, self.style.fg(Color::Cyan), None);
            }
        }
    }

    fn start<'a>(&mut self, tag: Tag<'a>) {
        match tag {
            Tag::Paragraph => {}
            Tag::Heading { .. } => {
                self.flush_line();
                self.push_style();
                self.style = self.style.fg(Color::Yellow).add_modifier(Modifier::BOLD);
            }
            Tag::BlockQuote(_) => { self.flush_line(); self.quote_depth += 1; }
            Tag::CodeBlock(_) => {
                self.flush_line();
                self.in_code_block = true;
                self.code_buffer.clear();
            }
            Tag::HtmlBlock => self.flush_line(),
            Tag::List(start) => {
                self.flush_line();
                self.list_stack.push(ListFrame { ordered: start.is_some(), next: start.unwrap_or(1) });
            }
            Tag::Item => {
                self.flush_line();
                self.emit_quote_prefix();
                let marker = if let Some(frame) = self.list_stack.last_mut() {
                    if frame.ordered {
                        let n = frame.next;
                        frame.next += 1;
                        format!("{}. ", n)
                    } else { "• ".to_string() }
                } else { "• ".to_string() };
                self.append_span(&marker, self.style.fg(Color::Cyan), None);
            }
            Tag::FootnoteDefinition(label) => {
                self.flush_line();
                self.push_span(&format!("[^{}] ", label), self.style.fg(Color::Cyan), None);
            }
            Tag::DefinitionList | Tag::DefinitionListTitle | Tag::DefinitionListDefinition => self.flush_line(),
            Tag::Table(_) => self.flush_line(),
            Tag::TableHead => {
                self.in_table_head = true;
                self.push_style();
                self.style = self.style.add_modifier(Modifier::BOLD);
            }
            Tag::TableRow => self.flush_line(),
            Tag::TableCell => {
                if self.current_has_content() { self.append_span(" │ ", Style::default(), None); }
            }
            Tag::Emphasis => { self.push_style(); self.style = self.style.add_modifier(Modifier::ITALIC); }
            Tag::Strong => { self.push_style(); self.style = self.style.add_modifier(Modifier::BOLD); }
            Tag::Strikethrough => { self.push_style(); self.style = self.style.add_modifier(Modifier::CROSSED_OUT); }
            Tag::Superscript | Tag::Subscript => self.push_style(),
            Tag::Link { dest_url, .. } => self.start_link(dest_url.to_string()),
            Tag::Image { .. } => { self.in_image = true; self.image_alt.clear(); }
            Tag::MetadataBlock(_) => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => self.flush_line(),
            TagEnd::Heading(_) => { self.flush_line(); self.pop_style(); }
            TagEnd::BlockQuote(_) => { self.flush_line(); self.quote_depth = self.quote_depth.saturating_sub(1); }
            TagEnd::CodeBlock => { self.flush_line(); self.render_code_block(); self.in_code_block = false; }
            TagEnd::HtmlBlock => self.flush_line(),
            TagEnd::List(_) => { self.flush_line(); self.list_stack.pop(); }
            TagEnd::Item => self.flush_line(),
            TagEnd::FootnoteDefinition => self.flush_line(),
            TagEnd::DefinitionList | TagEnd::DefinitionListTitle | TagEnd::DefinitionListDefinition => self.flush_line(),
            TagEnd::Table => self.flush_line(),
            TagEnd::TableHead => { self.flush_line(); self.pop_style(); self.in_table_head = false; }
            TagEnd::TableRow => self.flush_line(),
            TagEnd::TableCell => {}
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough | TagEnd::Superscript | TagEnd::Subscript => self.pop_style(),
            TagEnd::Link => self.end_link(),
            TagEnd::Image => {
                let alt = if self.image_alt.is_empty() { "image".to_string() } else { self.image_alt.clone() };
                self.push_span(&format!("[{}]", alt), self.style, self.link.clone());
                self.in_image = false;
                self.image_alt.clear();
            }
            TagEnd::MetadataBlock(_) => {}
        }
    }

    fn render_code_block(&mut self) {
        let code_style = Style::default().fg(Color::Yellow).bg(Color::DarkGray);
        let raw = self.code_buffer.clone();
        let mut content = raw.as_str();
        if let Some(stripped) = content.strip_suffix('\n') { content = stripped; }
        if let Some(stripped) = content.strip_suffix('\r') { content = stripped; }
        if content.is_empty() {
            self.flush_line_force();
        } else {
            for line in content.split('\n') {
                let line = line.strip_suffix('\r').unwrap_or(line);
                self.append_span(line, code_style, None);
                self.flush_line_force();
            }
        }
        self.code_buffer.clear();
    }

    fn start_link(&mut self, url: String) {
        self.push_style();
        self.link_stack.push(self.link.clone());
        self.link = Some(url);
        self.style = self.style.fg(Color::Blue).add_modifier(Modifier::UNDERLINED);
    }

    fn end_link(&mut self) {
        self.pop_style();
        self.link = self.link_stack.pop().flatten();
    }

    fn push_style(&mut self) { self.style_stack.push(self.style); }
    fn pop_style(&mut self) { if let Some(style) = self.style_stack.pop() { self.style = style; } }

    fn push_text(&mut self, text: &str) {
        if text.is_empty() { return; }
        if text.contains('\n') { self.push_multiline(text); return; }
        if self.link.is_some() {
            self.push_span(text, self.style, self.link.clone());
            return;
        }
        push_plain_text_with_urls(self, text);
    }

    fn push_multiline(&mut self, text: &str) {
        let mut first = true;
        for part in text.split('\n') {
            if !first { self.flush_line(); }
            let part = part.strip_suffix('\r').unwrap_or(part);
            if !part.is_empty() { self.push_text(part); }
            first = false;
        }
        if text.ends_with('\n') { self.flush_line(); }
    }

    fn push_span(&mut self, text: &str, style: Style, link: Option<String>) {
        if text.is_empty() { return; }
        self.emit_quote_prefix();
        self.append_span(text, style, link);
    }

    fn append_span(&mut self, text: &str, style: Style, link: Option<String>) {
        if text.is_empty() { return; }
        if let Some(last) = self.current.last_mut() {
            if last.style == style && last.link == link {
                last.text.push_str(text);
                return;
            }
        }
        self.current.push(MdSpan { text: text.to_string(), style, link });
    }

    fn emit_quote_prefix(&mut self) {
        if self.current_has_content() || self.quote_depth == 0 { return; }
        let prefix = "│ ".repeat(self.quote_depth);
        self.append_span(&prefix, self.style.fg(Color::DarkGray), None);
    }

    fn current_has_content(&self) -> bool { !self.current.is_empty() && self.current.iter().any(|s| !s.text.is_empty()) }

    fn flush_line(&mut self) {
        if !self.current_has_content() { self.current.clear(); return; }
        self.lines.push(MdLine { spans: std::mem::take(&mut self.current) });
    }

    fn flush_line_force(&mut self) { self.lines.push(MdLine { spans: std::mem::take(&mut self.current) }); }

    fn finish(mut self) -> Vec<MdLine> {
        self.flush_line();
        // Trim leading/trailing empty lines; don't collapse inside code blocks.
        while self.lines.first().map(|l| !l.has_content()).unwrap_or(false) { self.lines.remove(0); }
        while self.lines.last().map(|l| !l.has_content()).unwrap_or(false) { self.lines.pop(); }
        self.lines
    }
}

fn push_plain_text_with_urls(r: &mut Renderer, text: &str) {
    let mut finder = linkify::LinkFinder::new();
    finder.url_must_have_scheme(false);
    finder.kinds(&[linkify::LinkKind::Url]);

    for span in finder.spans(text) {
        if span.kind() != Some(&linkify::LinkKind::Url) { continue; }
        let start = span.start();
        let end = span.end();
        let url_text = span.as_str();
        if start > 0 { r.push_span(&text[..start], r.style, None); }

        let href = if url_text.contains("://") || url_text.starts_with("mailto:") || url_text.starts_with("ftp:") {
            url_text.to_string()
        } else if let Some(rest) = url_text.strip_prefix("www.") {
            let _ = rest;
            format!("http://{}", url_text)
        } else {
            format!("http://{}", url_text)
        };
        let link_style = r.style.fg(Color::Blue).add_modifier(Modifier::UNDERLINED);
        r.push_span(url_text, link_style, Some(href));
        // Continue rendering remaining text in following spans; track offset recursively for simplicity.
        let rest = &text[end..];
        if !rest.is_empty() { render_remaining_plain_text(r, rest); }
        return;
    }
    if !text.is_empty() { r.push_span(text, r.style, None); }
}

fn render_remaining_plain_text(r: &mut Renderer, text: &str) { push_plain_text_with_urls(r, text); }

pub fn sanitize_osc8_url(url: &str) -> String {
    url.chars().filter(|c| !c.is_control()).collect::<String>().trim().to_string()
}

pub fn sanitize_osc0_title(title: &str) -> String {
    title.chars().map(|c| if c.is_control() { ' ' } else { c }).collect::<String>().trim().to_string()
}

#[cfg(test)]
pub fn osc0_title_sequence(title: &str) -> String { format!("\x1b]0;{}\x07", sanitize_osc0_title(title)) }

pub fn osc8_open(url: &str) -> String { format!("\x1b]8;;{}\x07", sanitize_osc8_url(url)) }
pub fn osc8_close() -> String { "\x1b]8;;\x07".to_string() }

#[cfg(test)]
mod tests {
    use super::*;

    fn flatten(lines: &[MdLine]) -> String { lines.iter().map(|l| l.to_plain_string()).collect::<Vec<_>>().join("\n") }

    #[test]
    fn markdown_styles_and_links() {
        let md = "# Heading\n\n**bold** _italic_ `code` ~~gone~~\n\n- a\n- b\n\n[Codemao](https://shequ.codemao.cn/community/546774)";
        let lines = render_markdown(md, &[]);
        let all = flatten(&lines);
        assert!(all.contains("Heading"), "{}", all);
        assert!(all.contains("bold"));
        assert!(all.contains("italic"));
        assert!(all.contains("code"));
        assert!(all.contains("gone"));
        assert!(all.contains("• a"), "{}", all);
        assert!(all.contains("• b"));
        assert!(!all.is_empty());

        let heading = lines.iter().find(|l| l.to_plain_string().contains("Heading")).unwrap();
        assert!(heading.spans.iter().any(|s| s.style.add_modifier.contains(Modifier::BOLD)));
        let inline_line = lines.iter().find(|l| l.to_plain_string().contains("bold")).unwrap();
        assert!(inline_line.spans.iter().any(|s| s.text.contains("bold") && s.style.add_modifier.contains(Modifier::BOLD)));
        assert!(inline_line.spans.iter().any(|s| s.text.contains("italic") && s.style.add_modifier.contains(Modifier::ITALIC)));
        assert!(inline_line.spans.iter().any(|s| s.text.contains("code") && s.style.bg == Some(Color::DarkGray)));
        assert!(inline_line.spans.iter().any(|s| s.text.contains("gone") && s.style.add_modifier.contains(Modifier::CROSSED_OUT)));
        let link = lines.iter().flat_map(|l| l.spans.iter()).find(|s| s.text.contains("Codemao")).unwrap();
        assert_eq!(link.link.as_deref(), Some("https://shequ.codemao.cn/community/546774"));
    }

    #[test]
    fn bare_urls_become_links() {
        let lines = render_markdown("see https://example.com/a?x=1&y=2.", &[]);
        let link = lines.iter().flat_map(|l| l.spans.iter()).find(|s| s.link.is_some()).unwrap();
        assert_eq!(link.text, "https://example.com/a?x=1&y=2");
        assert_eq!(link.link.as_deref(), Some("https://example.com/a?x=1&y=2"));
    }

    #[test]
    fn kitty_tokens_survive_markdown() {
        let keys = vec!["emotion_编程猫_厉害了".to_string(), "center_image".to_string()];
        let lines = render_markdown("**a**[emotion_编程猫_厉害了][center_image]x", &keys);
        let all = flatten(&lines);
        assert!(all.contains("[emotion_编程猫_厉害了]"), "{}", all);
        assert!(all.contains("[center_image]"), "{}", all);
    }

    #[test]
    fn osc8_and_osc0_sequences() {
        let url = "https://example.com/a";
        assert_eq!(osc8_open(url), "\x1b]8;;https://example.com/a\x07");
        assert_eq!(osc8_close(), "\x1b]8;;\x07");
        let title_seq = osc0_title_sequence("文章标题\n\x1b]0;x\x07");
        assert!(title_seq.starts_with("\x1b]0;"));
        assert!(title_seq.ends_with("\x07"));
        let inside = &title_seq["\x1b]0;".len()..title_seq.len() - 1];
        assert!(!inside.contains('\x1b'));
        assert!(!inside.contains('\x07'));
        let evil = sanitize_osc8_url("https://example.com/\x1b]8;;x\x07\n");
        assert!(!evil.contains('\x1b'));
        assert!(!evil.contains('\x07'));
        assert!(!evil.contains('\n'));
    }
}

#[cfg(test)]
mod linkify_tests {
    use super::*;
    #[test]
    fn scheme_less_web_urls_become_osc8_targets() {
        let lines = render_markdown("kn.codemao.cn and www.example.com/x.", &[]);
        let links: Vec<&MdSpan> = lines.iter().flat_map(|l| l.spans.iter()).filter(|s| s.link.is_some()).collect();
        assert!(links.iter().any(|s| s.text == "kn.codemao.cn" && s.link.as_deref() == Some("http://kn.codemao.cn")), "{:?}", links);
        assert!(links.iter().any(|s| s.text == "www.example.com/x" && s.link.as_deref() == Some("http://www.example.com/x")), "{:?}", links);
    }
}
