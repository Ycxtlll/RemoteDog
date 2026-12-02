# 04 · 终端渲染器

> 前端只做三件事：算布局、贴图、收事件。这篇讲怎么把这三件做到不掉帧。

---

## 1. 组件结构

```
TerminalView                 容器：尺寸监听、焦点管理
 ├── TerminalCanvas          画布：收帧、绘制、ack
 ├── SelectionLayer          选区与拖拽手势（透明覆盖层，不需要单独的 canvas）
 ├── ImeOverlay              IME 组合态显示
 └── HiddenTextarea          接收键盘与输入法事件的 1×1 透明输入框
```

只有 `TerminalCanvas` 持有 canvas。其他都是 DOM 或无渲染。

---

## 2. 尺寸与单元格测量

### 2.1 测一次，缓存

```ts
function measureCell(font: string): { w: number; h: number } {
  const c = document.createElement('canvas')
  const ctx = c.getContext('2d')!
  ctx.font = font

  // 不能只测 'M'：CJK 字体里西文宽度经常不等于标称宽度
  const wm = ctx.measureText('M').width
  const wc = ctx.measureText('中').width / 2
  const w = Math.max(wm, wc)

  // 行高用字体度量，比 fontSize * 1.2 准
  const m = ctx.measureText('Mg')
  const h = m.fontBoundingBoxAscent + m.fontBoundingBoxDescent
    || parseFloat(font.match(/(\d+(?:\.\d+)?)px/)?.[1] ?? '14') * 1.4

  return { w: Math.ceil(w), h: Math.ceil(h) }
}
```

**`fontBoundingBoxAscent` 在部分 WebView 上是 undefined**（老版本 WebKit），要兜底。

### 2.2 列数行数

```ts
const cols = Math.floor(cssWidth / cellWidth)
const rows = Math.floor(cssHeight / cellHeight)
```

变化时调 `session_resize(id, cols, rows)`，**debounce 100ms**。拖拽窗口会每帧触发 `ResizeObserver`。

### 2.3 DPR

```ts
const dpr = window.devicePixelRatio || 1
canvas.width = cssWidth * dpr
canvas.height = cssHeight * dpr
canvas.style.width = `${cssWidth}px`
canvas.style.height = `${cssHeight}px`
ctx.setTransform(dpr, 0, 0, dpr, 0, 0)
```

**之后所有坐标都用 CSS 像素**，不要自己乘 dpr。字形缓存也要按 dpr 栅格化，否则会模糊。

---

## 3. 字形缓存

这是渲染性能的核心。每帧调 `fillText` 会让文字排版（shaping）成为瓶颈。

### 3.1 结构

```ts
type GlyphKey = `${number}|${number}|${number}|${number}` // ch|fg|bg|flags

class GlyphCache {
  private map = new Map<GlyphKey, HTMLCanvasElement>()
  private maxSize = 4000

  get(ch: number, fg: number, bg: number, flags: number, theme: Theme, cell: CellSize, dpr: number) {
    const key = `${ch}|${fg}|${bg}|${flags & APPEARANCE_MASK}` as GlyphKey
    let c = this.map.get(key)
    if (c) return c
    c = this.render(ch, fg, bg, flags, theme, cell, dpr)
    if (this.map.size >= this.maxSize) this.evict()
    this.map.set(key, c)
    return c
  }
}
```

**key 只包含影响外观的位**。`WIDE_CHAR` / `WIDE_SPACER` 不影响单个格子的外观，不进 key。

```ts
const APPEARANCE_MASK = BOLD | ITALIC | UNDERLINE | DOUBLE_UL | UNDERCURL
  | DOTTED_UL | DASHED_UL | STRIKEOUT | INVERSE | HIDDEN | DIM
```

### 3.2 栅格化

```ts
private render(ch, fg, bg, flags, theme, cell, dpr) {
  const c = document.createElement('canvas')
  c.width = cell.w * dpr
  c.height = cell.h * dpr
  const ctx = c.getContext('2d')!
  ctx.scale(dpr, dpr)

  const [realFg, realBg] = resolveColors(fg, bg, flags, theme) // 处理 INVERSE / DIM / 默认色
  if (realBg !== theme.defaultBg) {
    ctx.fillStyle = realBg
    ctx.fillRect(0, 0, cell.w, cell.h)
  }

  ctx.font = buildFont(flags, theme)      // bold / italic 拼进 font 字符串
  ctx.fillStyle = realFg
  ctx.textBaseline = 'top'
  ctx.fillText(String.fromCodePoint(ch), 0, 0)

  if (flags & (UNDERLINE | DOUBLE_UL | UNDERCURL | DOTTED_UL | DASHED_UL)) drawUnderline(ctx, flags, cell)
  if (flags & STRIKEOUT) drawStrikeout(ctx, cell)

  return c
}
```

**注意**：`cell.w` 是整数，宽字符的字形可能比格子宽，会溢出到右格。栅格化时给 canvas 宽度 +1px 缓冲，或者用 `ctx.save/clip` 裁掉。前者更简单，画完裁掉多余部分交给 drawImage 的源矩形。

### 3.3 预热

启动后空闲时预栅格化 ASCII 33–126 × (常规 + 粗体) = 188 个：

```ts
requestIdleCallback(() => {
  for (const ch of asciiPrintable) {
    cache.get(ch, 0x02000000, 0x02000001, 0, ...)
    cache.get(ch, 0x02000000, 0x02000001, BOLD, ...)
  }
})
```

能消掉首屏的卡顿。实测这一步能省 30–50ms 首帧。

### 3.4 淘汰

满了就清掉最久未用的。简单做法：`Map` 的插入顺序就是 LRU 的近似——`get` 命中时 `delete` 再 `set` 一下即可。

不要用「清空整个缓存」，那会导致下一帧全量重建。

---

## 4. 绘制循环

### 4.1 触发方式

**不要用 React state 驱动**。收到帧时写入一个可变引用，然后 `requestAnimationFrame` 合并绘制。

```ts
let pendingFrame: Frame | null = null
let rafScheduled = false

function onFrame(f: Frame) {
  pendingFrame = merge(pendingFrame, f)   // 合并多帧，只保留最新的脏行
  if (!rafScheduled) {
    rafScheduled = true
    requestAnimationFrame(draw)
  }
}

function draw() {
  rafScheduled = false
  const f = pendingFrame
  pendingFrame = null
  if (!f) return

  paint(f)
  ack(f.seq)          // ★ 画完才 ack
}
```

**`merge` 的作用**：如果一帧还没画又来了两帧，只保留最后一次的每个脏行，不要排队画三次。

### 4.2 绘制顺序

```ts
function paint(f: Frame) {
  // 1. 清背景（只在 Full 时整屏清，否则只清脏行）
  if (f.full) {
    ctx.fillStyle = theme.bg
    ctx.fillRect(0, 0, w, h)
  }

  // 2. 逐行贴格子
  for (const row of f.rows) {
    const y = row.row * cellH
    let runBg = -1, runStart = 0
    for (let i = 0; i < row.cells.length; i++) {
      const cell = row.cells[i]
      if (cell.flags & WIDE_SPACER) continue          // 宽字符右半，跳过

      // 背景合并：连续相同的非默认背景一次 fillRect
      const bg = resolveBg(cell.bg, cell.flags, theme)
      if (bg !== runBg) {
        if (runBg !== -1 && runBg !== theme.bg) {
          ctx.fillStyle = runBg
          ctx.fillRect(runStart * cellW, y, (i - runStart) * cellW, cellH)
        }
        runBg = bg
        runStart = i
      }

      const glyph = cache.get(cell.ch, cell.fg, cell.bg, cell.flags, theme, cellSize, dpr)
      ctx.drawImage(glyph, (row.left + i) * cellW, y, cellW, cellH)
    }
  }

  // 3. 关键词高亮
  for (const span of f.highlights) {
    ctx.fillStyle = span.color
    ctx.globalAlpha = 0.25
    ctx.fillRect(span.left * cellW, span.row * cellH, (span.right - span.left + 1) * cellW, cellH)
    ctx.globalAlpha = 1
  }

  // 4. 搜索高亮
  for (const m of searchMatches) drawSearchBox(m)

  // 5. 选区
  if (selection) drawSelection(selection)

  // 6. 光标
  if (f.cursor?.visible) drawCursor(f.cursor)
}
```

**顺序不能乱**：背景 → 字形 → 高亮 → 选区 → 光标。光标必须在最上面，高亮必须在字形下面（否则盖住文字）。

实际上高亮应该在字形**下面**（先画背景色块再贴字），否则半透明色块会让文字发灰。调整：把高亮放在第 2 步之前，或者在同一循环里先画格子背景再画高亮再画字。

正确顺序：格子背景 → 高亮叠色 → 字形 → 选区 → 光标。

### 4.3 ack 时机

**必须在 `drawImage` 全部执行完之后**。不要在 `Promise` 或 `setTimeout` 里 ack——那时浏览器可能还没真正合成这一帧。

```ts
function draw() {
  paint(pendingFrame)
  // paint 里全是同步的 canvas 调用，返回时绘制指令已入队
  ack(pendingFrame.seq)
}
```

严格说 `drawImage` 只是入队，真正光栅化是异步的。但 `canvas` 的绘制指令队列有上限，连续入队超过一定量会阻塞。实践中「paint 返回后 ack」是够用的，因为如果前端真的卡了，指令队列会堆积，导致下次 paint 变慢，最终被 1 秒超时兜住。

---

## 5. CJK 与宽字符

### 5.1 对齐

**永远按格子坐标定位**：`x = col * cellW`。不要累加字符宽度。

```ts
// 错：几行之后必然漂移
let x = 0
for (const ch of text) { draw(ch, x); x += width(ch) }

// 对
for (let i = 0; i < cells.length; i++) { draw(cells[i], i * cellW) }
```

### 5.2 宽字符

Rust 侧已经标了 `WIDE_CHAR`（左半）和 `WIDE_SPACER`（右半）。渲染时：

- `WIDE_SPACER` → 跳过，什么都不画
- `WIDE_CHAR` → 画在 `col * cellW`，宽度按 `2 * cellW`（字形本身会溢出到右格，没关系）

如果字体渲染出来的 CJK 字符宽度不是正好 2 格，会有一两个像素的缝。可以用 `ctx.translate` 微调，或者接受它——原生终端也有这个问题。

### 5.3 emoji

emoji 通常是 2 格宽。`flags` 里同样是 `WIDE_CHAR`。但有两点不同：

- 彩色 emoji 不受 `fillStyle` 影响，画出来就是彩色
- 某些 emoji 是 ZWJ 组合（👨‍👩‍👧），需要一次性画整个序列，不能按码点拆

**一期简化**：只处理单码点 emoji，ZWJ 序列会显示成多个独立 emoji。这是已知限制，写进 README。

---

## 6. 光标

### 6.1 四种形状

| 样式 | 画法 |
|---|---|
| Block | 填一个格子，用反色文字（或者用 `globalCompositeOperation = 'difference'`） |
| Beam | 1–2px 竖线在格子左边 |
| Underline | 1–2px 横线在格子底部 |
| HollowBlock | 描边一个格子 |

Block 光标的文字反色最好用 `difference` 混合模式，比重新栅格化字形快：

```ts
ctx.globalCompositeOperation = 'difference'
ctx.fillStyle = '#fff'
ctx.fillRect(x, y, cellW, cellH)
ctx.globalCompositeOperation = 'source-over'
```

### 6.2 闪烁

```ts
let cursorVisible = true
setInterval(() => {
  if (!focused) return
  cursorVisible = !cursorVisible
  redrawCellAtCursor()   // 只重画光标所在那一格，不要整屏
}, 530)   // 530ms 是常见终端的默认值
```

**不要为闪烁重画整屏**。只重画光标位置的格子 + 光标本身。

打字时重置计时器，让光标保持可见（否则打字时一直在闪，很干扰）。

---

## 7. 选区

`alacritty_terminal` 的选区有 `Simple` / `Semantic` / `Lines` 三种。前端只负责把鼠标坐标转成 `(line, col)` 发给 Rust。

```ts
canvas.onmousedown = (e) => {
  const col = Math.floor(e.offsetX / cellW)
  const row = Math.floor(e.offsetY / cellH)
  const absLine = viewportTopLine + row     // 视口行 → 绝对行
  ipc.termSetSelection(id, 'start', absLine, col)
}

canvas.onmousemove = (e) => {
  if (!dragging) return
  ipc.termSetSelection(id, 'extend', absLine, col)
}
```

**双击选词、三击选行**：`click` 事件里判断 `e.detail`。

选区渲染：半透明覆盖，逐行画矩形（跨行要分成每行一段）。

---

## 8. 滚动

滚轮只改视口偏移，不改变终端内容。

```ts
canvas.onwheel = (e) => {
  e.preventDefault()
  const lines = Math.sign(e.deltaY) * (e.deltaMode === 1 ? 3 : 1)
  ipc.termScroll(id, -lines)   // 向上滚是减少偏移？
}
```

**方向要实测确认**：不同平台 `deltaY` 的正负约定不一样，滚反了很尴尬。

滚动会触发 Rust 发一个 Full 帧（整个视口都变了）。这是正常的，滚动本来就是全屏变化。

滚回底部：`term_scroll_to(id, 'Bottom')`。

---

## 9. IME（最容易出问题的一块）

### 9.1 结构

```html
<textarea class="hidden-input"
  style="position:absolute; width:1px; height:1px; opacity:0;
         border:none; outline:none; resize:none; padding:0;
         z-index:-1;" />
```

**必须真的可聚焦**，不能 `display:none` 或 `visibility:hidden`，否则收不到 IME 事件。

位置要跟随光标：

```ts
function syncImePosition(cursor: CursorState) {
  ta.style.left = `${cursor.col * cellW}px`
  ta.style.top = `${cursor.row * cellH}px`
}
```

### 9.2 事件流

```ts
let composing = false
let compositionText = ''

ta.addEventListener('compositionstart', () => {
  composing = true
  compositionText = ''
})

ta.addEventListener('compositionupdate', (e) => {
  compositionText = e.data
  drawComposition(cursor, compositionText)   // 在光标位置画组合态文字
})

ta.addEventListener('compositionend', (e) => {
  composing = false
  compositionText = ''
  if (e.data) ipc.sessionWrite(id, new TextEncoder().encode(e.data))
  clearComposition()
})

ta.addEventListener('keydown', (e) => {
  if (composing) return               // ★ 组合态期间不要处理普通按键
  const seq = keyToSequence(e, termMode)
  if (seq) { e.preventDefault(); ipc.sessionWrite(id, seq) }
})
```

**`composing` 期间必须屏蔽 `keydown`**，否则会重复输入（IME 已经把字符发出去了，keydown 又发一次）。

### 9.3 候选框定位

候选框由操作系统在 textarea 位置弹出。所以 textarea 必须跟着光标走，而且要处理：

- 分屏时每个终端的偏移量
- 页面滚动
- 窗口缩放
- 光标在最后一行时，候选框可能超出窗口底部 → 需要把 textarea 往上挪一点

这一块需要手动测。用微软拼音、搜狗、微信输入法各试一遍，动作要覆盖：输入中文、选词、上屏、删除、中英混输。

---

## 10. 键盘映射

`keydown` → 转义序列。这是个体力活，但必须做全。

```ts
function keyToSequence(e: KeyboardEvent, mode: TermMode): Uint8Array | null {
  const { key, ctrlKey, altKey, shiftKey } = e

  // 应用光标键模式：方向键要发 CSI O A 而不是 CSI A
  if (mode.applicationCursor && ARROWS.has(key)) {
    return enc(`\x1bO${{ ArrowUp: 'A', ArrowDown: 'B', ArrowRight: 'C', ArrowLeft: 'D' }[key]}`)
  }

  if (ctrlKey && key.length === 1) {
    const code = key.toUpperCase().charCodeAt(0)
    if (code >= 64 && code <= 95) return enc(String.fromCharCode(code - 64))
  }

  switch (key) {
    case 'Enter': return enc('\r')
    case 'Backspace': return enc('\x7f')
    case 'Tab': return enc('\t')
    case 'Escape': return enc('\x1b')
    case 'Delete': return enc('\x1b[3~')
    case 'Home': return enc(mode.applicationCursor ? '\x1bOH' : '\x1b[H')
    case 'End': return enc(mode.applicationCursor ? '\x1bOF' : '\x1b[F')
    // F1-F12、PageUp/Down、Insert...
  }

  if (e.key.length === 1 && !ctrlKey) return enc(e.key)
  return null
}
```

**`termMode` 从哪来**：帧里带（`applicationCursor`、`bracketedPaste`、鼠标上报模式）。前端要缓存最近一次的值。

### Bracketed paste

粘贴时如果 `mode.bracketedPaste` 为真，要在内容前后包 `\x1b[200~` / `\x1b[201~`。否则 `vim` 里粘贴多行会触发自动缩进。

---

## 11. 性能自检清单

改渲染代码前后对照这张表：

| 检查项 | 要求 |
|---|---|
| 绘制循环里有没有创建对象 | 不能有 `{}` / `[]` / 字符串拼接 |
| 有没有每帧 `measureText` | 不能有，尺寸只在 resize 时测 |
| 有没有每帧 `ctx.font = ...` | 尽量少，同一行内字体不变时不要重复设 |
| 有没有每帧 `save()` / `restore()` | 少用，有开销 |
| `globalAlpha` 有没有复位 | 必须复位，否则后续绘制全变透明 |
| 字形缓存命中率 | 正常滚动应 > 95% |
| 单帧绘制时间 | < 8ms（200×60） |

**测量方法**：

```ts
const t0 = performance.now()
paint(frame)
const dt = performance.now() - t0
if (dt > 8) console.warn(`slow paint: ${dt.toFixed(1)}ms, rows=${frame.rows.length}`)
```

上线后保留这个探针，但只在超过阈值时打日志。

---

## 12. 什么时候换 WebGL

**触发条件（满足任一）**：

- 单帧绘制时间持续 > 8ms
- 60fps 下可感知丢帧（滚动时明显顿挫）
- CPU 占用高但字形缓存命中率 > 95%（说明瓶颈在 `drawImage` 次数）

**不满足就别换**。Foot 全靠 CPU 渲染能跑赢 GPU 终端，说明 canvas 2D 不是瓶颈时换 WebGL 纯属浪费时间。

### 换的时候怎么做

保持 `GridPainter` 接口不变：

```ts
interface GridPainter {
  resize(cols: number, rows: number): void
  drawRows(rows: RowUpdate[], full: boolean): void
  drawCursor(c: CursorState): void
  dispose(): void
}
```

写一个 `WebglGridPainter` 实现同样的接口。字形图集从 CPU canvas 搬到 GPU 纹理，每个格子是一个 instanced quad。

**这一层抽象要在刚开始就留好**，不要等需要了再重构。
