//! 终端事件接收器。
//!
//! `alacritty_terminal` 需要 UI 应答一些事件。**漏掉 `PtyWrite` 会让 vim 卡住**，
//! 详见 `docs/03-terminal-engine.md` §3。

use std::sync::{Arc, Mutex};

use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::vte::ansi::{NamedColor, Rgb};

/// 终端产生的、需要上层处理的事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SinkEvent {
    /// 必须写回 PTY 的应答字节（设备属性、光标位置、颜色查询）。
    PtyWrite(Vec<u8>),
    /// 窗口标题变化（OSC 0/2）。
    Title(String),
    /// 响铃。
    Bell,
    /// 子进程退出码。
    ChildExit(i32),
    /// 远端请求写剪贴板（OSC 52）。**默认不执行**，交给上层决定。
    ClipboardStore(String),
    /// 光标闪烁状态变化。
    CursorBlinking(bool),
    /// 终端请求退出。
    Exit,
    /// 子进程退出后的清理请求。
    Shutdown,
}

const MAX_EVENTS: usize = 4096;
/// `PtyWrite` 是程序依赖的应答（`vim` / `htop` 会等），给更高额度。
const MAX_PTY_WRITES: usize = 16_384;

struct SinkState {
    events: Vec<SinkEvent>,
    pty_writes: usize,
}

#[derive(Debug, Clone, Copy)]
pub struct ThemeColors {
    pub foreground: Rgb,
    pub background: Rgb,
    pub cursor: Rgb,
    /// 前 16 个是标准色。索引 256+ 由 `ColorRequest` 单独查。
    pub palette: [[u8; 3]; 16],
}

impl Default for ThemeColors {
    fn default() -> Self {
        Self {
            foreground: Rgb { r: 0xE0, g: 0xE0, b: 0xE0 },
            background: Rgb { r: 0x1A, g: 0x1B, b: 0x26 },
            cursor: Rgb { r: 0xE0, g: 0xE0, b: 0xE0 },
            palette: [
                [0x1A, 0x1B, 0x26], [0xF2, 0x8B, 0x82], [0x9E, 0xCE, 0x6A],
                [0xE6, 0xC0, 0x7B], [0x7A, 0xA2, 0xF7], [0xC0, 0x9B, 0xF7],
                [0x7D, 0xCF, 0xFF], [0xC0, 0xCA, 0xF5], [0x4B, 0x52, 0x66],
                [0xFF, 0x7A, 0x85], [0xB9, 0xF2, 0x7E], [0xFF, 0xD1, 0x8A],
                [0x8C, 0xB4, 0xFF], [0xD2, 0xA8, 0xFF], [0x9A, 0xED, 0xFE],
                [0xFF, 0xFF, 0xFF],
            ],
        }
    }
}

/// 事件接收器。内部用 `Arc<Mutex<..>>`，因为 `EventListener` 只给 `&self`。
#[derive(Clone)]
pub struct EventSink {
    state: Arc<Mutex<SinkState>>,
    theme: Arc<Mutex<ThemeColors>>,
    size: Arc<Mutex<(u16, u16)>>,
}

impl Default for EventSink {
    fn default() -> Self {
        Self {
            state: Arc::new(Mutex::new(SinkState { events: Vec::new(), pty_writes: 0 })),
            theme: Arc::new(Mutex::new(ThemeColors::default())),
            size: Arc::new(Mutex::new((80, 24))),
        }
    }
}

impl EventSink {
    pub fn new(theme: ThemeColors) -> Self {
        Self {
            theme: Arc::new(Mutex::new(theme)),
            ..Default::default()
        }
    }

    /// 更新供 `TextAreaSizeRequest` 应答使用的尺寸。
    pub fn set_size(&self, cols: u16, rows: u16) {
        if let Ok(mut s) = self.size.lock() {
            *s = (cols, rows);
        }
    }

    pub fn set_theme(&self, theme: ThemeColors) {
        if let Ok(mut t) = self.theme.lock() {
            *t = theme;
        }
    }

    /// 取走已累积的事件。调用方负责处理（尤其 `PtyWrite` 要写回 PTY）。
    pub fn drain(&self) -> Vec<SinkEvent> {
        match self.state.lock() {
            Ok(mut s) => {
                s.pty_writes = 0;
                std::mem::take(&mut s.events)
            }
            Err(_) => Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.state
            .lock()
            .map(|s| s.events.is_empty())
            .unwrap_or(true)
    }

    fn push(&self, ev: SinkEvent) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        // `PtyWrite` 是程序依赖的应答，丢了会让 vim / htop 卡住，所以单独给高额度；
        // 其余事件（标题、响铃）丢几条无妨。
        let is_critical = matches!(ev, SinkEvent::PtyWrite(_));
        let allowed = if is_critical {
            state.pty_writes < MAX_PTY_WRITES
        } else {
            state.events.len() < MAX_EVENTS
        };
        if !allowed {
            return;
        }
        if is_critical {
            state.pty_writes += 1;
        }
        state.events.push(ev);
    }

    fn rgb_of(&self, index: usize) -> Rgb {
        let theme = self.theme.lock().map(|t| *t).unwrap_or_default();
        match index {
            // alacritty 约定：256 = 前景，257 = 背景，258 = 光标
            256 => theme.foreground,
            257 => theme.background,
            258 => theme.cursor,
            i if i < 16 => Rgb {
                r: theme.palette[i][0],
                g: theme.palette[i][1],
                b: theme.palette[i][2],
            },
            // 其余按 xterm 256 色标准近似
            i => {
                let i = i as u8;
                if i >= 232 {
                    let v = 8 + (i - 232) * 10;
                    Rgb { r: v, g: v, b: v }
                } else {
                    let i = i - 16;
                    let steps = [0u8, 0x5F, 0x87, 0xAF, 0xD7, 0xFF];
                    Rgb {
                        r: steps[(i / 36) as usize % 6],
                        g: steps[(i / 6) as usize % 6],
                        b: steps[(i % 6) as usize],
                    }
                }
            }
        }
    }
}

impl EventListener for EventSink {
    fn send_event(&self, event: Event) {
        match event {
            // ★ 最关键：终端的应答必须原样写回 PTY
            Event::PtyWrite(s) => self.push(SinkEvent::PtyWrite(s.into_bytes())),

            Event::Title(t) => self.push(SinkEvent::Title(t)),
            Event::ResetTitle => self.push(SinkEvent::Title(String::new())),

            Event::Bell => self.push(SinkEvent::Bell),

            Event::ChildExit(status) => {
                let code = status.code().unwrap_or(-1);
                self.push(SinkEvent::ChildExit(code));
            }

            Event::ColorRequest(index, format) => {
                let s = format(self.rgb_of(index));
                self.push(SinkEvent::PtyWrite(s.into_bytes()));
            }

            Event::TextAreaSizeRequest(format) => {
                let (cols, rows) = self.size.lock().map(|s| *s).unwrap_or((80, 24));
                let s = format(WindowSize {
                    num_lines: rows,
                    num_cols: cols,
                    cell_width: 0,
                    cell_height: 0,
                });
                self.push(SinkEvent::PtyWrite(s.into_bytes()));
            }

            // OSC 52：远端请求写本机剪贴板。只上报，不执行（安全默认值）
            Event::ClipboardStore(_, text) => self.push(SinkEvent::ClipboardStore(text)),

            Event::CursorBlinkingChange => self.push(SinkEvent::CursorBlinking(true)),

            // 终端请求退出 / 关闭。上层要据此结束会话，不能静默忽略。
            Event::Exit => self.push(SinkEvent::Exit),

            // 以下事件不影响我们的渲染路径
            Event::ClipboardLoad(_, _) | Event::Wakeup | Event::MouseCursorDirty => {}
        }
    }
}

/// 把 alacritty 的具名色映射到调色板索引。
pub fn named_to_index(n: NamedColor) -> u32 {
    match n {
        NamedColor::Black | NamedColor::DimBlack => 0,
        NamedColor::Red | NamedColor::DimRed => 1,
        NamedColor::Green | NamedColor::DimGreen => 2,
        NamedColor::Yellow | NamedColor::DimYellow => 3,
        NamedColor::Blue | NamedColor::DimBlue => 4,
        NamedColor::Magenta | NamedColor::DimMagenta => 5,
        NamedColor::Cyan | NamedColor::DimCyan => 6,
        NamedColor::White | NamedColor::DimWhite => 7,
        NamedColor::BrightBlack => 8,
        NamedColor::BrightRed => 9,
        NamedColor::BrightGreen => 10,
        NamedColor::BrightYellow => 11,
        NamedColor::BrightBlue => 12,
        NamedColor::BrightMagenta => 13,
        NamedColor::BrightCyan => 14,
        NamedColor::BrightWhite => 15,
        _ => {
            let _ = n;
            7
        }
    }
}
