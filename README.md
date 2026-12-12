# bcm-viewer-cli（cviewer）


## 终端截图

### 正文

![Kitty 终端中的正文与 Kitty 图片](screenshots/terminal-article.png)

### 评论 + 滚动

![Kitty 终端中的评论与独立滚动](screenshots/terminal-comments.png)

编程猫社区文章查看器的 **TUI 命令行版**，彻底绕开网页重定向：
数据直接来自官方 API（`api.codemao.cn`），**不加载任何会被重定向的 HTML 页面**。

## 特性

- **默认主页**：启动即载入示例帖子 `546774`，正文用 `html2text` 渲染，
  和官方 HTML 版看到的内容一致（段落、加粗、`[emotion]` 图片占位等）
- **html2text + Markdown**：用 `html2text` 把正文 HTML 转 Markdown，再用 `pulldown-cmark`
  渲染加粗、斜体、删除线、标题、列表、引用、代码、表格等终端样式；链接和裸 `http(s)://` URL
  转为 **OSC 8 可点击超链接**。文章标题通过 **OSC 0** 设置终端窗口/标签标题。
- **Kitty 图形协议（kittage）**：用 `kittage` crate 传输图片并创建 **Unicode 占位符**
  虚拟 placement（`a=T,U=1,c=...,r=...,f=100`），正文里的 `[emotion_...]`、
  `[center_image]` 等 html2text 占位被替换为 `U+10EEEE` + diacritics + 前景色
  编码的 image id —— 图片随文本移动，TUI 重绘不会冲掉。每张图输出完整 `cols×rows`
  `U+10EEEE` 网格；`cols/rows` 根据真实照片宽高、终端单元格像素比例和最大边界动态计算，
  不再硬编码照片尺寸；GIF/JPEG/WebP/PNG 会先转码为 Kitty `f=100` 要求的 PNG。
  `[emotion_...]`、`[center_image]` 等 html2text 占位会变成真实 Kitty 图片。默认开启图片模式，`g` 切换
- **Kitty 键盘协议**：启动时发 `CSI > 1u` / `CSI > 4u`，退出时 `CSI < u`，
  支持无歧义修饰键/功能键（在 Kitty 中方向键、Ctrl 组合不会和文本冲突）
- **完整回复**：`m` 分页加载更多回复，左右分栏（正文 / 回复列表）；**正文与评论独立滚动**
- **评论 Markdown + 图片**：评论内容也用 `pulldown-cmark` 渲染；评论里的
  `[emotion_*]`, `[center_image]` 以及实际 `<img>` 资源会下载、转 PNG、发送 Kitty、
  输出 Unicode placeholders，支持点击、灯箱、滚动切换；重复 `[alt]` 与文章图片共享
  per-occurrence alias / image id；评论翻页 `m` 会继续追加评论图片。
- **免登录**：所有 API 公开可访问，无鉴权

## 运行

```sh
cd ~/bcm-viewer-cli
cargo build --release
kitty ./target/release/bcm-viewer-cli      # 在 Kitty 里运行（图形/键盘协议）
```

普通终端也能跑（自动降级：图片/扩展按键不可用，文本正常）。

## 快捷键




### 异步线程 + Base64 / Replay

- 文章读取 `app.load()`、评论 `load_replies()`、照片 `add_images()` 不再阻塞 TUI 主线程。
- 网络请求、Base64 解码、GIF/JPEG/WebP/PNG → PNG 转码、图片尺寸读取在 **`std::thread`** 后台执行。
- 后台通过 `std::sync::mpsc` 发送 `WorkerMessage::{Post, Replies, Images}`。
- 主线程 `drain_worker()` `try_recv()`；**Kitty escape 输出、Kitty image id 分配、`render()` 都留在主线程**，避免转义输出交错。
- `apply_post`, `apply_replies`, `apply_images`, `apply_replies` 等 append/cache 不清空已加载内容；
  `render` / `scroll` 可继续；评论 `replies_loading` 防止重复请求同一页。
- 原有文章 / 评论 / 照片 cache 保留；新增照片追加 id；灯箱 id 不冲突。

**Base64 image `src`**（`extract_images` + `read_image_bytes`）：

```html
<img alt="x" src="data:image/png;base64,iVBORw0KGgo...">
<img alt="x" src="data:image/gif;base64,R0lGOD...">
<img alt="x" src="base64,iVBORw0KGgo...">
```

- `data:image/...;base64,...`
- `data:image/...;base64,...` GIF / JPEG / WebP / PNG
- raw `base64,<payload>`
- `base64;...` / `base64:<payload>` 兼容形式
- Base64 URL-safe / no-pad 解码
- `image::load_from_memory` 自动识别图片类型，再转 Kitty `f=100` PNG

**Base64 JSON replay / reply**：

`fetch_post` / `fetch_replies` 读取 text，先尝试普通 JSON，失败后 `parse_json_or_base64`：

```text
base64(replay),<payload>
base64(reply),<payload>
base64,<payload>
base64:<payload>
base64(replay) <payload>? use comma form: base64(replay),<payload>
```

也支持 **整个响应体本身就是 Base64 编码的 JSON**。`base64(replay)` / `base64(reply)`
都会去掉前缀并解码 UTF-8 JSON。

### PTY 窗口大小 / 照片显示宽高动态重算

- 监听 Crossterm `Event::Resize(cols, rows)`。
- 重新读取 **PTY `window_size`**：
  - `columns`, `rows`
  - `ws_xpixel`, `ws_ypixel`（Windows 对应 width/height）
  - `cell_width = pixel_width / columns`
  - `cell_height = pixel_height / rows`
- 终端像素尺寸不可用时保留安全 fallback（`8×16` cell pixels）；
  照片实际 `image_width`,`image_height` 始终从 PNG / 原始图片读取。
- `image_display_cells(...)` 根据 **照片宽高、真实 cell pixels、可用边界、宽高比**
  重新计算 Kitty `c`,`r`（`cols`,`rows`）。
- `relayout_images()`：
  - 已缓存照片**不重新下载**；
  - 已转码 PNG **不重复转码**；
  - Kitty image id / 原图保留；
  - 只在 `cols/rows` 改变时重新 `transmit_virtual`；
  - 正文 + 评论 + emotion + center_image + 灯箱内照片都覆盖。
- `relayout_lightbox()`：灯箱打开时按新的可用终端 `cols/rows`、照片宽高
  重新居中并重新输出灯箱副本。
- `terminal.clear()` + Ratatui re-render 重建 `U+10EEEE` placeholder grid；
  `render()` 按新 `cols×rows` 输出完整 Kitty placeholder，并更新点击区域 / scroll max。

### 滚动到最后一个评论 + 渐进式加载

- `End` / `Ctrl+End`：**正文 + 评论同时滚动到底**，并跳到最后一个已加载评论。
- 如果 `replies.len() < reply_total`，即最后一个已加载评论还不是数据中的最后一个，
  自动调用 `load_replies()` 加载**下一页（一次一页）**，不会清空重载。
- 评论滚动到当前底部且还有剩余数据时，也会触发 `maybe_load_replies()`；
  再次 `End` / 继续滚动，加载后续部分，直到 `replies.len() == reply_total`。
- **已加载评论、文章、Kitty 图片数据均缓存保留**；不会重复清空 `replies`，
  也不会重新下载已加载评论；新增评论的图片追加到 Kitty image id 后。
- `m` 仍可手动加载下一页；`render()` 将 `comment_scroll` clamp 到新 `comment_max_scroll`。

### Ctrl + 热键

所有原有 `m`, `g`, `i`, `Enter`, `Tab`, `Shift+Tab`, `Esc`, `Ctrl+Q`
都可用对应 **Ctrl +** 版本；`Ctrl+C` 也可退出。
`Ctrl+R` / `Ctrl+L` 重新读取；`Ctrl+W` 关闭灯箱；
`Ctrl+Up`, `Ctrl+Down`, `Ctrl+PageUp`, `Ctrl+PageDown`, `Ctrl+Home`, `Ctrl+End`
滚动；灯箱内 `Ctrl+Left`, `Ctrl+Right`, `Ctrl+N`, `Ctrl+P`, `Ctrl+Space` 等切换照片。

额外滚动：

| 热键 | 功能 |
|---|---|
| `Ctrl + -` | 当前窗格向上滚动 1 行（也支持 `Ctrl + _`） |
| `Ctrl + +` | 当前窗格向下滚动 1 行（也支持 `Ctrl + =`） |
| `Ctrl+D` / `Ctrl+U` | 向下 / 向上 3 行；灯箱中切换照片 |
| `Ctrl+F` / `Ctrl+B` | 向下 / 向上 20 行；灯箱中切换照片 |
| `Ctrl+E` / `Ctrl+Y` | 向下 / 向上 3 行 |
| `Ctrl+N` / `Ctrl+P` | 向下 / 向上；灯箱中下一张 / 上一张 |


| 键 | 功能 |
|---|---|
| `Enter` | 读取输入框里的帖子 ID / 链接 |
| `↑` / `↓` | 滚动当前窗格（正文或评论），灯箱中则切换照片 |
| `Tab` / `Shift+Tab` | 在正文 / 评论两个窗格之间切换 |
| 鼠标滚轮 | 在正文窗格滚动正文；在评论窗格滚动评论；灯箱中切换照片 |
| `m` | 加载更多回复 |
| `g` | 切换 Kitty 图片模式 |
| 鼠标点击图片 | 打开**灯箱**：用 Kitty 高 z-index（`z=10`）在屏幕中央放大显示原图，带暗色遮罩 |
| 灯箱内点击 / `[ X Close ]` / `Esc` | 关闭灯箱（任意点击均可，另有明确关闭按钮） |
| 灯箱内滚轮 / `↑↓←→` / `j/k` / `n/p` / `Space` | 切换上一张/下一张图片，自动循环；原图不删除，只替换灯箱副本 |
| `Esc` / `Ctrl+Q` | 退出（灯箱打开时 Esc 先关灯箱） |

鼠标事件通过 Crossterm 的 `EnableMouseCapture` 捕获；TUI 逐行绘制正文时记录每个
`U+10EEEE` 占位符的屏幕坐标，点击时命中测试定位到 image id，用 kittage 以
`z_index=10` 的真实 placement 在遮罩之上放大显示原图（真实照片宽高 + 可用终端区域动态计算，保持宽高比）。

## API

```
GET https://api.codemao.cn/web/forums/posts/{id}/details
GET https://api.codemao.cn/web/forums/posts/{id}/replies?page={n}&limit=20&sort=-created_at
```

## 验证

```sh
cargo test -- --nocapture
```


## License

MIT — see [LICENSE](LICENSE).
