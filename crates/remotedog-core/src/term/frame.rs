//! 帧协议：Rust → 前端的唯一数据格式。
//!
//! 设计约束见 `docs/02-ipc-contract.md` §5。
//! 一句话：前端收不到原始字节，只收到"哪几行的哪几列变了、变成什么样"。

use serde::{Deserialize, Serialize};

/// 协议版本。加字段就升版本，两端同版本发布。
pub const FRAME_VERSION: u8 = 1;

/// 一帧终端更新。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Frame {
    pub version: u8,
    /// 递增序号，前端用它回 ack 驱动流控。
    pub seq: u64,
    /// 整屏重绘（resize / 清屏 / 切 alt-screen）。
    pub full: bool,
    /// 变化的行。
    pub rows: Vec<RowUpdate>,
    /// 光标状态。None 表示光标不可见且位置未变。
    pub cursor: Option<CursorState>,
}

impl Frame {
    pub fn new(seq: u64) -> Self {
        Self {
            version: FRAME_VERSION,
            seq,
            ..Default::default()
        }
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty() && self.cursor.is_none()
    }

    /// 编码成二进制。用 postcard：u32 走 varint，ASCII 字符只占 1 字节。
    pub fn encode(&self) -> Result<Vec<u8>, postcard::Error> {
        postcard::to_allocvec(self)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, postcard::Error> {
        postcard::from_bytes(bytes)
    }
}

/// 一行中连续变化的一段。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RowUpdate {
    /// 视口行号，0 = 顶行。
    pub row: u32,
    /// 起始列（含）。
    pub left: u16,
    /// 结束列（含）。
    pub right: u16,
    /// 从 left 开始的格子，长度 = right - left + 1。
    pub cells: Vec<CellPack>,
}

/// 一个格子的渲染数据，14 字节起（varint 后更小）。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct CellPack {
    /// Unicode 码点。
    pub ch: u32,
    pub fg: u32,
    pub bg: u32,
    pub flags: u16,
}

impl Default for CellPack {
    fn default() -> Self {
        Self {
            ch: b' ' as u32,
            fg: COLOR_DEFAULT_FG,
            bg: COLOR_DEFAULT_BG,
            flags: 0,
        }
    }
}

/// 光标位置与样式。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct CursorState {
    pub row: u32,
    pub col: u16,
    pub style: CursorStyle,
    pub visible: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[repr(u8)]
pub enum CursorStyle {
    Block = 0,
    Beam = 1,
    Underline = 2,
    HollowBlock = 3,
}

// ---------------------------------------------------------------------------
// 颜色编码
//
// 编码值都尽量小，因为 postcard 用 varint：小整数占 1 字节，大整数占 5 字节。
// 早期版本把默认色编成 0x0200_0001，结果每个格子的 bg 都要 5 字节，
// 全屏帧从 40KB 涨到 56KB。改成小常数后回到 4 字节/格。
// ---------------------------------------------------------------------------

/// 主题默认前景。编码值 0，varint 只占 1 字节。
pub const COLOR_DEFAULT_FG: u32 = 0;
/// 主题默认背景。编码值 1。
pub const COLOR_DEFAULT_BG: u32 = 1;
/// 调色板索引的编码起点：索引 i 编码为 `COLOR_INDEXED_BASE + i`。
pub const COLOR_INDEXED_BASE: u32 = 2;
pub const COLOR_INDEXED_MAX: u32 = COLOR_INDEXED_BASE + 255;
/// 真彩色：0x01RRGGBB。
pub const COLOR_RGB_TAG: u32 = 0x0100_0000;

// 编译期保证默认色是极小值。写成 0x0200_0001 这种大数会让每格 bg 的
// varint 从 1 字节涨到 5 字节，全屏帧从 47KB 涨到 56KB。
#[allow(clippy::assertions_on_constants)] // 这是编译期断言，不是运行时检查
const _: () = assert!(COLOR_DEFAULT_FG < 2 && COLOR_DEFAULT_BG < 2);

pub fn color_rgb(r: u8, g: u8, b: u8) -> u32 {
    COLOR_RGB_TAG | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32)
}

pub fn color_indexed(i: u8) -> u32 {
    COLOR_INDEXED_BASE + i as u32
}

/// 解出调色板索引（仅当编码是索引色时）。
pub fn decode_indexed(color: u32) -> Option<u8> {
    if (COLOR_INDEXED_BASE..=COLOR_INDEXED_MAX).contains(&color) {
        Some((color - COLOR_INDEXED_BASE) as u8)
    } else {
        None
    }
}

/// 解出 RGB，供前端/测试用。默认色返回 `None`，由主题填充。
pub fn decode_rgb(color: u32, palette: &[[u8; 3]; 256]) -> Option<[u8; 3]> {
    if let Some(idx) = decode_indexed(color) {
        return Some(palette[idx as usize]);
    }
    if color & 0xFF00_0000 == COLOR_RGB_TAG {
        return Some([
            ((color >> 16) & 0xFF) as u8,
            ((color >> 8) & 0xFF) as u8,
            (color & 0xFF) as u8,
        ]);
    }
    None
}

// ---------------------------------------------------------------------------
// 标志位
// ---------------------------------------------------------------------------

pub mod flags {
    pub const BOLD: u16 = 1 << 0;
    pub const ITALIC: u16 = 1 << 1;
    pub const UNDERLINE: u16 = 1 << 2;
    pub const DOUBLE_UL: u16 = 1 << 3;
    pub const UNDERCURL: u16 = 1 << 4;
    pub const DOTTED_UL: u16 = 1 << 5;
    pub const DASHED_UL: u16 = 1 << 6;
    pub const STRIKEOUT: u16 = 1 << 7;
    pub const INVERSE: u16 = 1 << 8;
    pub const HIDDEN: u16 = 1 << 9;
    pub const DIM: u16 = 1 << 10;
    pub const WIDE_CHAR: u16 = 1 << 11;
    pub const WIDE_SPACER: u16 = 1 << 12;

    /// 影响单个格子外观的位。字形缓存 key 只用这些。
    pub const APPEARANCE_MASK: u16 =
        BOLD | ITALIC | UNDERLINE | DOUBLE_UL | UNDERCURL | DOTTED_UL | DASHED_UL | STRIKEOUT
            | INVERSE | HIDDEN | DIM;

    pub const UNDERLINE_MASK: u16 = UNDERLINE | DOUBLE_UL | UNDERCURL | DOTTED_UL | DASHED_UL;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_frame() -> Frame {
        Frame {
            version: FRAME_VERSION,
            seq: 42,
            full: false,
            rows: vec![RowUpdate {
                row: 3,
                left: 5,
                right: 7,
                cells: vec![
                    CellPack { ch: 'a' as u32, fg: color_indexed(2), bg: COLOR_DEFAULT_BG, flags: flags::BOLD },
                    CellPack { ch: '中' as u32, fg: color_rgb(0x12, 0x34, 0x56), bg: COLOR_DEFAULT_BG, flags: flags::WIDE_CHAR },
                    CellPack { ch: ' ' as u32, fg: COLOR_DEFAULT_FG, bg: COLOR_DEFAULT_BG, flags: flags::WIDE_SPACER },
                ],
            }],
            cursor: Some(CursorState { row: 3, col: 8, style: CursorStyle::Block, visible: true }),
        }
    }

    #[test]
    fn frame_roundtrip() {
        let f = sample_frame();
        let bytes = f.encode().unwrap();
        let back = Frame::decode(&bytes).unwrap();
        assert_eq!(f, back);
    }

    #[test]
    fn ascii_frame_is_compact() {
        // 200x60 全屏、纯 ASCII、256 色：验证 varint 真的在省空间。
        // 每格理论值：ch(1B) + fg(1B) + bg(1B) + flags(1B) = 4B。
        let cells: Vec<CellPack> = (0..200)
            .map(|i| CellPack {
                ch: (b'a' + (i % 26) as u8) as u32,
                fg: color_indexed((i % 16) as u8),
                bg: COLOR_DEFAULT_BG,
                flags: 0,
            })
            .collect();
        let mut f = Frame::new(1);
        for r in 0..60 {
            f.rows.push(RowUpdate { row: r, left: 0, right: 199, cells: cells.clone() });
        }
        let bytes = f.encode().unwrap();
        let per_cell = bytes.len() as f64 / (200.0 * 60.0);
        assert!(per_cell < 4.5, "ASCII 每格 {per_cell:.2} 字节，期望 < 4.5");
        assert!(bytes.len() < 56 * 1024, "全屏帧 {} 字节，期望 < 56KB", bytes.len());
    }

    #[test]
    fn color_encoding() {
        assert_eq!(decode_indexed(color_indexed(200)), Some(200));
        assert_eq!(color_rgb(0xAB, 0xCD, 0xEF), 0x01ABCDEF);
        let palette = [[0u8; 3]; 256];
        assert_eq!(decode_rgb(color_rgb(0xAB, 0xCD, 0xEF), &palette), Some([0xAB, 0xCD, 0xEF]));
        assert_eq!(decode_rgb(COLOR_DEFAULT_FG, &palette), None);
        assert_eq!(decode_rgb(COLOR_DEFAULT_BG, &palette), None);
    }
}
