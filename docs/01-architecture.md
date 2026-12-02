# 01 · 架构

> 读这篇之前先读 `AGENTS.md` 的 §2 和 §3。这里展开讲分层、进程模型、生命周期、错误。

---

## 1. 进程与运行时

```
┌─────────────────────────────────────────────────────────┐
│ RemoteDog 进程（单进程，多线程）                          │
│                                                          │
│  ┌────────────────────┐        ┌──────────────────────┐ │
│  │ 主线程              │        │ tokio runtime        │ │
│  │ · 窗口事件          │        │ · SSH 连接/读写       │ │
│  │ · 托盘              │        │ · PTY 读取           │ │
│  │ · IPC 分发          │        │ · 串口读写            │ │
│  │ · commands 执行     │        │ · SFTP 传输          │ │
│  └─────────┬──────────┘        │ · 帧编码             │ │
│            │                    └──────────┬───────────┘ │
│            │                               │             │
│            └───────────┬───────────────────┘             │
│                        ↓                                 │
│                 ipc::Channel                             │
│                        ↓                                 │
│  ┌─────────────────────────────────────────────────────┐│
│  │ WebView（独立渲染进程，Chromium）                     ││
│  │ React 19 + TS + Canvas                              ││
│  └─────────────────────────────────────────────────────┘│
└─────────────────────────────────────────────────────────┘
```

**要点**：

- **单进程**。不像 Electron 有 Node 主进程 + 多个渲染进程。WebView 由系统提供（Windows 上 WebView2 是独立进程组，但不是我们的代码）。
- **tokio runtime 跑所有 IO**。默认多线程 runtime，worker 数 = CPU 核数。
- **commands 可以跑在主线程**，所以命令处理必须快。任何超过 1ms 的工作都要 `spawn` 到 runtime。
- **`.unwrap()` 出现在命令层 = 整个 app 崩**。这是 Electron 里 reload 一下就恢复、Tauri 里直接退出的区别。

---

## 2. 模块与职责

```
src-tauri/src/
├── main.rs              应用入口：插件注册、窗口创建、单实例
├── lib.rs               模块声明、全局状态初始化
├── commands/            门面层。只做参数校验 + 转调。≤20 行/函数
├── session/             会话注册表、生命周期、事件扇出、流控
├── term/                终端状态机。纯计算，零 IO
├── ssh/                 SSH 连接、认证、跳板、代理、转发
├── sftp/                文件操作、传输队列
├── pty/                 本地终端的 PTY 封装
├── serial/              串口
├── conn/                连接配置、最近记录、ssh_config 解析
├── creds/               系统钥匙串、日志脱敏
└── log/                 会话日志
```

### 每个模块的边界

| 模块 | 拥有 | 不拥有 |
|---|---|---|
| `term/` | 网格、滚动缓冲、光标、选区、模式、搜索索引 | 任何 socket、文件、时间 |
| `session/` | 会话 id、状态机、flow 窗口、事件订阅者 | 协议细节 |
| `ssh/` | 连接、channel、认证状态 | 终端内容 |
| `sftp/` | 文件句柄、传输任务 | 终端内容 |
| `commands/` | 参数形状、错误映射 | 任何状态 |

### 依赖方向（必须单向）

```
commands → session → { ssh, sftp, pty, serial } → term
                                       conn, creds, log  ← 谁都可以用，但它们不反向依赖
```

`term/` 是最底层，**不 import 任何其他模块**。这让它可以脱离整个 app 单测。

---

## 3. 会话生命周期

每个终端会话是一个状态机。所有状态转换都要发事件给前端。

```
                 ┌──────────┐
     create ───→ │Creating  │
                 └────┬─────┘
                      │ TCP/PTY 建立
                      ↓
                 ┌──────────┐  auth failed  ┌────────┐
                 │Connecting├──────────────→│ Failed │
                 └────┬─────┘               └────────┘
                      │ 认证通过 + 开 shell        ↑
                      ↓                          │
                 ┌──────────┐  connection lost   │
                 │  Active  ├────────────────────┘
                 └────┬─────┘
                      │ 用户关闭 / 进程退出
                      ↓
                 ┌──────────┐
                 │  Closed  │
                 └──────────┘
```

「Failed」和「Closed」的区别：
- `Failed`：从没连上，或连上后异常断开 → 允许"重连"
- `Closed`：用户主动关闭，或远端 shell 正常退出 → 只能"新建"

**重连语义**（一期只做简单版）：
- SSH 断开后保留 grid 内容，标记为断开
- 用户点重连 → 新建连接，**清空网格**重新开始（不尝试恢复远端状态，那是 tmux 的活儿）

---

## 4. Task 模型

一个会话在 runtime 里通常是 **2 个常驻 task**：

```
Task A: reader
  loop {
      n = read from ssh channel / pty / serial
      if n == 0 { break }                    // EOF
      feed(token_bucket, bytes)              // 等待令牌，超限则阻塞
      engine.process(bytes)                  // 喂给 Term，同步、无 await
      if damage is non-empty {
          schedule_flush()                   // 见 §5
      }
  }

Task B: flusher（也可以合并进 A，用 select）
  loop {
      wait for flush signal (16ms timer or 32KB threshold)
      if pending_acks >= 2 { pause }         // 有界缓冲
      frame = encode_damage()
      channel.send(frame)
  }

Task C: writer（可选，用 channel 传输入）
  loop {
      bytes = input_rx.recv()
      ssh.write(bytes) / pty.write(bytes)
  }
```

**为什么解析（`engine.process`）是同步的**：`alacritty_terminal::Term` 不是 async，也不需要。解析本身很快（几十 MB/s），await 只会增加开销。关键是**解析前要拿到令牌**，这样 token bucket 才能真正限制内存。

---

## 5. 三个队列（都有界）

| 队列 | 容量 | 满了怎么办 |
|---|---|---|
| 输入队列（前端 → Rust） | 64 条 | 丢弃最旧的（打字场景下丢旧输入比卡住好） |
| 输出待发队列 | 2 帧 | 暂停读取源（背压） |
| 传输进度队列 | 32 条 | 合并同一条目的进度更新 |

任何队列都不能用无界 `mpsc::unbounded`。这是硬性要求。

---

## 6. 错误模型

### 分类

```rust
pub enum ErrorKind {
    Auth,       // 认证失败、MFA 超时、密钥被拒
    Network,    // 连不上、超时、断开、DNS 失败
    Protocol,   // 算法不匹配、握手失败、SFTP 版本不支持
    NotFound,   // 文件/会话不存在
    Invalid,    // 前端参数不合法
    Denied,     // 权限不足（SFTP permission denied）
    Internal,   // 我们的 bug
}
```

### 映射到前端

```rust
#[derive(Serialize)]
pub struct AppError {
    kind: ErrorKind,        // 前端可以 switch
    message: String,        // 用户可读，中文
    detail: Option<String>, // 技术细节，折叠显示
}
```

**message 要能直接展示给用户**，不要写 `io::ErrorKind::ConnectionRefused`。写"连接被拒绝，目标端口 22 可能没开 SSH 服务"。`detail` 里才放原始错误。

### 错误不吞

禁止 `let _ = do_something();`。至少在 `tracing::warn!` 里留一条。吞掉错误的代价是用户看到"没反应"。

---

## 7. 启动流程

```
1. main() 
2. 单实例检查（tauri-plugin-single-instance）
   └ 已有实例？→ 聚焦它，转发 argv（支持 `remotedog ssh://user@host`）→ 退出
3. 初始化 tracing（写到 app_data/logs/，按天轮转）
4. 加载配置（SQLite via rusqlite，app_data/remotedog.db）
5. 创建主窗口（先显示，别等数据）
6. 前端挂载 → 请求"最近连接"→ 渲染空态
7. 用户操作 → 建会话
```

**启动性能要求：冷启动到可交互 < 800ms。**
不要在第 5 步之前做任何磁盘扫描、密钥库加载、ssh_config 解析。这些应该在需要时才做，或后台做。

---

## 8. 配置文件位置

| 平台 | 路径 |
|---|---|
| Windows | `%APPDATA%\RemoteDog\` |
| macOS | `~/Library/Application Support/RemoteDog/` |
| Linux | `~/.config/remotedog/` |

```
remotedog.db        SQLite：最近连接、设置、known_hosts 缓存
logs/               日志，按天轮转，保留 7 天
keys/               用户导入的私钥（如果选择托管）
```

**凭据不进这些文件**，进系统钥匙串（`keyring` crate）。db 里只存 key 的名字。

---

## 9. 新增一个模块的检查清单

1. 它属于哪一层？能不能放进现有模块？
2. 它的依赖方向对吗？（不能反向、不能横跨）
3. 它有没有 IO？有就放 `ssh/` `sftp/` `pty/` `serial/`，没有就考虑 `term/`
4. 它需不需要过 IPC？要的话先去 `docs/02` 加契约
5. 它有没有超过 1ms 的同步计算？有的话确认跑在 runtime 而不是主线程
6. 它的错误能不能分类到 `ErrorKind`？
7. 写单测。纯逻辑的一定要写
