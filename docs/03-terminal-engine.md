# 03 · 终端引擎

> `term/` 是纯计算层，零 IO。所有 VT 状态都在这里，前端只是它的显示器。

---

## 1. 职责边界

**拥有**：网格（主屏 + 备屏）、滚动缓冲、光标、选区、终端模式（应用光标键、bracketed paste、鼠标上报）、字符集状态、搜索索引。

**不拥有**：socket、文件、时间、任何 async。`term/` 里不出现 `tokio`、`std::fs`。

**对外接口只有一个门**：`TermEngine`。`alacritty_terminal` 的类型不出现在它的 `pub` 签名里。

---

## 2. 初始化

```rust
pub struct TermEngine {
    term: Term<EventProxy>,
    decoder: Decoder,          // 编码转换状态
    damage_buf: Vec<LineDamageBounds>,
    highlight: HighlightSet,
    cols: u16,
    rows: u16,
}

impl TermEngine {
    pub fn new(cols: u16, rows: u16, scrollback: usize, encoding: &'static Encoding) -> Self {
        let config = Config {
            scrolling_history: scrollback,
            ..Config::default()
        };
        let size = TermSize::new(cols as usize, rows as usize);
        let term = Term::new(config, &size, EventProxy::default());
        ...
    }
}
```

**初始化参数**：

| 参数 | 默认 | 说明 |
|---|---|---|
| `scrollback` | 10_000 行 | 用户可配。1 万行 ≈ 8–15 MB |
| `encoding` | UTF-8 | 连老服务器时可切 GBK/BIG5 |
| `term_name` | `xterm-256color` | 通过 `TERM` 环境变量传给远端 |

**`scrollback = 0` 是合法的**，表示不要历史。某些用户为了省内存会这么设。

---

## 3. EventListener：必须实现的三件事

`Term` 需要一个 `EventListener`。这是个陷阱区——漏了会导致程序行为异常，但不会编译报错。

```rust
#[derive(Clone)]
pub struct EventProxy {
    tx: mpsc::UnboundedSender<TermEvent>,
}

impl EventListener for EventProxy {
    fn send_event(&self, event: Event) {
        match event {
            // ★ 最关键：终端在应答程序的查询，必须写回 PTY
            Event::PtyWrite(s) => { let _ = self.tx.send(TermEvent::PtyWrite(s.into_bytes())); }

            Event::Title(t) => { let _ = self.tx.send(TermEvent::Title(t)); }
            Event::ResetTitle => { let _ = self.tx.send(TermEvent::Title(String::new())); }

            Event::Bell => { let _ = self.tx.send(TermEvent::Bell); }

            // 子进程退出（本地终端）
            Event::ChildExit(status) => { let _ = self.tx.send(TermEvent::Exit(status)); }

            Event::ColorRequest(index, format) => {
                let rgb = self.theme.color(index);
                let _ = self.tx.send(TermEvent::PtyWrite(format(rgb).into_bytes()));
            }

            Event::TextAreaSizeRequest(format) => {
                let s = format(SizeInfo { cols: self.cols, rows: self.rows, .. });
                let _ = self.tx.send(TermEvent::PtyWrite(s.into_bytes()));
            }

            _ => {}
        }
    }
}
```

### 3.1 为什么 `PtyWrite` 不能漏

TUI 程序（`vim`、`htop`、`fzf`，以及用 Ink / ratatui 写的 CLI）会向终端发查询：

| 查询 | 终端应答 | 不回会怎样 |
|---|---|---|
| `DA`（设备属性） | `\x1b[?1;2c` | 程序等待超时，卡 1–2 秒或直接认为终端不支持 |
| `DSR`（光标位置） | `\x1b[{row};{col}R` | 无法定位光标，重绘错乱 |
| 颜色查询（`OSC 10/11`） | `rgb:...` | 主题自适应失效，输出黑白 |
| 窗口尺寸（`CSI 18 t`） | `\x1b[8;{rows};{cols}t` | 布局算错 |

**漏了 `PtyWrite` 的表现是「vim 卡住几秒才动」「htop 画面错位」。** 很多人以为是性能问题，其实是这里。

### 3.2 尺寸要能回答

`TextAreaSizeRequest` 需要引擎知道自己当前的 cols/rows，而且要在 resize 时更新。不要在闭包里捕获旧值。

---

## 4. 字节输入流水线

```
raw bytes
   ↓
[解码器]  非 UTF-8 时转码，保留跨包的残字节
   ↓
[Term::process]  逐字节状态机，同步执行
   ↓
[damage 累积]  记录哪些行变了
```

### 4.1 解码器必须是有状态的

TCP 会把一个多字节字符切成两个包。比如 GBK 的「中」是 `D6 D0`，可能第一包收到 `D6`，第二包才收到 `D0`。

```rust
pub struct Decoder {
    inner: &'static Encoding,   // UTF_8 / GBK / BIG5 / ...
    carry: Vec<u8>,             // 上一包没解完的字节
}

impl Decoder {
    pub fn decode(&mut self, input: &[u8], out: &mut String) {
        if self.inner == encoding_rs::UTF_8 {
            // UTF-8 走快速路径：合法的直接用，不合法才走慢路径
            ...
        } else {
            // 慢路径：encoding_rs 流式解码，自动保留不完整序列
            let (result, _, _) = self.inner.decode(input);
            out.push_str(&result);
        }
    }
}
```

`encoding_rs` 的 `decode` 方法是**一次性**的，会替换非法字节成 `�`。要处理跨包残字节，得用 `Decoder` 结构体手动管：

```rust
let mut dec = self.inner.new_decoder();
let (result, read, had_errors) = dec.decode_to_string(&input, &mut out, false);
// read < input.len() 说明尾部有没解完的，留到下一包
self.carry.extend_from_slice(&input[read..]);
```

**UTF-8 走快速路径**：`std::str::from_utf8` 成功就直接用，失败才进慢路径。UTF-8 是 99% 的情况，不能为了兼容 GBK 让所有人都走慢路径。

### 4.2 process 是同步的，不 await

```rust
pub fn feed(&mut self, bytes: &[u8]) {
    self.decoder.decode(bytes, &mut self.scratch);
    self.term.process(self.scratch.as_bytes());
    // damage 已经累积在 term 内部
}
```

不做 `async fn feed`。`Term::process` 很快（几十 MB/s），await 只会增加开销和状态复杂度。

调用方负责在 feed **之前**拿到令牌（流控），而不是在 feed 里面等。

---

## 5. damage 的收集与编码

### 5.1 读取

```rust
pub fn collect_damage(&mut self) -> Damage {
    match self.term.damage() {
        TermDamage::Full => Damage::Full,
        TermDamage::Partial(iter) => {
            self.damage_buf.clear();
            for bounds in iter {
                self.damage_buf.push(bounds);
            }
            Damage::Rows(&self.damage_buf)
        }
    }
}
```

**读完必须 `reset_damage()`**，否则下次还是同一份，前端会收到重复的脏行。

```rust
self.term.reset_damage();
```

### 5.2 Full 什么时候发生

- `resize`
- 清屏（`CSI 2J`）
- 切 alt-screen（`vim` 启动/退出）
- `reset_state`

Full 时直接发整屏，不要试图优化。这种情况每秒最多几次。

### 5.3 行号转换

`LineDamageBounds` 里的 `line` 是**绝对行号**（含 scrollback，负数表示历史区）。帧协议里的 `row` 是**视口相对行号**（0..rows）。

```rust
let display_offset = term.grid().display_offset();  // 视口相对最新行的偏移
let viewport_row = line.0 + display_offset as i32;
if viewport_row < 0 || viewport_row >= rows as i32 { continue; }  // 不在视口内，跳过
```

**这个转换错了会导致画面错行或丢行。** 单元测试要覆盖：滚到历史区时、滚动时、resize 时。

### 5.4 一行内的左右边界

`LineDamageBounds { left, right }` 给了列范围。`left..=right` 是要重画的格子。

注意 `right` 是包含的，而且可能超出当前宽度（resize 后的残留），要 clamp。

---

## 6. 关键词高亮

**这一项原本在 Netcatty 的前端做，输出多时是每帧跑一遍正则。搬到 Rust 后，只在行变化时算一次。**

### 6.1 数据结构

```rust
pub struct HighlightRule {
    pub id: String,
    pub pattern: String,          // 正则
    pub fg: Option<u32>,
    pub bg: Option<u32>,
    pub priority: u8,
}

pub struct HighlightSet {
    rules: Vec<CompiledRule>,     // 预编译的 regex
    // 绝对行号 → [(起始列, 结束列, 规则索引)]
    marks: HashMap<i32, Vec<Span>>,
}
```

### 6.2 计算时机

只对 **damage 涉及的行**重算：

```rust
pub fn refresh_highlight(&mut self, dirty_lines: &[i32]) {
    for &line in dirty_lines {
        self.highlight.marks.remove(&line);
        let text = self.line_text(line);        // 从 grid 取这一行的字符串
        for (idx, rule) in self.rules.iter().enumerate() {
            for m in rule.regex.find_iter(&text) {
                // 字节偏移 → 列偏移（要处理宽字符）
                let (start_col, end_col) = byte_range_to_cols(&text, m.start(), m.end());
                self.highlight.marks.entry(line).or_default()
                    .push(Span { start_col, end_col, rule: idx });
            }
        }
    }
}
```

**字节偏移转列偏移是坑**：中文占 3 字节但 2 列，emoji 占 4 字节可能 2 列。必须走宽度表。

### 6.3 输出

高亮区间随帧一起发，前端只管按坐标画半透明背景。

```rust
pub struct Frame {
    ...
    pub highlights: Vec<HighlightSpan>,  // { row, left, right, rule_color }
}
```

**只发视口内的**，区间的绝对行号在发帧时转成视口行号。

### 6.4 规则数量上限

最多 32 条规则。每条正则编译后占用内存，而且每行都要跑一遍。超过上限直接拒绝。

---

## 7. 搜索

### 7.1 全量搜

```rust
pub fn search(&self, query: &str, opts: SearchOpts) -> Vec<SearchMatch> {
    let mut results = Vec::new();
    let top = self.term.grid().topmost_line().0;
    let bottom = self.term.grid().bottommost_line().0;

    for line_no in top..=bottom {
        let text = self.line_text(line_no);
        let haystack = if opts.case_sensitive { text.clone() } else { text.to_lowercase() };
        let needle = if opts.case_sensitive { query.to_string() } else { query.to_lowercase() };

        let mut start = 0;
        while let Some(pos) = haystack[start..].find(&needle) {
            let abs_pos = start + pos;
            let (col_start, col_end) = byte_range_to_cols_absolute(&text, abs_pos, abs_pos + needle.len());
            results.push(SearchMatch { line: line_no, col_start, col_end });
            start = abs_pos + needle.len().max(1);
            if results.len() > MAX_RESULTS { return results; }
        }
    }
    results
}
```

**上限 10_000 条**。超过就截断并告诉前端"结果过多，请细化搜索词"。

### 7.2 性能

1 万行 × 200 列 = 200 万字符。朴素 `find` 扫一遍约 5–10ms，可接受。不要为了一期做索引。

如果实测超过 50ms，再加优化（比如按行缓存小写副本）。

### 7.3 搜索结果的高亮

搜索结果和关键词高亮是两套东西，不要混。搜索结果画黄色框，关键词高亮画背景色。

---

## 8. 选区

**不要自己实现选区逻辑**，用 `alacritty_terminal` 的：

```rust
term.selection = Some(Selection::new(SelectionType::Simple, start_point, side));
term.selection_to_string()   // 已经处理好宽字符和换行
```

`SelectionType`：`Simple`（字符）、`Semantic`（双击选词）、`Lines`（三击选行）。

**选区是"用户态"的，不属于 damage**。文档明确说了：选区变化不会产生 damage。所以选区改变时要手动发一帧（只带 selection 信息，不重画格子）。

---

## 9. 尺寸变化

```rust
pub fn resize(&mut self, cols: u16, rows: u16) {
    if cols == self.cols && rows == self.rows { return; }
    self.cols = cols;
    self.rows = rows;
    self.term.resize(TermSize::new(cols as usize, rows as usize));
    // resize 内部会标记 Full damage
}
```

**顺序很重要**：先更新引擎自己的 cols/rows，再 `term.resize`。因为 resize 过程中可能触发 `TextAreaSizeRequest`，需要拿到新尺寸。

**前端注意**：`ResizeObserver` 触发很密集（拖拽窗口时每帧都触发）。要 debounce 到 100ms，或者用 `requestAnimationFrame` 合并。

---

## 10. OSC 序列处理

`alacritty_terminal` 不处理所有 OSC。需要自己监听：

| OSC | 含义 | 怎么拿 |
|---|---|---|
| `OSC 7` | 当前工作目录 `file://host/path` | 需要劫持解析，或用 `Term::shell_integration` |
| `OSC 0/1/2` | 窗口标题 | 走 `Event::Title` |
| `OSC 4` | 改调色板 | `alacritty_terminal` 内部处理 |
| `OSC 52` | 剪贴板 | **需要自己实现**（安全：要询问用户） |

`OSC 7` 是 SFTP 跟随终端目录的基础。`alacritty_terminal` 0.26 有 shell integration 支持，但 API 可能需要启用特性。如果拿不到，退回到「用户点刷新时执行 `pwd`」。

`OSC 52` 是远端写剪贴板。**默认必须禁用**，因为这是从远端往本机注入数据的通道。要开启必须用户在设置里明确打开。

---

## 11. 会话恢复（一期简化）

完整恢复 `Term` 状态需要序列化整个 grid，成本高且 `alacritty_terminal` 不提供现成序列化。

**一期方案：只恢复布局，不恢复内容。**

- 保存：哪些会话开着、分屏结构、每个会话的连接参数
- 恢复：重建会话，重新连接，终端显示一条提示"已恢复连接"

理由：内容恢复的价值主要在"断线后看之前的输出"，而这需要保留 grid。二期的做法是保存最近的纯文本（不带颜色）作为只读历史。

不要在这上面花时间，先把核心跑通。

---

## 12. 已知坑清单

| 坑 | 表现 | 原因 |
|---|---|---|
| 漏 `PtyWrite` | `vim` 卡、`htop` 错位 | 终端查询没人应答 |
| 忘记 `reset_damage` | 前端重复收到同样的脏行，白白重画 | damage 是累积的 |
| 行号没做视口转换 | 画面错行、滚动后内容跳 | 绝对行号 ≠ 视口行号 |
| 解码器无状态 | GBK 中文变成乱码，尤其跨包时 | 多字节字符被 TCP 切断 |
| UTF-8 也走慢路径 | 吞吐掉一半 | 没做快速路径 |
| 宽字符当两格画 | 中文重叠、光标位置偏 | `WIDE_CHAR` / `WIDE_SPACER` 没处理 |
| resize 时顺序反了 | 尺寸回答错误 | 先改自身再 resize |
| 高亮用视口行号存 | 滚动后高亮位置错乱 | 应该用绝对行号存，发帧时转换 |
| 搜索没上限 | 搜 "e" 返回几十万条，前端卡死 | 没设 MAX_RESULTS |
| OSC 52 默认开着 | 远端能往你剪贴板写东西 | 安全默认值错了 |
