//! RemoteDog 核心：终端引擎、帧协议、流控。
//!
//! 这个 crate **不做任何 IO**，方便单测和基准测试。
//! SSH / PTY / 串口在 `src-tauri` 里接入。

pub mod session;
pub mod term;

pub use session::flow::{Batcher, FlowState, SendVerdict, TokenBucket};
pub use term::frame::{CellPack, CursorState, CursorStyle, Frame, RowUpdate, FRAME_VERSION};
pub use term::{GridSize, SinkEvent, TermEngine, ThemeColors};
