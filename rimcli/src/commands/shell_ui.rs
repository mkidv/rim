// SPDX-License-Identifier: MIT

//! Interactive `ratatui` Explorer TUI (`rim shell --ui`, compiled with `--features ui`).

use std::fs::File;
use std::io::{self, Write};
use std::path::Path;
use std::time::Duration;

use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap};

use rimfs::core::resolver::attr::{FileAttributes, NodeKind};
use rimfs::core::vfs::{VfsCapabilities, VfsDirEntry, VfsStat};
use rimio::prelude::ReadOnlyFileRimIO;

use crate::commands::shell::{format_hexdump, resolve_shell_path};
use crate::session::{DiskSession, PartitionSummary, SessionMode};
use crate::ui::format::pretty_bytes;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusPane {
    Partitions,
    Entries,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum InputMode {
    Normal,
    Filter,
    Mkdir,
    Extract,
    PutHost,
    Rename(String),
    ConfirmDelete(String),
}

struct ExplorerApp {
    session: DiskSession,
    partitions: Vec<PartitionSummary>,
    part_state: ListState,
    active_part: Option<usize>,
    active_fs: String,
    active_caps: VfsCapabilities,
    cwd: String,
    all_entries: Vec<VfsDirEntry>,
    entry_state: ListState,
    focus: FocusPane,
    filter: String,
    input_mode: InputMode,
    input_buf: String,
    force_hex: bool,
    preview_title: String,
    preview_body: String,
    preview_scroll: u16,
    status_msg: String,
}

impl ExplorerApp {
    fn new(session: DiskSession, initial_partition: Option<usize>) -> anyhow::Result<Self> {
        let partitions = session.summarize_partitions()?;
        let active_idx = initial_partition
            .and_then(|p| partitions.iter().position(|x| x.index == p))
            .unwrap_or(0);
        let active_part = partitions.get(active_idx).map(|p| p.index);

        let mut part_state = ListState::default();
        if !partitions.is_empty() {
            part_state.select(Some(active_idx));
        }

        let mut app = Self {
            session,
            partitions,
            part_state,
            active_part,
            active_fs: "Unknown".to_string(),
            active_caps: VfsCapabilities::default(),
            cwd: "/".to_string(),
            all_entries: Vec::new(),
            entry_state: ListState::default(),
            focus: FocusPane::Entries,
            filter: String::new(),
            input_mode: InputMode::Normal,
            input_buf: String::new(),
            force_hex: false,
            preview_title: "Preview".to_string(),
            preview_body: String::new(),
            preview_scroll: 0,
            status_msg: "Ready — 'q' quit, Tab panes, '/' filter, PgUp/PgDn scroll preview"
                .to_string(),
        };
        app.reload_dir();
        Ok(app)
    }

    fn visible_entries(&self) -> Vec<VfsDirEntry> {
        let mut out = Vec::new();
        if self.cwd != "/" && self.filter.is_empty() {
            out.push(VfsDirEntry {
                name: "..".to_string(),
                stat: VfsStat::new_dir(FileAttributes::new_dir()),
            });
        }
        if self.filter.is_empty() {
            out.extend(self.all_entries.iter().cloned());
        } else {
            let needle = self.filter.to_ascii_lowercase();
            out.extend(
                self.all_entries
                    .iter()
                    .filter(|e| e.name.to_ascii_lowercase().contains(&needle))
                    .cloned(),
            );
        }
        out
    }

    fn reload_dir(&mut self) {
        self.all_entries.clear();
        self.preview_scroll = 0;
        let cwd = self.cwd.clone();
        match self.session.with_vfs_read(self.active_part, |vfs| {
            let id = vfs.identifier().to_string();
            let caps = vfs.capabilities();
            let entries = vfs
                .read_dir_entries(&cwd)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            Ok((id, caps, entries))
        }) {
            Ok((id, caps, entries)) => {
                self.active_fs = id;
                self.active_caps = caps;
                self.all_entries = entries;
                if self.visible_entries().is_empty() {
                    self.entry_state.select(None);
                } else {
                    self.entry_state.select(Some(0));
                }
                self.refresh_preview();
            }
            Err(e) => {
                self.active_fs = "Unavailable".to_string();
                self.active_caps = VfsCapabilities::default();
                self.entry_state.select(None);
                self.preview_title = "Error".to_string();
                self.preview_body = format!("{e}");
                self.status_msg = format!("Error: {e}");
            }
        }
    }

    fn selected_entry(&self) -> Option<VfsDirEntry> {
        let idx = self.entry_state.selected()?;
        self.visible_entries().get(idx).cloned()
    }

    fn refresh_preview(&mut self) {
        self.preview_scroll = 0;
        let Some(entry) = self.selected_entry() else {
            self.preview_title = "Preview".to_string();
            self.preview_body = "(empty directory)".to_string();
            return;
        };

        if entry.name == ".." {
            self.preview_title = ".. (Parent Directory)".to_string();
            self.preview_body = format!("Press Enter or Backspace to go up from {}", self.cwd);
            return;
        }

        let full_path = resolve_shell_path(&self.cwd, &entry.name);
        self.preview_title = format!("{} ({:?})", entry.name, entry.stat.kind());

        if entry.stat.is_dir() {
            let count = self
                .session
                .with_vfs_read(self.active_part, |vfs| {
                    Ok(vfs.read_dir(&full_path).map(|v| v.len()).unwrap_or(0))
                })
                .unwrap_or(0);
            self.preview_body = format!(
                "Directory: {full_path}\nItems: {count}\nRead-only: {}\nHidden: {}",
                entry.stat.attr.read_only, entry.stat.attr.hidden
            );
            return;
        }

        match self.session.with_vfs_read(self.active_part, |vfs| {
            let mut reader = vfs
                .open_file(&full_path)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            let total = reader.total_size().map_err(|e| anyhow::anyhow!("{e}"))?;
            let cap = (total as usize).min(16384);
            let mut buf = vec![0u8; cap];
            if cap > 0 {
                reader
                    .read_at(0, &mut buf)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
            }
            Ok((total, buf))
        }) {
            Ok((total, buf)) => {
                let header = format!(
                    "Path: {full_path}\nSize: {} ({total} bytes)\n\n",
                    pretty_bytes(total)
                );
                let is_text =
                    !self.force_hex && !buf.contains(&0) && std::str::from_utf8(&buf).is_ok();
                if is_text {
                    let text = std::str::from_utf8(&buf).unwrap_or("");
                    self.preview_body = format!("{header}{text}");
                } else {
                    self.preview_body = format!("{header}{}", format_hexdump(&buf, 2048));
                }
            }
            Err(e) => {
                self.preview_body = format!("Cannot preview: {e}");
            }
        }
    }

    fn move_selection(&mut self, delta: isize) {
        match self.focus {
            FocusPane::Partitions => {
                let len = self.partitions.len();
                if len == 0 {
                    return;
                }
                let cur = self.part_state.selected().unwrap_or(0) as isize;
                let next = (cur + delta).clamp(0, (len - 1) as isize) as usize;
                self.part_state.select(Some(next));
                self.active_part = Some(self.partitions[next].index);
                self.cwd = "/".to_string();
                self.filter.clear();
                self.reload_dir();
            }
            FocusPane::Entries => {
                let len = self.visible_entries().len();
                if len == 0 {
                    self.entry_state.select(None);
                    return;
                }
                let cur = self.entry_state.selected().unwrap_or(0) as isize;
                let next = (cur + delta).clamp(0, (len - 1) as isize) as usize;
                self.entry_state.select(Some(next));
                self.refresh_preview();
            }
        }
    }

    fn enter_selected(&mut self) {
        if self.focus == FocusPane::Partitions {
            self.focus = FocusPane::Entries;
            return;
        }
        if let Some(entry) = self.selected_entry() {
            if entry.name == ".." {
                self.go_up();
            } else if entry.stat.is_dir() {
                self.cwd = resolve_shell_path(&self.cwd, &entry.name);
                self.filter.clear();
                self.reload_dir();
            }
        }
    }

    fn go_up(&mut self) {
        if self.cwd != "/" {
            self.cwd = resolve_shell_path(&self.cwd, "..");
            self.filter.clear();
            self.reload_dir();
        }
    }

    fn extract_selected(&mut self, host_dst: &str) {
        let Some(entry) = self.selected_entry() else {
            return;
        };
        if entry.name == ".." || entry.stat.is_dir() {
            self.status_msg =
                "Extract supports files; use `rim copy` for full directories".to_string();
            return;
        }
        let full_path = resolve_shell_path(&self.cwd, &entry.name);
        match self.session.with_vfs_read(self.active_part, |vfs| {
            let mut reader = vfs
                .open_file(&full_path)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            let total = reader.total_size().map_err(|e| anyhow::anyhow!("{e}"))?;
            let mut out = File::create(host_dst)?;
            let mut buf = [0u8; 65536];
            let mut off = 0u64;
            while off < total {
                let chunk = ((total - off) as usize).min(buf.len());
                reader
                    .read_at(off, &mut buf[..chunk])
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                out.write_all(&buf[..chunk])?;
                off += chunk as u64;
            }
            Ok(total)
        }) {
            Ok(total) => {
                self.status_msg = format!(
                    "Extracted {} ({}) -> {host_dst}",
                    entry.name,
                    pretty_bytes(total)
                );
            }
            Err(e) => {
                self.status_msg = format!("Extract failed: {e}");
            }
        }
    }

    fn put_host_file(&mut self, spec: &str) {
        if self.session.mode() == SessionMode::ReadOnly {
            self.status_msg = "Read-only session — reopen with --rw or --sandbox".to_string();
            return;
        }
        let mut parts = spec.split_whitespace();
        let Some(host_src) = parts.next() else {
            return;
        };
        let dst_name = parts.next().unwrap_or_else(|| {
            Path::new(host_src)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file")
        });
        let dst_path = resolve_shell_path(&self.cwd, dst_name);

        let res = (|| -> anyhow::Result<u64> {
            let file = File::open(host_src)?;
            let size = file.metadata()?.len();
            let mut reader = ReadOnlyFileRimIO::from_file(file)?;
            self.session.with_vfs_mut(self.active_part, |vfs| {
                vfs.write_file(
                    &dst_path,
                    &mut reader,
                    size,
                    &FileAttributes::new_file(),
                    true,
                )
                .map_err(|e| anyhow::anyhow!("{e}"))
            })?;
            Ok(size)
        })();

        match res {
            Ok(size) => {
                self.status_msg = format!("Put {host_src} ({}) -> {dst_path}", pretty_bytes(size));
                self.reload_dir();
            }
            Err(e) => self.status_msg = format!("put failed: {e}"),
        }
    }

    fn mkdir_in_cwd(&mut self, name: &str) {
        if self.session.mode() == SessionMode::ReadOnly {
            self.status_msg = "Read-only session — reopen with --rw or --sandbox".to_string();
            return;
        }
        let target = resolve_shell_path(&self.cwd, name);
        match self.session.with_vfs_mut(self.active_part, |vfs| {
            vfs.create_dir(&target, &FileAttributes::new_dir())
                .map_err(|e| anyhow::anyhow!("{e}"))
        }) {
            Ok(()) => {
                self.status_msg = format!("Created {target}");
                self.reload_dir();
            }
            Err(e) => {
                self.status_msg = format!("mkdir failed: {e}");
            }
        }
    }

    fn rename_path(&mut self, from: &str, to_input: &str) {
        if self.session.mode() == SessionMode::ReadOnly {
            self.status_msg = "Read-only session — reopen with --rw or --sandbox".to_string();
            return;
        }
        let to = resolve_shell_path(&self.cwd, to_input);
        match self.session.with_vfs_mut(self.active_part, |vfs| {
            vfs.rename(from, &to).map_err(|e| anyhow::anyhow!("{e}"))
        }) {
            Ok(()) => {
                self.status_msg = format!("Renamed {from} -> {to}");
                self.reload_dir();
            }
            Err(e) => self.status_msg = format!("rename failed: {e}"),
        }
    }

    fn delete_path(&mut self, target: &str) {
        if self.session.mode() == SessionMode::ReadOnly {
            self.status_msg = "Read-only session — reopen with --rw or --sandbox".to_string();
            return;
        }
        match self.session.with_vfs_mut(self.active_part, |vfs| {
            vfs.remove(target).map_err(|e| anyhow::anyhow!("{e}"))
        }) {
            Ok(()) => {
                self.status_msg = format!("Removed {target}");
                self.reload_dir();
            }
            Err(e) => {
                self.status_msg = format!("rm failed: {e}");
            }
        }
    }
}

pub fn run_tui(session: DiskSession, initial_partition: Option<usize>) -> anyhow::Result<()> {
    let mut app = ExplorerApp::new(session, initial_partition)?;

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let res = run_event_loop(&mut terminal, &mut app);

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;

    res
}

fn run_event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut ExplorerApp,
) -> anyhow::Result<()> {
    loop {
        terminal.draw(|f| draw_ui(f, app))?;

        if !event::poll(Duration::from_millis(100))? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }

        match app.input_mode.clone() {
            InputMode::Normal => match key.code {
                KeyCode::Char('q') => return Ok(()),
                KeyCode::Tab => {
                    app.focus = match app.focus {
                        FocusPane::Partitions => FocusPane::Entries,
                        FocusPane::Entries => FocusPane::Partitions,
                    };
                }
                KeyCode::Down | KeyCode::Char('j') => app.move_selection(1),
                KeyCode::Up | KeyCode::Char('k') => app.move_selection(-1),
                KeyCode::PageDown | KeyCode::Char('J') => {
                    app.preview_scroll = app.preview_scroll.saturating_add(10);
                }
                KeyCode::PageUp | KeyCode::Char('K') => {
                    app.preview_scroll = app.preview_scroll.saturating_sub(10);
                }
                KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => app.enter_selected(),
                KeyCode::Backspace | KeyCode::Left | KeyCode::Char('h') => app.go_up(),
                KeyCode::Char('x') => {
                    app.force_hex = !app.force_hex;
                    app.refresh_preview();
                    app.status_msg = if app.force_hex {
                        "Preview mode: HEX".to_string()
                    } else {
                        "Preview mode: AUTO (Text/Hex)".to_string()
                    };
                }
                KeyCode::Char('/') => {
                    app.input_mode = InputMode::Filter;
                    app.input_buf = app.filter.clone();
                }
                KeyCode::Char('e') => {
                    if let Some(entry) = app.selected_entry()
                        && entry.name != ".."
                    {
                        app.input_mode = InputMode::Extract;
                        app.input_buf = entry.name;
                    }
                }
                KeyCode::Char('p') => {
                    app.input_mode = InputMode::PutHost;
                    app.input_buf.clear();
                }
                KeyCode::Char('n') => {
                    app.input_mode = InputMode::Mkdir;
                    app.input_buf.clear();
                }
                KeyCode::Char('r') => {
                    if let Some(entry) = app.selected_entry()
                        && entry.name != ".."
                    {
                        let from = resolve_shell_path(&app.cwd, &entry.name);
                        app.input_buf = entry.name;
                        app.input_mode = InputMode::Rename(from);
                    }
                }
                KeyCode::Char('d') => {
                    if let Some(entry) = app.selected_entry()
                        && entry.name != ".."
                    {
                        let target = resolve_shell_path(&app.cwd, &entry.name);
                        app.input_mode = InputMode::ConfirmDelete(target);
                    }
                }
                KeyCode::Char('v') => match app.session.check_partition(app.active_part) {
                    Ok(rep) => {
                        app.status_msg = if rep.has_error() {
                            format!("Check FAILED ({} findings)", rep.findings.len())
                        } else {
                            format!("Check PASSED ({} findings)", rep.findings.len())
                        };
                    }
                    Err(e) => app.status_msg = format!("Check unavailable: {e}"),
                },
                _ => {}
            },
            InputMode::Filter => match key.code {
                KeyCode::Esc => {
                    app.filter.clear();
                    app.input_mode = InputMode::Normal;
                    app.refresh_preview();
                }
                KeyCode::Enter => {
                    app.filter = app.input_buf.clone();
                    app.input_mode = InputMode::Normal;
                    app.entry_state.select(if app.visible_entries().is_empty() {
                        None
                    } else {
                        Some(0)
                    });
                    app.refresh_preview();
                }
                KeyCode::Backspace => {
                    app.input_buf.pop();
                    app.filter = app.input_buf.clone();
                }
                KeyCode::Char(c) => {
                    app.input_buf.push(c);
                    app.filter = app.input_buf.clone();
                }
                _ => {}
            },
            InputMode::Mkdir => match key.code {
                KeyCode::Esc => app.input_mode = InputMode::Normal,
                KeyCode::Enter => {
                    let name = app.input_buf.trim().to_string();
                    app.input_mode = InputMode::Normal;
                    if !name.is_empty() {
                        app.mkdir_in_cwd(&name);
                    }
                }
                KeyCode::Backspace => {
                    app.input_buf.pop();
                }
                KeyCode::Char(c) => app.input_buf.push(c),
                _ => {}
            },
            InputMode::Extract => match key.code {
                KeyCode::Esc => app.input_mode = InputMode::Normal,
                KeyCode::Enter => {
                    let dst = app.input_buf.trim().to_string();
                    app.input_mode = InputMode::Normal;
                    if !dst.is_empty() {
                        app.extract_selected(&dst);
                    }
                }
                KeyCode::Backspace => {
                    app.input_buf.pop();
                }
                KeyCode::Char(c) => app.input_buf.push(c),
                _ => {}
            },
            InputMode::PutHost => match key.code {
                KeyCode::Esc => app.input_mode = InputMode::Normal,
                KeyCode::Enter => {
                    let spec = app.input_buf.trim().to_string();
                    app.input_mode = InputMode::Normal;
                    if !spec.is_empty() {
                        app.put_host_file(&spec);
                    }
                }
                KeyCode::Backspace => {
                    app.input_buf.pop();
                }
                KeyCode::Char(c) => app.input_buf.push(c),
                _ => {}
            },
            InputMode::Rename(from) => match key.code {
                KeyCode::Esc => app.input_mode = InputMode::Normal,
                KeyCode::Enter => {
                    let to = app.input_buf.trim().to_string();
                    app.input_mode = InputMode::Normal;
                    if !to.is_empty() {
                        app.rename_path(&from, &to);
                    }
                }
                KeyCode::Backspace => {
                    app.input_buf.pop();
                }
                KeyCode::Char(c) => app.input_buf.push(c),
                _ => {}
            },
            InputMode::ConfirmDelete(target) => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    app.input_mode = InputMode::Normal;
                    app.delete_path(&target);
                }
                _ => {
                    app.input_mode = InputMode::Normal;
                    app.status_msg = "Delete cancelled".to_string();
                }
            },
        }
    }
}

fn draw_ui(f: &mut ratatui::Frame<'_>, app: &mut ExplorerApp) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(5),
            Constraint::Length(3),
        ])
        .split(f.area());

    // Header
    let (mode_label, mode_color) = match app.session.mode() {
        SessionMode::ReadOnly => ("[RO] ".to_string(), Color::Yellow),
        SessionMode::ReadWrite => ("[RW] ".to_string(), Color::Red),
        SessionMode::Sandbox => (
            format!("[SANDBOX: {}p] ", app.session.sandbox_dirty_pages()),
            Color::Magenta,
        ),
    };
    let header = Paragraph::new(Line::from(vec![
        Span::styled(
            " RIM Explorer ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!(" {} ", app.session.path().display())),
        Span::styled(
            mode_label,
            Style::default().fg(mode_color).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("{} ", app.active_fs),
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("{} ", app.cwd),
            Style::default()
                .fg(Color::Blue)
                .add_modifier(Modifier::BOLD),
        ),
    ]))
    .block(Block::default().borders(Borders::ALL));
    f.render_widget(header, chunks[0]);

    // Main 3-pane body
    let body = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(22),
            Constraint::Percentage(43),
            Constraint::Percentage(35),
        ])
        .split(chunks[1]);

    // Left: Partitions
    let part_items: Vec<ListItem<'_>> = app
        .partitions
        .iter()
        .map(|p| {
            let label = if p.name.is_empty() {
                format!("#{}", p.index)
            } else {
                format!("#{} {}", p.index, p.name)
            };
            ListItem::new(format!(
                "{label} [{}] ({})",
                p.fs_identifier,
                pretty_bytes(p.size_bytes)
            ))
        })
        .collect();
    let part_border = if app.focus == FocusPane::Partitions {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default()
    };
    let parts_list = List::new(part_items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(part_border)
                .title("Partitions"),
        )
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        );
    f.render_stateful_widget(parts_list, body[0], &mut app.part_state);

    // Center: Directory Entries
    let visible = app.visible_entries();
    let entries_items: Vec<ListItem<'_>> = visible
        .iter()
        .map(|e| {
            let tag = match e.stat.kind() {
                NodeKind::Directory => Span::styled("DIR  ", Style::default().fg(Color::Blue)),
                NodeKind::Symlink => Span::styled("LNK  ", Style::default().fg(Color::Cyan)),
                _ => Span::styled("FILE ", Style::default().fg(Color::Gray)),
            };
            let sz = e
                .stat
                .size
                .map(pretty_bytes)
                .unwrap_or_else(|| "-".to_string());
            ListItem::new(Line::from(vec![
                tag,
                Span::raw(format!("{:<28} {:>10}", e.name, sz)),
            ]))
        })
        .collect();
    let entries_border = if app.focus == FocusPane::Entries {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default()
    };
    let entries_title = if app.filter.is_empty() {
        format!("Entries ({})", app.all_entries.len())
    } else {
        format!("Entries ({}) [filter: {}]", visible.len(), app.filter)
    };
    let entries_list = List::new(entries_items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(entries_border)
                .title(entries_title),
        )
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        );
    f.render_stateful_widget(entries_list, body[1], &mut app.entry_state);

    // Right: Live Preview (scrollable)
    let preview_title = if app.preview_scroll > 0 {
        format!("{} [line +{}]", app.preview_title, app.preview_scroll)
    } else {
        app.preview_title.clone()
    };
    let preview = Paragraph::new(app.preview_body.as_str())
        .scroll((app.preview_scroll, 0))
        .wrap(Wrap { trim: false })
        .block(Block::default().borders(Borders::ALL).title(preview_title));
    f.render_widget(preview, body[2]);

    // Footer / Prompt
    let footer_text = match &app.input_mode {
        InputMode::Normal => format!(
            "{}  |  ↑↓ Nav  PgUp/Dn Scroll  Tab Panes  / Filter  x Hex  p Put  e Extract  n Mkdir  r Ren  d Del  v Check  q Quit",
            app.status_msg
        ),
        InputMode::Filter => format!("Filter: {}_", app.input_buf),
        InputMode::Mkdir => format!("New directory name (Enter/Esc): {}_", app.input_buf),
        InputMode::Extract => format!("Extract to host path (Enter/Esc): {}_", app.input_buf),
        InputMode::PutHost => {
            format!(
                "Put host file (<host_path> [dst_name], Enter/Esc): {}_",
                app.input_buf
            )
        }
        InputMode::Rename(from) => format!("Rename '{from}' to (Enter/Esc): {}_", app.input_buf),
        InputMode::ConfirmDelete(t) => {
            format!("Delete '{t}'? Press 'y' to confirm, any other key to cancel.")
        }
    };
    let footer = Paragraph::new(footer_text).block(Block::default().borders(Borders::ALL));
    f.render_widget(footer, chunks[2]);
}
