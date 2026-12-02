# 02 · IPC 契约

> 这份文档是前后端之间唯一的协议真相。改协议 = 改这里 + 改两端 + 加往返测试。

---

## 1. 三条约定

### 1.1 命名

命令用 `模块_动作`，全小写下划线：`session_open`、`sftp_list`、`transfer_enqueue`。
事件用 `域://动作`：`session://state`、`transfer://progress`。

### 1.2 传输方式

| 场景 | 方式 | 为什么 |
|---|---|---|
| 请求-响应 | `#[tauri::command]` | 有明确返回值 |
| 终端帧 | `ipc::Channel<Vec<u8>>` | 每秒几十次，必须二进制 |
| 状态通知 | `app.emit("域://动作", payload)` | 一对多 |
| 大块数据（文件内容） | 命令返回 `Vec<u8>` + base64 走 Tauri 的自动编解码 | 低频，不值得优化 |

**终端帧和传输块禁止用 JSON**。体积 +40%，序列化吃 CPU，都是白白浪费。

### 1.3 版本

帧协议头有 `version` 字节。加字段就升版本，前端遇到不认识的版本直接断开并提示"版本不匹配"——不要试图兼容，两端同版本发布。

---

## 2. 数据结构

### 2.1 通用

```rust
#[derive(Serialize, Deserialize, Clone)]
pub struct AppError {
    pub kind: ErrorKind,
    pub message: String,          // 用户可读，中文
    pub detail: Option<String>,   // 技术细节
}

pub type SessionId = String;   // "s-{uuid}" 简写为 12 位随机
pub type SftpId = String;
pub type TransferId = String;
pub type ForwardId = String;
pub type PromptId = String;
```

### 2.2 连接

```rust
pub struct RecentConn {
    pub id: String,
    pub label: String,
    pub protocol: Protocol,     // Ssh | Telnet | Serial | Local
    pub host: String,
    pub port: u16,
    pub username: String,
    pub last_used_at: i64,      // unix ms
    pub connect_count: u32,
}

pub struct OpenRequest {
    pub protocol: Protocol,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth: AuthSpec,
    pub cols: u16,
    pub rows: u16,
    pub term: String,           // "xterm-256color"
    pub chain: Vec<ChainHop>,   // 跳板链，空 = 直连
    pub proxy: Option<ProxySpec>,
    pub keepalive_ms: Option<u32>,
    pub env: Vec<(String, String)>,
}

pub enum AuthSpec {
    Password,                    // 前端随后通过 prompt 提供
    Key { key_ref: String },     // 钥匙串里的名字，不是私钥内容
    Agent,
    KeyboardInteractive,
}

pub struct ChainHop {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth: AuthSpec,
}
```

**注意 `AuthSpec::Key` 里是 `key_ref`（钥匙串里的名字），不是私钥。** 前端永远不知道私钥长什么样。

### 2.3 SFTP

```rust
pub struct Entry {
    pub name: String,
    pub kind: EntryKind,        // File | Dir | Symlink | Other
    pub size: u64,
    pub mtime: i64,             // unix 秒
    pub mode: u32,              // 权限位
    pub owner: Option<String>,
    pub link_target: Option<EntryKind>,
}
```

`Entry` 的排序和过滤在 Rust 做，前端拿到的是已排好序的数组。

### 2.4 传输

```rust
pub struct TransferRequest {
    pub direction: Direction,   // Upload | Download
    pub local_path: String,
    pub remote_path: String,
    pub overwrite: OverwritePolicy,  // Skip | Overwrite | Rename | Ask
}

pub struct TransferState {
    pub id: TransferId,
    pub direction: Direction,
    pub local_path: String,
    pub remote_path: String,
    pub state: TransferStatus,  // Queued|Running|Paused|Done|Failed|Cancelled
    pub bytes_done: u64,
    pub bytes_total: u64,       // 0 = 未知
    pub speed_bps: u64,
    pub error: Option<AppError>,
}
```

---

## 3. 命令清单

### 3.1 会话

| 命令 | 入参 | 返回 | 说明 |
|---|---|---|---|
| `session_open` | `req: OpenRequest` | `SessionId` | 立即返回 id，连接过程异步。进度通过 `session://state` 事件推送 |
| `session_attach` | `id, channel: Channel<Vec<u8>>` | `()` | 前端挂载帧通道。**必须在 open 之后、收到帧之前调用** |
| `session_write` | `id, data: Vec<u8>` | `()` | 键盘输入。用字节不用字符串，避免编码往返 |
| `session_resize` | `id, cols: u16, rows: u16` | `()` | 前端 fit 之后调用，Rust 同步 `pty_request` |
| `session_close` | `id` | `()` | 用户主动关闭 |
| `session_ack` | `id, seq: u64` | `()` | 前端画完一帧后确认，驱动流控 |

**`session_write` 用 `Vec<u8>` 而不是 `String`**：不同键盘布局、组合键产生的字节序列不一定是合法 UTF-8，转字符串会丢信息。

### 3.2 终端

| 命令 | 入参 | 返回 | 说明 |
|---|---|---|---|
| `term_search` | `id, query, case_sensitive, regex` | `Vec<SearchMatch>` | 在 Rust 扫网格，结果带行号和列范围 |
| `term_selection_text` | `id` | `String` | 选区内容，宽字符边界已处理 |
| `term_set_selection` | `id, start: (i32,u16), end: (i32,u16)` | `()` | 只改选区状态，不重算文本 |
| `term_scroll` | `id, delta: i32` | `()` | 视口滚动。触发一次全屏重绘帧 |
| `term_scroll_to` | `id, position: ScrollPos` | `()` | Top / Bottom / Line(i32) |
| `term_snapshot` | `id` | `Vec<u8>` | 网格序列化，用于会话恢复 |
| `term_set_highlight` | `rules: Vec<HighlightRule>` | `()` | 全局规则，解析时打标记 |

### 3.3 交互式提示（密码、MFA、host key）

这是 SSH 认证的关键机制。Rust 侧需要用户输入时，发事件，前端弹窗，用户输入后调 `prompt_respond`。

| 命令 | 入参 | 返回 |
|---|---|---|
| `prompt_respond` | `prompt_id, response: String` | `()` |
| `prompt_cancel` | `prompt_id` | `()` |

事件 payload：

```rust
pub struct PromptRequest {
    pub id: PromptId,
    pub kind: PromptKind,   // Password | Passphrase | Otp | KeyboardInteractive | HostKey
    pub title: String,
    pub message: String,
    pub echo: bool,         // 密码类 false，不显示输入
    pub prompts: Vec<String>, // keyboard-interactive 可能有多个问题
    pub host_key: Option<HostKeyInfo>,  // 首次连接时的指纹信息
}
```

**密码流**：用户点连接 → `session_open(AuthSpec::Password)` → Rust 发 `prompt://request(Password)` → 用户输入 → `prompt_respond(id, "明文密码")` → Rust 用完立即 `zeroize` → 前端清空输入框，不存 state。

### 3.4 SFTP

| 命令 | 入参 | 返回 |
|---|---|---|
| `sftp_open` | `session_id` | `SftpId` |
| `sftp_list` | `sftp_id, path, sort: SortSpec, filter: Option<String>` | `Vec<Entry>` |
| `sftp_stat` | `sftp_id, path` | `Entry` |
| `sftp_mkdir` | `sftp_id, path` | `()` |
| `sftp_rename` | `sftp_id, from, to` | `()` |
| `sftp_delete` | `sftp_id, paths: Vec<String>, recursive: bool` | `()` |
| `sftp_chmod` | `sftp_id, path, mode: u32` | `()` |
| `sftp_read_text` | `sftp_id, path, max_bytes` | `String` |
| `sftp_write_text` | `sftp_id, path, content` | `()` |
| `sftp_home_dir` | `sftp_id` | `String` |
| `sftp_realpath` | `sftp_id, path` | `String` |

`sftp_list` 的 `sort` 和 `filter` 在 Rust 做。**不要返回全部然后让前端排序**——一万个文件在 JS 里排序会卡。

`sftp_read_text` 有 `max_bytes` 上限（默认 2MB），超了返回错误并提示"文件太大，用下载"。

### 3.5 传输

| 命令 | 入参 | 返回 |
|---|---|---|
| `transfer_enqueue` | `sftp_id, req: TransferRequest` | `TransferId` |
| `transfer_cancel` | `id` | `()` |
| `transfer_pause` | `id` | `()` |
| `transfer_resume` | `id` | `()` |
| `transfer_retry` | `id` | `()` |
| `transfer_list` | `sftp_id` | `Vec<TransferState>` |
| `transfer_set_concurrency` | `n: u8` | `()` |

### 3.6 串口 / 本地终端

| 命令 | 入参 | 返回 |
|---|---|---|
| `serial_list` | | `Vec<PortInfo>` |
| `serial_open` | `req: SerialConfig` | `SessionId` |
| `local_shells` | | `Vec<ShellInfo>` |

串口打开的会话和 SSH 会话用同一套 `session_write` / `session_resize` / `session_ack`。

### 3.7 端口转发

| 命令 | 入参 | 返回 |
|---|---|---|
| `forward_start` | `session_id, spec: ForwardSpec` | `ForwardId` |
| `forward_stop` | `id` | `()` |
| `forward_list` | `session_id` | `Vec<ForwardState>` |

### 3.8 连接管理

| 命令 | 入参 | 返回 |
|---|---|---|
| `conn_recent_list` | `limit: u32` | `Vec<RecentConn>` |
| `conn_recent_touch` | `id` | `()` |
| `conn_recent_remove` | `id` | `()` |
| `conn_ssh_config` | | `Vec<ParsedHost>` |

---

## 4. 事件清单

| 事件名 | payload | 何时发 |
|---|---|---|
| `session://state` | `{ id, state, error? }` | 状态机每次转换 |
| `session://cwd` | `{ id, cwd }` | 收到 OSC 7 |
| `session://title` | `{ id, title }` | 收到 OSC 0/2 |
| `session://bell` | `{ id }` | 收到 BEL |
| `session://closed` | `{ id, reason }` | 会话结束 |
| `prompt://request` | `PromptRequest` | 需要用户输入 |
| `transfer://state` | `TransferState` | 传输状态变化 |
| `transfer://done` | `{ id, ok }` | 单个传输结束 |
| `forward://state` | `ForwardState` | 转发状态变化 |

**事件要节流**：`transfer://state` 在传输中每秒最多 4 次，不要每个块都发。

---

## 5. 终端帧协议

### 5.1 结构

```rust
pub struct Frame {
    pub version: u8,          // 1
    pub seq: u64,             // 递增，前端用它 ack
    pub rows: Vec<RowUpdate>,
    pub cursor: Option<CursorState>,
    pub viewport: Option<ViewportState>,  // 只有滚动时才有
}

pub struct RowUpdate {
    pub row: u32,             // 视口行号 0..rows-1
    pub left: u16,            // 起始列
    pub right: u16,           // 结束列（含）
    pub cells: Vec<CellPack>,
}

pub struct CellPack {
    pub ch: u32,              // Unicode 码点
    pub fg: u32,
    pub bg: u32,
    pub flags: u16,
}

pub struct CursorState {
    pub row: u32,
    pub col: u16,
    pub style: CursorStyle,   // Block | Beam | Underline | HollowBlock
    pub visible: bool,
}
```

编解码用 `postcard`。`u32` 走 varint，ASCII 字符只占 1 字节，比固定 14 字节/格更省。

### 5.2 颜色编码

`fg` / `bg` 都是 u32，高字节区分类型：

| 范围 | 含义 |
|---|---|
| `0x0000_0000` – `0x0000_00FF` | 调色板索引 0–255（最常用，1 字节） |
| `0x0100_0000` + RGB | 真彩色，低 24 位是 `0xRRGGBB` |
| `0x0200_0000` | 用主题默认前景色 |
| `0x0200_0001` | 用主题默认背景色 |

前端维护一张 256 色调色板表（跟随主题），遇到索引就查表，遇到真彩色直接用。

**为什么不让 Rust 直接给 RGB**：渐变、反显、主题切换都要重算，而且真彩色会让所有 fg/bg 都变成 4 字节 varint，体积翻倍。

### 5.3 flags 位定义

```rust
const BOLD:          u16 = 1 << 0;
const ITALIC:        u16 = 1 << 1;
const UNDERLINE:     u16 = 1 << 2;
const DOUBLE_UL:     u16 = 1 << 3;
const UNDERCURL:     u16 = 1 << 4;
const DOTTED_UL:     u16 = 1 << 5;
const DASHED_UL:     u16 = 1 << 6;
const STRIKEOUT:     u16 = 1 << 7;
const INVERSE:       u16 = 1 << 8;
const HIDDEN:        u16 = 1 << 9;
const DIM:           u16 = 1 << 10;
const WIDE_CHAR:     u16 = 1 << 11;   // 本格是宽字符的左半
const WIDE_SPACER:   u16 = 1 << 12;   // 本格是宽字符的右半，跳过不画
```

### 5.4 尺寸估算

| 场景 | 载荷 | 说明 |
|---|---|---|
| 全屏（200×60，全是 ASCII + 256 色） | ~40 KB | 每格约 3.3 字节（varint 生效） |
| 全屏（中文 + 真彩色） | ~130 KB | 每格约 11 字节 |
| 滚动 3 行 | 2–6 KB | |
| 打字回显 1 行 | 0.5–2 KB | |
| 空闲 | 0 | 没变化不发 |

前端 ack 后 Rust 才能继续发下一帧（最多 2 帧未确认）。

---

## 6. 流控握手

```
Rust                         前端
 │                             │
 ├── Frame(seq=1) ───────────→ │
 ├── Frame(seq=2) ───────────→ │   （最多 2 帧在途）
 │                             │  画完了
 │ ←──────────── session_ack(1)│
 ├── Frame(seq=3) ───────────→ │
 │                             │
 │  ⚠ 1 秒没收到 ack           │
 │  → 假设前端卡死/崩溃        │
 │  → 暂停读取，打 warning 日志 │
```

**前端 ack 的时机**：`requestAnimationFrame` 回调里，`ctx.drawImage` 全部执行完之后。不要在 `setTimeout` 或 `Promise.then` 里 ack，那时可能还没真正绘制。

---

## 7. 类型生成

Rust 侧的类型用 `ts-rs` 导出到 `src/ipc/generated/`：

```bash
cargo test export_bindings
```

前端 import 生成的文件，**不要手写**。改了 Rust 结构体忘了改 TS 是低级错误，类型生成能直接消灭。

---

## 8. 加一个新命令的步骤

1. 在本文档对应表格里加一行
2. 在 `commands/` 加函数，参数用 `serde` 结构体（不要一堆裸参数）
3. 加参数校验（长度、范围）
4. 在 `src/ipc/` 加类型化封装
5. 跑 `cargo test export_bindings` 生成 TS 类型
6. 加一个集成测试：调用 → 断言返回结构
