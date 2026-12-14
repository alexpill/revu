//! Read-only code buffers: any file of the PR head (or outside it, for
//! language-server jumps into dependencies), with search and LSP motions.

use super::Outcome;
use super::files::{WHEEL_X, cells, slice, vertical, with_cursor, word_motion};
use crate::app::ui::{self, DIM, SELECTED};
use crate::highlight::{Highlighter, StyledLine};
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::Stylize;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

pub struct Buffer {
    /// Repo-relative, or absolute for files outside the repo.
    pub path: String,
    /// Raw lines; `None` while loading.
    lines: Option<Result<Vec<String>, String>>,
    hl: Vec<StyledLine>,
    pub cursor: usize,
    /// Display column (tabs expanded).
    pub col: usize,
    scroll: usize,
    /// First column shown when lines aren't wrapped.
    hscroll: usize,
    /// The wheel scrolled sideways: leave the view there until a key other than up/down.
    hfree: bool,
    wrap: bool,
    height: usize,
    code_area: Rect,
    /// (line, first column) of each row on screen.
    rows: Vec<(usize, usize)>,
    gutter: usize,
    code_w: usize,
    pending_g: bool,
    /// `/` prompt being typed, and the last search.
    input: Option<String>,
    search: String,
}

impl Buffer {
    pub fn loading(path: String, cursor: usize, col: usize) -> Self {
        Self {
            path,
            lines: None,
            hl: Vec::new(),
            cursor,
            col,
            scroll: 0,
            hscroll: 0,
            hfree: false,
            wrap: false,
            code_area: Rect::default(),
            rows: Vec::new(),
            gutter: 4,
            code_w: 80,
            height: 20,
            pending_g: false,
            input: None,
            search: String::new(),
        }
    }

    pub fn loaded(&mut self, text: Result<String, String>, hl: &Highlighter) {
        self.lines = Some(text.map(|t| t.lines().map(String::from).collect()));
        if let Some(Ok(lines)) = &self.lines {
            self.hl = hl.file(&self.path, lines.iter().map(String::as_str));
            // Center the target line once.
            self.scroll = self.cursor.saturating_sub(self.height / 3);
        }
    }

    pub fn goto(&mut self, line: usize, col: usize) {
        self.cursor = line;
        self.col = col;
        self.scroll = line.saturating_sub(self.height / 3);
        self.hfree = false;
    }

    pub fn raw_line(&self, n: usize) -> Option<&str> {
        self.lines.as_ref()?.as_ref().ok()?.get(n).map(String::as_str)
    }

    fn len(&self) -> usize {
        self.lines.as_ref().and_then(|l| l.as_ref().ok()).map_or(0, Vec::len)
    }

    fn chars(&self) -> Vec<char> {
        self.raw_line(self.cursor)
            .map(|l| l.replace('\t', "    ").chars().collect())
            .unwrap_or_default()
    }

    fn move_to(&mut self, line: usize) {
        self.cursor = line.min(self.len().saturating_sub(1));
    }

    /// Next (or previous) line containing the search, case-insensitive, wrapping.
    fn find(&mut self, forward: bool) {
        let needle = self.search.to_lowercase();
        let n = self.len();
        if needle.is_empty() || n == 0 {
            return;
        }
        let hit = (1..=n)
            .map(|o| {
                if forward {
                    (self.cursor + o) % n
                } else {
                    (self.cursor + n - o) % n
                }
            })
            .find(|&i| self.raw_line(i).is_some_and(|l| l.to_lowercase().contains(&needle)));
        if let Some(i) = hit {
            let line = self.raw_line(i).unwrap().replace('\t', "    ").to_lowercase();
            let col = line.find(&needle).map_or(0, |b| line[..b].chars().count());
            self.goto(i, col);
        }
    }

    pub fn on_key(&mut self, k: KeyEvent) -> Outcome {
        if let Some(input) = &mut self.input {
            match k.code {
                KeyCode::Esc => self.input = None,
                KeyCode::Enter => {
                    self.search = self.input.take().unwrap_or_default();
                    self.find(true);
                }
                KeyCode::Backspace => {
                    input.pop();
                }
                KeyCode::Char(c) => input.push(c),
                _ => {}
            }
            return Outcome::Handled;
        }
        let pos = || Some((self.path.clone(), self.cursor as u32, self.col));
        if std::mem::take(&mut self.pending_g) {
            return match k.code {
                KeyCode::Char('g') => {
                    self.move_to(0);
                    Outcome::Handled
                }
                KeyCode::Char('d') => pos().map_or(Outcome::Handled, |(p, l, c)| Outcome::Definition(p, l, c)),
                KeyCode::Char('r') => pos().map_or(Outcome::Handled, |(p, l, c)| Outcome::References(p, l, c)),
                _ => Outcome::Handled,
            };
        }
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        self.hfree &= vertical(&k);
        self.on_motion_key(k, ctrl)
    }

    fn on_motion_key(&mut self, k: KeyEvent, ctrl: bool) -> Outcome {
        let pos = || Some((self.path.clone(), self.cursor as u32, self.col));
        match k.code {
            KeyCode::Char('z') if k.modifiers.contains(KeyModifiers::ALT) => {
                self.wrap = !self.wrap;
                self.hscroll = 0;
            }
            KeyCode::Char('j') | KeyCode::Down => self.move_to(self.cursor + 1),
            KeyCode::Char('k') | KeyCode::Up => self.move_to(self.cursor.saturating_sub(1)),
            KeyCode::Char('d') if ctrl => self.move_to(self.cursor + self.height / 2),
            KeyCode::PageDown => self.move_to(self.cursor + self.height / 2),
            KeyCode::Char('u') if ctrl => self.move_to(self.cursor.saturating_sub(self.height / 2)),
            KeyCode::PageUp => self.move_to(self.cursor.saturating_sub(self.height / 2)),
            KeyCode::Char('h') | KeyCode::Left => self.col = self.col.saturating_sub(1),
            KeyCode::Char('l') | KeyCode::Right => self.col = (self.col + 1).min(self.chars().len().saturating_sub(1)),
            KeyCode::Char('w') => self.col = word_motion(&self.chars(), self.col, true),
            KeyCode::Char('b') => self.col = word_motion(&self.chars(), self.col, false),
            KeyCode::Char('0') => self.col = 0,
            KeyCode::Char('$') => self.col = self.chars().len().saturating_sub(1),
            KeyCode::Char('g') => self.pending_g = true,
            KeyCode::Char('G') => self.move_to(usize::MAX),
            KeyCode::Char('/') => self.input = Some(String::new()),
            KeyCode::Char('n') => self.find(true),
            KeyCode::Char('N') => self.find(false),
            KeyCode::Char('K') => return pos().map_or(Outcome::Handled, |(p, l, c)| Outcome::Hover(p, l, c)),
            _ => return Outcome::Unhandled,
        }
        Outcome::Handled
    }

    /// Moves the cursor to the clicked line and column.
    pub fn on_click(&mut self, pos: Position) {
        if self.input.is_some() {
            return;
        }
        self.pending_g = false;
        if let Some(&(line, start)) = ui::row_at(self.code_area, 0, pos).and_then(|r| self.rows.get(r)) {
            self.cursor = line;
            let x = (pos.x - self.code_area.x) as usize;
            self.col = (x.saturating_sub(self.gutter) + start).min(self.chars().len().saturating_sub(1));
        }
    }

    /// The sideways wheel scrolls unwrapped lines.
    pub fn on_mouse(&mut self, m: MouseEvent) -> bool {
        if !matches!(m.kind, MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight) {
            return false;
        }
        if !self.wrap {
            let max = (0..self.len())
                .filter_map(|i| self.raw_line(i))
                .map(cells)
                .max()
                .unwrap_or(0);
            self.hscroll = match m.kind {
                MouseEventKind::ScrollRight => self.hscroll + WHEEL_X,
                _ => self.hscroll.saturating_sub(WHEEL_X),
            }
            .min(max.saturating_sub(self.code_w));
            self.hfree = true;
        }
        true
    }

    pub fn render(&mut self, f: &mut Frame, area: Rect) {
        let block = ui::block(&self.path, true);
        let inner = block.inner(area);
        f.render_widget(block, area);
        let lines = match &self.lines {
            None => return f.render_widget(Paragraph::new(" loading…").dark_gray(), inner),
            Some(Err(e)) => return f.render_widget(Paragraph::new(format!(" {e}")).red(), inner),
            Some(Ok(l)) => l,
        };
        let (code_area, prompt) = match &self.input {
            Some(_) => {
                let [a, b] = Layout::vertical([Constraint::Fill(1), Constraint::Length(1)]).areas(inner);
                (a, Some(b))
            }
            None => (inner, None),
        };
        self.height = code_area.height as usize;
        self.code_area = code_area;
        self.cursor = self.cursor.min(lines.len().saturating_sub(1));
        let width = lines.len().to_string().len().max(3);
        self.gutter = width + 1;
        self.code_w = (code_area.width as usize).saturating_sub(self.gutter).max(1);
        let code_w = self.code_w;
        let line_w = |i: usize| {
            self.hl
                .get(i)
                .map_or(0, |l| l.iter().map(|s| s.content.chars().count()).sum())
        };
        let segs = |i: usize| {
            if self.wrap {
                line_w(i).div_ceil(code_w).max(1)
            } else {
                1
            }
        };
        let col = self.col.min(line_w(self.cursor).saturating_sub(1));
        let cur_seg = if self.wrap { col / code_w } else { 0 };
        if self.cursor < self.scroll {
            self.scroll = self.cursor;
        } else if self.cursor >= self.scroll + self.height {
            self.scroll = self.cursor + 1 - self.height;
        }
        // Wrapped lines above may still push the cursor's row off the bottom.
        while self.wrap && self.scroll < self.cursor {
            if (self.scroll..self.cursor).map(segs).sum::<usize>() + cur_seg < self.height {
                break;
            }
            self.scroll += 1;
        }
        if self.wrap {
            self.hscroll = 0;
        } else if !self.hfree {
            if col < self.hscroll {
                self.hscroll = col;
            } else if col >= self.hscroll + code_w {
                self.hscroll = col + 1 - code_w;
            }
        }
        self.rows.clear();
        let mut rendered = Vec::new();
        'lines: for i in self.scroll..self.hl.len() {
            let cur = i == self.cursor;
            for s in 0..segs(i) {
                if rendered.len() == self.height {
                    break 'lines;
                }
                let start = if self.wrap { s * code_w } else { self.hscroll };
                let gutter = match s {
                    0 => format!("{:>width$} ", i + 1),
                    _ => " ".repeat(width + 1),
                };
                let mut spans = vec![Span::styled(gutter, if cur { ui::ACCENT.into() } else { DIM })];
                let code = slice(&self.hl[i], start, code_w);
                // Off screen while the wheel scrolled away from it.
                match col.checked_sub(start).filter(|&c| cur && c < code_w) {
                    Some(c) => spans.extend(with_cursor(&code, c)),
                    None => spans.extend(code),
                }
                let line = Line::from(spans);
                rendered.push(if cur { line.patch_style(SELECTED) } else { line });
                self.rows.push((i, start));
            }
        }
        f.render_widget(Paragraph::new(rendered), code_area);
        if let (Some(p), Some(input)) = (prompt, &self.input) {
            f.render_widget(
                Paragraph::new(Line::from(vec!["/".cyan(), input.clone().into(), "█".dark_gray()])),
                p,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::KeyModifiers;

    fn screen(b: &mut Buffer) -> Vec<String> {
        let mut t = Terminal::new(TestBackend::new(16, 5)).unwrap();
        t.draw(|f| b.render(f, f.area())).unwrap();
        let buf = t.backend().buffer();
        (1..4)
            .map(|y| (1..15).map(|x| buf[(x, y)].symbol()).collect())
            .collect()
    }

    #[test]
    fn wraps_and_scrolls_sideways() {
        // 14 inner columns: a 4-cell gutter leaves 10 for code.
        let mut b = Buffer::loading("a.txt".into(), 0, 0);
        b.loaded(Ok("0123456789abcdef\nx".into()), &Highlighter::new(None));
        assert_eq!(screen(&mut b)[0], "  1 0123456789");

        let wheel = |kind| MouseEvent {
            kind,
            column: 5,
            row: 2,
            modifiers: KeyModifiers::NONE,
        };
        assert!(b.on_mouse(wheel(MouseEventKind::ScrollRight)));
        assert_eq!(screen(&mut b)[0], "  1 456789abcd");
        b.on_mouse(wheel(MouseEventKind::ScrollRight)); // capped at the longest line
        assert_eq!(screen(&mut b)[0], "  1 6789abcdef");
        b.on_key(KeyCode::Char('0').into()); // moving in the line comes back to the cursor
        assert_eq!(screen(&mut b)[0], "  1 0123456789");

        b.on_key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::ALT));
        assert_eq!(screen(&mut b), ["  1 0123456789", "    abcdef    ", "  2 x         "]);
        b.on_click(Position::new(6, 2)); // second row of line 1
        assert_eq!((b.cursor, b.col), (0, 11));
    }
}
