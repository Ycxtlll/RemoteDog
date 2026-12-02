//! 三层流控：批量、确认、令牌桶。
//!
//! 为什么必须三层（见 `docs/02-ipc-contract.md` §4.3）：
//!
//! - **只做批量**：更大的消息塞进无界队列，还是无界队列。
//! - **只做 ack**：每个字节单独发一次 IPC，开销全在序列化上。
//! - **不做令牌桶**：SSH 读 socket 的速度由 TCP 窗口决定，我们控制不了，
//!   数据会堆在 Rust 内存里。
//!
//! 这里的实现**不碰 IO、不依赖 tokio**，所有等待决策都以 `Duration` 形式返回，
//! 由上层真正去 sleep 或 select。这样才能纯逻辑单测。

use std::time::Duration;

/// 时钟抽象。用自同一基准的耗时，方便测试推进时间。
pub type Clock = Duration;

// ---------------------------------------------------------------------------
// 令牌桶
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct TokenBucket {
    capacity: f64,
    tokens: f64,
    refill_per_sec: f64,
    last_refill: Clock,
}

impl TokenBucket {
    /// `rate_bytes_per_sec` 是稳态吞吐，`burst_bytes` 是一次能攒多少。
    pub fn new(rate_bytes_per_sec: f64, burst_bytes: f64) -> Self {
        Self {
            capacity: burst_bytes.max(1.0),
            tokens: burst_bytes.max(1.0),
            refill_per_sec: rate_bytes_per_sec.max(1.0),
            last_refill: Duration::ZERO,
        }
    }

    fn refill(&mut self, now: Clock) {
        if now <= self.last_refill {
            return;
        }
        let elapsed = (now - self.last_refill).as_secs_f64();
        self.tokens = (self.tokens + elapsed * self.refill_per_sec).min(self.capacity);
        self.last_refill = now;
    }

    /// 尝试取走 `bytes` 个令牌。
    ///
    /// 超支时**把桶清空**并返回需要等待的时长。不清空的话，一次超支读取之后
    /// 桶里还剩旧令牌，`can_read` 会误判"还能读"，限速就失效了。
    pub fn try_consume(&mut self, bytes: usize, now: Clock) -> Result<(), Duration> {
        self.refill(now);
        let need = bytes as f64;
        if need <= self.tokens {
            self.tokens -= need;
            return Ok(());
        }
        let deficit = need - self.tokens;
        self.tokens = 0.0;
        Err(Duration::from_secs_f64(deficit / self.refill_per_sec))
    }

    pub fn available(&self) -> f64 {
        self.tokens
    }

    /// 不消耗令牌，只算"要凑够 `bytes` 还得等多久"。
    pub fn wait_for(&self, bytes: usize, now: Clock) -> Duration {
        let elapsed = now.saturating_sub(self.last_refill).as_secs_f64();
        let tokens = (self.tokens + elapsed * self.refill_per_sec).min(self.capacity);
        let deficit = bytes as f64 - tokens;
        if deficit <= 0.0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64(deficit / self.refill_per_sec)
        }
    }
}

// ---------------------------------------------------------------------------
// 批量缓冲
// ---------------------------------------------------------------------------

/// 攒批策略：满 `flush_bytes` 或等 `flush_interval` 就发。
///
/// 16ms ≈ 一帧，所以不会让人感觉到延迟；60fps 下 IPC 上限约 60 次/秒。
/// 遇到 `\n` / `\r` / ESC 提前冲刷，交互才跟手。
#[derive(Debug)]
pub struct Batcher {
    buf: Vec<u8>,
    started_at: Option<Clock>,
    flush_interval: Duration,
    flush_bytes: usize,
    hard_limit: usize,
    /// 收到过换行 / ESC 等交互字符，下一次查询应立刻冲刷。
    urgent: bool,
}

impl Batcher {
    pub fn new(flush_interval: Duration, flush_bytes: usize) -> Self {
        Self {
            buf: Vec::with_capacity(flush_bytes),
            started_at: None,
            flush_interval,
            flush_bytes,
            // 1MB 硬上限：单帧不能无限大
            hard_limit: 1024 * 1024,
            urgent: false,
        }
    }

    pub fn push(&mut self, bytes: &[u8], now: Clock) {
        if self.buf.is_empty() {
            self.started_at = Some(now);
        }
        if !self.urgent && Self::has_interactive_marker(bytes) {
            self.urgent = true;
        }
        self.buf.extend_from_slice(bytes);
    }

    /// 是否应该现在冲刷。
    pub fn should_flush(&self, now: Clock) -> bool {
        if self.buf.is_empty() {
            return false;
        }
        // 交互字符优先：用户敲了回车或方向键，就别等 16ms 了
        if self.urgent {
            return true;
        }
        if self.buf.len() >= self.flush_bytes || self.buf.len() >= self.hard_limit {
            return true;
        }
        match self.started_at {
            Some(t) => now.saturating_sub(t) >= self.flush_interval,
            None => false,
        }
    }

    /// 距离下次必须冲刷还有多久。用于上层设定时器。
    pub fn time_until_flush(&self, now: Clock) -> Option<Duration> {
        if self.buf.is_empty() {
            return None;
        }
        let started = self.started_at?;
        let elapsed = now.saturating_sub(started);
        Some(self.flush_interval.saturating_sub(elapsed))
    }

    pub fn take(&mut self) -> Vec<u8> {
        self.started_at = None;
        self.urgent = false;
        std::mem::take(&mut self.buf)
    }

    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// 数据里是否有"应该立刻响应"的字符。
    pub fn has_interactive_marker(bytes: &[u8]) -> bool {
        bytes.iter().any(|b| matches!(b, b'\n' | b'\r' | 0x1b))
    }
}

// ---------------------------------------------------------------------------
// 组合：发送许可
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendVerdict {
    /// 可以继续读、继续发。
    Allow,
    /// 令牌不够，等这么久再试。
    Throttle(Duration),
    /// 未确认的帧太多，必须等前端 ack。
    WaitAck,
}

#[derive(Debug, Clone)]
pub struct FlowState {
    bucket: TokenBucket,
    /// 已发出但前端还没 ack 的帧序号。
    inflight: u64,
    max_inflight: u64,
    /// ack 超时：超过这个时间没收到 ack，认为前端卡住，记一次告警。
    ack_timeout: Duration,
    last_ack_at: Clock,
}

impl FlowState {
    pub fn new(rate_bytes_per_sec: f64) -> Self {
        Self {
            bucket: TokenBucket::new(rate_bytes_per_sec, rate_bytes_per_sec * 0.05),
            inflight: 0,
            max_inflight: 2,
            ack_timeout: Duration::from_secs(1),
            last_ack_at: Duration::ZERO,
        }
    }

    pub fn with_limits(rate_bytes_per_sec: f64, max_inflight: u64) -> Self {
        let mut s = Self::new(rate_bytes_per_sec);
        s.max_inflight = max_inflight.max(1);
        s
    }

    /// 读数据之前问一次：现在能不能读。
    ///
    /// 注意这里**不预扣令牌**——读到的字节数要读完才知道（可能 EOF、可能短读）。
    /// 预扣会让限速偏保守，实际速率低于设定值。
    pub fn can_read(&self, now: Clock) -> SendVerdict {
        if self.inflight >= self.max_inflight {
            return SendVerdict::WaitAck;
        }
        let wait = self.bucket.wait_for(1, now);
        if wait > Duration::ZERO {
            return SendVerdict::Throttle(wait);
        }
        SendVerdict::Allow
    }

    /// 实际读到 `bytes` 个字节之后调用，按真实用量扣令牌。
    /// 返回 `Some(wait)` 表示这次超支了，下次读之前应该等这么久。
    pub fn on_bytes_read(&mut self, bytes: usize, now: Clock) -> Option<Duration> {
        self.bucket.try_consume(bytes, now).err()
    }

    pub fn on_frame_sent(&mut self) {
        self.inflight += 1;
    }

    pub fn on_ack(&mut self, now: Clock) {
        self.inflight = self.inflight.saturating_sub(1);
        self.last_ack_at = now;
    }

    pub fn inflight(&self) -> u64 {
        self.inflight
    }

    /// 是否该报"前端 ack 超时"。
    pub fn is_ack_stalled(&self, now: Clock) -> bool {
        self.inflight > 0 && now.saturating_sub(self.last_ack_at) > self.ack_timeout
    }

    pub fn max_inflight(&self) -> u64 {
        self.max_inflight
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_allows_within_capacity() {
        let mut b = TokenBucket::new(1024.0 * 1024.0, 64.0 * 1024.0);
        assert!(b.try_consume(60 * 1024, Duration::ZERO).is_ok());
    }

    #[test]
    fn bucket_throttles_beyond_capacity() {
        let mut b = TokenBucket::new(1024.0 * 1024.0, 64.0 * 1024.0);
        assert!(b.try_consume(64 * 1024, Duration::ZERO).is_ok());
        // 令牌耗尽，再要就得多等
        let wait = b.try_consume(32 * 1024, Duration::ZERO).unwrap_err();
        assert!(wait > Duration::ZERO);
    }

    #[test]
    fn bucket_refills_over_time() {
        let mut b = TokenBucket::new(1_000_000.0, 1000.0);
        assert!(b.try_consume(1000, Duration::ZERO).is_ok());
        assert!(b.try_consume(500, Duration::ZERO).is_err());
        // 1ms 后回填 1000 字节
        assert!(b.try_consume(900, Duration::from_millis(1)).is_ok());
    }

    #[test]
    fn batcher_holds_small_writes_until_interval() {
        let mut b = Batcher::new(Duration::from_millis(16), 64 * 1024);
        b.push(b"a", Duration::ZERO);
        assert!(!b.should_flush(Duration::from_millis(5)));
        assert!(b.should_flush(Duration::from_millis(16)));
    }

    #[test]
    fn batcher_flushes_immediately_when_full() {
        let mut b = Batcher::new(Duration::from_millis(16), 1024);
        b.push(&vec![b'x'; 1024], Duration::ZERO);
        assert!(b.should_flush(Duration::ZERO), "达到阈值应立即冲刷");
    }

    #[test]
    fn batcher_take_resets_state() {
        let mut b = Batcher::new(Duration::from_millis(16), 1024);
        b.push(b"hello", Duration::ZERO);
        assert_eq!(b.take(), b"hello");
        assert!(b.is_empty());
        assert!(!b.should_flush(Duration::from_millis(100)));
    }

    #[test]
    fn batch_reduces_ipc_count() {
        // 1000 次 1 字节写入，16ms 内应该只产生很少几次冲刷
        let mut b = Batcher::new(Duration::from_millis(16), 64 * 1024);
        let mut flushes = 0;
        for i in 0..1000u64 {
            b.push(b"x", Duration::from_micros(i * 10));
            if b.should_flush(Duration::from_micros(i * 10)) {
                flushes += 1;
                b.take();
            }
        }
        assert!(flushes < 10, "1000 次输入产生了 {flushes} 次冲刷，批量没生效");
    }

    #[test]
    fn interactive_marker_detected() {
        assert!(Batcher::has_interactive_marker(b"ls\n"));
        assert!(Batcher::has_interactive_marker(b"\x1b[A"));
        assert!(!Batcher::has_interactive_marker(b"abc"));
    }

    #[test]
    fn flow_blocks_when_two_frames_inflight() {
        let mut f = FlowState::with_limits(1e9, 2);
        assert_eq!(f.can_read(Duration::ZERO), SendVerdict::Allow);
        f.on_frame_sent();
        f.on_frame_sent();
        assert_eq!(f.can_read(Duration::ZERO), SendVerdict::WaitAck);
        f.on_ack(Duration::from_millis(1));
        assert_eq!(f.can_read(Duration::from_millis(1)), SendVerdict::Allow);
    }

    #[test]
    fn flow_throttles_after_actual_usage() {
        // 速率 10_000 B/s → 桶容量 500 字节。一次读 2000 必然超支。
        let mut f = FlowState::with_limits(10_000.0, 8);
        let over = f.on_bytes_read(2_000, Duration::ZERO);
        assert!(over.is_some(), "一次读超容量应该报超支");
        assert!(
            matches!(f.can_read(Duration::ZERO), SendVerdict::Throttle(_)),
            "超支后应被限速"
        );
    }

    #[test]
    fn small_reads_do_not_waste_tokens() {
        // 按预估预扣的老实现里，小额读取会浪费令牌；按实际扣就不会。
        let mut f = FlowState::with_limits(100_000.0, 8);
        for _ in 0..10 {
            assert!(matches!(f.can_read(Duration::ZERO), SendVerdict::Allow));
            assert!(f.on_bytes_read(10, Duration::ZERO).is_none());
        }
    }

    #[test]
    fn batcher_flushes_immediately_on_newline() {
        let mut b = Batcher::new(Duration::from_millis(16), 64 * 1024);
        b.push(b"ls\n", Duration::ZERO);
        assert!(b.should_flush(Duration::ZERO), "收到换行应立即冲刷，不等 16ms");
    }

    #[test]
    fn batcher_urgent_cleared_after_take() {
        let mut b = Batcher::new(Duration::from_millis(16), 64 * 1024);
        b.push(b"x\n", Duration::ZERO);
        let _ = b.take();
        b.push(b"y", Duration::ZERO);
        assert!(!b.should_flush(Duration::ZERO), "take 之后紧急标记应清除");
    }

    #[test]
    fn ack_stall_detected() {
        let mut f = FlowState::with_limits(1e9, 2);
        f.on_frame_sent();
        assert!(!f.is_ack_stalled(Duration::from_millis(500)));
        assert!(f.is_ack_stalled(Duration::from_millis(1500)));
        f.on_ack(Duration::from_millis(1600));
        assert!(!f.is_ack_stalled(Duration::from_millis(1700)));
    }
}
