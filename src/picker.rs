//! Interactive file picker. Draws on stderr so stdout stays clean for pipes.

use std::io::{self, Stderr};

use anyhow::Result;
use indicatif::HumanBytes;
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::layout::{Constraint, Flex, Layout, Rect};
use ratatui::prelude::CrosstermBackend;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Cell, Clear, Paragraph, Row, Table, TableState};
use ratatui::{Frame, Terminal};

use crate::meta::{IaFile, Item};

pub struct Picked {
    pub files: Vec<usize>,
    pub torrent: bool,
}

pub struct Options {
    /// Indices into item.files the user may choose from.
    pub candidates: Vec<usize>,
    /// Initially selected (indices into item.files).
    pub preselect: Vec<usize>,
    pub torrent_available: bool,
    pub torrent: bool,
}

#[derive(Copy, Clone, PartialEq)]
enum Sort {
    Name,
    Size,
    Format,
}

impl Sort {
    fn next(self) -> Self {
        match self {
            Sort::Name => Sort::Size,
            Sort::Size => Sort::Format,
            Sort::Format => Sort::Name,
        }
    }
    fn label(self) -> &'static str {
        match self {
            Sort::Name => "name",
            Sort::Size => "size",
            Sort::Format => "format",
        }
    }
}

struct App<'a> {
    item: &'a Item,
    candidates: Vec<usize>,
    selected: Vec<bool>, // indexed like item.files
    view: Vec<usize>,    // indices into item.files, in display order
    table: TableState,
    filter: String,
    editing: bool,
    show_meta: bool,
    sort: Sort,
    formats: Vec<String>,
    format_idx: Option<usize>,
    torrent_available: bool,
    torrent: bool,
    help: bool,
    page: usize,
    matcher: Matcher,
}

/// Restores the terminal even if we bail out or panic.
struct Guard;

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stderr(), LeaveAlternateScreen);
    }
}

pub fn run(item: &Item, opts: Options) -> Result<Option<Picked>> {
    let mut selected = vec![false; item.files.len()];
    for &i in &opts.preselect {
        selected[i] = true;
    }
    let mut formats: Vec<String> = opts
        .candidates
        .iter()
        .map(|&i| item.files[i].format.clone())
        .collect();
    formats.sort();
    formats.dedup();

    // hide IA's bookkeeping files unless they're all there is, or preselected
    let only_meta = opts
        .candidates
        .iter()
        .all(|&i| item.files[i].source == "metadata");
    let meta_selected = opts
        .preselect
        .iter()
        .any(|&i| item.files[i].source == "metadata");

    let mut app = App {
        item,
        candidates: opts.candidates,
        selected,
        view: Vec::new(),
        table: TableState::default().with_selected(Some(0)),
        filter: String::new(),
        editing: false,
        show_meta: only_meta || meta_selected,
        sort: Sort::Name,
        formats,
        format_idx: None,
        torrent_available: opts.torrent_available,
        torrent: opts.torrent && opts.torrent_available,
        help: false,
        page: 10,
        matcher: Matcher::new(Config::DEFAULT.match_paths()),
    };
    app.rebuild();

    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(io::stderr(), LeaveAlternateScreen);
        prev_hook(info);
    }));

    enable_raw_mode()?;
    let _guard = Guard;
    execute!(io::stderr(), EnterAlternateScreen)?;
    let mut term: Terminal<CrosstermBackend<Stderr>> =
        Terminal::new(CrosstermBackend::new(io::stderr()))?;

    loop {
        term.draw(|f| app.draw(f))?;
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        match app.handle(key) {
            Flow::Continue => {}
            Flow::Cancel => return Ok(None),
            Flow::Done => {
                let mut files: Vec<usize> = (0..app.selected.len())
                    .filter(|&i| app.selected[i])
                    .collect();
                if files.is_empty() {
                    // enter on an empty selection takes the row under the cursor
                    if let Some(i) = app.cursor_file() {
                        files.push(i);
                    } else {
                        continue;
                    }
                }
                return Ok(Some(Picked {
                    files,
                    torrent: app.torrent,
                }));
            }
        }
    }
}

enum Flow {
    Continue,
    Cancel,
    Done,
}

impl App<'_> {
    fn file(&self, i: usize) -> &IaFile {
        &self.item.files[i]
    }

    fn cursor_file(&self) -> Option<usize> {
        self.table
            .selected()
            .and_then(|r| self.view.get(r).copied())
    }

    fn rebuild(&mut self) {
        let keep = self.cursor_file();
        let pattern = (!self.filter.is_empty())
            .then(|| Pattern::parse(&self.filter, CaseMatching::Ignore, Normalization::Smart));
        let fmt = self.format_idx.map(|i| self.formats[i].clone());
        let mut buf = Vec::new();
        let mut view: Vec<usize> = Vec::new();
        for &i in &self.candidates {
            let f = &self.item.files[i];
            if !self.show_meta && f.source == "metadata" && !self.selected[i] {
                continue;
            }
            if fmt.as_ref().is_some_and(|x| *x != f.format) {
                continue;
            }
            if let Some(p) = &pattern
                && p.score(Utf32Str::new(&f.name, &mut buf), &mut self.matcher)
                    .is_none()
            {
                continue;
            }
            view.push(i);
        }
        let files = &self.item.files;
        match self.sort {
            Sort::Name => view.sort_by(|&a, &b| files[a].name.cmp(&files[b].name)),
            Sort::Size => view.sort_by(|&a, &b| files[b].size.cmp(&files[a].size)),
            Sort::Format => view.sort_by(|&a, &b| {
                (&files[a].format, &files[a].name).cmp(&(&files[b].format, &files[b].name))
            }),
        }
        self.view = view;
        let row = keep
            .and_then(|k| self.view.iter().position(|&i| i == k))
            .unwrap_or_else(|| {
                self.table
                    .selected()
                    .unwrap_or(0)
                    .min(self.view.len().saturating_sub(1))
            });
        self.table.select(if self.view.is_empty() {
            None
        } else {
            Some(row)
        });
    }

    fn move_by(&mut self, delta: isize) {
        if self.view.is_empty() {
            return;
        }
        let cur = self.table.selected().unwrap_or(0) as isize;
        let max = self.view.len() as isize - 1;
        self.table
            .select(Some((cur + delta).clamp(0, max) as usize));
    }

    fn set_visible(&mut self, f: impl Fn(bool) -> bool) {
        for &i in &self.view {
            self.selected[i] = f(self.selected[i]);
        }
    }

    fn handle(&mut self, key: KeyEvent) -> Flow {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && matches!(key.code, KeyCode::Char('c')) {
            return Flow::Cancel;
        }
        if self.editing {
            match key.code {
                KeyCode::Enter => self.editing = false,
                KeyCode::Esc => {
                    self.editing = false;
                    self.filter.clear();
                    self.rebuild();
                }
                KeyCode::Backspace => {
                    self.filter.pop();
                    self.rebuild();
                }
                KeyCode::Char('u') if ctrl => {
                    self.filter.clear();
                    self.rebuild();
                }
                KeyCode::Char('w') if ctrl => {
                    let t = self
                        .filter
                        .trim_end()
                        .rfind(' ')
                        .map(|p| p + 1)
                        .unwrap_or(0);
                    self.filter.truncate(t);
                    self.rebuild();
                }
                KeyCode::Down => self.move_by(1),
                KeyCode::Up => self.move_by(-1),
                KeyCode::Char(c) if !ctrl => {
                    self.filter.push(c);
                    self.rebuild();
                }
                _ => {}
            }
            return Flow::Continue;
        }
        if self.help {
            self.help = false;
            return Flow::Continue;
        }
        let page = self.page as isize;
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => return Flow::Cancel,
            KeyCode::Enter => return Flow::Done,
            KeyCode::Down | KeyCode::Char('j') => self.move_by(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_by(-1),
            KeyCode::PageDown => self.move_by(page),
            KeyCode::PageUp => self.move_by(-page),
            KeyCode::Char('d') if ctrl => self.move_by(page / 2),
            KeyCode::Char('u') if ctrl => self.move_by(-page / 2),
            KeyCode::Home | KeyCode::Char('g') => self.move_by(isize::MIN / 2),
            KeyCode::End | KeyCode::Char('G') => self.move_by(isize::MAX / 2),
            KeyCode::Char(' ') | KeyCode::Tab => {
                if let Some(i) = self.cursor_file() {
                    self.selected[i] = !self.selected[i];
                    self.move_by(1);
                }
            }
            KeyCode::Char('a') => self.set_visible(|_| true),
            KeyCode::Char('n') => self.set_visible(|_| false),
            KeyCode::Char('i') => self.set_visible(|s| !s),
            KeyCode::Char('/') => self.editing = true,
            KeyCode::Char('f') | KeyCode::Char('F') if !self.formats.is_empty() => {
                let n = self.formats.len();
                let fwd = key.code == KeyCode::Char('f');
                self.format_idx = match (self.format_idx, fwd) {
                    (None, true) => Some(0),
                    (None, false) => Some(n - 1),
                    (Some(i), true) => (i + 1 < n).then_some(i + 1),
                    (Some(i), false) => i.checked_sub(1),
                };
                self.rebuild();
            }
            KeyCode::Char('s') => {
                self.sort = self.sort.next();
                self.rebuild();
            }
            KeyCode::Char('m') => {
                self.show_meta = !self.show_meta;
                self.rebuild();
            }
            KeyCode::Char('t') if self.torrent_available => self.torrent = !self.torrent,
            KeyCode::Char('?') => self.help = true,
            _ => {}
        }
        Flow::Continue
    }

    fn draw(&mut self, f: &mut Frame) {
        let [head, body, status, keys] = Layout::vertical([
            Constraint::Length(3),
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(f.area());

        let dim = Style::new().fg(Color::DarkGray);
        let accent = Style::new().fg(Color::Cyan);

        // header
        let total: u64 = self
            .candidates
            .iter()
            .filter_map(|&i| self.file(i).size)
            .sum();
        let mut meta = vec![
            Span::styled(self.item.id.clone(), accent),
            Span::styled("  |  ", dim),
            Span::raw(format!(
                "{} files, {}",
                self.candidates.len(),
                HumanBytes(total)
            )),
            Span::styled("  |  ", dim),
        ];
        if self.torrent_available {
            meta.push(Span::raw("torrent available, "));
            meta.push(if self.torrent {
                Span::styled("using it", Style::new().fg(Color::Green).bold())
            } else {
                Span::styled("not using it", dim)
            });
            meta.push(Span::styled(" (t)", dim));
        } else {
            meta.push(Span::styled("no torrent", dim));
        }
        let header = Text::from(vec![
            Line::from(Span::styled(self.item.title(), Style::new().bold())),
            Line::from(meta),
        ]);
        f.render_widget(Paragraph::new(header), head);

        // table
        self.page = body.height.saturating_sub(2).max(1) as usize;
        let rows = self
            .view
            .iter()
            .map(|&i| {
                let file = self.file(i);
                let on = self.selected[i];
                let mark = if on {
                    Span::styled("[x]", Style::new().fg(Color::Green).bold())
                } else {
                    Span::styled("[ ]", dim)
                };
                let mut name = vec![Span::styled(
                    file.name.clone(),
                    if on {
                        Style::new().fg(Color::Green)
                    } else {
                        Style::new()
                    },
                )];
                if file.private {
                    name.push(Span::styled("  private", Style::new().fg(Color::Yellow)));
                }
                let src = match file.source.as_str() {
                    "original" => "orig",
                    "derivative" => "deriv",
                    "metadata" => "meta",
                    other => other,
                }
                .to_string();
                let row_style = if file.source == "metadata" {
                    dim
                } else {
                    Style::new()
                };
                Row::new(vec![
                    Cell::from(mark),
                    Cell::from(Line::from(name)),
                    Cell::from(
                        Line::from(
                            file.size
                                .map(|s| HumanBytes(s).to_string())
                                .unwrap_or_default(),
                        )
                        .right_aligned(),
                    ),
                    Cell::from(Span::styled(file.format.clone(), dim)),
                    Cell::from(Span::styled(src, dim)),
                ])
                .style(row_style)
            })
            .collect::<Vec<_>>();
        let table = Table::new(
            rows,
            [
                Constraint::Length(3),
                Constraint::Fill(1),
                Constraint::Length(11),
                Constraint::Length(24),
                Constraint::Length(5),
            ],
        )
        .header(
            Row::new(["", "name", "size", "format", "src"].map(|h| {
                if h == "size" {
                    Cell::from(Line::from(h).right_aligned())
                } else {
                    Cell::from(h)
                }
            }))
            .style(dim.add_modifier(Modifier::UNDERLINED)),
        )
        .column_spacing(2)
        .row_highlight_style(
            Style::new()
                .bg(Color::Indexed(236))
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol(Span::styled("> ", accent));
        f.render_stateful_widget(table, body, &mut self.table);
        if self.view.is_empty() {
            let msg = Paragraph::new(Span::styled("no files match", dim)).centered();
            f.render_widget(
                msg,
                Rect {
                    y: body.y + 2,
                    height: 1,
                    ..body
                },
            );
        }

        // status line
        let (n, bytes) = self
            .selected
            .iter()
            .enumerate()
            .filter(|(_, s)| **s)
            .fold((0usize, 0u64), |(n, b), (i, _)| {
                (n + 1, b + self.file(i).size.unwrap_or(0))
            });
        let mut st = vec![
            Span::styled(
                format!("{n} selected, {}", HumanBytes(bytes)),
                Style::new().bold(),
            ),
            Span::styled("  |  ", dim),
            Span::raw(format!(
                "{}/{} shown",
                self.view.len(),
                self.candidates.len()
            )),
            Span::styled("  |  ", dim),
            Span::raw(format!("sort {}", self.sort.label())),
        ];
        if let Some(i) = self.format_idx {
            st.push(Span::styled("  |  ", dim));
            st.push(Span::raw(format!("format {}", self.formats[i])));
        }
        if !self.show_meta {
            st.push(Span::styled("  |  ", dim));
            st.push(Span::styled("meta hidden", dim));
        }
        if self.editing || !self.filter.is_empty() {
            st.push(Span::styled("  |  ", dim));
            st.push(Span::styled("/", accent));
            st.push(Span::raw(self.filter.clone()));
            if self.editing {
                st.push(Span::styled("_", accent.add_modifier(Modifier::SLOW_BLINK)));
            }
        }
        f.render_widget(Paragraph::new(Line::from(st)), status);

        let hints = if self.editing {
            "type to filter (fzf syntax: 'exact ^prefix suffix$ !not)   enter keep   esc clear"
        } else {
            "space toggle  a all  n none  i invert  / filter  f format  s sort  m meta  t torrent  enter go  q quit  ? help"
        };
        f.render_widget(Paragraph::new(Span::styled(hints, dim)), keys);

        if self.help {
            draw_help(f);
        }
    }
}

fn draw_help(f: &mut Frame) {
    const HELP: &[(&str, &str)] = &[
        ("j k / arrows", "move"),
        ("pgup pgdn ^u ^d", "page"),
        ("g G / home end", "top, bottom"),
        ("space, tab", "toggle file under cursor"),
        ("a / n / i", "select / clear / invert everything shown"),
        ("/", "filter by name (fuzzy, fzf syntax)"),
        ("f / F", "cycle format filter"),
        ("s", "cycle sort: name, size, format"),
        ("m", "show or hide IA metadata files"),
        ("t", "toggle downloading over BitTorrent"),
        ("enter", "download selection (or the file under cursor)"),
        ("q, esc", "quit without downloading"),
    ];
    let lines: Vec<Line> = HELP
        .iter()
        .map(|(k, v)| {
            Line::from(vec![
                Span::styled(format!("{k:>18}  "), Style::new().fg(Color::Cyan)),
                Span::raw(*v),
            ])
        })
        .collect();
    let [area] = Layout::vertical([Constraint::Length(lines.len() as u16 + 2)])
        .flex(Flex::Center)
        .areas(f.area());
    let [area] = Layout::horizontal([Constraint::Length(68)])
        .flex(Flex::Center)
        .areas(area);
    f.render_widget(Clear, area);
    f.render_widget(
        Paragraph::new(lines).block(
            Block::bordered()
                .border_type(BorderType::Rounded)
                .title(" keys "),
        ),
        area,
    );
}
