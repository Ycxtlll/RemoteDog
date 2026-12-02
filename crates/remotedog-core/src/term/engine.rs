//! 终端引擎：`alacritty_terminal::Term` 的封装。
//!
//! 对外只暴露本模块的类型，`alacritty_terminal` 不泄漏出去（见 `AGENTS.md` §3）。

use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::Flags as TFlags;
use alacritty_terminal::term::{Config, Term, TermDamage, TermMode};
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor, Processor};

use crate::term::event::{named_to_index, EventSink, SinkEvent, ThemeColors};
use crate::term::frame::{
    color_indexed, color_rgb, flags as F, CellPack, CursorState, CursorStyle, Frame, RowUpdate,
    COLOR_DEFAULT_BG, COLOR_DEFAULT_FG,
};

/// 自己实现 `Dimensions`，不依赖 `alacritty_terminal` 的测试模块。
#[derive(Debug, Clone, Copy)]
pub struct GridSize {
    pub cols: usize,
    pub rows: usize,
}

impl GridSize {
    pub fn new(cols: usize, rows: usize) -> Self {
        Self { cols, rows }
    }
}

impl Dimensions for GridSize {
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

pub struct TermEngine {
    term: Term<EventSink>,
    parser: Processor,
    sink: EventSink,
    cols: u16,
    rows: u16,
    seq: u64,
    /// 上一帧的光标状态，用于判断"只有光标动了"。
    last_cursor: Option<CursorState>,
    /// 光标所在行的内容指纹。`alacritty_terminal` 每次 `damage()` 都会强制标记光标行，
    /// 靠这个指纹区分"真的变了"和"只是光标在那儿"。
    last_cursor_row: Option<(u32, u64)>,
}

impl TermEngine {
    pub fn new(cols: u16, rows: u16, scrollback: usize) -> Self {
        Self::with_theme(cols, rows, scrollback, ThemeColors::default())
    }

    pub fn with_theme(cols: u16, rows: u16, scrollback: usize, theme: ThemeColors) -> Self {
        let config = Config {
            scrolling_history: scrollback,
            ..Config::default()
        };
        let size = GridSize::new(cols as usize, rows as usize);
        let sink = EventSink::new(theme);
        sink.set_size(cols, rows);
        let term = Term::new(config, &size, sink.clone());

        Self {
            term,
            parser: Processor::new(),
            sink,
            cols,
            rows,
            seq: 0,
            last_cursor: None,
            last_cursor_row: None,
        }
    }

    /// 喂原始字节。**同步执行**，调用方负责在此之前拿到流控令牌。
    pub fn feed(&mut self, bytes: &[u8]) {
        self.parser.advance(&mut self.term, bytes);
    }

    pub fn take_events(&self) -> Vec<SinkEvent> {
        self.sink.drain()
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        if cols == self.cols && rows == self.rows {
            return;
        }
        // 先更新自身尺寸：resize 过程中可能触发 TextAreaSizeRequest
        self.cols = cols;
        self.rows = rows;
        self.sink.set_size(cols, rows);
        self.term.resize(GridSize::new(cols as usize, rows as usize));
    }

    /// 滚动视口。正数往下（看更新的内容）。
    pub fn scroll_display(&mut self, delta: i32) {
        self.term.scroll_display(Scroll::Delta(delta));
    }

    pub fn scroll_to_bottom(&mut self) {
        self.term.scroll_display(Scroll::Bottom);
    }

    pub fn display_offset(&self) -> usize {
        self.term.grid().display_offset()
    }

    pub fn dimensions(&self) -> (u16, u16) {
        (self.cols, self.rows)
    }

    pub fn is_alternate_screen(&self) -> bool {
        self.term.mode().contains(TermMode::ALT_SCREEN)
    }

    pub fn application_cursor(&self) -> bool {
        self.term.mode().contains(TermMode::APP_CURSOR)
    }

    pub fn bracketed_paste(&self) -> bool {
        self.term.mode().contains(TermMode::BRACKETED_PASTE)
    }

    /// 取一帧增量更新。没有变化返回 `None`。
    ///
    /// 内部顺序很重要：先收集 damage（释放借用）→ 复位 damage → 再读网格。
    /// 忽略返回值等于丢帧，所以标了 `#[must_use]`。
    #[must_use = "忽略返回值会丢掉这一帧的更新"]
    pub fn take_frame(&mut self) -> Option<Frame> {
        enum Damage {
            Full,
            /// (视口行号, 起始列, 结束列)。`LineDamageBounds.line` 已经是视口行。
            Parts(Vec<(usize, usize, usize)>),
        }

        let damage = match self.term.damage() {
            TermDamage::Full => Damage::Full,
            TermDamage::Partial(iter) => {
                Damage::Parts(iter.map(|b| (b.line, b.left, b.right)).collect())
            }
        };
        self.term.reset_damage();

        let offset = self.term.grid().display_offset() as i32;
        let cursor = self.cursor_state(offset);
        let cursor_changed = cursor != self.last_cursor;

        // 空闲去重：`damage()` 每次都会 "Always damage current cursor"，
        // 所以光标行永远在脏列表里。若唯一脏行就是光标行、光标没动、
        // 且该行内容指纹没变，就没有真正需要重画的东西。
        if let (Damage::Parts(parts), Some(cur)) = (&damage, cursor) {
            if parts.len() == 1 && !cursor_changed {
                if let Some((last_row, last_hash)) = self.last_cursor_row {
                    if last_row == cur.row
                        && parts[0].0 == cur.row as usize
                        && self.row_hash(parts[0].0, offset) == last_hash
                    {
                        return None;
                    }
                }
            }
        }

        let mut frame = Frame::new(self.seq + 1);
        let mut has_rows = false;

        match damage {
            Damage::Full => {
                frame.full = true;
                for row in 0..self.rows as usize {
                    if let Some(update) = self.read_row(row, 0, self.cols as usize - 1, offset) {
                        frame.rows.push(update);
                    }
                }
                has_rows = true;
            }
            Damage::Parts(parts) => {
                for (viewport_row, left, right) in parts {
                    if viewport_row >= self.rows as usize {
                        continue;
                    }
                    if let Some(update) = self.read_row(viewport_row, left, right, offset) {
                        frame.rows.push(update);
                        has_rows = true;
                    }
                }
            }
        }

        if !has_rows && !cursor_changed {
            return None;
        }

        frame.cursor = cursor;
        self.last_cursor = cursor;
        if let Some(c) = cursor {
            self.last_cursor_row = Some((c.row, self.row_hash(c.row as usize, offset)));
        }
        self.seq += 1;
        Some(frame)
    }

    /// 一行内容的指纹，用于判断"光标行是不是真的变了"。
    fn row_hash(&self, viewport_row: usize, offset: i32) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        if let Some(update) = self.read_row(viewport_row, 0, self.cols as usize - 1, offset) {
            for c in &update.cells {
                c.ch.hash(&mut hasher);
                c.fg.hash(&mut hasher);
                c.bg.hash(&mut hasher);
                c.flags.hash(&mut hasher);
            }
        }
        hasher.finish()
    }

    fn cursor_state(&self, display_offset: i32) -> Option<CursorState> {
        let content = self.term.renderable_content();
        let cursor = content.cursor;
        if cursor.shape == CursorShape::Hidden {
            return None;
        }
        let viewport_row = cursor.point.line.0 + display_offset;
        if viewport_row < 0 || viewport_row >= self.rows as i32 {
            return None;
        }
        Some(CursorState {
            row: viewport_row as u32,
            col: cursor.point.column.0 as u16,
            style: match cursor.shape {
                CursorShape::Block => CursorStyle::Block,
                CursorShape::Underline => CursorStyle::Underline,
                CursorShape::Beam => CursorStyle::Beam,
                CursorShape::HollowBlock => CursorStyle::HollowBlock,
                CursorShape::Hidden => CursorStyle::Block,
            },
            visible: true,
        })
    }

    /// 读视口某一行的一段。
    ///
    /// `viewport_row` 是视口行号（0 = 顶行），内部转成绝对行（可为负）。
    fn read_row(
        &self,
        viewport_row: usize,
        left: usize,
        right: usize,
        display_offset: i32,
    ) -> Option<RowUpdate> {
        if viewport_row >= self.rows as usize {
            return None;
        }
        // 视口行 → 绝对行：Line(0) 是视口顶行，向上滚 offset 行
        let abs_line = viewport_row as i32 - display_offset;
        let cols = self.cols as usize;
        let left = left.min(cols.saturating_sub(1));
        let right = right.min(cols.saturating_sub(1));
        if left > right {
            return None;
        }

        let grid = self.term.grid();
        let line_cells = &grid[Line(abs_line)];

        let mut cells = Vec::with_capacity(right - left + 1);
        for col in left..=right {
            let cell = &line_cells[Column(col)];
            cells.push(CellPack {
                ch: cell.c as u32,
                fg: map_color(cell.fg),
                bg: map_color(cell.bg),
                flags: map_flags(cell.flags),
            });
        }

        Some(RowUpdate {
            row: viewport_row as u32,
            left: left as u16,
            right: right as u16,
            cells,
        })
    }

    /// 调试用：导出整个视口为纯文本（每行一个 `\n`）。
    pub fn dump_text(&self) -> String {
        let grid = self.term.grid();
        let offset = grid.display_offset() as i32;
        let mut out = String::with_capacity(self.rows as usize * (self.cols as usize + 1));
        for row in 0..self.rows {
            let abs = row as i32 - offset;
            let line = &grid[Line(abs)];
            let mut line_text = String::with_capacity(self.cols as usize);
            for col in 0..self.cols as usize {
                line_text.push(line[Column(col)].c);
            }
            out.push_str(line_text.trim_end());
            out.push('\n');
        }
        out
    }
}

fn map_color(color: Color) -> u32 {
    match color {
        Color::Spec(rgb) => color_rgb(rgb.r, rgb.g, rgb.b),
        Color::Indexed(i) => color_indexed(i),
        Color::Named(name) => match name {
            NamedColor::Foreground => COLOR_DEFAULT_FG,
            NamedColor::Background => COLOR_DEFAULT_BG,
            NamedColor::Cursor => COLOR_DEFAULT_FG,
            other => color_indexed(named_to_index(other) as u8),
        },
    }
}

fn map_flags(flags: TFlags) -> u16 {
    let mut out = 0u16;
    if flags.contains(TFlags::BOLD) {
        out |= F::BOLD;
    }
    if flags.contains(TFlags::ITALIC) {
        out |= F::ITALIC;
    }
    if flags.contains(TFlags::UNDERLINE) {
        out |= F::UNDERLINE;
    }
    if flags.contains(TFlags::DOUBLE_UNDERLINE) {
        out |= F::DOUBLE_UL;
    }
    if flags.contains(TFlags::UNDERCURL) {
        out |= F::UNDERCURL;
    }
    if flags.contains(TFlags::DOTTED_UNDERLINE) {
        out |= F::DOTTED_UL;
    }
    if flags.contains(TFlags::DASHED_UNDERLINE) {
        out |= F::DASHED_UL;
    }
    if flags.contains(TFlags::STRIKEOUT) {
        out |= F::STRIKEOUT;
    }
    if flags.contains(TFlags::INVERSE) {
        out |= F::INVERSE;
    }
    if flags.contains(TFlags::HIDDEN) {
        out |= F::HIDDEN;
    }
    if flags.contains(TFlags::DIM) {
        out |= F::DIM;
    }
    if flags.contains(TFlags::WIDE_CHAR) {
        out |= F::WIDE_CHAR;
    }
    if flags.contains(TFlags::WIDE_CHAR_SPACER) {
        out |= F::WIDE_SPACER;
    }
    out
}

/// 让 `TermEngine` 在没有 IO 的前提下也能被单测构造。
impl TermEngine {
    #[cfg(test)]
    pub(crate) fn raw_text_of_row(&self, viewport_row: usize) -> String {
        let grid = self.term.grid();
        let offset = grid.display_offset() as i32;
        let abs = viewport_row as i32 - offset;
        let line = &grid[Line(abs)];
        let mut s = String::new();
        for col in 0..self.cols as usize {
            s.push(line[Column(col)].c);
        }
        s.trim_end().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine() -> TermEngine {
        TermEngine::new(20, 5, 100)
    }

    #[test]
    fn plain_text_lands_in_grid() {
        let mut e = engine();
        e.feed(b"hello");
        assert_eq!(e.raw_text_of_row(0), "hello");
    }

    #[test]
    fn newline_moves_to_next_row() {
        let mut e = engine();
        e.feed(b"a\r\nb");
        assert_eq!(e.raw_text_of_row(0), "a");
        assert_eq!(e.raw_text_of_row(1), "b");
    }

    #[test]
    fn frame_contains_only_damaged_rows() {
        let mut e = engine();
        let _ = e.take_frame(); // 消化初始的 Full
        e.feed(b"x");
        let f = e.take_frame().expect("应有帧");
        assert!(!f.full);
        assert_eq!(f.rows.len(), 1, "只应有一行脏");
        assert_eq!(f.rows[0].row, 0);
    }

    #[test]
    fn frame_reports_cursor() {
        let mut e = engine();
        e.feed(b"abc");
        let f = e.take_frame().expect("应有帧");
        let c = f.cursor.expect("应有光标");
        assert_eq!(c.row, 0);
        assert_eq!(c.col, 3);
    }

    #[test]
    fn damage_is_reset_between_frames() {
        let mut e = engine();
        e.feed(b"abc");
        assert!(e.take_frame().is_some());
        // 没有新输入，不应再产生脏行
        let second = e.take_frame();
        assert!(
            second.is_none(),
            "damage 未复位，第二帧不应有脏行：{:?}",
            second.map(|f| f.rows.len())
        );
    }

    #[test]
    fn ansi_color_becomes_indexed() {
        let mut e = engine();
        e.feed(b"\x1b[31mR\x1b[0m");
        let f = e.take_frame().expect("应有帧");
        let cell = &f.rows[0].cells[0];
        assert_eq!(cell.ch, b'R' as u32);
        assert_eq!(cell.fg, crate::term::frame::color_indexed(1), "31 应映射到调色板索引 1");
    }

    #[test]
    fn truecolor_becomes_rgb() {
        let mut e = engine();
        e.feed(b"\x1b[38;2;18;52;86mX\x1b[0m");
        let f = e.take_frame().expect("应有帧");
        assert_eq!(f.rows[0].cells[0].fg, color_rgb(18, 52, 86));
    }

    #[test]
    fn wide_char_sets_flags() {
        let mut e = engine();
        e.feed("中".as_bytes());
        let f = e.take_frame().expect("应有帧");
        assert_ne!(f.rows[0].cells[0].flags & F::WIDE_CHAR, 0, "应标记宽字符");
        assert_ne!(f.rows[0].cells[1].flags & F::WIDE_SPACER, 0, "右半应是 spacer");
    }

    #[test]
    fn bold_sets_flag() {
        let mut e = engine();
        e.feed(b"\x1b[1mB\x1b[0m");
        let f = e.take_frame().expect("应有帧");
        assert_ne!(f.rows[0].cells[0].flags & F::BOLD, 0);
    }

    #[test]
    fn resize_changes_dimensions() {
        let mut e = engine();
        e.resize(40, 10);
        assert_eq!(e.dimensions(), (40, 10));
        let f = e.take_frame().expect("resize 应产生 Full 帧");
        assert!(f.full);
        assert_eq!(f.rows.len(), 10);
    }

    #[test]
    fn scrolling_moves_viewport() {
        let mut e = TermEngine::new(20, 3, 100);
        for i in 0..10 {
            e.feed(format!("line{i}\r\n").as_bytes());
        }
        e.scroll_display(5);
        assert_eq!(e.display_offset(), 5);
        e.scroll_to_bottom();
        assert_eq!(e.display_offset(), 0);
    }

    #[test]
    fn pty_write_is_reported() {
        // 光标位置查询：ESC [ 6 n，终端应回 ESC [ row ; col R
        let mut e = engine();
        e.feed(b"\x1b[6n");
        let events = e.take_events();
        assert!(
            events
                .iter()
                .any(|ev| matches!(ev, SinkEvent::PtyWrite(b) if !b.is_empty())),
            "应产生 PtyWrite 应答，实际：{events:?}"
        );
    }
}
