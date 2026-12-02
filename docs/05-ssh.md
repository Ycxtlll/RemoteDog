# 05 · SSH

> `russh` 是纯 Rust 实现，原生支持密码、公钥、keyboard-interactive、OpenSSH 证书、agent 转发、PPK。
> 这篇讲怎么把它接成一个能用、能报错、能排查的连接层。

---

## 1. 连接的基本形状

```rust
use russh::{client, ChannelMsg};

pub async fn connect(req: &OpenRequest) -> Result<Handle, AppError> {
    let config = Arc::new(client::Config {
        keepalive_interval: req.keepalive_ms.map(Duration::from_millis),
        keepalive_max: 3,
        inactivity_timeout: None,          // 不要设，会误杀长时间运行的命令
        ..Default::default()
    });

    // 1. TCP（可能经过代理，见 §5）
    let stream = open_transport(req).await?;

    // 2. 协议握手 + host key 校验（见 §4）
    let handler = SshHandler::new(req.host.clone(), host_key_verifier);
    let mut session = client::connect_stream(config, stream, handler).await
        .map_err(|e| map_russh_error(e, &req.host))?;

    // 3. 认证（见 §3）
    authenticate(&mut session, req).await?;

    Ok(session)
}
```

**`inactivity_timeout` 千万别设。** 用户跑一个 30 分钟的 `mysqldump`，设了超时就会被断开，且现场没有任何线索。

---

## 2. 开一个 shell 会话

```rust
pub async fn open_shell(handle: Handle, cols: u16, rows: u16, env: &[(String,String)])
    -> Result<Channel<client::Msg>, AppError>
{
    let mut ch = handle.channel_open_session().await?;

    // 环境变量必须在 pty 之前请求
    for (k, v) in env {
        let _ = ch.set_env(false, k.as_str(), v.as_str()).await;  // 失败不致命
    }

    ch.request_pty(false, "xterm-256color", cols as u32, rows as u32, 0, 0, &[]).await?;
    ch.request_shell(true).await?;

    Ok(ch)
}
```

`request_pty` 的字符串参数是 `TERM`。默认 `xterm-256color`，因为我们的渲染器支持 256 色。

`env` 里的 `LANG` 要注意：远端如果只支持 `C` locale，中文会显示成 `?`。可以在设置里让用户指定。

---

## 3. 认证矩阵

### 3.1 五种方式，按优先级

```rust
async fn authenticate(session: &mut client::Handle<SshHandler>, req: &OpenRequest)
    -> Result<(), AppError>
{
    match &req.auth {
        AuthSpec::Password => {
            let pw = ask_password(&req.host).await?;          // 见 3.2
            session.authenticate_password(&req.username, pw).await?;
        }
        AuthSpec::Key { key_ref } => {
            let key = creds::load_key(key_ref).await?;        // 从钥匙串解密
            let key = if key.is_encrypted() {
                let pass = ask_passphrase(&key.fingerprint()).await?;
                key.decrypt(pass)?
            } else { key };

            let hash = session.best_supported_rsa_hash().await?
                .flatten();
            session.authenticate_publickey(&req.username, PrivateKeyWithHashAlg::new(Arc::new(key), hash)).await?;
        }
        AuthSpec::Agent => {
            let mut agent = creds::connect_agent().await?;    // SSH_AUTH_SOCK 或 Windows named pipe
            let identities = agent.request_identities().await?;
            let mut authed = false;
            for id in identities {
                if let Ok(true) = session.authenticate_publickey_with(&req.username, id, None, &mut agent).await {
                    authed = true;
                    break;
                }
            }
            if !authed { return Err(AppError::auth("agent 里没有可用的密钥")); }
        }
        AuthSpec::KeyboardInteractive => { keyboard_interactive(session, req).await?; }
    }
    Ok(())
}
```

### 3.2 密码提示不能阻塞 runtime

密码是异步跟用户要的。用一个 oneshot：

```rust
async fn ask_password(host: &str) -> Result<String, AppError> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let prompt_id = PROMPTS.register(tx);                 // 全局 prompt 注册表
    emit_prompt_request(PromptRequest {
        id: prompt_id.clone(),
        kind: PromptKind::Password,
        title: format!("{host} 需要密码"),
        echo: false,
        ..Default::default()
    });
    // 60 秒超时，用户不填就放弃
    tokio::time::timeout(Duration::from_secs(60), rx).await
        .map_err(|_| AppError::auth("密码输入超时"))?
        .map_err(|_| AppError::auth("已取消"))
}
```

**密码用完立即清零**：

```rust
use zeroize::Zeroize;
let mut pw = pw;
let result = session.authenticate_password(&user, &pw).await;
pw.zeroize();
result?;
```

### 3.3 keyboard-interactive（MFA 的关键）

服务器可能发多轮提问。必须支持循环：

```rust
async fn keyboard_interactive(session, req) -> Result<(), AppError> {
    let mut resp = session.authenticate_keyboard_interactive_start(&req.username, None::<String>).await?;
    loop {
        match resp {
            client::AuthResult::Success => return Ok(()),
            client::AuthResult::Failure { remaining_methods, .. } => {
                return Err(AppError::auth(format!("认证失败，服务器还支持：{remaining_methods:?}")));
            }
            client::AuthResult::Partial => unreachable!(),
        }
    }
}
```

实际用 russh 时，要配合 `Handler::auth_banner` 和内部的 kbd-interactive 回调。russh 的 API 允许在 `Handler` 里拿到 prompt 并返回响应：

```rust
impl client::Handler for SshHandler {
    async fn auth_keyboard_interactive(
        &mut self, user: &str, submethods: &str, response: Option<Response<'_>>,
    ) -> Result<client::AuthResult, russh::Error> {
        match response {
            Some(Response::AuthInfo { name, instruction, prompts, .. }) => {
                // 每个 prompt 弹一次输入框（第一个通常是密码，第二个是验证码）
                let mut answers = Vec::with_capacity(prompts.len());
                for p in prompts {
                    answers.push(ask_generic(&p.prompt, p.echo).await);
                }
                Ok(client::AuthResult::Success)  // 实际返回需要构造继续消息
            }
            _ => Ok(client::AuthResult::Success),
        }
    }
}
```

**具体 API 以 `russh` 0.65 的 `client::Handler` 为准**。写代码时对照 docs.rs，不要照抄本文——这块 API 演进较快。

### 3.4 认证失败的报错要准

| 情况 | 用户看到 |
|---|---|
| 服务器只接受 publickey | "服务器不接受密码登录，请换成密钥" |
| 密码错 | "密码错误" |
| 密钥没被接受 | "服务器拒绝了这把密钥，可能是没加到 authorized_keys" |
| agent 里没密钥 | "SSH agent 里没有可用密钥" |
| 超出尝试次数 | "尝试次数过多，服务器断开连接" |

`russh` 的 `remaining_methods` 能告诉你服务器还支持什么，用它来生成建议。

---

## 4. host key 校验

### 4.1 为什么必须做

不做 host key 校验等于放弃中间人防护。这不是"可选的安全加固"，是 SSH 的基本前提。

### 4.2 Handler 里校验

```rust
impl client::Handler for SshHandler {
    async fn check_server_key(&mut self, key: &russh::keys::PublicKey) -> Result<bool, russh::Error> {
        let fingerprint = key.fingerprint(russh::keys::HashAlg::Sha256).to_string();
        let key_type = key.algorithm().as_str().to_string();
        let key_b64 = key.to_openssh()?;
        let host_id = format!("[{}]:{}", self.host, self.port);

        match known_hosts::lookup(&host_id, &key_type) {
            KnownHost::Match(stored) if stored == key_b64 => Ok(true),

            KnownHost::Match(_) => {
                // ★ 严重：host key 变了，可能是中间人，也可能是服务器重装
                let accepted = ask_host_key_changed(&self.host, &fingerprint, &stored_fp).await;
                if accepted { known_hosts::replace(&host_id, &key_type, &key_b64); Ok(true) }
                else { Ok(false) }
            }

            KnownHost::NotFound => {
                let accepted = ask_host_key_new(&self.host, &fingerprint, &key_type).await;
                if accepted { known_hosts::append(&host_id, &key_type, &key_b64); Ok(true) }
                else { Ok(false) }
            }
        }
    }
}
```

`check_server_key` 是 `async`，所以可以 `await` 用户确认。这是 russh 相比 ssh2 好用的一点。

### 4.3 known_hosts 格式

```
[example.com]:2222 ssh-ed25519 AAAAC3Nza...
example.com,10.0.0.1 ssh-rsa AAAAB3Nza...
|1|base64hash|base64salt ssh-ed25519 AAAAC3...
```

三件事要处理：

1. **非 22 端口要方括号**：`[host]:port`
2. **一行可以有多个 host**（逗号分隔），匹配任意一个即可
3. **hash 格式**（`|1|`）：用 HMAC-SHA1 计算，不能直接字符串比对

读写 `~/.ssh/known_hosts` 要**加文件锁**，因为用户可能同时开着 `ssh` 命令行。用 `fs2` 或者写完 rename。

**不要覆盖整个文件**。追加时按行处理，保留原有注释和格式。

### 4.4 用户拒绝时

返回 `Ok(false)` → russh 会返回错误。要把它映射成明确的 `ErrorKind::Auth`，消息是"你拒绝了服务器的主机密钥"。

---

## 5. 代理

三种，实现路径完全不同，不要试图用一个 trait 包住。

### 5.1 HTTP CONNECT

```rust
async fn http_connect(proxy: &ProxySpec, target: &str, port: u16) -> Result<TcpStream, AppError> {
    let mut s = TcpStream::connect((proxy.host.as_str(), proxy.port)).await?;
    let auth = proxy.credentials.as_ref()
        .map(|(u, p)| format!("Proxy-Authorization: Basic {}\r\n", base64(format!("{u}:{p}"))))
        .unwrap_or_default();
    write!(s, "CONNECT {target}:{port} HTTP/1.1\r\nHost: {target}:{port}\r\n{auth}\r\n").await?;
    let mut buf = vec![0u8; 1024];
    let n = s.read(&mut buf).await?;
    let head = String::from_utf8_lossy(&buf[..n]);
    if !head.starts_with("HTTP/1.1 200") && !head.starts_with("HTTP/1.0 200") {
        return Err(AppError::network(format!("代理拒绝连接：{}", head.lines().next().unwrap_or(""))));
    }
    Ok(s)
}
```

**坑**：响应头可能跨多个 TCP 包。严格实现要读到 `\r\n\r\n` 为止。上面的简化版对大多数代理够用，但遇到慢代理会误判。

### 5.2 SOCKS5

握手三步：方法协商 → 认证（如果需要）→ CONNECT 请求。

```rust
// 1. 问候：VER=5, NMETHODS, METHODS
s.write_all(&[0x05, 0x01, 0x00]).await?;      // 只要 "无认证"
let mut r = [0u8; 2];
s.read_exact(&mut r).await?;
if r[1] == 0xFF { return Err(AppError::network("代理要求认证，暂不支持")); }

// 2. CONNECT：VER, CMD=1, RSV, ATYP=3(域名), LEN, DOMAIN, PORT
let mut req = vec![0x05, 0x01, 0x00, 0x03, target.len() as u8];
req.extend_from_slice(target.as_bytes());
req.extend_from_slice(&port.to_be_bytes());
s.write_all(&req).await?;

let mut resp = [0u8; 4];
s.read_exact(&mut resp).await?;
if resp[1] != 0x00 { return Err(AppError::network(format!("SOCKS5 连接失败，错误码 {}", resp[1]))); }
// 还要读掉 BND.ADDR + BND.PORT，长度取决于 ATYP
```

或者直接用 `tokio-socks` crate，省事。

### 5.3 ProxyCommand

起子进程，把它的 stdin/stdout 当 stream：

```rust
let mut child = tokio::process::Command::new("sh")
    .arg("-c").arg(&cmd)
    .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;

struct ProcStream { stdin: ChildStdin, stdout: ChildStdout }
impl AsyncRead for ProcStream { ... }
impl AsyncWrite for ProcStream { ... }
```

Windows 上 `sh` 要用 `cmd /c` 或者检测 git bash。这是个平台差异点，要单独处理。

**ProxyCommand 的安全提示**：它执行的是用户配置的任意命令。UI 上要明确标注"这会执行本地命令"，并从 `~/.ssh/config` 导入时保留原样、不静默执行。

---

## 6. 跳板链

不是 `ProxyJump` 走一遍。每一跳都要独立完成「TCP → 握手 → 认证 → 开 direct-tcpip channel」。

```rust
pub async fn connect_chain(hops: &[ChainHop], target: &OpenRequest) -> Result<Handle, AppError> {
    if hops.is_empty() { return connect_direct(target).await; }

    // 第一跳：正常连
    let mut session = connect_direct(&hops[0]).await?;

    // 中间跳：用上一跳的 direct-tcpip 作为传输层
    for hop in &hops[1..] {
        let ch = session.channel_open_direct_tcpip(&hop.host, hop.port as u32, "127.0.0.1", 0).await
            .map_err(|e| AppError::network(format!("第 {} 跳建立隧道失败：{e}", idx)))?;
        let stream = ChannelStream::new(ch);          // 把 channel 包成 AsyncRead+AsyncWrite
        session = client::connect_stream(config.clone(), stream, handler_for(hop)).await?;
        authenticate(&mut session, hop).await
            .map_err(|e| AppError::auth(format!("第 {} 跳（{}）认证失败：{}", idx, hop.host, e.message)))?;
    }

    // 最后一跳：开隧道到目标
    let ch = session.channel_open_direct_tcpip(&target.host, target.port as u32, "127.0.0.1", 0).await?;
    client::connect_stream(config, ChannelStream::new(ch), handler_for(target)).await
}
```

### 6.1 报错要说清是第几跳

用户配了三跳，第二跳密码错了，必须告诉他"第 2 跳（bastion-2）认证失败"，而不是笼统的"连接失败"。

每跳的状态要发 `session://state` 事件，前端显示进度：

```
正在连接 bastion-1... ✓
正在连接 bastion-2... ✗ 认证失败
```

### 6.2 每跳的 host key 都要校验

不要因为"在隧道里"就跳过。中间人可以在任意一跳注入。

---

## 7. 连接复用

同一个 host 开终端 + SFTP + 端口转发，应该共享一条 SSH 连接。

```rust
pub struct ConnectionPool {
    // (host, port, user, auth_fingerprint) → 连接
    entries: DashMap<ConnKey, Arc<SharedSession>>,
}

pub struct SharedSession {
    handle: Handle,
    refcount: AtomicUsize,
    last_used: AtomicI64,
}
```

**规则**：

- 开新会话时先查池，命中就 `refcount += 1`
- 会话关闭时 `refcount -= 1`，减到 0 后**延迟 30 秒**再真正断开（避免用户关掉终端立刻开 SFTP 又重新登录）
- 认证参数变了（换密钥、换密码）不复用
- 池里最多 16 条，超了淘汰最久未用的

**坑**：SFTP 关掉不能把终端弄断。这靠 refcount 保证，但要注意 panic 路径也要减引用——用 `Drop` 实现。

---

## 8. 端口转发

### 8.1 本地转发（-L）

```rust
// 监听本地端口
let listener = TcpListener::bind(("127.0.0.1", local_port)).await?;
loop {
    let (mut inbound, peer) = listener.accept().await?;
    let ch = handle.channel_open_direct_tcpip(&remote_host, remote_port as u32, "127.0.0.1", 0).await?;
    tokio::spawn(async move {
        let mut outbound = ChannelStream::new(ch);
        let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
    });
}
```

### 8.2 状态上报

前端要能看到每条转发的连接数、字节数。用一个计数器，每秒发一次事件。

### 8.3 端口占用

`bind` 失败要给出明确错误："本地端口 3306 已被占用"。不要笼统报"启动失败"。

---

## 9. 错误映射

```rust
fn map_russh_error(e: russh::Error, host: &str) -> AppError {
    match e {
        russh::Error::IO(io) => match io.kind() {
            ErrorKind::ConnectionRefused => AppError::network(format!("{host} 拒绝连接，SSH 服务可能没开")),
            ErrorKind::TimedOut => AppError::network(format!("连接 {host} 超时")),
            ErrorKind::NotFound => AppError::network(format!("找不到主机 {host}")),
            _ => AppError::network(format!("连接 {host} 失败：{io}")),
        },
        russh::Error::NoCommonKexAlgo => AppError::protocol("服务器不支持任何共同的密钥交换算法"),
        russh::Error::NoCommonCipher => AppError::protocol("服务器不支持任何共同的加密算法"),
        russh::Error::KeyChanged { .. } => AppError::auth("服务器主机密钥已变更，可能是中间人或服务器重装"),
        other => AppError::internal(format!("SSH 错误：{other}")),
    }
}
```

**不要把所有错误都塞进「连接失败」**。用户排查问题时，错误信息就是他唯一的线索。

---

## 10. 已知坑

| 坑 | 表现 | 解决 |
|---|---|---|
| 设了 `inactivity_timeout` | 长命令被莫名中断 | 不设 |
| `env` 在 `request_pty` 之后发 | 环境变量不生效 | 顺序反了 |
| 跳板链没做 host key 校验 | 中间人可注入 | 每跳都校验 |
| known_hosts 没加锁 | 和命令行 ssh 同时写导致文件损坏 | 文件锁 + 原子替换 |
| 密码没清零 | 内存里长期残留明文 | `zeroize` |
| 复用池不判认证参数 | 换了密钥还用旧连接 | key 里带上认证指纹 |
| 复用池 refcount 漏减 | 连接永远不断，服务器连接数打满 | `Drop` + panic 安全 |
| 代理响应跨包 | 慢代理下误判失败 | 读到 `\r\n\r\n` |
| `-L` 端口占用报"启动失败" | 用户不知道是端口冲突 | 单独映射 `AddrInUse` |
