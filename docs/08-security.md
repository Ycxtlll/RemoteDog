# 08 · 安全

> 性能问题是慢，安全问题是漏。这篇列的每一条都要能在代码里找到对应实现。

---

## 1. 威胁模型

先明确"谁可能攻击我们"，不然安全设计没有靶子。

| 攻击者 | 能力 | 能造成什么 |
|---|---|---|
| **恶意 SSH 服务器** | 返回任意终端输出、任意 SFTP 文件名/权限、任意错误信息 | 终端渲染异常、前端崩溃、路径穿越写文件 |
| **恶意网页**（WebView 里被注入脚本） | 能调所有 IPC 命令 | 如果凭据过了 IPC，就能偷走 |
| **本地其他进程** | 能读文件系统、能读进程内存（同用户权限） | 如果密码落盘明文，就能读走 |
| **网络中间人** | 能改 TCP 流 | 不校验 host key 就能劫持 |
| **用户粘贴的内容** | 任意文本 | 粘贴到终端 = 执行命令（这是用户意图，不算攻击，但要确认） |

**不在范围内**：物理接触（能拆你硬盘的人）、提权漏洞（那是 OS 的事）、供应链攻击（我们自己管好依赖）。

---

## 2. 信任边界

```
┌──────────────────────────────────────────────┐
│ 受信区：Rust 进程                             │
│  · 私钥、密码、口令、token                     │
│  · host key 校验逻辑                          │
│  · 日志脱敏                                   │
│  · 路径规范化                                 │
└──────────────────┬───────────────────────────┘
                   │  IPC（只过数据，不过凭据）
┌──────────────────┴───────────────────────────┐
│ 不可信区：WebView                             │
│  · 第三方 npm 依赖                            │
│  · 终端内容（来自远端）                        │
│  · 用户输入                                   │
└──────────────────────────────────────────────┘
```

**推论**：WebView 里的一切都当作可能被攻破。它拿不到凭据，拿到也做不了什么（最多捣乱自己的显示）。

---

## 3. 凭据流（最重要的一条）

### 3.1 单向规则

```
TS ──→ Rust    hostId、用户当场敲的密码（一次性）
Rust ──→ TS    永不返回：privateKey / passphrase / password / token
               只返回：label、算法、公钥指纹
```

### 3.2 实现检查点

| 位置 | 该做什么 | 检查方法 |
|---|---|---|
| `commands/session.rs` 的 `OpenRequest` | `AuthSpec::Key` 里是 `key_ref`（钥匙串名），不是私钥 | grep 结构体定义 |
| `conn_recent_list` 返回 | 不含密码字段 | 看 serde 结构 |
| `creds/` 的所有 `pub fn` | 没有返回 `Vec<u8>` 私钥的 | 逐个看签名 |
| 前端 state | 不存密码 | 搜 `password` in `src/` |
| 前端输入框 | 提交后立即清空 | 看组件 |

### 3.3 内存里的凭据

```rust
use zeroize::{Zeroize, Zeroizing};

let mut password = prompt.await?;
let result = session.authenticate_password(&user, &password).await;
password.zeroize();      // 用完立刻清零
result?;
```

`Zeroizing<String>` 更保险——Drop 时自动清零，不会因为提前 return 而漏掉。

**`alacritty_terminal` 和 `russh` 内部会不会复制密码？** 会。你控制不了。但至少你自己这一层不要长期持有。

---

## 4. 密钥存储

### 4.1 三种模式

| 模式 | 做法 | 适用 |
|---|---|---|
| 引用路径（推荐） | 只记 `~/.ssh/id_ed25519` 的路径，用时读取 | 用户已有密钥管理习惯 |
| 托管到钥匙串 | 加密后存系统钥匙串 | 用户想要"随处可用" |
| 每次输入 | 不保存，用一次输一次 | 高安全场景 |

**默认是"引用路径"**。这样私钥始终在用户自己的 `~/.ssh/` 里，权限由 OS 管。

### 4.2 私钥文件权限

读取前检查：

```rust
#[cfg(unix)]
let mode = std::fs::metadata(path)?.permissions().mode();
if mode & 0o077 != 0 {
    return Err(AppError::invalid(format!(
        "{} 权限过宽（{:o}），私钥应该只有属主可读。请执行 chmod 600 {}",
        path.display(), mode & 0o777, path.display()
    )));
}
```

**不要自动 chmod**。改用户文件权限是侵入性操作，应该让用户自己决定。

Windows 上没这个概念，跳过。

### 4.3 支持的格式

- OpenSSH 新格式（`-----BEGIN OPENSSH PRIVATE KEY-----`）
- PEM（RSA/EC）
- PKCS#8
- PuTTY PPK（v2/v3，需要转换）

`russh` 的 `russh::keys::PrivateKey::from_openssh` 能处理前三种。PPK 需要 `putty` 相关 crate 转换。

**加密密钥（有 passphrase）** 要用 `decrypt`，失败时明确提示"口令错误"，不要吞成"密钥格式不支持"。

---

## 5. host key 校验

见 `docs/05-ssh.md` §4。这里只强调三条：

1. **每一跳都要校验**，包括跳板链中间跳
2. **首次连接必须问用户**，显示指纹（SHA256 base64，和 `ssh` 命令行格式一致）
3. **变更时必须是强警告**，不是普通提示。文案要说清"可能是中间人攻击，也可能是服务器重装"

指纹格式要和 OpenSSH 一致，用户才能拿去比对：

```
ED25519 key fingerprint is SHA256:xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx
```

---

## 6. IPC 攻击面

### 6.1 路径穿越（最容易被忽略）

SFTP 返回的文件名可能包含 `..` 或绝对路径：

```rust
// 攻击者构造的文件名："../../../../etc/cron.d/evil"
let local = Path::new(&download_dir).join(&entry.name);
// → /home/user/Downloads/../../../../etc/cron.d/evil
```

防护：

```rust
fn safe_join(base: &Path, name: &str) -> Result<PathBuf, AppError> {
    // 1. 拒绝包含路径分隔符的名字
    if name.contains('/') || name.contains('\\') || name == ".." || name == "." {
        return Err(AppError::invalid(format!("非法文件名：{name}")));
    }
    // 2. 规范化后确认还在 base 下
    let full = base.join(name);
    let canon = full.canonicalize().unwrap_or(full.clone());
    if !canon.starts_with(base) {
        return Err(AppError::invalid("路径越界"));
    }
    Ok(full)
}
```

**Windows 还要额外拒绝**：`CON`、`PRN`、`AUX`、`NUL`、`COM1..9`、`LPT1..9`、结尾的点或空格、`:`。

### 6.2 参数上限

每个命令都要检查：

```rust
const MAX_PATH: usize = 4096;
const MAX_BATCH: usize = 10_000;
const MAX_TEXT_FILE: usize = 2 * 1024 * 1024;
const MAX_ENTRIES: usize = 50_000;
const MAX_SEARCH_RESULTS: usize = 10_000;
const MAX_TRANSFER_CONCURRENCY: u8 = 16;
const MAX_SCROLLBACK: usize = 1_000_000;
```

写一个宏或者 helper，别每条命令手写一遍。

### 6.3 资源上限（防"打爆"）

| 资源 | 上限 | 超了怎么办 |
|---|---|---|
| 单帧 IPC 载荷 | 1 MB | 拆帧 |
| 待发帧队列 | 2 帧 | 暂停读源 |
| 单会话 scrollback | 可配，默认 1 万行 | 滚动丢弃最旧 |
| 传输并发 | 16 | 拒绝 |
| 日志单文件 | 10 MB，轮转 | 新建文件 |
| 终端搜索 | 1 万条结果 | 截断并提示 |

**没有上限的 `Vec` / `HashMap` 增长，都是潜在的内存耗尽。**

---

## 7. 终端内容的处理

### 7.1 canvas 是安全红利

终端里打印 `<img src=x onerror=alert(1)>`：

- **DOM renderer**：必须严格转义，任何遗漏都是 XSS
- **canvas**：画出来就是一串字符，没有任何执行可能

**所以永远不要为了"方便"改成 `innerHTML` 渲染终端内容。**

### 7.2 OSC 52（远端写剪贴板）

`\x1b]52;c;base64\x07` 能让远端往你剪贴板写东西。

**默认必须禁用。** 开启时：
- 设置里明确开关，默认关
- 每次触发时弹确认（或者至少限制长度）

### 7.3 超链接（OSC 8）

终端里的链接 `\x1b]8;;https://...\x07text\x1b]8;;\x07`。

点击时：
- 只允许 `http` / `https`
- **禁止 `javascript:`、`file:`、`data:`**
- 用系统浏览器打开，不要在 WebView 里打开

### 7.4 超长转义序列

恶意服务器可能发一个 10MB 的 CSI 序列。`alacritty_terminal` 内部有缓冲上限，但我们自己的解析（OSC 7 / 52）要单独加上限：

```rust
const MAX_OSC_LEN: usize = 4096;
if buf.len() > MAX_OSC_LEN { buf.clear(); return; }   // 丢弃超长序列
```

---

## 8. 日志脱敏

会话日志是明文写盘的，里面有用户敲过的命令——**可能包含密码**。

```rust
lazy_static! {
    static ref SECRET_PATTERNS: Vec<Regex> = vec![
        Regex::new(r"(?i)(password|passwd|pwd)\s*[=:]\s*\S+").unwrap(),
        Regex::new(r"(?i)--password[= ]\S+").unwrap(),
        Regex::new(r"(?i)mysql\s+-u\S+\s+-p\S+").unwrap(),
        Regex::new(r"AKIA[0-9A-Z]{16}").unwrap(),              // AWS key
        Regex::new(r"ghp_[0-9a-zA-Z]{36}").unwrap(),           // GitHub token
        Regex::new(r"-----BEGIN [A-Z ]*PRIVATE KEY-----").unwrap(),
    ];
}

pub fn redact(line: &str) -> String {
    let mut out = line.to_string();
    for p in SECRET_PATTERNS.iter() {
        out = p.replace_all(&out, |caps: &Captures| {
            format!("{} [已隐藏]", &caps[0].split_at(caps[0].len() / 3).0)
        }).to_string();
    }
    out
}
```

**脱敏不能保证 100%**，所以：
- 日志功能默认关闭
- 开启时提示"日志可能包含敏感信息"
- 日志文件权限设为只有自己可读

---

## 9. WebView 的加固

### 9.1 CSP

```html
<meta http-equiv="Content-Security-Policy"
      content="default-src 'self';
               script-src 'self';
               style-src 'self' 'unsafe-inline';
               img-src 'self' data:;
               connect-src 'self' ipc: http://ipc.localhost;
               object-src 'none';
               base-uri 'none';
               frame-ancestors 'none';">
```

`style-src` 的 `unsafe-inline` 是给 Tailwind 和动态样式留的。如果可能，改用 nonce。

### 9.2 禁用危险能力

```rust
// tauri.conf.json
"security": {
  "dangerousDisableAssetCspModification": false
}
```

不要开 `allowlist` 里用不到的能力。不要 `withGlobalTauri: true`（暴露整套 API 给页面）。

### 9.3 外部内容

SFTP 内置编辑器打开的文件可能是任意内容。Monaco 是安全的（渲染在自己的 DOM 里，不用 `dangerouslySetInnerHTML`）。但如果以后加 Markdown 预览，必须走 DOMPurify。

---

## 10. 审计检查清单

每次发布前过一遍：

- [ ] 搜 `unwrap()` 在 `commands/` 和 `session/` 里，应该为 0
- [ ] 搜 `password` / `private_key` / `passphrase` 在 `src/`（前端）里，只应该出现在输入框组件
- [ ] 搜 `invoke(` 在 `components/` 里，应该为 0
- [ ] 搜 `innerHTML` / `dangerouslySetInnerHTML`，应该为 0
- [ ] 所有 IPC 命令都有参数上限（对照 `docs/02` 检查）
- [ ] 所有 `Vec` 有容量上限
- [ ] 路径拼接都走 `safe_join`
- [ ] 日志脱敏规则覆盖了常见密码模式
- [ ] CSP 没有放宽
- [ ] 依赖清单里没有已知漏洞（`cargo audit` + `npm audit`）
- [ ] OSC 52 默认关闭
- [ ] host key 变更会强警告

---

## 11. 依赖安全

```bash
cargo audit          # Rust
npm audit            # 前端
```

**新增依赖前问四件事**：

1. 谁在维护？最近一次提交是什么时候？
2. 许可证能不能接受（GPL 会传染）？
3. 它拉进来多少个间接依赖？
4. 有没有更小、更专注的替代品？

`alacritty_terminal` 拉进来 ~40 个依赖，但它是核心，值得。
`左旋pad` 这种拉进来一堆东西只为对齐字符串的，不值得。
