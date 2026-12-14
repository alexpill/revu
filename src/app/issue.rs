//! Issue page: description and comments.

use super::{Action, Ctx, Key, Msg};
use super::{actions, optimistic, ui};
use crate::gh::{self, model::IssueDetail, mutation::Mutation};
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::Stylize;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};

pub const HELP: &[(&str, &str)] = &[
    ("j/k Ctrl-d/u", "scroll (PageUp/PageDown too)"),
    ("g/G", "top / bottom"),
    ("C", "comment (or retry the one not sent)"),
    ("M", "actions: labels, assignees (confirmed first)"),
    ("o", "open in browser"),
    ("Ctrl-r", "refresh"),
    ("Esc", "back (never quits)"),
    ("q / Q", "close (quits when it's the last screen) / quit"),
];

pub struct IssueScreen {
    key: Key,
    /// As fetched, then as shown: with the comments in flight added.
    fetched: Option<IssueDetail>,
    detail: Option<Result<IssueDetail, String>>,
    /// `Ctx::ops_version` when `detail` was laid.
    laid: u64,
    scroll: u16,
}

impl IssueScreen {
    pub fn open(key: Key, ctx: &mut Ctx) -> Self {
        let s = Self {
            key,
            fetched: None,
            detail: None,
            laid: 0,
            scroll: 0,
        };
        s.load(ctx);
        s
    }

    fn load(&self, ctx: &mut Ctx) {
        let (key, n) = (self.key, ctx.next_seq());
        let (owner, name) = ctx.owner_name(key.0);
        ctx.spawn(move || Msg::Issue(key, n, gh::issue(&owner, &name, key.1)));
    }

    /// Lays the comments in flight over the issue as fetched.
    fn lay(&mut self, ctx: &Ctx) {
        self.laid = ctx.ops_version();
        if let Some(fetched) = &self.fetched {
            let mut d = fetched.clone();
            optimistic::apply_issue(&mut d, ctx.ops(self.key), &ctx.viewer);
            self.detail = Some(Ok(d));
        }
    }

    pub fn on_msg(&mut self, msg: Msg, ctx: &mut Ctx) -> Option<Msg> {
        match msg {
            Msg::Issue(key, n, r) if key == self.key => match r {
                Ok(d) => {
                    ctx.loaded(key, n);
                    self.fetched = Some(d);
                    self.lay(ctx);
                }
                Err(e) => {
                    self.fetched = None;
                    self.detail = Some(Err(e.to_string()));
                }
            },
            Msg::Mutated(key, ..) if key == self.key => self.load(ctx),
            m => return Some(m),
        }
        None
    }

    pub fn on_key(&mut self, k: KeyEvent, ctx: &mut Ctx) -> Action {
        if self.laid != ctx.ops_version() {
            self.lay(ctx);
        }
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Char('q') => return Action::Pop,
            KeyCode::Char('Q') => return Action::Quit,
            KeyCode::Esc => return Action::Back,
            KeyCode::Char('?') => return Action::Help,
            KeyCode::Char('r') if ctrl => {
                self.load(ctx);
                ctx.refreshing();
            }
            KeyCode::Char('d') if ctrl => self.scroll += 15,
            KeyCode::PageDown => self.scroll += 15,
            KeyCode::Char('u') if ctrl => self.scroll = self.scroll.saturating_sub(15),
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(15),
            KeyCode::Char('j') | KeyCode::Down => self.scroll += 1,
            KeyCode::Char('k') | KeyCode::Up => self.scroll = self.scroll.saturating_sub(1),
            KeyCode::Char('g') => self.scroll = 0,
            KeyCode::Char('G') => self.scroll = u16::MAX / 2,
            KeyCode::Char('o') => ctx.browse(self.key),
            KeyCode::Char('M') => {
                if let Some(Ok(d)) = &self.detail {
                    ctx.actions(actions::Menu::new(
                        self.key,
                        &d.id,
                        &d.title,
                        &d.labels,
                        &d.assignees,
                        None,
                    ));
                }
            }
            KeyCode::Char('C') => {
                if let Some(id) = ctx.failed_comment(self.key) {
                    ctx.retry(id);
                } else if let Some(Ok(d)) = &self.detail {
                    ctx.compose(self.key, &d.id, Mutation::Comment { body: String::new() });
                }
            }
            _ => {}
        }
        Action::None
    }

    pub fn render(&mut self, f: &mut Frame, area: Rect, ctx: &Ctx) {
        if self.laid != ctx.ops_version() {
            self.lay(ctx);
        }
        let title = format!("{} #{}", ctx.repo(self.key.0), self.key.1);
        let d = match &self.detail {
            None => {
                return f.render_widget(
                    Paragraph::new(" loading…").dark_gray().block(ui::block(title, true)),
                    area,
                );
            }
            Some(Err(e)) => {
                return f.render_widget(Paragraph::new(e.clone()).red().block(ui::block(title, true)), area);
            }
            Some(Ok(d)) => d,
        };
        let state = if d.state == "OPEN" {
            " open ".on_green().black()
        } else {
            " closed ".on_magenta().black()
        };
        let mut lines = vec![
            Line::from(vec![state, " ".into(), d.title.clone().bold()]),
            Line::from(vec![
                ui::login(&d.author).into(),
                format!(" opened {}", ui::ago_text(&d.created_at)).dark_gray(),
            ]),
        ];
        let labels: Vec<Span> = d
            .labels
            .nodes
            .iter()
            .map(|l| format!(" {} ", l.name).on_dark_gray())
            .collect();
        if !labels.is_empty() {
            lines.push(Line::from(labels));
        }
        if !d.assignees.nodes.is_empty() {
            let who: Vec<_> = d.assignees.nodes.iter().map(|a| a.login.as_str()).collect();
            lines.push(Line::from(format!("assigned: {}", who.join(", "))).dark_gray());
        }
        lines.push(Line::default());
        let width = area.width.saturating_sub(2) as usize;
        lines.extend(ui::comment(&d.author, &d.created_at, "".into(), &d.body, &ctx.hl));
        lines.push(ui::separator(width));
        lines.push(Line::default());
        for c in &d.comments.nodes {
            lines.extend(ui::comment(
                &c.author,
                &c.created_at,
                ui::sync_badge(c.sync),
                &c.body,
                &ctx.hl,
            ));
        }
        let lines: Vec<_> = lines.into_iter().flat_map(|l| ui::wrap_comment(l, width)).collect();
        self.scroll = self.scroll.min(lines.len().saturating_sub(1) as u16);
        let p = Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((self.scroll, 0))
            .block(ui::block(title, true));
        f.render_widget(p, area);
    }
}
