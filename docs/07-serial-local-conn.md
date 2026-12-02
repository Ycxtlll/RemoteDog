# 07 · 串口 / 本地终端 / 连接管理

> 三块相对独立的模块，放在一篇里。共同点：都不走 SSH，但共用同一套终端引擎和帧协议。

---

## 一、串口

### 1. 为什么串口也要走 TermEngine

串口设备（路由器、开发板、传感器）输出的也是带 ANSI 转义序列的字节流。用同一套 `TermEngine` 意味着：

- 颜色、光标、清屏、滚动全部免费
- 帧协议不用改
- 前端渲染器不用改

唯一不同的是**字节来源**：从 `serialport::SerialPort` 而不是 SSH channel。

### 2. 枚举

```rust
pub fn list_ports() -> Vec<PortInfo> {
    serialport::available_ports()
        .unwrap_or_default()          // 枚举失败不要 panic，返回空
        .into_iter()
        .map(|p| PortInfo {
            name: p.port_name,                                    // "COM3" / "/dev/ttyUSB0"
            kind: match p.port_type {
                SerialPortType::UsbPort(info) => PortKind::Usb {
                    vid: info.vid, pid: info.pid,
                    product: info.product,
                    serial: info.serial_number,
                },
                SerialPortType::BluetoothPort => PortKind::Bluetooth,
                SerialPortType::PciPort => PortKind::Pci,
                SerialPortType::Unknown => PortKind::Unknown,
            },
        })
        .collect()
}
```

**USB 设备的 product 和 vid/pid 要展示给用户**。`COM3` 和 `COM4` 分不清哪个是开发板，但 `FTDI FT232R (0403:6001)` 一眼就知道。

### 3. 配置与打开

```rust
pub struct SerialConfig {
    pub port: String,
    pub baud: u32,           // 9600 / 115200 / 1500000...
    pub data_bits: u8,       // 5..8
    pub stop_bits: u8,       // 1 / 2
    pub parity: Parity,      // None | Odd | Even
    pub flow: FlowControl,   // None | RtsCts | XonXoff
    pub local_echo: bool,    // 本地回显，见 5
}
```

```rust
let port = serialport::new(&cfg.port, cfg.baud)
    .data_bits(cfg.data_bits.into())
    .stop_bits(cfg.stop_bits.into())
    .parity(cfg.parity.into())
    .flow_control(cfg.flow.into())
    .timeout(Duration::from_millis(50))
    .open()?;
```

**波特率枚举要给常用值**，但允许自定义。有些设备用 250000、921600 这种。

### 4. 读写

```rust
// 读
loop {
    match port.read(&mut buf) {
        Ok(0) => continue,
        Ok(n) => engine.feed(&buf[..n]),
        Err(e) if e.kind() == ErrorKind::TimedOut => continue,   // 正常，没数据
        Err(e) if e.kind() == ErrorKind::BrokenPipe => break,    // 设备拔了
        Err(e) => { report(e); break; }
    }
}
```

**超时是正常情况，不是错误。** 设 50ms 超时轮询，不要设 0（会 busy loop）也不要设很大（Ctrl+C 响应会延迟）。

### 5. 本地回显

串口设备和 Unix 终端不一样：**它不做行编辑、不回显**。

如果用户敲 `ls`，设备收到的是 `ls`，但它不一定回显。所以需要选项：

- `local_echo = true`：用户输入的字节**同时**发给设备**和**本地终端引擎，这样屏幕上有显示
- `local_echo = false`：只发给设备，靠设备自己回显

默认应该是 `true`，因为大多数嵌入式设备没有行编辑。

另外还要处理退格：设备端可能不处理 `\x7f`，用户按退格只会在屏幕上删掉字符，设备那边还是原样。这是串口调试的常见困惑，UI 上给个说明。

### 6. 热插拔

设备拔掉时：
- `read` 返回错误 → 会话进入 `Failed`，消息是"串口设备已断开"
- 不要自动重连（设备可能换成另一台了）
- 提供"重新打开"按钮

设备插上时：
- 后端不主动发现（会浪费 CPU）
- 用户点"刷新端口列表"时重新枚举

### 7. YMODEM

YMODEM 是串口传文件的协议：1024 字节块 + CRC16 + ACK/NAK 握手。

```rust
pub async fn ymodem_send(port: &mut SerialPort, path: &Path, progress: impl Fn(u64, u64)) -> Result<()> {
    let data = tokio::fs::read(path).await?;
    // 1. 等接收方发 'C'（0x43）
    wait_for(port, 0x43)?;
    // 2. 发文件名包（块号 0）
    send_block(port, 0, &file_header(name, data.len()))?;
    // 3. 逐块发，每块等 ACK
    for (i, chunk) in data.chunks(1024).enumerate() {
        send_block(port, (i + 1) as u8, chunk)?;
        wait_for(port, 0x06)?;              // ACK
    }
    // 4. 发 EOT 结束
    send_eot(port)?;
}
```

**这条通路上不能有其他数据**。用户开 YMODEM 传输时，要锁定终端输入（否则敲键盘会破坏协议）。UI 上显示"传输中，键盘已锁定"。

**CRC16-CCITT** 用查表法，不要逐位算。

### 8. 串口的已知坑

| 坑 | 表现 | 解决 |
|---|---|---|
| 超时设成 0 | CPU 100%，风扇狂转 | 50ms 轮询 |
| 超时设成很大 | Ctrl+C 半秒才响应 | 同上 |
| 不做本地回显 | 用户以为键盘坏了 | 默认开 |
| 拔设备没处理 | 进程崩或卡死 | 捕获错误转 Failed |
| YMODEM 时没锁输入 | 传输总是失败 | 锁定键盘 |
| 波特率错 | 满屏乱码 | 提示常见值，允许自定义 |

---

## 二、本地终端

### 1. 走 portable-pty

```rust
use portable_pty::{native_pty_system, CommandBuilder, PtySize};

let pty = native_pty_system().openpty(PtySize {
    rows, cols,
    pixel_width: 0, pixel_height: 0,     // 0 表示不关心像素
})?;

let mut cmd = CommandBuilder::new(program);
cmd.args(args);
cmd.cwd(home_dir());
cmd.env("TERM", "xterm-256color");

let child = pty.slave.spawn_command(cmd)?;
let mut reader = pty.master.try_clone_reader()?;
let mut writer = pty.master.take_writer()?;
```

Windows 上 `portable-pty` 自动用 ConPTY（Win10 1809+）。老系统会退回 winpty，但我们已经不支持老系统了。

### 2. Shell 发现

```rust
pub fn discover_shells() -> Vec<ShellInfo> {
    #[cfg(windows)]
    {
        vec![
            ShellInfo { id: "powershell", name: "Windows PowerShell", path: "powershell.exe" },
            ShellInfo { id: "pwsh",       name: "PowerShell 7",       path: "pwsh.exe" },
            ShellInfo { id: "cmd",        name: "命令提示符",          path: "cmd.exe" },
            // WSL 发行版：跑 `wsl -l -q` 解析
        ]
    }
    #[cfg(unix)]
    {
        // 读 /etc/shells，加 $SHELL
    }
}
```

**WSL 发行版要动态列**：

```bash
wsl.exe -l -q
```

输出是 UTF-16LE（Windows 的坑），要按 UTF-16 解码，否则会看到乱码和空字符。

启动：`wsl.exe -d <distro> --cd ~`

### 3. ConPTY 的性能天花板

**Windows 本地终端大约 1.7 MiB/s，这是 ConPTY 的限制，不是我们的问题。**

对比：SSH 直连能到 80+ MiB/s（因为我们不经过 ConPTY）。所以：

- 本地 PowerShell 里 `type` 大文件会卡 → 正常，Windows Terminal 也一样
- SSH 里 `cat` 大文件很流畅 → 这才是我们优化的目标

**不要在本地终端上去优化吞吐，那是白费力气。**

### 4. 目录跟踪

PowerShell / WSL 要输出 OSC 7 才能让 SFTP 跟随。需要注入一小段 profile 或者 prompt hook。

一期：**不做自动注入**。只在 UI 上给一个"如何启用目录跟踪"的帮助链接。

### 5. 子进程退出

```rust
Event::ChildExit(status) => {
    // shell 自己 exit 了（用户敲 exit，或者崩溃）
    session.set_closed(ExitReason::ProcessExited(status));
}
```

不要在这个时候 kill 整个会话——用户可能想看最后的输出。UI 上显示"进程已退出（代码 0）"并保留屏幕内容。

---

## 三、连接管理（极简版）

### 1. 为什么不做 Vault

Netcatty 的 Vault 有分组树、标签、三视图、拖拽排序、导入导出、云同步——那是一整套资产管理系统。你说了不需要。

但**完全不做也不行**：用户总得有个地方看到"我连过哪些机器"。

所以做一个最小形态：**地址栏直连 + 最近历史 + 读 ssh_config**。

### 2. 地址栏

支持这几种输入：

| 输入 | 解析结果 |
|---|---|
| `user@host` | ssh，端口 22 |
| `user@host:2222` | ssh，端口 2222 |
| `host` | 用当前用户名 |
| `ssh://user@host:22` | URI 形式 |
| `COM3` | 串口 |
| `local:ps` | 本地 PowerShell |

解析在 Rust 做（`conn/parse.rs`），前端只管把字符串发过去。

### 3. 最近历史

```sql
CREATE TABLE recent_conn (
    id          TEXT PRIMARY KEY,
    label       TEXT NOT NULL,
    protocol    TEXT NOT NULL,
    host        TEXT NOT NULL,
    port        INTEGER NOT NULL,
    username    TEXT NOT NULL,
    last_used   INTEGER NOT NULL,
    use_count   INTEGER NOT NULL DEFAULT 1,
    UNIQUE(protocol, host, port, username)
);
```

同一个 `user@host:port` 重复连接只更新 `last_used` 和 `use_count`，不新增行。

**不存密码**。密码在系统钥匙串里，key 是 `remotedog://{protocol}/{user}@{host}:{port}`。

### 4. ssh_config 解析

支持这些字段就够了：

| 字段 | 用途 |
|---|---|
| `Host` | 别名（可以有多个模式） |
| `HostName` | 真实地址 |
| `User` | 用户名 |
| `Port` | 端口 |
| `IdentityFile` | 私钥路径 |
| `ProxyJump` | 跳板链 |
| `ProxyCommand` | 代理命令 |

**不要做完整的 ssh_config 支持**。通配符 `Host *` 的继承规则很复杂（`Host a *` 匹配什么），一期只处理精确匹配和简单的 `*` 兜底。

解析结果**只读展示，不写入**。用户想改去改文件本身。

```rust
pub fn parse_ssh_config(text: &str) -> Vec<ParsedHost> {
    // 逐行，跳过注释和空行
    // "Host a b c" 开始一个新块
    // 其他 "Key Value" 填进当前块
    // 最后把每个 Host 展开成 ParsedHost
}
```

### 5. 密码存储

```
Windows  → 凭据管理器（keyring crate）
macOS    → Keychain
Linux    → Secret Service（gnome-keyring / KWallet）
```

keyring 不可用时（比如 Linux 没装 keyring 守护进程）：
- 明确告诉用户"密码无法保存"
- 不要静默降级到明文文件

### 6. 已知坑

| 坑 | 表现 | 解决 |
|---|---|---|
| 地址栏解析在前端做 | 前后端规则不一致 | 只在 Rust 做 |
| 最近列表不去重 | 同一个 host 几十条 | UNIQUE 约束 |
| ssh_config 通配符做太复杂 | 引出一堆边界 bug | 一期只做精确匹配 |
| keyring 失败静默降级 | 密码明文落盘 | 明确报错 |
| WSL 输出按 UTF-8 解 | 中文发行版名乱码 | 按 UTF-16LE 解 |
