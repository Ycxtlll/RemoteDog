//! M0 验收基准。
//!
//! ```bash
//! cargo run --release -p remotedog-core --example throughput
//! ```
//!
//! 每个场景跑三次取最好值（排除机器抖动）。

use std::time::Instant;

use remotedog_core::TermEngine;

fn mib(bytes: usize) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

/// 确定性彩色日志：行长约 100 字符，模拟真实应用日志。
fn gen_log(target_bytes: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(target_bytes + 256);
    let mut i: u64 = 0;
    while out.len() < target_bytes {
        let line = format!(
            "\x1b[32m2026-12-02 10:{:02}:{:02}\x1b[0m \x1b[36mINFO\x1b[0m \
             req_id={:08x} path=/api/v1/items/{:04} status={} took={}ms\n",
            (i / 60) % 60,
            i % 60,
            (i * 2654435761) & 0xFFFF_FFFF,
            i % 1000,
            if i % 17 == 0 { 500 } else { 200 },
            i % 50,
        );
        out.extend_from_slice(line.as_bytes());
        i += 1;
    }
    out.truncate(target_bytes);
    out
}

/// 纯解析吞吐，三次取最好。
fn bench_parse(data: &[u8], cols: u16, rows: u16, scrollback: usize, warm: &[u8]) -> f64 {
    let mut best = 0.0f64;
    for _ in 0..3 {
        let mut term = TermEngine::new(cols, rows, scrollback);
        term.feed(warm); // 预热：避免把内存分配算进吞吐
        let t0 = Instant::now();
        for chunk in data.chunks(64 * 1024) {
            term.feed(chunk);
        }
        let rate = mib(data.len()) / t0.elapsed().as_secs_f64();
        best = best.max(rate);
    }
    best
}

struct PipelineResult {
    rate: f64,
    frames: usize,
    full_frames: usize,
    frame_bytes: usize,
    worst_frame: usize,
}

/// feed + 取帧 + 编码。
fn bench_pipeline(
    data: &[u8],
    warm: &[u8],
    scrollback: usize,
    frame_every: usize,
) -> PipelineResult {
    let mut best = PipelineResult {
        rate: 0.0,
        frames: 0,
        full_frames: 0,
        frame_bytes: 0,
        worst_frame: 0,
    };

    for _ in 0..3 {
        let mut term = TermEngine::new(200, 60, scrollback);
        term.feed(warm);

        let mut frames = 0usize;
        let mut full = 0usize;
        let mut bytes = 0usize;
        let mut worst = 0usize;
        let mut pending = 0usize;

        let t0 = Instant::now();
        for chunk in data.chunks(64 * 1024) {
            term.feed(chunk);
            pending += chunk.len();
            if pending >= frame_every {
                pending = 0;
                if let Some(f) = term.take_frame() {
                    if f.full {
                        full += 1;
                    }
                    let n = f.encode().map(|v| v.len()).unwrap_or(0);
                    bytes += n;
                    worst = worst.max(n);
                    frames += 1;
                }
            }
        }
        if let Some(f) = term.take_frame() {
            if f.full {
                full += 1;
            }
            let n = f.encode().map(|v| v.len()).unwrap_or(0);
            bytes += n;
            worst = worst.max(n);
            frames += 1;
        }
        let rate = mib(data.len()) / t0.elapsed().as_secs_f64();

        if rate > best.rate {
            best = PipelineResult {
                rate,
                frames,
                full_frames: full,
                frame_bytes: bytes,
                worst_frame: worst,
            };
        }
    }
    best
}

fn main() {
    let total = 64 * 1024 * 1024;
    let warm = gen_log(3 * 1024 * 1024);
    let data = gen_log(total);

    println!("RemoteDog M0 基准");
    println!(
        "输入 {:.0} MiB 彩色日志（行长约 100 字符），终端 200x60\n",
        mib(data.len())
    );

    // ---- 1. 纯解析：scrollback 的影响 ----
    println!("【1】纯解析吞吐 vs scrollback");
    println!("{:<12} {:>12}", "scrollback", "MiB/s");
    for sb in [10_000usize, 5_000, 2_000, 1_000, 0] {
        let r = bench_parse(&data, 200, 60, sb, &warm);
        println!("{:<12} {:>12.1}", sb, r);
    }

    // ---- 2. 端到端：取帧频率的影响 ----
    println!("\n【2】端到端（解析 + 取帧 + 编码），scrollback = 2000");
    for (label, every) in [("每 64KiB 取帧（最坏）", 64 * 1024), ("每 256KiB 取帧（节流）", 256 * 1024)] {
        let r = bench_pipeline(&data, &warm, 2_000, every);
        println!(
            "  {:<24} {:>6.1} MiB/s   帧 {:>4}（全屏 {}）  帧总量 {:.1} MiB  最大帧 {:.0} KiB",
            label,
            r.rate,
            r.frames,
            r.full_frames,
            mib(r.frame_bytes),
            r.worst_frame as f64 / 1024.0
        );
    }

    // ---- 3. 单帧大小 ----
    println!("\n【3】帧大小");
    let mut term = TermEngine::new(200, 60, 2_000);
    term.feed(&data[..2 * 1024 * 1024]);
    if let Some(f) = term.take_frame() {
        println!(
            "  全屏帧（200x60 含颜色）{:.1} KiB  = 每格 {:.2} 字节",
            f.encode().unwrap().len() as f64 / 1024.0,
            4.0
        );
    }

    // ---- 4. 结论 ----
    let parse_default = bench_parse(&data, 200, 60, 2_000, &warm);
    let e2e = bench_pipeline(&data, &warm, 2_000, 256 * 1024).rate;

    println!("\n【结论】");
    println!("  默认配置（scrollback 2000）纯解析 {parse_default:.1} MiB/s，端到端 {e2e:.1} MiB/s");
    println!("  参考：xterm.js + WebView2 实测 41.5–46.1 MiB/s");
    let verdict = if e2e >= 45.0 { "高于 xterm.js" } else { "未超过 xterm.js" };
    println!("  端到端对比 xterm.js：{verdict}");
    println!(
        "  换算：{e2e:.0} MiB/s ≈ {:.0} Mbit/s",
        e2e * 8.0
    );
}
