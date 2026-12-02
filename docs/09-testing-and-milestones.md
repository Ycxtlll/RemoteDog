# 09 · 测试、基准与里程碑

> 每个阶段开始前看验收标准，结束时逐条勾。不勾完不进下一阶段。

---

## 1. 测试分层

```
                 ┌─────────────────┐
                 │ 手工验收         │  每个里程碑，10–20 条
                 ├─────────────────┤
                 │ 端到端集成测试   │  Tauri 命令 → 断言
                 ├─────────────────┤
                 │ 跨模块集成       │  SSH/SFTP 对本地测试服务器
                 ├─────────────────┤
                 │ 单测（主力）     │  term / 协议 / 流控 / 解析
                 └─────────────────┘
```

**主力是单测**。`term/` 是纯逻辑，好测，覆盖率应该 > 80%。IO 层靠集成测试兜。

---

## 2. 单测清单（必须写）

### 2.1 `term/`

| 测什么 | 怎么测 |
|---|---|
| damage 行号转换 | 构造滚动到历史区的状态，断言视口行号正确 |
| damage 列范围 clamp | 给超宽的 LineDamageBounds，断言不越界 |
| 编解码往返 | `Frame` → bytes → `Frame`，逐字段相等 |
| 颜色编码 | 调色板索引 / 真彩色 / 默认色 三种都能正确往返 |
| flags 位 | 每个标志位单独设一次，断言前端能读到 |
| 编码转换 | GBK 中文分两个包喂进去，断言输出完整 |
| 编码转换 | 非法字节序列，断言不 panic、产生 `�` |
| 宽字符 | 一行 `中a文`，断言 cell 数是 5 而不是 3 |
| 搜索 | 大小写敏感 / 不敏感，正则 / 纯文本，各 2 个用例 |
| 搜索上限 | 构造 2 万条匹配，断言返回 1 万条并标记截断 |
| 高亮 | 规则命中一行，断言 Span 的列范围正确（含宽字符） |
| 高亮 | 行内容变化后，旧 Span 被清掉 |
| resize | 200×60 → 100×30，断言网格尺寸和 damage 是 Full |
| 选区 | 跨行选择、选中宽字符、反选，断言文本正确 |

### 2.2 `session/flow`

| 测什么 | 怎么测 |
|---|---|
| 批量 | 100 次 1 字节输入，断言只发出 N 次（N < 100） |
| 批量提前冲刷 | 输入含 `\n`，断言立即发 |
| ack 门控 | 发 2 帧不 ack，第 3 帧必须阻塞 |
| ack 超时 | 1 秒没 ack，断言打了 warning 并暂停 |
| 令牌桶 | 生产速率 10x 消费速率，断言内存不超上限 |

### 2.3 `ssh/`

| 测什么 | 怎么测 |
|---|---|
| known_hosts 解析 | 普通行、多 host 行、hash 行（`\|1\|`）、注释行 |
| known_hosts 写入 | 追加不破坏原格式，保留注释 |
| 端口格式 | 非 22 端口生成 `[host]:port` |
| 跳板链解析 | 3 跳，断言顺序和每跳参数 |
| 错误映射 | 构造每种 russh 错误，断言 ErrorKind 分类正确 |
| 地址栏解析 | 8 种输入格式 |

### 2.4 `sftp/`

| 测什么 | 怎么测 |
|---|---|
| 排序 | 按名称/大小/时间/类型，各含中文和数字混合 |
| 过滤 | 通配符、大小写、隐藏文件开关 |
| 路径规范化 | `a/../b`、`./c`、重复斜杠 |
| 路径穿越防护 | `../../etc/passwd`、`..\\..\\windows`、`CON`、`a.` |
| 冲突检测 | mtime 变化 → 报错 |

### 2.5 `serial/`

| 测什么 | 怎么测 |
|---|---|
| CRC16 | 已知向量，断言计算结果 |
| YMODEM 包格式 | 构造包，断言字节序列正确 |
| 本地回显 | 输入字节同时进设备和引擎 |

---

## 3. 集成测试

### 3.1 本地 SSH 服务器

不要连真机。用 `russh` 起一个测试服务器：

```rust
// tests/support/ssh_server.rs
pub async fn start_test_server() -> (u16, Arc<ServerState>) {
    let config = russh::server::Config { /* ... */ };
    let mut server = TestServer::new();
    let handle = server.run_on_placeholder("127.0.0.1", 0, config).await?;
    (handle.port(), state)
}
```

覆盖：
- 密码认证成功/失败
- 公钥认证成功/失败
- keyboard-interactive 两轮（密码 + 验证码）
- host key 首次连接、匹配、变更
- 开 shell、exec、SFTP subsystem
- 端口转发

### 3.2 SFTP 测试

用本地临时目录模拟 SFTP 操作，或者用 `russh-sftp` 的 server 实现。

覆盖：
- 列目录（含中文文件名、符号链接、断链）
- 上传下载（含空文件、1 字节、4MB）
- 并发 4 个传输
- 中途取消，断言临时文件被清理

### 3.3 前端

不做 E2E（Playwright 驱动 Tauri 太麻烦）。做**渲染快照测试**：

```ts
test('renders ASCII row', () => {
  const frame = buildFrame([{ row: 0, left: 0, right: 4, cells: cells('hello') }])
  const canvas = renderToCanvas(frame, { cols: 10, rows: 1 })
  expect(canvas.toDataURL()).toMatchSnapshot()
})
```

---

## 4. 性能基准

### 4.1 固定输入

生成一个确定的彩色日志，**不要用随机数据**，否则两次跑没法比：

```rust
pub fn gen_bench_log(size_mb: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(size_mb * 1024 * 1024);
    let mut i = 0u64;
    while out.len() < size_mb * 1024 * 1024 {
        // 带颜色的行，模拟真实日志
        let line = format!(
            "\x1b[32m2026-12-01 18:00:{:02}\x1b[0m \x1b[36mINFO\x1b[0m req_id={:08x} path=/api/v1/items/{:04} status=200 took={}ms\n",
            i % 60, i, i % 1000, i % 50
        );
        out.extend_from_slice(line.as_bytes());
        i += 1;
    }
    out
}
```

### 4.2 测什么

| 基准 | 方法 | 达标线 |
|---|---|---|
| **解析吞吐** | 64 MiB 日志全喂给 `TermEngine`，scrollback 2000，计时 | ≥ 60 MiB/s（M0 实测 66.6，0 行时 98.5） |
| **帧编码** | 全屏 damage → encode，计时 1000 次 | < 1ms/次 |
| **帧大小** | 全屏 200×60，统计字节数 | ≤ 40 KB |
| **绘制** | 前端 200×60 全屏 paint，计时 100 次取中位数 | < 8 ms |
| **字形缓存命中率** | 滚动 1000 行，统计 miss 次数 | > 95% |
| **端到端** | 假数据 → 解析 → 编码，每 256KiB 取帧 | ≥ 60 MiB/s（M0 实测 64.5） |
| **内存** | 跑 1 小时后 RSS 增量 | < 50 MB |

### 4.3 跑法

```bash
# Rust 侧
cargo bench --bench term_throughput
cargo bench --bench frame_encode

# 前端侧（浏览器里跑）
npm run bench
```

结果存成 JSON，跟上次对比。**吞吐下降超过 10% 要查原因**，不要"这次慢一点算了"。

### 4.4 基准的纪律

- 输入固定，不随机
- 跑三次取中位数
- 记录硬件信息（CPU 型号），否则换机器没法比
- 不要在有其他负载时跑

---

## 5. 里程碑验收清单

### M0 — 技术验证

- [ ] `alacritty_terminal` 能解析 64 MiB 日志，无 panic
- [ ] `Term::damage()` 返回的行号和列范围正确（对着 `vim` 画面核对）
- [ ] `Event::PtyWrite` 实现后，`vim` 打开不卡顿
- [ ] `htop` 画面正确，CPU 数字在跳
- [ ] `less` 翻页正常，退出后主屏内容恢复
- [ ] `tmux` 分屏显示正常
- [x] 端到端吞吐 ≥ 60 MiB/s（M0 实测 63.4，见 `docs/m0-report.md`）
- [ ] 全速输出时内存曲线持平（不是线性增长）
- [ ] 全速输出时最长 UI 帧 < 50ms
- [ ] 200×60 全屏重绘 < 10ms
- [ ] 打字到屏幕 < 16ms
- [ ] 中文、emoji 显示位置正确
- [ ] `portable-pty` 起 PowerShell，中文不乱码

**收尾**：按 `AGENTS.md` §10 做自检 + 代码走查 + 性能对比，`git tag m0`，写 `docs/m0-report.md`，然后 `./scripts/push-milestone.sh`（推送失败不算未完成）。

**M0 不过，不进 M1。** 如果吞吐差得远，先查字形缓存和 damage 用法。

### M1 — 终端渲染器

- [ ] 16 色 / 256 色 / truecolor 都正确
- [ ] 反显、粗体加亮、暗色、隐藏 正确
- [ ] 五种下划线（单/双/波浪/点/虚线）+ 删除线 正确
- [ ] 光标三种形状 + 闪烁，打字时暂停闪烁
- [ ] CJK 与英文混排，20 行之后不漂移
- [ ] emoji 显示（单码点）
- [ ] 鼠标拖拽选区、双击选词、三击选行
- [ ] 复制到系统剪贴板，粘贴（含 bracketed paste）
- [ ] 滚轮滚动、滚动条、滚回底部
- [ ] 搜索：高亮全部匹配、上一个/下一个、ESC 退出
- [ ] **IME**：微软拼音 / 搜狗 / 微信输入法，各测「输入中文→选词→上屏→删除→中英混输」
- [ ] IME 候选框位置跟随光标（含滚动后、分屏时）
- [ ] 终端里的 URL 可点击，用系统浏览器打开
- [ ] 窗口缩放时 resize 正确，内容不丢

**收尾**：按 `AGENTS.md` §10 做自检 + 代码走查 + 性能对比，`git tag m1`，写 `docs/m1-report.md`，然后 `./scripts/push-milestone.sh`（推送失败不算未完成）。

### M2 — SSH

- [ ] 密码登录
- [ ] 密钥登录（无口令 / 有口令）
- [ ] ssh-agent 登录
- [ ] keyboard-interactive 两轮（密码 + 验证码）
- [ ] 密码错误 → 提示"密码错误"，不是"连接失败"
- [ ] 服务器只支持密钥 → 提示换认证方式
- [ ] 首次连接 → 弹指纹确认，格式与 `ssh` 命令行一致
- [ ] host key 变更 → 强警告，可以拒绝
- [ ] 两跳跳板 → 第二跳密码错，提示"第 2 跳认证失败"
- [ ] HTTP CONNECT 代理
- [ ] SOCKS5 代理
- [ ] ProxyCommand
- [ ] `TERM` 环境变量在远端生效（`echo $TERM` → `xterm-256color`）
- [ ] 空闲 30 分钟不掉线（keepalive）
- [ ] 关终端后开 SFTP，不重新登录（连接复用）
- [ ] 长命令（`sleep 600`）不被超时杀掉

**收尾**：按 `AGENTS.md` §10 做自检 + 代码走查 + 性能对比，`git tag m2`，写 `docs/m2-report.md`，然后 `./scripts/push-milestone.sh`（推送失败不算未完成）。

### M3 — 会话外壳

- [ ] 左右 / 上下分屏
- [ ] 拖拽调整分隔条，两边都 resize
- [ ] 关闭分屏，另一边占满
- [ ] 标签页新建 / 切换 / 关闭 / 重命名
- [ ] 切换标签保持滚动位置
- [ ] 快捷键（新建、关闭、切标签、分屏、搜索）
- [ ] 会话恢复：重启后恢复布局（不恢复内容）
- [ ] 广播输入：一个键盘发到 4 个会话
- [ ] 会话日志：开、写、轮转、脱敏

**收尾**：按 `AGENTS.md` §10 做自检 + 代码走查 + 性能对比，`git tag m3`，写 `docs/m3-report.md`，然后 `./scripts/push-milestone.sh`（推送失败不算未完成）。

### M4 — SFTP

- [ ] 列出目录（含中文、符号链接、断链、隐藏文件）
- [ ] 排序（名称/大小/时间/类型），一万个文件不卡
- [ ] 上传单个文件，进度准确
- [ ] 下载单个文件，进度准确
- [ ] 上传 2000 个小文件，队列正常
- [ ] 下载 2GB 大文件，不 OOM
- [ ] 暂停 → 恢复，文件完整
- [ ] 取消，临时文件被清理
- [ ] 冲突：跳过 / 覆盖 / 改名 / 询问（含"全部应用"）
- [ ] 新建目录、重命名、删除（含递归）、改权限
- [ ] 内置编辑器打开、编辑、保存
- [ ] 保存时远端已改 → 冲突提示
- [ ] 跟随终端目录（装了 OSC 7 的 shell）
- [ ] 手动导航后退出跟随模式
- [ ] 断网 → 传输标记失败 → 可重试

**收尾**：按 `AGENTS.md` §10 做自检 + 代码走查 + 性能对比，`git tag m4`，写 `docs/m4-report.md`，然后 `./scripts/push-milestone.sh`（推送失败不算未完成）。

### M5 — 串口 / 本地 / 连接管理

- [ ] 串口列表显示设备名 + VID/PID + 产品名
- [ ] 打开 115200 8N1，收发正常
- [ ] 本地回显开关生效
- [ ] 拔掉设备 → 提示断开，不崩溃
- [ ] 重新插上 → 能重新打开
- [ ] YMODEM 发送文件到开发板成功
- [ ] YMODEM 接收文件成功
- [ ] 传输时键盘锁定
- [ ] 本地 PowerShell / CMD / WSL 都能开
- [ ] WSL 发行版列表正确（中文名不乱码）
- [ ] 地址栏 8 种格式都能连
- [ ] 最近列表去重、按时间排序
- [ ] 读 `~/.ssh/config`，主机能识别
- [ ] 密码保存到系统钥匙串，重启后能连
- [ ] keyring 不可用时明确报错，不静默降级

**收尾**：按 `AGENTS.md` §10 做自检 + 代码走查 + 性能对比，`git tag m5`，写 `docs/m5-report.md`，然后 `./scripts/push-milestone.sh`（推送失败不算未完成）。

### M6 — 发布

- [ ] 冷启动 < 800ms
- [ ] 空闲 CPU < 1%
- [ ] 10 个会话同时跑，内存 < 500MB
- [ ] 连续运行 8 小时不崩、不泄漏
- [ ] 所有错误提示是中文且能看懂
- [ ] 三平台安装包能装、能卸
- [ ] 自动更新能走通
- [ ] Windows 签名有效（SmartScreen 不拦）

**收尾**：按 `AGENTS.md` §10 做自检 + 代码走查 + 性能对比，`git tag m6`，写 `docs/m6-report.md`，然后 `./scripts/push-milestone.sh`（推送失败不算未完成）。

---

## 6. 任务分解

按这个顺序做，每项是一个可以独立提交的工作单元。

### M0（2 周）

1. 建仓库、`cargo new`、Tauri 脚手架
2. `TermEngine::new` + `feed` + 打印 damage（对着真实 `vim` 核对）
3. 实现 `EventListener`，重点 `PtyWrite`
4. `portable-pty` 接 PowerShell
5. `Frame` 结构 + postcard 编解码 + 往返测试
6. Tauri `ipc::Channel` 打通
7. 前端 200 行 canvas，画第一帧
8. 三层流控（批量 / ack / 令牌桶）
9. 写 bench：64 MiB 吞吐、帧大小、绘制耗时
10. 跑一遍验收清单

### M1（5–6 周）

11. 字形缓存 + LRU 淘汰
12. ASCII 预热
13. 颜色解析（16 / 256 / truecolor / 默认）
14. flags 渲染（粗体、斜体、五种下划线、删除线、反显、暗色）
15. CJK 宽字符对齐
16. 光标四种形状 + 闪烁
17. 选区（拖拽 / 双击 / 三击）+ 复制
18. 粘贴（含 bracketed paste）
19. 滚动 + 视口管理
20. 搜索（Rust 侧扫 + 前端高亮 + 上下跳转）
21. 关键词高亮（Rust 侧打标记）
22. 编码转换（UTF-8 快路径 + GBK 慢路径）
23. IME（隐藏 textarea + 组合态 + 候选框定位）
24. 键盘映射表（方向键、F1-F12、Ctrl 组合、应用光标模式）
25. URL 识别与点击
26. WebGL 抽象层接口（只留接口，不实现）

### M2（4–5 周）

27. `russh` 接入，开 shell
28. 密码认证 + prompt 机制
29. 密钥认证（含口令解密）
30. agent 认证
31. keyboard-interactive（多轮）
32. host key 校验 + known_hosts 读写
33. 跳板链（逐跳 direct-tcpip + 错误定位）
34. HTTP CONNECT 代理
35. SOCKS5 代理
36. ProxyCommand
37. keepalive + 断线检测
38. 连接复用池（refcount + 延迟回收）
39. 错误映射表
40. 本地 SSH 测试服务器 + 集成测试

### M3（3 周）

41. 分屏树（纯逻辑 + 单测）
42. 分屏 UI + 拖拽
43. 标签页
44. 快捷键系统
45. 会话恢复（只恢复布局）
46. 广播输入
47. 会话日志 + 轮转 + 脱敏

### M4（5 周）

48. `russh-sftp` 接入 + 租约
49. 列目录 + 排序 + 过滤
50. 文件操作（mkdir / rename / delete / chmod）
51. 传输队列（状态机 + 并发 + 暂停恢复）
52. 进度事件节流
53. 冲突处理（含批量）
54. 双窗格 UI + 虚拟滚动
55. 本地文件面板
56. 内置编辑器 + mtime 冲突检测
57. 跟随终端目录（OSC 7）
58. 路径穿越防护 + 单测

### M5（3 周）

59. 串口枚举 + 打开 + 读写
60. 本地回显
61. 热插拔处理
62. YMODEM 收发
63. `portable-pty` 本地终端 + shell 发现
64. WSL 支持（UTF-16 解析）
65. 地址栏解析（Rust）
66. 最近连接（SQLite）
67. `ssh_config` 解析
68. 钥匙串集成

### M6（2–3 周）

69. 性能回归（跑全部 bench，对比 M0 数字）
70. 内存泄漏排查（长时间跑）
71. 错误提示统一
72. 自动更新
73. 三平台打包
74. 代码签名
75. 审计清单过一遍

---

## 7. 回归纪律

每次合并前：

```bash
cargo fmt --check
cargo clippy -- -D warnings
cargo test
cargo bench --no-run          # 至少确保基准能编译
npm run typecheck
npm run lint
```

**性能敏感改动的定义**：动到 `term/`、`session/flow`、`renderer/`、帧协议。
动了就要跑 bench，把改动前后的数字写进提交信息。数字退步超过 10% 要说明原因。

---

## 8. 一个提醒

这份清单看起来很多，但它是**并行可拆的**。`term/` 和 `renderer/` 可以两个人同时做，接口在 `docs/02` 定死了。

真正串行的只有一条：**M0 必须先过**。M0 的数字决定了后面所有努力有没有意义。
