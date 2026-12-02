# RemoteDog 开发计划（第二版）

> 定位：**SSH / SFTP / 串口 / 本地终端一体工具，终端解析与渲染状态跑在 Rust。**
> 参考产品：Netcatty（Electron + xterm.js），只复刻交互，不复刻它的性能架构。
> 调研快照：Netcatty main 分支，2026-12-01。

---

## 文档地图

这份是**总览**：范围、取舍、路线图、工期。判断"做什么、为什么、多久"看这里。

动手写代码前，按顺序读另外两份：

| 文件 | 什么时候读 |
|---|---|
| **[`AGENTS.md`](./AGENTS.md)** | **每次动手前必读**。六条铁律、依赖方向、代码规范、性能预算、反模式清单 |
| [`docs/01-architecture.md`](./docs/01-architecture.md) | 新增模块、不确定东西该放哪层 |
| [`docs/02-ipc-contract.md`](./docs/02-ipc-contract.md) | 加接口、改帧协议 |
| [`docs/03-terminal-engine.md`](./docs/03-terminal-engine.md) | 动终端逻辑（damage / 编码 / 搜索 / 高亮） |
| [`docs/04-renderer.md`](./docs/04-renderer.md) | 动渲染（字形缓存 / CJK / 光标 / IME） |
| [`docs/05-ssh.md`](./docs/05-ssh.md) | 动 SSH（认证 / 跳板 / 代理 / 转发） |
| [`docs/06-sftp.md`](./docs/06-sftp.md) | 动 SFTP（传输队列 / 冲突 / 编辑器） |
| [`docs/07-serial-local-conn.md`](./docs/07-serial-local-conn.md) | 动串口 / 本地终端 / 连接管理 |
| [`docs/08-security.md`](./docs/08-security.md) | 碰凭据、用户输入、文件路径 |
| [`docs/09-testing-and-milestones.md`](./docs/09-testing-and-milestones.md) | 每个阶段开始和结束时 |

**下面这篇不再重复细节**，只讲判断和取舍。

---

## 0. 一句话

不是「把 Electron 换成 Tauri」，是**把终端模拟器从 JS 搬到 Rust**，让 WebView 退化成一块画布。
这一步决定了性能上限，也决定了后面所有模块的边界。

---

## 1. 范围

### 做

| 功能 | 程度 | 备注 |
|---|---|---|
| **终端** | 完整，且解析在 Rust | 核心。SSH / 本地 / 串口共用一套网格 |
| **SSH** | 密码、私钥、agent、keyboard-interactive、known_hosts、跳板链、代理 | 主力协议 |
| **SFTP** | 双窗格、上传下载队列、暂停恢复、内置编辑器、跟随终端目录 | 第二重头戏 |
| **串口** | 端口枚举、参数配置、收发、YMODEM | 你特别提到的 |
| **本地终端** | PowerShell / CMD / WSL | portable-pty |
| **连接管理** | 地址栏直连 + 最近历史 + 读 `~/.ssh/config` | 极简，不做主机库 |
| **分屏 / 标签** | 左右上下分屏、标签页、会话恢复 | 交互复刻 |
| **端口转发** | 本地转发（远程转发放二期） | 可延后 |

### 不做

| 砍掉 | 原因 |
|---|---|
| **Vault 主机库** | 你明确说没用。分组树、标签、三视图、拖拽排序、导入导出、云同步全部不做 |
| 主题 / 换肤 / logo / 品牌定制 | 你明确不需要。只做一套深色 + 一套浅色，跟随系统 |
| AI Agent | 你明确不要 |
| 插件平台 | Netcatty 自己标 unstable，且会拖垮核心进度 |
| RDP / VNC | 独立的另一套技术栈 |
| Mosh / EternalTerminal | 要打包外部二进制，收益低 |
| 内联图片（SIXEL / Kitty / iTerm） | 自研渲染器做这个成本极高，收益极低 |
| 字体连字（ligature） | 同上。而且它正是 Netcatty 打 3 个 xterm 补丁的原因，是性能坑 |

---

## 2. 架构原则：CPU 密集和安全敏感的全在 Rust

这条是项目的总纲，后面所有模块划分都从它推出来。

### 2.1 分界判据

判断一个功能放哪边，按顺序问三个问题：

1. **它碰不碰密钥、密码、指纹、凭据？**
   碰 → 必须在 Rust，而且**永不返回前端**。这是硬边界，没有例外。
2. **它单次的计算量，是不是明显大于一次 IPC 的序列化成本？**
   是 → Rust。典型：解析几 MB 字节、扫一万行网格、算 GB 级哈希。
   否 → TypeScript。典型：拼个字符串、算个布局、判个颜色。
3. **它是纯展示和输入采集吗？**
   是 → TypeScript。绘制循环、弹窗、菜单、键盘鼠标事件。

判据 2 容易被搞反。**搬去 Rust 不是免费的**——每次调用都要过 IPC，序列化 + 拷贝 + 反序列化。如果一次计算只花 0.05ms 而 IPC 花 0.2ms，搬过去反而更慢。所以不是"越多越好"，是"超过阈值才搬"。

### 2.2 为什么终端必须整块搬，不能只搬一半

xterm.js 是「解析 + 渲染」一体的，没有对外暴露「只渲染」的入口。想只换解析器，得 fork 改源码，工作量比自研还大。

所以只有两个选项：

- **A：整包用 xterm.js** → 天花板 45 MiB/s，生态完整
- **B：解析搬到 Rust，前端自绘网格** → 天花板 170+ MiB/s，生态自己补

你选了 B。那就不要在 A 上磨时间，架构直接按 B 铺。

### 2.3 职责分界表

#### 必须在 Rust — CPU 密集

| 功能 | 为什么 | Netcatty 现在在哪 |
|---|---|---|
| **VT 解析 + 网格管理** | 逐字节状态机，几十 MB/s | JS（xterm.js） |
| **增量帧编码** | 序列化，走 `postcard` | 无此概念 |
| **终端搜索** | 扫一万行网格 | 前端 JS |
| **关键词高亮** | 每行跑正则，输出多时是每帧都在跑 | **前端 JS** ← 隐性性能杀手 |
| **文本编码转换** | GBK / BIG5 / UTF-16 整块转码 | Node |
| **日志脱敏** | 写盘前扫密码/token | Node |
| **日志写入与轮转** | 磁盘 IO + 格式化 | Node |
| **SFTP 分块校验** | GB 级文件算哈希 | Node |
| **本地打包 / 解包** | tar / zip / gzip 压缩 | Node |
| **远端目录排序过滤** | 上万条目排序 + 模糊匹配 | **前端 JS** |
| **大文件预览解码** | 编码判定 + 分块读取 | 前端 / Node |
| **YMODEM 分包与 CRC** | 逐块计算 | Node |
| **网格序列化（会话恢复）** | 大对象快照 | 前端 |

标粗的三项（VT 解析、关键词高亮、目录排序）是 Netcatty 留在 JS 里、但恰恰最容易在数据量大时拖垮界面的地方。搬到 Rust 之后，它们从"每帧可能卡一下"变成"根本不在主线程"。

#### 必须在 Rust — 安全敏感

| 功能 | 为什么 |
|---|---|
| 私钥解析 / 口令解密 / 签名 | 私钥本体永不进 WebView |
| 密码与口令存储 | 系统钥匙串（`keyring`） |
| known_hosts 校验、主机指纹计算 | 中间人防护，逻辑必须在受信侧 |
| 凭据注入连接 | 前端只发 `hostId`，Rust 自己查 |
| 敏感内容脱敏 | 防止日志/导出泄漏 |
| 资源上限保护 | 防异常输出打爆前端（见 §2.5） |

#### 留在 TypeScript — UI 与交互

| 功能 | 为什么 |
|---|---|
| 布局、分屏树、标签页 | 纯 UI 状态，无计算量 |
| Canvas 绘制循环 | 必须显示，但只做贴图——颜色、位置、字符都是 Rust 算好的 |
| 键盘 / 鼠标事件采集 | 原生事件只在 WebView 里有 |
| 弹窗、菜单、快捷键、命令面板 | 交互逻辑 |
| 进度条、列表渲染、状态展示 | 数据已在 Rust 侧算好 |

#### 灰区（一期放 TS，量到问题再搬）

| 功能 | 判断依据 |
|---|---|
| 字形栅格化 | 缓存命中率高时，`fillText` 开销远小于每字形一次 IPC。**触发线：新字符产生速率 > 500/秒** 才考虑搬 Rust（用 `swash` 栅格化再传位图） |
| 滚动位置计算 | 纯算术，IPC 更贵 |
| 主题色派生 | 一次性计算 |
| 小字符串格式化 | IPC 比 `String.concat` 贵几十倍 |

### 2.4 数据流

```
SSH (russh) ─┐
PTY (ConPTY) ─┼─→ 原始字节 → [编码转换] → alacritty_terminal::Term
串口         ─┘                              │  解析 VT 序列
                                             │  维护网格 + scrollback
                                             │  关键词高亮打标记
                                             │  选区 / 搜索 / 模式追踪
                                             ↓
                                       Term::damage()
                                       → 脏行 + 脏列范围
                                             ↓
                                 增量编码（postcard 二进制）
                                             ↓
                                       ipc::Channel
                                             ↓
                              前端：只画格子和光标
```

**关键点：前端收不到原始字节，只收到「第几行、第几列到第几列、这些格子长什么样」。**
VT 解析、滚动、选区、搜索、高亮全部在 Rust。

### 2.5 安全边界：把 WebView 当成不可信区域

这是整个设计里最该守住的一条。WebView 里有第三方依赖、有渲染终端输出、有用户粘贴的任意内容——它不能碰凭据。

**凭据单向流动**

```
TS ──→ Rust    只有两种东西能过去：
                 hostId（要连哪台）
                 用户当场敲的密码（一次性，用完即弃，不落前端状态）
Rust ──→ TS    永不返回：password、privateKey、passphrase、token
                 密钥库列表只给：label、算法类型、公钥指纹、指纹哈希
```

**IPC 输入校验**

所有 `#[tauri::command]` 参数用 `serde` 强类型，并且带硬上限：路径长度、批量文件数、并发数、scrollback 行数、单帧字节数。前端传 `1e9` 过来不能把内存吃光。

**资源上限（防"打爆"）**

| 位置 | 上限 | 不设的后果 |
|---|---|---|
| 单会话待发队列 | 2 帧未 ack 即暂停 | 内存无界增长 |
| 单帧大小 | 1 MB | 一次 resize 卡死 |
| scrollback | 可配，默认 1 万行 | 长跑一天吃几个 GB |
| 日志单文件 | 可配轮转 | 磁盘写满 |
| 并发传输 | 可配，默认 4 | 服务器被打死 |

**一个白送的安全红利**

用 canvas 画格子，**终端里打印的任何内容都不可能变成 DOM**。没有 `<script>` 注入、没有 CSS 逃逸、没有 `javascript:` 链接被点击的可能。xterm.js 的 DOM renderer 虽然做了转义，但这类风险始终存在；自绘 canvas 从根上没有这个问题。

### 2.6 连锁收益

| 收益 | 说明 |
|---|---|
| 传输量降两个数量级 | 全屏 200×60 约 168 KB；正常滚动只有几行脏，约 5 KB/帧 |
| 前端代码量大幅下降 | 不再需要终端模拟、缓冲区管理、选区计算、搜索、高亮——从 Netcatty 的 17 万行降到估计 2–3 万行 |
| 搜索和高亮不再抢 UI 线程 | 原来在 JS 主线程，输出一多就掉帧 |
| 选区复制准确 | `selection_to_string()` 是现成的，不用处理宽字符边界 |
| 会话恢复容易 | `Term` 状态可序列化，重启能还原屏幕 |
| 安全边界清晰 | 凭据只存在一个进程里，审计面小 |
| 前端可替换 | 哪天想换框架或渲染后端，Rust 侧不动 |

### 2.7 代价

| 代价 | 程度 |
|---|---|
| 要自己写渲染器 | 字符图集、CJK 宽度、装饰线、光标——4–5 周才能到"能用" |
| IME（中文输入法）要自己接 | 用隐藏 textarea 收 composition 事件，标准做法但细节多 |
| Rust 侧代码量上升 | 高亮、编码、哈希、脱敏这些原本在 Node 的活儿都要重写 |
| `alacritty_terminal` API 在小版本间不稳定 | 用一层自己的 crate 包住，控制改动的爆炸半径 |
| 失去 xterm.js 的 addon 生态 | web-links、unicode11、search、fit 全部要自己实现 |

---

## 3. 技术选型

### Rust 侧

| 用途 | 选型 | 说明 |
|---|---|---|
| 异步运行时 | `tokio` | |
| **终端状态机** | **`alacritty_terminal` 0.26+** | Apache-2.0。`Term::damage()` 直接给行级脏区和列范围；`selection_to_string()`、`TermMode` 全都有 |
| VT 解析（备选） | `vt100` crate | MIT，更简单但功能少一截。只在 `alacritty_terminal` 出问题时才考虑 |
| SSH | `russh` 0.65+ | 原生支持密码 / 公钥 / keyboard-interactive / OpenSSH 证书 / agent 转发 / PPK |
| SFTP | `russh-sftp` 3.x | |
| 本地 PTY | `portable-pty` | Windows 走 ConPTY |
| 串口 | `serialport` | |
| 凭据 | `keyring` | 系统钥匙串 |
| 序列化 | `serde` + `postcard`（二进制，比 JSON 小且快） | 增量帧必须用二进制 |
| 日志 | `tracing` | |

**关于 `alacritty_terminal` 的三个实用细节**（读源码确认过）：

1. `Term::damage()` 返回 `TermDamage::Full`（整屏，发生在 resize / 清屏 / 切 alt-screen）或 `TermDamage::Partial(iterator)`，每个元素是 `LineDamageBounds { line, left, right }`——**列范围都给了，不用自己 diff**。
2. 读完 damage 必须调 `reset_damage()`，否则下次还是同一份。
3. `Event::PtyWrite` 必须实现并写回 PTY。TUI 程序（`vim`、`htop`、以及 Ink 写的 CLI）会发设备属性查询（DA）、光标位置查询（DSR）、颜色查询，不回就卡死或画错。

### 前端侧

| 用途 | 选型 | 说明 |
|---|---|---|
| 框架 | React 19 + TypeScript | |
| 构建 | Vite | |
| 样式 | Tailwind | |
| **终端渲染** | **自写 canvas 2D**（后期按需上 WebGL） | 见 §5 |
| 编辑器 | Monaco 或 CodeMirror 6 | SFTP 内置编辑 |
| 状态 | zustand | |

**渲染后端为什么先上 canvas 2D 而不是 WebGL**：Foot 全靠 CPU 渲染（pixman）跑出 11 MB/251ms，比 Alacritty 的 GPU 渲染还快。说明瓶颈在解析和字形缓存，不在 GPU。canvas 2D 先跑通，量到不够再换 WebGL，避免一上来就陷在着色器里。

---

## 4. 增量协议设计

### 4.1 帧结构

```rust
struct Frame {
    seq: u64,                    // 递增，前端按序 ack
    rows: Vec<RowUpdate>,
    cursor: Option<CursorUpdate>, // 光标位置 + 形状 + 可见性
}

struct RowUpdate {
    row: u32,        // 视口行号 0..rows
    left: u16,       // 起始列，来自 LineDamageBounds
    right: u16,      // 结束列
    cells: Vec<CellPack>,
}

struct CellPack {
    ch: u32,      // 4B  字符码点
    fg: u32,      // 4B
    bg: u32,      // 4B
    flags: u16,   // 2B  bold/italic/underline/strike/inverse/hidden/dim/wide/spacer
}                 // 14 字节/格
```

颜色编码（省空间）：`0x00000000..0x00FFFFFF` = RGB；`0xFF000000 | index` = 调色板索引。

用 `postcard` 序列化成 `Vec<u8>` 走 `ipc::Channel`，**不走 JSON**。

### 4.2 流量估算

| 场景 | 每帧大小 | 60fps 下带宽 |
|---|---|---|
| 全屏重绘（200×60） | ~168 KB | 10 MB/s（只在 resize/切屏时） |
| 正常滚动（2–5 行脏） | 5–14 KB | 300–840 KB/s |
| 打字（1 行） | ~2.8 KB | 170 KB/s |
| 空闲 | 0（不发） | 0 |

对比：xterm.js 在全速输出时要吃 45 MiB/s 的原始字节流。

### 4.3 流控（三层，缺一不可）

1. **批量**：攒 8–16ms 或 32KB 再发。遇 CR / ESC 提前冲刷，交互才跟手。
2. **ack + 有界缓冲**：前端画完回 `seq`，Rust 最多 2 帧未确认就暂停解析，1 秒超时兜底。
3. **输入侧限流**：SSH 读 socket 的速度由 TCP 窗口决定，不受控。Rust 侧要有令牌桶，超过前端消费速率就停读。

**只做批量不做 ack 是无效的**——更大的消息塞进无界队列，还是无界队列。

> 参考数据：xterm.js 无流控时不仅从 45 MiB/s 掉到 8.7 MiB/s，还会静默丢数据（内部硬编码：待解析超过 50MB 直接 throw 并丢弃）。自研方案必须一开始就把这三层做进去。

---

## 5. 前端渲染器设计

### 5.1 分层

```
TerminalCanvas
  ├── 字形缓存 GlyphCache      char + 样式 → 离屏 canvas
  ├── 网格绘制 GridPainter      按行贴图，只画脏区
  ├── 光标 CursorRenderer       块/竖线/下划线，闪烁
  ├── 选择 SelectionOverlay     半透明矩形
  └── 输入 InputBridge          隐藏 textarea 收键盘 + IME
```

### 5.2 字形缓存（性能关键）

按 `(char, fg, bg, flags)` 做 key，第一次遇到时用 `fillText` 画到一个小的离屏 canvas，之后一律 `drawImage` 贴图。

这比每帧调 `fillText` 快一个数量级，因为文字排版（shaping）是最贵的部分。

预热：启动后 `requestIdleCallback` 里把 ASCII 33–126 × 常规/粗体 共 188 个字预先栅格化。

### 5.3 CJK 与宽字符

- 用 `UnicodeWidthStr` 或内置区间表判断宽度，占 2 格
- 宽字符在网格里占两个 cell，第二个是 spacer（`flags & WIDE_CHAR_SPACER`），不画
- 中文和英文混排时按单元格对齐，不要按像素累加，否则会漂移

### 5.4 输入与 IME

canvas 没有原生文本输入。方案：

- 一个 1×1 透明 textarea 绝对定位在光标处，接收 focus 和 composition 事件
- `compositionstart` → 进入组合态，把未上屏的文字画在光标位置（走一层 overlay）
- `compositionend` → 把最终字符串转成字节发回 Rust
- 组合态期间屏蔽普通 `keydown`，避免重复输入

这是 xterm.js 的标准做法，照做即可，但要注意中文输入法的候选框定位。

### 5.5 渲染顺序

1. 背景色填整屏
2. 逐行贴字形（只贴脏行）
3. 画装饰线（下划线 / 删除线）
4. 画选区（半透明覆盖）
5. 画光标
6. 画 IME 组合态

### 5.6 什么时候上 WebGL

量到这两个信号之一才动手：单帧绘制时间 > 8ms，或 60fps 下丢帧。到时候把 `GridPainter` 换成 WebGL 实例，接口不变。

---

## 6. 模块划分

```
src-tauri/src/
  main.rs / lib.rs
  commands/                    薄命令层：serde 校验 + 转发，不放逻辑
    session.rs                 开/关/写/改尺寸
    terminal.rs                拉历史、搜索、选区、高亮规则
    sftp.rs                    文件操作
    serial.rs                  串口
    conn.rs                    连接配置与最近记录
  term/
    engine.rs                  alacritty_terminal::Term 封装（外部只见自定义类型）
    damage.rs                  damage → Frame
    frame.rs                   postcard 编解码
    search.rs                  网格内搜索（万行级）
    highlight.rs               关键词高亮：解析时直接给 cell 打标记，不在前端跑正则
    encode.rs                  GBK / BIG5 / UTF-16 转码，喂给 Term 之前做
    snapshot.rs                网格序列化（会话恢复）
  session/
    manager.rs                 会话注册表、生命周期、事件扇出
    flow.rs                    三层流控
    limits.rs                  单帧/队列/scrollback/并发上限，防打爆
  ssh/
    client.rs                  russh Handler
    auth.rs                    认证矩阵
    chain.rs                   跳板链
    proxy.rs                   HTTP / SOCKS5 / ProxyCommand
    known_hosts.rs             校验 + 写入
    forward.rs                 端口转发
  sftp/
    ops.rs                     列目录、stat、读写、改名、删、权限
    transfer.rs                队列、并发、暂停恢复
    hash.rs                    传输校验（GB 级）
    sort.rs                    上万条目排序 + 模糊匹配
  pty/local.rs
  serial/
    port.rs
    ymodem.rs                  分包 + CRC
  conn/
    store.rs                   最近连接
    ssh_config.rs              解析 ~/.ssh/config
  creds/
    keyring.rs                 系统钥匙串
    redact.rs                  日志/导出前的敏感内容打码
  log/                         会话日志写入与轮转
```

**两条硬性原则**：

1. `alacritty_terminal` 的类型不要泄漏到 commands 层和协议里。包一层 `TermEngine`，它 API 变了只改一个文件。
2. `commands/` 只做参数校验和转发。任何超过 20 行的逻辑都不属于它——要么在 `term/`、要么在 `session/`。

---

## 7. 阶段计划

每个阶段结束都有能跑的版本。

### M0 — 技术验证（2 周）★ 决定项目能不能成

不写业务，只证明三件事。

| 验证项 | 验收标准 |
|---|---|
| **终端吞吐** | Rust 生成 64 MiB 彩色日志 → `Term` 解析 → damage 增量 → canvas 渲染。端到端 ≥ 60 MiB/s，0 丢字节，最长 UI 帧 ≤ 50ms（M0 实测 63.4，见 `docs/m0-report.md`） |
| **增量协议正确性** | 跑 `vim`、`htop`、`less`、`tmux`，画面完全正确，光标位置对，alt-screen 切换干净 |
| **前端的账算得过来** | 200×60 全屏重绘 < 10ms；打字延迟 < 16ms |

**为什么 M0 是 2 周而不是 1 周**：比第一版方案多了自研渲染器的验证，这块不先证明，后面全是空的。

如果 M0 吞吐上不去，先查字形缓存和 damage 使用方式，不要急着换 WebGL——大概率不是 GPU 的问题。

### M1 — 终端渲染器做扎实（4–5 周）

- 字形缓存 + 预热
- CJK 宽字符、emoji（不做连字）
- 16 色 / 256 色 / truecolor、反显、粗体加亮、暗色
- 光标三种形状 + 闪烁（跟随 `CursorStyle`）
- 装饰线：单/双/波浪/点/虚线下划线、删除线
- 选区（鼠标拖拽 + 双击选词 + 三击选行 + shift 扩展）
- 复制粘贴（含 bracketed paste 模式）
- 滚动（滚轮 + 视口偏移 + 滚回底部）
- IME 中文输入
- 搜索（Rust 侧找，前端高亮）
- 终端内 URL 识别与点击（自己实现，替代 web-links addon）

**验收**：用 `vim` 编辑代码、`htop` 看进程、`less` 翻日志、`tmux` 分屏，中文输入流畅，滚动历史不卡。

### M2 — SSH（4–5 周）

- `russh` 接入，`TermEngine` 打通
- 认证：密码、私钥（含口令）、ssh-agent、keyboard-interactive（MFA 多轮）
- host key 校验：known_hosts 读写、首次指纹确认、变更告警
- 跳板链：逐跳 `direct-tcpip`，失败要报「第几跳、什么原因」
- 代理：HTTP CONNECT、SOCKS5、ProxyCommand
- keepalive、断线检测、错误分类
- 连接复用：同 host 共享底层连接
- 窗口 resize 时同步 `pty_request` 尺寸

**验收**：两跳跳板 + 私钥 + 口令连生产环境；输错密码有明确报错；host key 变更会拦截。

### M3 — 会话外壳（2–3 周）

- 分屏树（左右/上下、拖拽调整、关闭折叠）
- 标签页、标签重命名、关闭确认
- 命令面板 / 快捷键
- 会话恢复（`Term` 状态序列化）
- 广播输入（一个键盘同时发给多个会话）
- 会话日志

**验收**：开 4 个会话分屏，来回切换保持滚动位置，重启后能还原。

### M4 — SFTP（4–5 周）

- `russh-sftp`，与 SSH 共享连接（不重复登录）
- 双窗格：本地 + 远程
- 传输队列：并发可调、暂停/恢复/取消、失败重试
- 进度事件（速度、剩余、当前文件）
- 拖拽上传下载、右键菜单（新建/改名/删除/权限）
- 跟随终端目录（OSC 7 优先，`pwd` 兜底）
- 内置编辑器：拉取到临时目录 → 编辑 → 回传，带冲突检测

**验收**：传 2000 个小文件 + 1 个 2GB 大文件，中途暂停能续；编辑远端文件保存后内容正确。

**注意**：Netcatty 的 `transferBridge` 有 8627 行，是整个项目最大的单文件。一期只做「固定并发 + 队列 + 暂停恢复 + 重试」，优先级调度、跨主机传输、打包下载全部放二期。

### M5 — 串口 + 本地终端 + 连接管理（3 周）

- 串口：枚举、参数配置、收发、YMODEM 收发
- 本地终端：PowerShell / CMD / WSL，走 `portable-pty`
- 连接管理：地址栏直连、最近历史、读 `~/.ssh/config`
- 密码/口令存系统钥匙串

**验收**：串口连开发板收发文件；本地 PowerShell 中文正常；`ssh config` 里的主机能被识别。

### M6 — 打磨发布（2–3 周）

- 性能回归（吞吐、内存、启动时间）
- 错误提示统一
- 自动更新
- 三平台打包（NSIS/MSI、dmg、AppImage）
- Windows 代码签名（不做会被 SmartScreen 拦）

---

## 8. 你会失去什么（诚实清单）

自研渲染器不能 4 周追平 xterm.js 八年，这些功能明确不做或者要很久以后：

| 功能 | 影响 | 判断 |
|---|---|---|
| 字体连字（`=>` `!=` 变成符号） | 字体控会在意 | 不做。它也是 Netcatty 的性能坑 |
| 内联图片（SIXEL / Kitty / iTerm） | 少数工具用（`chafa`、`viu`） | 不做 |
| 屏幕阅读器 / 无障碍 | 有视障用户会在意 | 二期 |
| 完整的 Kitty 键盘协议 | 部分新版 TUI 依赖 | 一期先禁用，退回传统键编码 |
| 鼠标上报的边角场景 | `vim` 里鼠标选区可能不完全一致 | 做常用部分 |
| 各种冷门转义序列 | 老程序可能显示异常 | 跟着 `alacritty_terminal` 走，它覆盖度很高 |

**保留的**：选区、复制粘贴、滚动、光标、颜色、装饰线、搜索、URL 点击、中文输入、alt-screen——这些是日常 95% 的使用场景。

---

## 9. 硬骨头

### 9.1 字形缓存与 CJK 对齐

最容易被低估。中文和英文混排时，如果按字符宽度累加像素，几行之后就会漂移。必须严格按单元格坐标定位：`x = col * cellWidth`，不要累加。

`cellWidth` 要按字体实际测量，不能假设等宽字体就是固定宽度（CJK 字体里西文字符宽度经常不等于标称值）。

### 9.2 IME 组合态

中文输入法的候选框位置依赖隐藏 textarea 的位置。textarea 必须跟着光标走，且要考虑滚动偏移、分屏位置、窗口缩放。

这里出 bug 的表现是：候选框跑到屏幕角落、或者上屏文字重复、或者组合态字符画错位置。

### 9.3 `Event::PtyWrite` 不能漏

`alacritty_terminal` 需要你实现 `EventListener`。其中 `Event::PtyWrite` 是终端对程序的应答（设备属性、光标位置、颜色查询）。**不实现或写错，`vim` 会卡、Ink 写的 CLI 会画错。**

这一条在 M0 就会暴露，不用等到后面。

### 9.4 SSH 跳板链

不是 `ProxyJump` 走一遍那么简单。每一跳都要独立完成「TCP → 握手 → 认证 → 开 `direct-tcpip` channel」，然后把 channel 当 socket 喂给下一跳。任意一跳失败要能说清是哪一跳。

### 9.5 SFTP 传输调度

Netcatty 8627 行的教训：这块会无限膨胀。一期强行限制在「固定并发 + 队列 + 暂停恢复 + 重试」，别碰优先级调度。

---

## 10. 风险

| 风险 | 概率 | 影响 | 对策 |
|---|---|---|---|
| 自研渲染器工期超预期 | **高** | 高 | M0 先做最小渲染器验证；M1 只做日常场景，边角往后放 |
| IME 出问题，中文用户体验差 | 中 | 高 | M1 单独留时间，用搜狗/微软拼音/微信输入法各测一轮 |
| `alacritty_terminal` 升级破坏 | 中 | 中 | 包一层 `TermEngine`，版本锁死，升级单独排期 |
| M0 吞吐没到 60 MiB/s | 低 | 高 | 先查 scrollback 设置（实测 0 行 98.5、1 万行 58.8），再考虑滚动指令优化 |
| SFTP 模块膨胀 | 高 | 中 | 一期硬性砍范围 |
| **Rust 侧范围蔓延**（什么都想搬过去） | **高** | 中 | 守住 §2.1 的判据 2：算一下"计算耗时 vs IPC 耗时"，算不过来就留在 TS |
| GPL 传染（如果复用 Netcatty 代码） | 高（若商用） | 致命 | 见 §11 |
| Rust 不熟 | 中 | 中 | M0/M1 用最小代码摸清 async 和生命周期 |

---

## 11. 法律那条仍然有效

Netcatty 是 **GPL-3.0-or-later**。

- 自己用 / 内部自用 / 同样开源 → 可以复用它的代码
- 闭源商用 → **只能参考交互，不能复制代码**

好消息是：这个方案本来就要重写终端核心，`domain/` 那 53k 行里真正能直接用的（工作区树、SFTP 冲突策略、known_hosts 格式）没那么多。**所以哪怕不能复用，工期影响比第一版方案小**——因为大头（终端）本来就要自己写。

---

## 12. 工期

| 阶段 | 内容 | 周 |
|---|---|---|
| M0 | 技术验证 | 2 |
| M1 | 终端渲染器 + 高亮 + 编码转换 | 5–6 |
| M2 | SSH | 4–5 |
| M3 | 会话外壳 + 会话日志 | 3 |
| M4 | SFTP + 传输校验 + 目录排序 | 5 |
| M5 | 串口 + 本地终端 + 连接管理 + 脱敏 | 3 |
| M6 | 打磨发布 | 2–3 |
| **合计** | | **24–27 周** |

对比第一版（含 Vault、xterm.js 方案）的 20–29 周：砍掉 Vault 省 3–4 周，自研渲染器多花 4–5 周，**把高亮/编码/哈希/排序搬进 Rust 又多 2 周**，总量基本持平，但性能上限和安全性是另一个量级。

Rust 不熟 ×1.4。

---

## 12.5 一个容易被忽略的收益

这套分界做完之后，「前端卡顿」这个类别的问题基本消失了。因为前端只剩三件事：算布局、贴图、收事件。它不再做任何可能因为数据量大而线性变慢的工作。

反过来，性能问题的定位也变简单了：**如果卡，一定在 Rust 侧的某条 pipeline 上**，用 `tracing` 打点就能定位到具体阶段（读 socket / 解码 / 解析 / 编码帧 / 发 IPC）。不用再猜"是不是 React 重渲染""是不是 GC"。

这是把计算搬到 Rust 之后最实际的好处——**问题从"玄学"变成"可测量"**。

---

## 13. 开工第一周

1. `cargo new` 一个最小 crate，把 `alacritty_terminal` 拉进来，喂一段假的彩色日志，打印 damage 结果——先确认 API 用对了
2. 同一个 crate 里起 `portable-pty` 接 PowerShell，把字节喂给 `Term`
3. Tauri 工程跑起来，`ipc::Channel<Vec<u8>>` 把 Frame 发到前端
4. 前端写 200 行 canvas，把第一帧画出来
5. `cat` 一个 64 MiB 文件压一遍，记录：吞吐、帧时间、IPC 次数、内存曲线
6. 第 5 步数字达标 → 继续 M1；不达标 → 先解决，别往下走
