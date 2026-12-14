//! Application shell: event loop, screen stack, background jobs.
//!
//! Background work (gh calls, git, LSP I/O) runs on plain threads that report
//! back through a single `Msg` channel; the UI thread never blocks on I/O.

mod actions;
mod help;
mod issue;
mod main_screen;
mod optimistic;
mod picker;
mod pr;
pub mod ui;

pub use pr::KEYS as PR_KEYS;

use crate::config::{self, Config};
use crate::gh::model::*;
use crate::gh::mutation::{self, Job, Mutation};
use crate::highlight::Highlighter;
use crate::source::Source;
use anyhow::Result;
use ratatui::DefaultTerminal;
use ratatui::Frame;
use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton,
    MouseEvent, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::layout::{Constraint, Layout, Position};
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::widgets::{Clear, Paragraph};
use ratatui_textarea::{TextArea, WrapMode};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, SystemTime};

const REFRESHING: &str = "refreshing…";

/// (index of the repo in `Ctx::sources`, PR or issue number)
pub type Key = (usize, u64);

// Messages are moved once through a channel, so boxing the big results buys nothing.
#[allow(clippy::large_enum_variant)]
pub enum Msg {
    /// Search results for a view of the main screen.
    Activity(usize, Result<Activity>),
    /// A repo cloned by `Ctx::clone_repo`, with its path.
    Cloned(usize, Result<PathBuf>),
    /// With the sequence number of the request (`Ctx::next_seq`).
    Issue(Key, u64, Result<IssueDetail>),
    /// With the sequence number of the request (`Ctx::next_seq`), to drop answers overtaken by a later one.
    Pr(Key, u64, Result<PrDetail>),
    Files(Key, u64, Result<(Vec<ChangedFile>, HashMap<String, bool>)>),
    Fetched(Key, Result<()>),
    /// All paths at the PR head.
    Tree(Key, Result<Vec<String>>),
    FileText(Key, String, Result<String>),
    Worktree(Key, Result<PathBuf>),
    /// From the language server with this id (not counted as a background job).
    Lsp(i64, crate::lsp::Event),
    /// With the id `Ctx::mutate` gave it.
    Mutated(Key, u64, Mutation, Result<()>),
    /// (id, name) of a repo's labels or users, for the actions menu.
    Choices(Key, actions::Edit, Result<Vec<(String, String)>>),
}

/// Something that needs the terminal, run between frames.
pub enum External {
    /// Finish a draft in $EDITOR, then send it.
    Compose { to: To, text: String },
    /// Open a file at a 1-based line in $EDITOR.
    Open { path: PathBuf, line: u32 },
    /// A custom command (`sh -c`), then wait for Enter so its output can be read.
    Run(String),
}

/// Where a draft goes once written.
pub enum To {
    /// GitHub: `mutation`, with the text as its body.
    GitHub {
        key: Key,
        pr_id: String,
        mutation: Mutation,
        /// A failed op this draft retries: dropped once the draft is sent (or emptied).
        retries: Option<u64>,
    },
    /// Claude Code, through the inbox file: the text after `context`.
    Claude { context: String },
}

/// A comment or message being written in the compose box.
pub struct Draft {
    to: To,
    text: TextArea<'static>,
}

pub enum Action {
    None,
    Push(Screen),
    /// `q`: close the screen, and quit from the last one.
    Pop,
    /// `Esc`: back to the screen underneath, never out of revu.
    Back,
    Quit,
    Help,
}

pub enum Screen {
    Issue(Box<issue::IssueScreen>),
    Pr(Box<pr::PrScreen>),
}

impl Screen {
    fn on_key(&mut self, k: KeyEvent, ctx: &mut Ctx) -> Action {
        match self {
            Screen::Issue(s) => s.on_key(k, ctx),
            Screen::Pr(s) => s.on_key(k, ctx),
        }
    }
    fn on_click(&mut self, pos: Position, ctx: &mut Ctx) -> Action {
        match self {
            Screen::Issue(_) => Action::None,
            Screen::Pr(s) => s.on_click(pos, ctx),
        }
    }
    fn on_msg(&mut self, msg: Msg, ctx: &mut Ctx) -> Option<Msg> {
        match self {
            Screen::Issue(s) => s.on_msg(msg, ctx),
            Screen::Pr(s) => s.on_msg(msg, ctx),
        }
    }
    fn render(&mut self, f: &mut Frame, area: ratatui::layout::Rect, ctx: &Ctx) {
        match self {
            Screen::Issue(s) => s.render(f, area, ctx),
            Screen::Pr(s) => s.render(f, area, ctx),
        }
    }
    fn help(&self) -> &'static [(&'static str, &'static str)] {
        match self {
            Screen::Issue(_) => issue::HELP,
            Screen::Pr(_) => pr::HELP,
        }
    }
}

/// State shared with every screen.
pub struct Ctx {
    pub cfg: Config,
    /// Every repo seen so far; `Key`s index into it, so it only grows.
    pub sources: Vec<Source>,
    /// Remembered local clones, by lowercased owner/name.
    links: HashMap<String, PathBuf>,
    pub hl: Highlighter,
    pub viewer: String,
    tx: Sender<Msg>,
    worker: Sender<Job<Key>>,
    /// Background jobs not yet reported back, for the activity indicator.
    inflight: usize,
    status: Option<(String, bool)>,
    external: Option<External>,
    draft: Option<Draft>,
    actions: Option<actions::Menu>,
    /// PRs whose review submit/discard is sent but not yet reloaded.
    pub submitting: Vec<Key>,
    /// Numbers requests and writes, in the order they are made.
    seq: u64,
    /// Comment writes shown before GitHub has them (see `optimistic`).
    ops: Vec<optimistic::Op>,
    /// Bumped whenever `ops` change, so screens know to lay them again.
    ops_version: u64,
}

impl Ctx {
    pub fn spawn(&mut self, job: impl FnOnce() -> Msg + Send + 'static) {
        self.inflight += 1;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(job());
        });
    }

    pub fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    /// Queues a write; comment ones show on screen right away.
    pub fn mutate(&mut self, key: Key, pr_id: &str, mutation: Mutation) {
        self.inflight += 1;
        if matches!(mutation, Mutation::Submit { .. } | Mutation::DiscardReview) {
            self.submitting.push(key);
        }
        let id = self.next_seq();
        if optimistic::shown(&mutation) {
            self.ops.push(optimistic::Op {
                id,
                key,
                pr_id: pr_id.to_string(),
                mutation: mutation.clone(),
                state: optimistic::State::Sending,
                created_at: ui::now_ts(),
            });
            self.ops_version += 1;
        }
        let _ = self.worker.send(Job {
            id,
            key,
            pr_id: pr_id.to_string(),
            mutation,
        });
    }

    /// The writes not yet seen in a load of `key`, in the order sent.
    pub fn ops(&self, key: Key) -> impl Iterator<Item = &optimistic::Op> {
        self.ops.iter().filter(move |o| o.key == key)
    }

    pub fn ops_version(&self) -> u64 {
        self.ops_version
    }

    /// Records how write `id` went: a failed one goes, unless it holds text to retry.
    fn settle(&mut self, id: u64, ok: bool) {
        let seq = self.next_seq();
        if let Some(i) = self.ops.iter().position(|o| o.id == id) {
            if ok {
                self.ops[i].state = optimistic::State::Sent(seq);
            } else if optimistic::kept(&self.ops[i].mutation) {
                self.ops[i].state = optimistic::State::Failed;
            } else {
                self.ops.remove(i);
            }
            self.ops_version += 1;
        }
    }

    /// A load of `key` asked for as request `seq` answered: the writes done before it are in it.
    pub fn loaded(&mut self, key: Key, seq: u64) {
        let before = self.ops.len();
        self.ops
            .retain(|o| o.key != key || !matches!(o.state, optimistic::State::Sent(s) if s < seq));
        if self.ops.len() != before {
            self.ops_version += 1;
        }
    }

    /// Drops a failed comment; one still sending can't be called back.
    pub fn drop_failed(&mut self, id: u64) {
        match self.ops.iter().position(|o| o.id == id) {
            Some(i) if self.ops[i].state == optimistic::State::Failed => {
                self.ops.remove(i);
                self.ops_version += 1;
                self.info("dropped");
            }
            _ => self.info("still sending, try again in a moment"),
        }
    }

    /// Reopens a failed comment in the compose box, to send it again (or drop it, emptied).
    pub fn retry(&mut self, id: u64) {
        let Some(op) = self.ops.iter().find(|o| o.id == id) else {
            return;
        };
        if op.state != optimistic::State::Failed {
            return self.info("still sending, try again in a moment");
        }
        let (key, pr_id, mutation) = (op.key, op.pr_id.clone(), op.mutation.clone());
        let text = match &mutation {
            Mutation::AddThread { body, .. } | Mutation::Reply { body, .. } | Mutation::Comment { body } => {
                body.clone()
            }
            _ => String::new(),
        };
        self.draft_to(
            To::GitHub {
                key,
                pr_id,
                mutation,
                retries: Some(id),
            },
            &text,
        );
    }

    /// The latest failed top-level comment on `key`, if any.
    pub fn failed_comment(&self, key: Key) -> Option<u64> {
        self.ops(key)
            .filter(|o| o.state == optimistic::State::Failed && matches!(o.mutation, Mutation::Comment { .. }))
            .last()
            .map(|o| o.id)
    }

    pub fn compose(&mut self, key: Key, pr_id: &str, mutation: Mutation) {
        self.draft_to(
            To::GitHub {
                key,
                pr_id: pr_id.to_string(),
                mutation,
                retries: None,
            },
            "",
        );
    }

    fn draft_to(&mut self, to: To, text: &str) {
        let mut text = TextArea::new(text.lines().map(String::from).collect());
        text.set_wrap_mode(WrapMode::WordOrGlyph);
        text.set_cursor_line_style(ratatui::style::Style::new());
        self.draft = Some(Draft { to, text });
    }

    /// Queues the comment or message; an empty one is dropped, except a review submit.
    fn send(&mut self, to: To, body: String) {
        match to {
            To::GitHub { retries: Some(id), .. } if body.is_empty() => self.drop_failed(id),
            To::GitHub { mutation, .. } if body.is_empty() && !matches!(mutation, Mutation::Submit { .. }) => {
                self.info("empty comment, cancelled")
            }
            To::GitHub {
                key,
                pr_id,
                mutation,
                retries,
            } => {
                if let Some(id) = retries {
                    self.ops.retain(|o| o.id != id);
                    self.ops_version += 1;
                }
                // Comments show their own "sending…".
                if !optimistic::shown(&mutation) {
                    self.info("sending…");
                }
                self.mutate(key, &pr_id, mutation.with_body(body));
            }
            To::Claude { .. } if body.is_empty() => self.info("empty message, cancelled"),
            To::Claude { context } => match send_to_claude(&format!("{context}\n{body}")) {
                Ok(()) => self.info("sent to Claude"),
                Err(e) => self.error(format!("sending to Claude failed: {e}")),
            },
        }
    }

    /// Opens the actions menu of a PR or issue (the `M` key).
    pub fn actions(&mut self, menu: actions::Menu) {
        self.actions = Some(menu);
    }

    pub fn open_in_editor(&mut self, path: PathBuf, line: u32) {
        self.external = Some(External::Open { path, line });
    }

    pub fn run(&mut self, cmd: String) {
        self.external = Some(External::Run(cmd));
    }

    pub fn ask_claude(&mut self, context: String) {
        if std::env::var_os(CLAUDE_INBOX).is_none() {
            return self.error("start revu from Claude Code (/revu) to send it messages");
        }
        self.draft_to(To::Claude { context }, "");
    }

    pub fn sender(&self) -> Sender<Msg> {
        self.tx.clone()
    }

    pub fn clear_status(&mut self) {
        self.status = None;
    }

    /// Shown until every request in flight has answered.
    pub fn refreshing(&mut self) {
        self.info(REFRESHING);
    }

    pub fn info(&mut self, s: impl Into<String>) {
        self.status = Some((s.into(), false));
    }

    pub fn error(&mut self, e: impl std::fmt::Display) {
        self.status = Some((e.to_string(), true));
    }

    pub fn repo(&self, i: usize) -> &str {
        &self.sources[i].repo
    }

    pub fn owner_name(&self, i: usize) -> (String, String) {
        let (o, n) = self.sources[i].owner_name();
        (o.to_string(), n.to_string())
    }

    /// The index of `repo` in `sources`, added (with its remembered clone) if new.
    pub fn repo_index(&mut self, repo: &str) -> usize {
        if let Some(i) = self.sources.iter().position(|s| s.repo.eq_ignore_ascii_case(repo)) {
            return i;
        }
        let local = self.links.get(&repo.to_lowercase()).cloned();
        self.sources.push(Source {
            repo: repo.to_string(),
            local,
        });
        self.sources.len() - 1
    }

    /// Pinned repos come first: configured ones, then the clone revu runs from.
    pub fn pinned(&self, repo: &str) -> Option<usize> {
        self.cfg.repos.iter().position(|r| r.name.eq_ignore_ascii_case(repo))
    }

    /// `clone_dir/name`: short paths, a fork and its parent would collide (reported, not overwritten).
    pub fn clone_target(&self, i: usize) -> PathBuf {
        self.cfg.clone_dir().join(self.owner_name(i).1)
    }

    pub fn clone_repo(&mut self, i: usize) {
        if let Some(p) = &self.sources[i].local {
            return self.info(format!("already cloned at {}", p.display()));
        }
        let (repo, dir) = (self.repo(i).to_string(), self.clone_target(i));
        self.info(format!("cloning {repo} into {}…", dir.display()));
        self.spawn(move || {
            // An existing clone of the same repo there is just linked.
            let same = config::local_repo(&dir).is_ok_and(|r| r.name.eq_ignore_ascii_case(&repo));
            let res = match same {
                true => Ok(()),
                false if dir.exists() => Err(anyhow::anyhow!("{} already exists", dir.display())),
                false => crate::gh::clone(&repo, &dir),
            };
            Msg::Cloned(i, res.map(|()| dir))
        });
    }

    pub fn browse(&mut self, key: Key) {
        let repo = self.repo(key.0).to_string();
        if let Err(e) = crate::gh::browse(&repo, key.1) {
            self.error(e);
        }
    }
}

pub struct App {
    ctx: Ctx,
    rx: Receiver<Msg>,
    main: main_screen::MainScreen,
    stack: Vec<Screen>,
    help: Option<help::Help>,
    quit: bool,
    /// Opened on one PR (`--pr`): leaving it quits.
    single: bool,
}

/// File the Claude Code mod set for us: one JSON line `{"text": ...}` per message.
const CLAUDE_INBOX: &str = "REVU_CLAUDE_INBOX";

impl App {
    /// `pr`: (owner/name, number) to open alone instead of the home screen.
    pub fn new(cfg: Config, pr: Option<(String, u64)>) -> Self {
        let (tx, rx) = channel();
        let done_tx = tx.clone();
        let worker = mutation::spawn_worker(move |job: Job<Key>, res| {
            let _ = done_tx.send(Msg::Mutated(job.key, job.id, job.mutation, res));
        });
        let links = config::links();
        let sources = cfg
            .repos
            .iter()
            .map(|r| Source {
                repo: r.name.clone(),
                local: r.path.clone().or_else(|| links.get(&r.name.to_lowercase()).cloned()),
            })
            .collect();
        let hl = Highlighter::new(cfg.theme.as_deref());
        let mut ctx = Ctx {
            cfg,
            sources,
            links,
            hl,
            viewer: String::new(),
            tx,
            worker,
            inflight: 0,
            status: None,
            external: None,
            draft: None,
            actions: None,
            submitting: Vec::new(),
            seq: 0,
            ops: Vec::new(),
            ops_version: 0,
        };
        let single = pr.is_some();
        // With --pr the home screen is never shown: skip its search.
        let main = match single {
            true => main_screen::MainScreen::empty(),
            false => main_screen::MainScreen::new(&mut ctx),
        };
        let stack = pr
            .map(|(repo, n)| {
                let key = (ctx.repo_index(&repo), n);
                Screen::Pr(Box::new(pr::PrScreen::open(key, &mut ctx)))
            })
            .into_iter()
            .collect();
        Self {
            ctx,
            rx,
            main,
            stack,
            help: None,
            quit: false,
            single,
        }
    }

    pub fn run(mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        let mut dirty = true;
        while !self.quit {
            if dirty {
                terminal.draw(|f| self.render(f))?;
                dirty = false;
            }
            // Handle every queued key before redrawing, so held keys don't lag.
            let mut timeout = Duration::from_millis(50);
            while event::poll(timeout)? {
                match event::read()? {
                    Event::Key(k) if k.kind == KeyEventKind::Press => self.on_key(k),
                    // The wheel scrolls whatever has focus, like j/k.
                    Event::Mouse(m) if m.kind == MouseEventKind::ScrollDown => self.on_key(KeyCode::Down.into()),
                    Event::Mouse(m) if m.kind == MouseEventKind::ScrollUp => self.on_key(KeyCode::Up.into()),
                    // Sideways, code views scroll themselves; elsewhere it's h/l.
                    Event::Mouse(m) if matches!(m.kind, MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight) => {
                        if !self.on_mouse(m) {
                            let right = m.kind == MouseEventKind::ScrollRight;
                            self.on_key(if right { KeyCode::Right } else { KeyCode::Left }.into())
                        }
                    }
                    Event::Mouse(m) if m.kind == MouseEventKind::Down(MouseButton::Left) => {
                        if !self.on_mouse(m) {
                            self.on_click(Position::new(m.column, m.row))
                        }
                    }
                    // Motion reports flood in while the pointer moves; redraw only when a border reacts.
                    Event::Mouse(m) if !self.on_mouse(m) => {
                        timeout = Duration::ZERO;
                        continue;
                    }
                    _ => {}
                }
                dirty = true;
                timeout = Duration::ZERO;
                if self.ctx.external.is_some() || self.quit {
                    break;
                }
            }
            while let Ok(msg) = self.rx.try_recv() {
                self.on_msg(msg);
                dirty = true;
            }
            // Keeps the spinner turning while requests are in flight.
            dirty |= self.ctx.inflight > 0;
            if let Some(ext) = self.ctx.external.take() {
                self.run_external(ext, terminal);
                terminal.clear()?;
                dirty = true;
            }
        }
        Ok(())
    }

    fn on_key(&mut self, k: KeyEvent) {
        if k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL) {
            self.quit = true;
            return;
        }
        if let Some(h) = &mut self.help {
            if !h.on_key(k) {
                self.help = None;
            }
            return;
        }
        self.ctx.status = None;
        if self.ctx.draft.is_some() {
            return self.on_draft_key(k);
        }
        if let Some(mut menu) = self.ctx.actions.take() {
            if menu.on_key(k, &mut self.ctx) {
                self.ctx.actions = Some(menu);
            }
            return;
        }
        let action = match self.stack.last_mut() {
            Some(s) => s.on_key(k, &mut self.ctx),
            None => self.main.on_key(k, &mut self.ctx),
        };
        self.apply(action);
    }

    fn on_draft_key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let Some(d) = self.ctx.draft.as_mut() else { return };
        match k.code {
            KeyCode::Esc => {
                self.ctx.draft = None;
                self.ctx.info("cancelled");
            }
            KeyCode::Char('s') if ctrl => {
                let d = self.ctx.draft.take().unwrap();
                let body = d.text.lines().join("\n").trim().to_string();
                self.ctx.send(d.to, body);
            }
            KeyCode::Char('o') if ctrl => {
                let d = self.ctx.draft.take().unwrap();
                self.ctx.external = Some(External::Compose {
                    text: d.text.lines().join("\n"),
                    to: d.to,
                });
            }
            _ => {
                d.text.input(k);
            }
        }
    }

    fn on_click(&mut self, pos: Position) {
        if self.ctx.draft.is_some() || self.ctx.actions.take().is_some() {
            return;
        }
        if self.help.take().is_some() {
            return;
        }
        self.ctx.status = None;
        let action = match self.stack.last_mut() {
            Some(s) => s.on_click(pos, &mut self.ctx),
            None => self.main.on_click(pos, &mut self.ctx),
        };
        self.apply(action);
    }

    /// Pane borders: hover, grab and drag. True when one reacted.
    fn on_mouse(&mut self, m: MouseEvent) -> bool {
        match self.stack.last_mut() {
            Some(Screen::Pr(s)) if self.ctx.draft.is_none() && self.ctx.actions.is_none() && self.help.is_none() => {
                s.on_mouse(m)
            }
            _ => false,
        }
    }

    fn apply(&mut self, action: Action) {
        match action {
            Action::None => {}
            Action::Push(s) => self.stack.push(s),
            Action::Pop => {
                if self.stack.pop().is_none() || (self.single && self.stack.is_empty()) {
                    self.quit = true;
                }
            }
            Action::Back => {
                if self.stack.len() > 1 || (!self.single && !self.stack.is_empty()) {
                    self.stack.pop();
                } else {
                    self.ctx.info("q to quit");
                }
            }
            Action::Quit => self.quit = true,
            Action::Help => {
                let help = self.stack.last().map_or(main_screen::HELP, |s| s.help());
                let mut lines: Vec<(String, String)> = help.iter().map(|&(k, d)| (k.into(), d.into())).collect();
                if matches!(self.stack.last(), Some(Screen::Pr(_))) && !self.ctx.cfg.commands.is_empty() {
                    lines.push((String::new(), "custom commands".into()));
                    lines.extend(self.ctx.cfg.commands.iter().map(|c| (c.key.to_string(), c.run.clone())));
                }
                self.help = Some(help::Help::new(lines));
            }
        }
    }

    fn on_msg(&mut self, msg: Msg) {
        if !matches!(msg, Msg::Lsp(..)) {
            self.ctx.inflight = self.ctx.inflight.saturating_sub(1);
            if self.ctx.inflight == 0 && self.ctx.status.as_ref().is_some_and(|(s, _)| s == REFRESHING) {
                self.ctx.clear_status();
            }
        }
        let msg = match msg {
            Msg::Activity(view, r) => return self.main.on_activity(view, r, &mut self.ctx),
            Msg::Cloned(i, r) => {
                match r {
                    Ok(dir) => {
                        let repo = self.ctx.repo(i).to_string();
                        if let Err(e) = config::save_link(&repo, &dir) {
                            self.ctx.error(e);
                        } else {
                            self.ctx.info(format!("cloned {repo} into {}", dir.display()));
                        }
                        self.ctx.links.insert(repo.to_lowercase(), dir.clone());
                        self.ctx.sources[i].local = Some(dir);
                    }
                    Err(e) => self.ctx.error(format!("clone failed: {e}")),
                }
                return;
            }
            Msg::Choices(key, edit, r) => {
                if let Some(mut menu) = self.ctx.actions.take()
                    && menu.on_choices(key, edit, r, &mut self.ctx)
                {
                    self.ctx.actions = Some(menu);
                }
                return;
            }
            Msg::Mutated(key, id, m, res) => {
                if res.is_ok() {
                    self.main.on_mutated(key, &m);
                }
                self.ctx.settle(id, res.is_ok());
                match &res {
                    Ok(()) if m.needs_reload() => self.ctx.info("saved"),
                    Ok(()) => {}
                    Err(e) => self.ctx.error(optimistic::failure(&m, e)),
                }
                Msg::Mutated(key, id, m, res)
            }
            m => m,
        };
        let mut msg = Some(msg);
        for s in self.stack.iter_mut().rev() {
            msg = s.on_msg(msg.take().unwrap(), &mut self.ctx);
            if msg.is_none() {
                break;
            }
        }
    }

    fn run_external(&mut self, ext: External, _terminal: &mut DefaultTerminal) {
        match ext {
            External::Compose { to, text } => {
                let file = config::cache_dir().join("COMMENT.md");
                match compose(&file, &text) {
                    Ok(body) => self.ctx.send(to, body),
                    Err(e) => self.ctx.info(format!("cancelled ({e})")),
                }
            }
            External::Open { path, line } => {
                if let Err(e) = with_terminal_released(&mut editor(&[&format!("+{line}"), &path.to_string_lossy()])) {
                    self.ctx.error(e);
                }
            }
            External::Run(cmd) => {
                use std::io::Write;
                restore_terminal();
                let status = Command::new("sh").arg("-c").arg(&cmd).status();
                print!("\n[revu] press Enter to go back");
                let _ = std::io::stdout().flush();
                let _ = std::io::stdin().read_line(&mut String::new());
                init_terminal();
                match status {
                    Ok(s) if s.success() => {}
                    Ok(s) => self.ctx.error(format!("{cmd} exited with {s}")),
                    Err(e) => self.ctx.error(e),
                }
            }
        }
    }

    fn render(&mut self, f: &mut Frame) {
        let [body, bar] = Layout::vertical([Constraint::Fill(1), Constraint::Length(1)]).areas(f.area());
        match self.stack.last_mut() {
            Some(s) => s.render(f, body, &self.ctx),
            None => self.main.render(f, body, &self.ctx),
        }

        let mut right = Vec::new();
        if self.ctx.inflight > 0 {
            const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
            let ms = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            right.push(format!("{} ", FRAMES[(ms / 80 % 10) as usize]).yellow());
        }
        let count = |s: optimistic::State| self.ctx.ops.iter().filter(|o| o.state == s).count();
        match count(optimistic::State::Sending) {
            0 => {}
            n => right.push(format!("{n} sending ").yellow()),
        }
        match count(optimistic::State::Failed) {
            0 => {}
            n => right.push(format!("{n} not sent ").red()),
        }
        if let Some((s, err)) = &self.ctx.status {
            right.push(if *err { s.clone().red() } else { s.clone().green() });
        }
        let right = Line::from(right).right_aligned();
        f.render_widget(Paragraph::new(Line::from(" ? help").dark_gray()), bar);
        f.render_widget(right, bar);

        if let Some(mut menu) = self.ctx.actions.take() {
            menu.render(f, &self.ctx);
            self.ctx.actions = Some(menu);
        }
        if let Some(d) = &mut self.ctx.draft {
            let area = ui::centered(f.area(), 90, 16);
            d.text.set_block(
                ui::block(draft_title(&d.to), true).title_bottom(
                    Line::from(" Ctrl-s send · Esc cancel · Ctrl-o $EDITOR ")
                        .dark_gray()
                        .right_aligned(),
                ),
            );
            f.render_widget(Clear, area);
            f.render_widget(&d.text, area);
        }

        if let Some(h) = &mut self.help {
            h.render(f);
        }
    }
}

/// `ratatui::init` plus mouse reporting.
pub fn init_terminal() -> DefaultTerminal {
    let terminal = ratatui::init();
    let _ = execute!(std::io::stdout(), EnableMouseCapture);
    terminal
}

pub fn restore_terminal() {
    let _ = execute!(std::io::stdout(), DisableMouseCapture);
    ratatui::restore();
}

/// Runs a command with the terminal handed over to it.
pub fn with_terminal_released(cmd: &mut Command) -> Result<()> {
    restore_terminal();
    let status = cmd.status();
    init_terminal();
    let status = status?;
    anyhow::ensure!(status.success(), "{cmd:?} exited with {status}");
    Ok(())
}

/// `$EDITOR` (shell-split, e.g. "nvim -u NONE") with extra args.
pub fn editor(args: &[&str]) -> Command {
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg("exec ${VISUAL:-${EDITOR:-vi}} \"$@\"")
        .arg("sh")
        .args(args);
    cmd
}

fn draft_title(to: &To) -> String {
    let mutation = match to {
        To::GitHub { mutation, .. } => mutation,
        To::Claude { context } => return format!("to Claude: {}", context.lines().next().unwrap_or_default()),
    };
    match mutation {
        Mutation::AddThread {
            path, line, start_line, ..
        } => match start_line {
            Some(s) => format!("comment {path}:{s}-{line}"),
            None => format!("comment {path}:{line}"),
        },
        Mutation::Reply { .. } => "reply".into(),
        Mutation::Submit { event, .. } => format!("review: {}", event.to_lowercase().replace('_', " ")),
        _ => "comment".into(),
    }
}

fn send_to_claude(text: &str) -> Result<()> {
    use std::io::Write;
    let path = std::env::var_os(CLAUDE_INBOX).ok_or_else(|| anyhow::anyhow!("{CLAUDE_INBOX} is not set"))?;
    let line = serde_json::json!({ "text": text }).to_string();
    if let Some(dir) = std::path::Path::new(&path).parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    // One write per message, so the reader never sees half a line.
    Ok(f.write_all(format!("{line}\n").as_bytes())?)
}

/// Lets the user write a comment; errors when the editor exits non-zero (`:cq`).
fn compose(file: &PathBuf, text: &str) -> Result<String> {
    std::fs::create_dir_all(file.parent().unwrap())?;
    std::fs::write(file, text)?;
    with_terminal_released(&mut editor(&[&file.to_string_lossy()]))?;
    Ok(std::fs::read_to_string(file)?.trim().to_string())
}
