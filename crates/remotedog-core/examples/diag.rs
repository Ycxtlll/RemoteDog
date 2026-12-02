//! 瓶颈定位：分清"字符解析"和"换行卷屏"各占多少。
//!
//! 跑法：`cargo run --release -p remotedog-core --example diag`

use std::time::Instant;

use remotedog_core::TermEngine;

fn mib(bytes: usize) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

/// 生成指定行长、可选颜色的日志。
fn gen(line_len: usize, total: usize, color: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(total + 512);
    let mut i = 0u64;
    while out.len() < total {
        if color {
            out.extend_from_slice(b"\x1b[32m");
        }
        let budget = line_len.saturating_sub(if color { 9 } else { 0 } + 1);
        let mut filled = 0;
        while filled < budget {
            let chunk = format!("{:08x}", i.wrapping_mul(2654435761));
            let take = chunk.len().min(budget - filled);
            out.extend_from_slice(&chunk.as_bytes()[..take]);
            filled += take;
            i += 1;
        }
        if color {
            out.extend_from_slice(b"\x1b[0m");
        }
        out.push(b'\n');
    }
    out.truncate(total);
    out
}

fn run(data: &[u8], cols: u16, rows: u16, scrollback: usize) -> f64 {
    // 预热：让 scrollback 填满、内存都触碰过，避免把预分配和 page fault 算进吞吐。
    let warm = gen(100, 3 * 1024 * 1024, true);

    let mut best = 0.0f64;
    for _ in 0..3 {
        let mut term = TermEngine::new(cols, rows, scrollback);
        term.feed(&warm);

        let t0 = Instant::now();
        for chunk in data.chunks(64 * 1024) {
            term.feed(chunk);
        }
        let secs = t0.elapsed().as_secs_f64();
        let rate = mib(data.len()) / secs;
        if rate > best {
            best = rate;
        }
    }
    best
}

fn main() {
    let total = 32 * 1024 * 1024;
    println!("每个场景 32 MiB 输入，终端 200x60\n");
    println!("{:<38} {:>10}", "场景", "MiB/s");
    println!("{}", "-".repeat(50));

    let cases: Vec<(&str, usize, bool, usize)> = vec![
        ("行 100 + ANSI，scrollback 10000", 100, true, 10_000),
        ("行 100 + ANSI，scrollback 5000", 100, true, 5_000),
        ("行 100 + ANSI，scrollback 3000", 100, true, 3_000),
        ("行 100 + ANSI，scrollback 2000", 100, true, 2_000),
        ("行 100 + ANSI，scrollback 1000", 100, true, 1_000),
        ("行 100 + ANSI，scrollback 500", 100, true, 500),
        ("行 100 + ANSI，scrollback 0", 100, true, 0),
        ("行 200 + ANSI，scrollback 2000", 200, true, 2_000),
        ("行 200 + ANSI，scrollback 0", 200, true, 0),
        ("行 1000 + ANSI，scrollback 2000", 1000, true, 2_000),
        ("行 1000 + ANSI，scrollback 0", 1000, true, 0),
    ];

    for (label, line_len, color, sb) in cases {
        let data = gen(line_len, total, color);
        let rate = run(&data, 200, 60, sb);
        println!("{:<38} {:>10.2}", label, rate);
    }

    println!("\n对照：同一份数据只做 memchr（不含任何解析）");
    let data = gen(200, total, true);
    let t0 = Instant::now();
    let newlines = data.iter().filter(|b| **b == b'\n').count();
    let secs = t0.elapsed().as_secs_f64();
    println!("  行数 {}，扫描 {:.2} MiB/s", newlines, mib(data.len()) / secs);

    // ---------------------------------------------------------------
    // 分离：alacritty 原生 + VoidListener，绕开我的封装
    // ---------------------------------------------------------------
    println!("\n对照：alacritty_terminal 原生（VoidListener，无封装开销）");
    for sb in [10_000usize, 2_000, 0] {
        let rate = raw_alacritty(&data, 200, 60, sb);
        println!("  scrollback {sb:<6} {rate:>8.2} MiB/s");
    }
}

/// 直接用 alacritty_terminal 的 API，不经过 TermEngine，用来分离封装开销。
fn raw_alacritty(data: &[u8], cols: u16, rows: u16, scrollback: usize) -> f64 {
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::grid::Dimensions;
    use alacritty_terminal::term::{Config, Term};
    use alacritty_terminal::vte::ansi::Processor;

    struct Sz {
        cols: usize,
        rows: usize,
    }
    impl Dimensions for Sz {
        fn total_lines(&self) -> usize {
            self.rows
        }
        fn screen_lines(&self) -> usize {
            self.rows
        }
        fn columns(&self) -> usize {
            self.cols
        }
    }

    let warm = gen(100, 3 * 1024 * 1024, true);
    let mut best = 0.0f64;

    for _ in 0..3 {
        let config = Config {
            scrolling_history: scrollback,
            ..Config::default()
        };
        let size = Sz { cols: cols as usize, rows: rows as usize };
        let mut term = Term::new(config, &size, VoidListener);
        let mut parser: Processor = Processor::new();

        for chunk in warm.chunks(64 * 1024) {
            parser.advance(&mut term, chunk);
        }

        let t0 = Instant::now();
        for chunk in data.chunks(64 * 1024) {
            parser.advance(&mut term, chunk);
        }
        let rate = mib(data.len()) / t0.elapsed().as_secs_f64();
        if rate > best {
            best = rate;
        }
    }
    best
}
