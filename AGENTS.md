# AGENTS.md — RemoteDog 开发原则与规范

> 这份文档是**约束**，不是介绍。写代码前读一遍，改代码时对照检查。
> 任何与本文冲突的实现，以本文为准；如果本文本身有问题，先改本文再改代码。

---

## 1. 项目是什么

一个 SSH / SFTP / 串口 / 本地终端一体工具。技术栈 Tauri 2 + Rust + React。

**核心差异点**：终端模拟器（VT 解析、网格、选区、搜索）跑在 Rust，WebView 只负责把格子画出来。

不是"用 Tauri 重写一个 Electron 应用"，是"把终端从 JS 搬到 Rust"。这个区别决定了后面所有设计。

---

## 2. 六条铁律

违反任何一条，代码不予合入。

### 2.1 凭据单向流动

```
TS → Rust    只允许：hostId、用户当场敲的密码/口令（一次性）
Rust → TS    永不返回：privateKey、passphrase、password、token
```

前端能拿到的密钥信息只有：label、算法类型（ed25519/rsa-4096…）、公钥指纹。
任何时候不要为了"方便"把私钥内容塞进 IPC 返回值。哪怕是调试。

### 2.2 终端状态只有一个主人

`TermEngine` 是网格、滚动缓冲、光标、选区、模式的唯一持有者。前端**不保存**终端内容，只保存最近一帧的绘制状态。

推论：
- 前端不能"顺手改一下字符"——它没有字符，只有像素
- 会话恢复从 Rust 序列化，不从前端拼
- 换前端框架不需要迁移终端数据

### 2.3 前端不做 O(n)

任何计算量随数据量线性增长的事情，都必须在 Rust。

判断方法：问"如果用户 `cat` 一个 1GB 文件，这段代码会跑多少次？"
- 答案是"每次输出都跑一遍" → Rust
- 答案是"每次点击跑一次" → TS 可以

已经在 Rust 的：VT 解析、搜索、高亮、编码转换、哈希、排序过滤、日志脱敏。
明确留在 TS 的：布局计算、字形贴图、事件采集、小字符串拼接。

### 2.4 所有 IPC 入参必须有上限

前端传来的数字一律当作不可信。路径长度、文件数、并发数、行数、字节数，全部设上限，超了返回错误，不返回 panic。

```rust
// 好
#[tauri::command]
async fn sftp_list(session_id: String, path: String) -> Result<Vec<Entry>, AppError> {
    if path.len() > 4096 { return Err(AppError::InvalidInput("path too long")); }
    ...
}

// 坏：直接透传，前端传 1e9 个字符就能把内存打光
```

### 2.5 所有流式数据必须有流控

终端输出、传输进度、日志流，三件事必须同时做到：

1. **批量**：攒 8–16ms 或 32KB 再投递
2. **确认**：接收方处理完回 ack，最多 2 帧未确认就暂停生产
3. **令牌桶**：数据源（socket / PTY）的读取速率要受消费速率约束

只做批量不做 ack 等于没做。验收标准：全速输出时内存曲线是平的。

### 2.6 不引入未经评估的依赖

新增 crate 或 npm 包前，先说清四件事：维护活跃度、许可证、编译/打包体积影响、有没有替代品。
`alacritty_terminal` 是唯一允许"API 不稳定但值得"的例外，因为它被一层 `TermEngine` 包住了。

---

## 3. 分层的依赖方向

依赖只能从上往下，不能反向，不能横跨。

```
commands/          ← 只做参数校验和转发，≤ 20 行
    ↓
session/           ← 生命周期、事件扇出、流控
    ↓
ssh/  pty/  serial/  sftp/   ← IO 适配器，互不依赖
    ↓
term/              ← 纯状态机，不做任何 IO
```

**具体禁止**：

| 禁止 | 原因 |
|---|---|
| `term/` 里出现 `tokio::net`、`std::fs`、`reqwest` | 终端引擎必须可单测，不能有 IO |
| `ssh/` 直接调 `ipc::Channel::send` | 必须经 `session/flow`，否则绕过流控 |
| `commands/` 里写超过 20 行逻辑 | 业务逻辑属于下层，命令层只是门面 |
| `sftp/` 依赖 `term/` | 两者无关，SFTP 不需要终端状态 |
| `term/` 把 `alacritty_terminal::*` 类型放在 `pub` 签名里 | 外部只见自定义类型，升级只改一层 |

**前端侧**：

```
components/      ← 纯展示，不调 invoke
    ↓
hooks/           ← 状态 + 副作用
    ↓
ipc/             ← 类型化封装，唯一允许出现 invoke 的地方
    ↓
（Tauri）
```

组件里出现 `invoke(` 就是错的。

---

## 4. Rust 代码规范

### 4.1 错误

- 内部用 `thiserror` 定义错误枚举
- 跨 IPC 的错误统一 `AppError`，实现 `Serialize`，前端拿到 `{ kind, message }`
- **生产路径禁止 `unwrap()` / `expect()`**。测试里可以。
- 所有 `pub fn` 的文档注释要写清"什么情况下失败"

```rust
#[derive(Debug, thiserror::Error)]
pub enum TermError {
    #[error("terminal resized to invalid dimensions: {cols}x{rows}")]
    InvalidSize { cols: u16, rows: u16 },
}

#[derive(serde::Serialize)]
pub struct AppError {
    kind: &'static str,   // "auth" | "network" | "protocol" | "invalid" | "internal"
    message: String,
}
```

错误分类要让用户看得懂：
- `auth`：密码错、密钥被拒、MFA 超时
- `network`：连不上、超时、断开
- `protocol`：服务器不支持某算法、握手失败
- `invalid`：前端参数不合法
- `internal`：我们自己 bug

### 4.2 异步

- async 里禁止 `std::fs`、`std::net`，用 tokio 对应版本
- 禁止在 async 里做超过 1ms 的同步计算（会卡住 runtime 线程），用 `spawn_blocking` 或拆到独立 task
- 所有长生命周期 task 要有明确的退出路径，不能只在 Drop 里 fire-and-forget

### 4.3 数据

- 终端帧、传输块一律 `Vec<u8>` + `postcard`，**禁止 JSON**
- 颜色、标志位用整数打包，不用嵌套 enum（序列化开销）
- 大结构体用 `#[serde(skip)]` 排除不需要过 IPC 的字段

### 4.4 命名

- 模块名说清楚职责：`encode.rs` 不是 `utils.rs`
- 不允许出现 `utils.rs`、`helpers.rs`、`common.rs` —— 这是垃圾场
- 函数名用动词开头，布尔返回值用 `is_` / `has_` / `can_`

---

## 5. TypeScript 代码规范

- `strict: true`，禁止 `any`（真需要时用 `unknown` + 类型守卫）
- 所有 IPC 调用集中在 `src/ipc/`，导出类型化函数
- 类型定义从 Rust 生成（`ts-rs` 或 `specta`），不手写两份
- 渲染循环里禁止分配对象（复用预分配的数组和对象）
- 组件不持有终端数据，只持有"这一帧要画什么"

---

## 6. 性能预算（硬指标）

超出就是 bug，不是"优化项"。

| 指标 | 预算 | 怎么测 |
|---|---|---|
| 全屏重绘（200×60） | < 8 ms | `performance.now()` 包住绘制函数 |
| 单帧 IPC 载荷 | ≤ 1 MB | 编码后 `len()` |
| 端到端吞吐 | ≥ 60 MiB/s（且高于 xterm.js 的 45） | 64 MiB 定长彩色日志，`cargo run --release --example throughput` |
| 打字延迟（按键到屏幕） | < 16 ms | 手动 + 埋点 |
| 单会话内存（1 万行 scrollback） | ≤ 30 MB | 进程 RSS 增量 |
| 启动到可交互 | < 800 ms | 冷启动计时 |
| 空闲 CPU | < 1% | 任务管理器 |

**性能测试必须可重复**：固定的输入数据、固定的终端尺寸、跑三次取中位数。

---

## 7. 安全红线

除了 §2.1 的凭据边界，还有五条：

1. **IPC 参数校验**：见 §2.4
2. **资源上限**：单帧 1MB、待发队列 2 帧、scrollback 默认可配、并发传输默认 4、日志文件轮转
3. **不执行远程内容**：远端返回的 HTML/Markdown 一律当不可信，消毒后渲染；禁止在 WebView 里 `eval`
4. **CSP 严格**：禁止外链脚本，只允许 `self`
5. **日志脱敏**：写盘前扫密码、token、私钥片段，命中即打码。这条在 `creds/redact.rs`，是安全代码，改动要 review

**一个已经拿到的红利，不要弄丢**：终端用 canvas 画，终端里打印的 `<script>` 永远不会变成 DOM。任何时候都不要为了"方便"改用 `innerHTML` 渲染终端内容。

---

## 8. 测试要求

| 层 | 要求 |
|---|---|
| `term/` 纯逻辑 | 必须有单测。damage 编码、搜索、高亮、编码转换都是纯函数，好测 |
| 协议编解码 | 必须有往返测试（encode → decode → 相等） |
| 流控 | 必须有模拟测试：慢消费者不能让内存涨 |
| `ssh/` `sftp/` | 对接本地测试服务器（`russh` 可以起），不用真机 |
| 前端渲染器 | 快照测试：给定帧，画出预期像素（或至少不抛异常） |
| 每个里程碑 | 手工验收清单，见 `docs/09-testing-and-milestones.md` |

**不允许**：为了过测试而把断言改弱。测试挂了先查是实现错了还是测试写错了，两个都要能说清。

---

## 9. 提交规范

```
<类型>(<范围>): <一句话说明>

<正文：为什么这么改，不写"改了什么"——diff 已经有了>
```

类型：`feat` `fix` `perf` `refactor` `test` `docs` `chore`
范围：`term` `render` `ssh` `sftp` `serial` `ipc` `ui` `infra`

示例：
```
perf(term): batch terminal output at 16ms and require ack

无流控时 xterm 类方案在全速输出下会累积到 GB 级内存。
改成攒批 + 前端 ack + 最多 2 帧未确认即暂停读取，
全速输出内存曲线从线性增长变为持平。
```

---

## 10. 里程碑收尾：Review 与提交

**触发**：`docs/09-testing-and-milestones.md` 里某个里程碑的验收清单全部勾完。

**四步，缺一不可。四步没走完的里程碑，不算完成。**

### 10.1 自检清单

逐条过，不要批量勾。

- [ ] **凭据没过 IPC**：搜 `password` / `private_key` / `passphrase` 在 `src/`（前端）
- [ ] **终端状态只在 Rust**：前端没有保存 grid 或滚动缓冲
- [ ] **前端无 O(n)**：新增前端代码里没有随数据量线性增长的计算
- [ ] **IPC 入参有上限**：新加的 `#[tauri::command]` 每个参数都校验过
- [ ] **流式数据有流控**：新增的 Channel 有批量 + ack + 令牌桶
- [ ] **依赖方向**：`term/` 无 IO，`ssh/` 不直接发帧，`commands/` 都在 20 行内
- [ ] **生产路径无 `unwrap()` / `expect()`**
- [ ] **容器有上限**：新增的 `Vec` / `HashMap` / 队列都有容量限制
- [ ] **测试全绿**，新增逻辑有对应单测
- [ ] **clippy 干净**：`cargo clippy --all-targets -- -D warnings`
- [ ] **文档已同步**：协议变了改 `docs/02`，行为变了改对应文档
- [ ] **遗留问题落到文档**：不能只留在代码注释里

### 10.2 代码走查

不是重读 diff，是带着五个问题读：

1. **错误处理**：每个 `?` 的错误信息用户能看懂吗？分类对吗（auth / network / protocol / invalid）？
2. **边界**：空输入、超大输入、并发调用、中途断开，四个都想过了吗？
3. **资源**：task、文件句柄、事件监听器，都有释放路径吗？
4. **一致性**：实现和 `docs/` 写的协议/行为，一字不差吗？
5. **死代码**：未使用的函数、字段、`#[allow(dead_code)]`，清掉了吗？

发现的问题分两类处理：

- **必修**：违反铁律、会导致错误行为、有安全隐患 → 本里程碑内修完再提交
- **记录**：性能优化、代码整洁、二期功能 → 写进 review 记录的"遗留"一节

### 10.3 性能对比

```bash
cargo run --release -p remotedog-core --example throughput
```

和上一个里程碑报告的数字比：

- 退步超过 10% → 必须查清原因并写进报告
- 有提升 → 记录幅度和原因

同机器对比才有意义。换了机器要在报告里注明。

### 10.4 提交、打标签与推送

```bash
git add -A
git commit -m "milestone(MN): 一句话说明"
git tag mN
./scripts/push-milestone.sh
```

**推送是"尽力而为"，不是里程碑完成的前提。**

- 远程：`https://github.com/Ycxtlll/RemoteDog.git`，远程名 `origin`，分支 `main`
- 脚本先探测 `http://127.0.0.1:7890`：通则给 github.com 挂代理，不通则直连
- 推送超时 90 秒，可用 `PUSH_TIMEOUT` 环境变量覆盖
- **无论成败退出码都是 0**，不中断收尾流程
- 结果写入 `.git/push-last-status`（不入库），下次可查

失败时的处理对照：

| 现象 | 原因 | 下一步 |
|---|---|---|
| `403` / `Permission to ... denied` | 当前 git 凭据不属于仓库所有者 | 在有权限的账号下生成 PAT，替换系统凭据管理器里的旧凭据 |
| `Authentication failed` / `could not read Username` | 没有可用凭据 | 配置 PAT。国内网络记得确认代理在跑 |
| `timeout` / `Could not resolve host` | 网络不通 | 忽略。本地提交不受影响，下次里程碑会再试 |
| `non-fast-forward` / `rejected` | 远程有新提交 | `git pull --rebase` 后重推 |
| `Load key ... Permission denied` | 运行环境不允许读 `~/.ssh` 私钥 | 换到普通终端手动跑 `./scripts/push-milestone.sh` |

**SSH 的两个前置条件**（缺一不可）：

1. `~/.ssh` 里有多把密钥时，必须用 `SSH_KEY` 显式指定，否则 ssh 会先试 `id_ed25519`，失败后再试 `id_rsa`，报错看着像"没配密钥"：
   ```bash
   SSH_KEY=~/.ssh/id_rsa ./scripts/push-milestone.sh
   ```
2. 国内直连 22 / 443 都不通，必须走代理。脚本用 `scripts/ssh-proxy.js` 把 HTTP CONNECT 包成 `ProxyCommand`，Node 缺失时会跳过并说明。

**改 `ssh-proxy.js` 时注意**：stdin 收到 EOF 时**不要**关闭 socket。git 是请求-响应模式，客户端发完请求就 EOF，此时服务器还没回数据；提前 half-close 会让代理拆掉隧道，报 `Connection closed by UNKNOWN port 65535`。这个坑排查了很久，见 `docs/m0-report.md` §9。

**为什么不把推送设成硬性要求**：网络和凭据问题不该卡住开发节奏。里程碑的价值在 review 和本地提交，不在那一次网络往返。失败记录在案即可，下一次自动重试。

一个里程碑一个 commit，不要把两个阶段的改动混在一起。tag 用于回滚和跨里程碑对比。

同时产出 `docs/m{N}-report.md`，必须包含：

1. 目标 vs 实测（表格）
2. 偏差原因（没达到就直说）
3. Review 发现的问题（必修 / 记录）
4. 遗留 TODO
5. 下一步
6. 推送结果（成功 / 失败原因）

### 10.5 为什么强制

里程碑是这个项目唯一的结构化节点。漏掉 review，问题会滚进下一阶段；等下一阶段出问题时，你已经分不清是新代码还是旧代码导致的。

**最贵的 bug 都来自"这个先放着，下次一起改"。**

---

## 11. 反模式清单

看到就改，不要"下次再说"。

| 反模式 | 为什么错 | 正确做法 |
|---|---|---|
| 用 JSON 传终端帧 | 体积 +40%，序列化吃 CPU | postcard + `Vec<u8>` |
| 前端保存终端缓冲区 | 两个真相源，必然不一致 | 只在 Rust |
| `useState` 驱动每帧重绘 | 每帧触发 React 渲染，必掉帧 | 渲染循环直写 canvas |
| commands 层写业务逻辑 | 无法单测，越写越乱 | 下沉到对应模块 |
| `unwrap()` 处理用户输入 | 一个畸形输入就崩 | `?` + 错误分类 |
| 私钥进 IPC 返回值 | 安全漏洞 | 只给指纹 |
| 无上限的 `Vec` 增长 | 内存打爆 | 设上限 + 背压 |
| 前端跑正则处理每行输出 | O(输出量)，必卡 | Rust 侧打标记 |
| `utils.rs` / `common.rs` | 垃圾场，职责不清 | 按职责命名 |
| 在 async 里同步读文件 | 卡住 runtime | `tokio::fs` |

---

## 12. 改代码的标准流程

1. **先读对应文档**：`docs/01`–`docs/09`，确认改动落在哪一层
2. **确认依赖方向**：你的改动会不会让上层依赖下层倒过来？
3. **改**。Rust 侧优先写测试再写实现（纯逻辑部分）
4. **跑检查**：
   ```bash
   cargo fmt --check
   cargo clippy -- -D warnings
   cargo test
   npm run typecheck
   npm run lint
   ```
5. **性能敏感改动**（`term/` `session/flow` `renderer`）：跑一次 bench，对比改动前的数字，写进提交信息
6. **改协议**：同时改两端 + 加往返测试 + 更新 `docs/02-ipc-contract.md`

---

## 13. 文档地图

| 文件 | 内容 | 什么时候看 |
|---|---|---|
| `AGENTS.md` | 本文。原则与规范 | 每次动手前 |
| `PLAN.md` | 范围、阶段、工期、取舍 | 规划工作时 |
| `docs/01-architecture.md` | 分层、模块边界、错误模型、启动流程 | 新增模块时 |
| `docs/02-ipc-contract.md` | IPC 命令清单、数据结构、帧协议 | 加接口时 |
| `docs/03-terminal-engine.md` | Term 封装、damage、编码、高亮、搜索 | 改终端逻辑时 |
| `docs/04-renderer.md` | 字形缓存、CJK、绘制顺序、IME、选区 | 改渲染时 |
| `docs/05-ssh.md` | 认证矩阵、跳板链、代理、known_hosts、转发 | 改 SSH 时 |
| `docs/06-sftp.md` | 会话、传输队列状态机、冲突、编辑器 | 改 SFTP 时 |
| `docs/07-serial-local-conn.md` | 串口、本地终端、连接管理 | 改这三块时 |
| `docs/08-security.md` | 安全模型、凭据流、审计清单 | 碰凭据或用户输入时 |
| `docs/09-testing-and-milestones.md` | 测试策略、性能基准、里程碑清单 | 每个阶段开始/结束时 |
| `docs/m{N}-report.md` | 各里程碑的目标 vs 实测、偏差原因、遗留 TODO | 进下一阶段前 |
| `docs/reviews/m{N}.md` | 各里程碑的 review 记录（必修项、记录项） | review 时对照 |
