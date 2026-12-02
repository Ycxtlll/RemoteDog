# 06 · SFTP

> Netcatty 的传输模块有 8627 行，是整个项目最大的单文件。这篇的目的是让你不要重蹈覆辙——一期把范围锁死。

---

## 1. 会话建立

SFTP 复用 SSH 连接，不重新登录。

```rust
pub async fn open_sftp(ssh: Arc<SharedSession>) -> Result<SftpId, AppError> {
    let channel = ssh.handle.channel_open_session().await?;
    channel.request_subsystem(true, "sftp").await?;
    let sftp = russh_sftp::client::SftpSession::new(channel.into_stream()).await?;
    // 记一条租约，保证 SSH 连接不会被回收
    let lease = ssh.acquire_lease();
    Ok(registry.insert(sftp, lease))
}
```

**关键**：`acquire_lease()` 让 SSH 连接的 refcount +1。SFTP 关掉时释放。没有这一步，用户关掉终端后连接被回收，SFTP 面板会突然失效。

---

## 2. 目录列表

### 2.1 基本流程

```rust
pub async fn list(&self, path: &str) -> Result<Vec<Entry>, AppError> {
    let mut rd = self.sftp.read_dir(path).await?;
    let mut out = Vec::with_capacity(64);

    while let Some(entry) = rd.next().await {
        let meta = entry.metadata();
        out.push(Entry {
            name: entry.file_name(),
            kind: classify(&meta),
            size: meta.size.unwrap_or(0),
            mtime: meta.mtime.unwrap_or(0) as i64,
            mode: meta.permissions.unwrap_or(0),
            owner: meta.uid.map(|u| u.to_string()),
            link_target: None,
        });
        if out.len() > MAX_ENTRIES { 
            return Err(AppError::invalid("目录超过 5 万项，请用命令行操作")); 
        }
    }

    sort_entries(&mut out, sort_spec);       // 在 Rust 排序
    Ok(out)
}
```

### 2.2 为什么排序必须在 Rust

一万个文件在 JS 里排序 + 过滤，加上 React 渲染，会明显卡顿。Rust 排序一万条不到 1ms。

**前端只负责虚拟滚动渲染可视的几十行。**

### 2.3 符号链接要标出来

`EntryKind::Symlink` 单独一类。目录列表里用不同颜色 + 箭标显示，点进去时跟随（如果目标是目录）。

**断链**（目标不存在）要能显示出来，不要让用户点了才知道。

### 2.4 隐藏文件

以 `.` 开头的默认不显示，但要有开关。这个过滤也在 Rust 做。

---

## 3. 传输队列（核心）

### 3.1 状态机

```
                enqueue
                   ↓
              ┌─────────┐
              │ Queued  │
              └────┬────┘
                   │ 拿到并发令牌
                   ↓
              ┌─────────┐   pause   ┌────────┐
              │ Running │──────────→│ Paused │
              └────┬────┘←──────────└────────┘
                   │      resume
        ┌──────────┼──────────┬──────────┐
        ↓          ↓          ↓          ↓
   ┌────────┐ ┌────────┐ ┌────────┐ ┌───────────┐
   │  Done  │ │ Failed │ │Cancelld│ │ Conflicted│
   └────────┘ └───┬────┘ └────────┘ └─────┬─────┘
                  │ retry                 │ 用户选择后
                  └──────→ Queued         └──→ Queued
```

### 3.2 调度器

```rust
pub struct TransferQueue {
    semaphore: Arc<Semaphore>,          // 并发上限，默认 4
    tasks: DashMap<TransferId, TransferTask>,
    events: mpsc::Sender<TransferState>,
}

impl TransferQueue {
    pub async fn enqueue(&self, req: TransferRequest) -> TransferId {
        let id = new_id();
        self.tasks.insert(id.clone(), TransferTask::queued(id.clone(), req));
        let permit = self.semaphore.clone().acquire_owned().await.unwrap();
        tokio::spawn(self.clone().run(id, permit));
        id
    }

    async fn run(self, id: TransferId, _permit: OwnedSemaphorePermit) {
        let mut task = self.tasks.get_mut(&id).unwrap();
        task.set_running();

        let result = match task.direction {
            Direction::Upload => self.upload(&mut task).await,
            Direction::Download => self.download(&mut task).await,
        };

        match result {
            Ok(()) => task.set_done(),
            Err(e) if e.is_cancelled() => task.set_cancelled(),
            Err(e) => task.set_failed(e),
        }
        self.emit(task.state());
    }
}
```

**`_permit` 不能在函数结束前 drop**，否则并发控制失效。用命名参数持有它。

### 3.3 分块传输与进度

```rust
async fn download(&self, task: &mut TransferTask) -> Result<(), AppError> {
    const CHUNK: usize = 256 * 1024;

    let total = task.bytes_total;
    let mut file = tokio::fs::File::create(&task.local_path).await?;
    let mut remote = self.sftp.open(&task.remote_path).await?;

    let mut buf = vec![0u8; CHUNK];
    loop {
        // 暂停检查：在块的边界停，不要半块
        while task.is_paused() {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if task.is_cancelled() { return Err(AppError::cancelled()); }
        }

        let n = remote.read(&mut buf).await?;
        if n == 0 { break; }
        file.write_all(&buf[..n]).await?;

        task.bytes_done += n as u64;
        task.maybe_emit_progress();      // 见 3.4
    }

    file.sync_all().await?;
    Ok(())
}
```

**暂停在块边界生效**：不要在 `read` 中间打断，那样文件会写坏。

### 3.4 进度节流

**每秒最多 4 次**。每个块都发会让 IPC 被进度事件淹没。

```rust
fn maybe_emit_progress(&mut self) {
    let now = Instant::now();
    if now.duration_since(self.last_emit) < Duration::from_millis(250) { return; }
    self.last_emit = now;
    self.speed = (self.bytes_done - self.last_bytes) * 4;   // 每秒速率
    self.last_bytes = self.bytes_done;
    emit(self.state());
}
```

### 3.5 并发数可调

用户拖到 1–16。调整时不能杀掉正在跑的，只影响后续调度：

```rust
pub fn set_concurrency(&self, n: u8) {
    self.semaphore.add_permits(n as usize);      // 只能加，不能减
    // 减容量的实现：用 Arc<AtomicU8> + 每次 acquire 前检查
}
```

russh 的 `Semaphore` 不支持减少许可。要减少的话得自己实现一个计数器，或者用 `Semaphore::forget_permits`。

一期建议：**只在队列空闲时允许改并发数**，避开这个复杂度。

---

## 4. 冲突处理

### 4.1 什么时候是冲突

- 上传：远端已存在同名文件
- 下载：本地已存在同名文件
- 重命名：目标已存在

### 4.2 策略

```rust
pub enum OverwritePolicy {
    Skip,             // 跳过，记一条 info
    Overwrite,        // 覆盖
    Rename,           // 自动改名（file.txt → file (1).txt）
    Ask,              // 弹窗问用户
}
```

`Ask` 的实现要小心：**不能阻塞整个队列**。

```rust
// 错的：整个队列停下来等用户
let decision = ask_user(path).await;   // 阻塞这个 task（可以，但不阻塞其他 task）

// 更好：把这一条标记为 Conflicted，让出并发令牌，用户决定后重新入队
task.set_conflicted();
drop(permit);                           // 让其他任务继续
```

### 4.3 批量冲突

上传 500 个文件，300 个冲突，不要弹 300 次窗。第一次问的时候给"全部应用"选项。

---

## 5. 内置编辑器

### 5.1 流程

```
1. 用户在 SFTP 面板双击文件
2. 读文件内容（≤2MB，超了提示"文件太大，请下载后编辑"）
3. 在 Monaco 里打开，标记 dirty = false
4. 用户编辑 → dirty = true
5. Ctrl+S → 上传
6. 上传前检查 mtime：如果远端 mtime 变了，提示"文件已被其他人修改"
7. 上传 → dirty = false
```

### 5.2 冲突检测

保存前 `stat` 一次，对比打开时的 mtime。不一致就警告。

```rust
if current.mtime != opened_at.mtime {
    return Err(AppError::invalid("文件在服务器上已被修改，请先刷新"));
}
```

### 5.3 大文件

超过 2MB 不给编辑器打开。语法高亮 + diff 在大文件上会卡死浏览器。

---

## 6. 跟随终端目录

### 6.1 首选 OSC 7

终端收到 `\x1b]7;file://host/path\x07` 时，`TermEngine` 解析出 cwd，发 `session://cwd` 事件。SFTP 面板订阅这个事件，自动切目录。

**只在 SFTP 当前目录等于"跟随模式"时才切**。用户手动导航过之后，就退出跟随模式（否则用户想看的目录会被不停拉走）。

### 6.2 兜底

shell 没配 OSC 7（很多默认配置没有），就在用户点"同步目录"时执行：

```bash
pwd -P
```

用独立的 exec channel，不干扰交互式 shell。

**注意**：`pwd` 拿到的是登录 shell 的目录，如果用户 `cd` 过，这里拿到的是当前 shell 的目录（因为 `pwd` 在同一个 shell 里执行）。实际上 exec channel 是新 shell，拿到的是 HOME。所以这个兜底只有部分场景有效。

更好的兜底：让用户装 shell 集成脚本（输出 OSC 7）。这是 Netcatty 的做法，也是唯一可靠的做法。

---

## 7. 文件操作

| 操作 | 注意 |
|---|---|
| `mkdir` | 已存在时返回明确错误，不要静默成功 |
| `rename` | 跨目录重命名可能失败（不同文件系统） |
| `delete` | 递归删除要先列再删，不能假设服务器支持递归 |
| `chmod` | 只对支持 POSIX 权限的服务器有效，Windows 服务器会报错 |
| `realpath` | 用于解析符号链接和 `..` |

### 递归删除要小心

```rust
async fn delete_recursive(&self, path: &str) -> Result<(), AppError> {
    let entries = self.list(path).await?;
    for e in entries {
        let child = format!("{}/{}", path.trim_end_matches('/'), e.name);
        if e.kind == EntryKind::Dir {
            Box::pin(self.delete_recursive(&child)).await?;   // 递归要 Box
        } else {
            self.remove_file(&child).await?;
        }
    }
    self.remove_dir(path).await
}
```

**递归深度要限制**（比如 32 层），防止符号链接成环导致无限递归。

---

## 8. 错误处理

| 情况 | 用户看到 |
|---|---|
| 权限不足 | "没有权限访问 /root，请换个目录或用 sudo 用户" |
| 文件不存在 | "文件不存在" |
| 磁盘满 | "服务器磁盘空间不足" |
| 连接断开 | "连接已断开，正在重连…"（并让传输任务进入 Failed 可重试） |
| 路径太长 | "路径超过服务器限制" |

**SFTP 的错误码很难用**：很多服务器对所有错误都返回 `Failure`，不给具体原因。所以错误信息主要靠上下文推断（哪个操作、哪个路径）。

---

## 9. 一期不做的事

明确写下来，防止范围失控：

| 不做 | 原因 |
|---|---|
| 打包下载（tar 流式） | 需要额外实现 tar 解析，一期用"下载文件夹 = 递归下载"代替 |
| 远端压缩 / 解压 | 依赖服务器有 `tar`/`zip`，兼容性差 |
| 跨主机传输 | 需要两个 SFTP 会话 + 中继，复杂度翻倍 |
| 断点续传（跨进程） | 需要持久化传输状态，一期只做会话内暂停 |
| 传输优先级调度 | 一期固定 FIFO + 并发上限 |
| 局域网发现 / mDNS | 和 SFTP 无关 |

---

## 10. 已知坑

| 坑 | 表现 | 解决 |
|---|---|---|
| 没记租约 | 关掉终端后 SFTP 突然失效 | `acquire_lease()` |
| 进度事件不节流 | IPC 被淹没，界面卡 | 250ms 节流 |
| 暂停在半块中间 | 文件写坏 | 只在块边界检查 |
| 并发令牌提前释放 | 实际并发数超过设定 | `_permit` 持有到函数结束 |
| 递归删除没深度限制 | 符号链接成环，栈溢出 | 限 32 层 |
| 冲突弹窗阻塞队列 | 一个冲突卡住所有传输 | 标记 Conflicted 后让出令牌 |
| 目录一次全返回 | 十万文件把前端打爆 | 上限 5 万 + 前端虚拟滚动 |
| 编辑器不检查 mtime | 覆盖别人的修改 | 保存前 stat |
| 跟随模式不退出 | 用户导航到别处又被拉回来 | 手动导航即退出跟随 |
