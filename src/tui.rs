//! Live view of the queue. Uses the terminal's own palette, so it follows light and dark themes.

use crate::{
    load, process,
    queue::{Finished, Queue, Ticket, day_start, duration, now},
};
use ratatui::{
    Frame,
    crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    layout::{Alignment, Constraint, Layout, Margin, Rect},
    style::{Color, Modifier, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, BorderType, Cell, Padding, Paragraph, Row, Table},
};
use std::{
    collections::HashMap,
    fs, io, thread,
    time::{Duration, SystemTime},
};

const TICK: Duration = Duration::from_millis(200);
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
/// Below this width the session column and the clock of finished runs make room for commands.
const WIDE: u16 = 84;
const FAINT: Style = Style::new().fg(Color::DarkGray);

pub fn run() -> io::Result<()> {
    let queue = Queue::open()?;
    let mut view = View::default();
    let mut terminal = ratatui::init();
    let result = loop {
        if let Err(error) = view.refresh(&queue) {
            break Err(error);
        }
        if let Err(error) = terminal.draw(|frame| view.draw(frame)) {
            break Err(error);
        }
        match event::poll(TICK) {
            Ok(false) => continue,
            Ok(true) => {}
            Err(error) => break Err(error),
        }
        match event::read() {
            Ok(Event::Key(key)) if key.kind == KeyEventKind::Press && view.key(key, &queue) => break Ok(()),
            Ok(_) => {}
            Err(error) => break Err(error),
        }
    };
    ratatui::restore();
    result
}

#[derive(Default)]
struct View {
    now: u64,
    load: f64,
    /// Running ones first, then the waiting ones in order.
    tickets: Vec<Ticket>,
    /// Runs finished today.
    history: Vec<Finished>,
    /// Day and file time of `history`.
    history_read: Option<(u64, Option<SystemTime>)>,
    /// Usual run time per project directory and command.
    usual: HashMap<(String, String), u64>,
    selected: Option<u64>,
    /// Ticket whose cancellation waits for a yes.
    confirm: Option<u64>,
}

impl View {
    fn refresh(&mut self, queue: &Queue) -> io::Result<()> {
        self.now = now();
        // SAFETY: the pointer is valid for the one value asked for.
        unsafe { libc::getloadavg(&mut self.load, 1) };
        let mut tickets = queue.tickets()?;
        tickets.sort_by_key(|ticket| (ticket.started_at.is_none(), ticket.seq));
        self.tickets = tickets;
        let modified = fs::metadata(queue.history_path()).and_then(|meta| meta.modified()).ok();
        let today = day_start(self.now);
        let read = Some((today, modified));
        if read != self.history_read {
            self.history_read = read;
            self.set_history(queue.history(today));
        }
        let gone = |seq: &u64| !self.tickets.iter().any(|ticket| ticket.seq == *seq);
        if self.selected.as_ref().is_none_or(gone) {
            self.selected = self.tickets.first().map(|ticket| ticket.seq);
        }
        if self.confirm.as_ref().is_some_and(gone) {
            self.confirm = None;
        }
        Ok(())
    }

    fn set_history(&mut self, history: Vec<Finished>) {
        let mut runs: HashMap<_, Vec<u64>> = HashMap::new();
        for run in history.iter().rev().filter(|run| run.code == Some(0)) {
            let times = runs.entry(key(&run.ticket)).or_default();
            if times.len() < 5 {
                times.push(run.ran());
            }
        }
        self.usual = runs
            .into_iter()
            .map(|(key, mut times)| {
                times.sort_unstable();
                (key, times[times.len() / 2])
            })
            .collect();
        self.history = history;
    }

    /// Returns whether to quit.
    fn key(&mut self, key: KeyEvent, queue: &Queue) -> bool {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return true;
        }
        if let Some(seq) = self.confirm.take() {
            if key.code == KeyCode::Char('y') {
                self.cancel(seq, queue);
            }
            return false;
        }
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => return true,
            KeyCode::Down | KeyCode::Char('j') => self.select(1),
            KeyCode::Up | KeyCode::Char('k') => self.select(-1),
            KeyCode::Char('x') => self.confirm = self.selected,
            _ => {}
        }
        false
    }

    fn select(&mut self, step: isize) {
        let at = self.tickets.iter().position(|ticket| Some(ticket.seq) == self.selected);
        let last = self.tickets.len().saturating_sub(1);
        let next = at.unwrap_or(0).saturating_add_signed(step).min(last);
        self.selected = self.tickets.get(next).map(|ticket| ticket.seq);
    }

    fn cancel(&self, seq: u64, queue: &Queue) {
        let Some(ticket) = self.tickets.iter().find(|ticket| ticket.seq == seq) else { return };
        if !queue.is_live(seq).unwrap_or(false) {
            return;
        }
        match &ticket.child {
            // The shim passes it on to everything it started. If it is dead, do that here.
            Some(child) if process::started(ticket.pid).is_none() => {
                let pid = child.pid;
                thread::spawn(move || process::terminate_tree(pid, libc::SIGTERM));
            }
            _ => process::signal(ticket.pid, libc::SIGTERM),
        }
    }

    fn usual(&self, ticket: &Ticket) -> Option<u64> {
        self.usual.get(&key(ticket)).copied().filter(|&time| time > 0)
    }

    fn draw(&self, frame: &mut Frame) {
        let area = frame.area().inner(Margin::new(1, 0));
        let running = self.tickets.iter().take_while(|ticket| ticket.started_at.is_some()).count();
        let (running, waiting) = self.tickets.split_at(running);
        let queue_height = if waiting.is_empty() { 0 } else { waiting.len() as u16 + 2 };
        let [header, _, top, middle, bottom, footer] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(2 + (running.len() as u16 * 4).saturating_sub(1).max(3)),
            Constraint::Max(queue_height),
            Constraint::Fill(1),
            Constraint::Length(1),
        ])
        .areas(area);
        self.draw_header(frame, header, running.len(), waiting.len());
        self.draw_running(frame, top, running, waiting.is_empty());
        if !waiting.is_empty() {
            self.draw_waiting(frame, middle, running, waiting);
        }
        self.draw_history(frame, bottom);
        self.draw_footer(frame, footer);
    }

    fn draw_header(&self, frame: &mut Frame, area: Rect, running: usize, waiting: usize) {
        let count = |mark: &'static str, number: usize, label: &'static str, color: Color| {
            let style = if number > 0 { Style::new().fg(color) } else { FAINT };
            [Span::styled(mark, style), Span::styled(format!(" {number} "), style.bold()), Span::styled(label, FAINT)]
        };
        let mut title = vec!["cargo".bold(), " 队列".bold(), "   ".into()];
        title.extend(count("●", running, "运行", Color::Green));
        title.push("   ".into());
        title.extend(count("○", waiting, "等待", Color::Yellow));
        frame.render_widget(Line::from(title), area);

        let cores = load::cores();
        let color = match self.load / cores as f64 {
            load if load > 1.5 => Color::Red,
            load if load > 1.0 => Color::Yellow,
            _ => Color::Green,
        };
        let load = Line::from(vec![
            Span::styled("负载 ", FAINT),
            Span::styled(format!("{:.1}", self.load), color),
            Span::styled(format!(" / {cores} 核"), FAINT),
        ]);
        frame.render_widget(load.alignment(Alignment::Right), area);
    }

    fn draw_running(&self, frame: &mut Frame, area: Rect, running: &[Ticket], idle: bool) {
        let block = panel("正在运行", None).padding(Padding::horizontal(1));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if running.is_empty() {
            let text = if idle { "队列空闲，下一条 cargo 命令会立即执行" } else { "正在交接…" };
            let [_, line] = Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).areas(inner);
            frame.render_widget(Line::styled(text, FAINT).alignment(Alignment::Center), line);
            return;
        }
        for (index, ticket) in running.iter().enumerate() {
            let top = index as u16 * 4;
            if top + 3 > inner.height {
                break;
            }
            self.draw_card(frame, Rect { y: inner.y + top, height: 3, ..inner }, ticket);
        }
    }

    fn draw_card(&self, frame: &mut Frame, area: Rect, ticket: &Ticket) {
        let rows: [Rect; 3] = Layout::vertical([Constraint::Length(1); 3]).areas(area);
        let spin = SPINNER[(self.now / TICK.as_millis() as u64) as usize % SPINNER.len()];
        let elapsed = self.now.saturating_sub(ticket.started_at.unwrap_or(self.now));

        frame.render_widget(
            Line::from(vec![self.marker(ticket), spin.green(), " ".into(), ticket.project.as_str().bold()]),
            rows[0],
        );
        let jobs = ticket.grant.as_ref().map_or(String::new(), |grant| format!("并行 {} · ", grant.jobs));
        let origin = Line::styled(format!("{jobs}{} · pid {}", origin(ticket), ticket.pid), FAINT);
        frame.render_widget(origin.alignment(Alignment::Right), rows[0]);

        let width = rows[1].width.saturating_sub(4) as usize;
        frame.render_widget(Line::from(vec!["    ".into(), fit(&ticket.command, width).cyan()]), rows[1]);

        let usual = self.usual(ticket);
        let (clock, late) = match usual {
            Some(usual) if elapsed > usual => (format!("{} · 超出平时 {}", duration(elapsed), duration(usual)), true),
            Some(usual) => (format!("{} / 约 {}", duration(elapsed), duration(usual)), false),
            None => (duration(elapsed), false),
        };
        let [_, bar, clock_area] = Layout::horizontal([
            Constraint::Length(4),
            Constraint::Fill(1),
            Constraint::Length(Line::raw(clock.as_str()).width() as u16 + 2),
        ])
        .areas(rows[2]);
        let color = if late { Color::Yellow } else { Color::Green };
        frame.render_widget(self.bar(bar.width as usize, elapsed, usual, color), bar);
        frame.render_widget(Line::styled(clock, color).alignment(Alignment::Right), clock_area);
    }

    /// Progress against the usual run time. Without one, a segment travels along the track.
    fn bar(&self, width: usize, elapsed: u64, usual: Option<u64>, color: Color) -> Line<'static> {
        let (start, filled) = match usual {
            Some(usual) => (0, (elapsed.min(usual) as usize * width) / usual as usize),
            None => {
                let filled = (width / 6).max(1).min(width);
                let room = (width - filled).max(1);
                let step = (self.now / TICK.as_millis() as u64) as usize % (room * 2);
                (if step < room { step } else { room * 2 - step }, filled)
            }
        };
        let start = start.min(width - filled);
        Line::from(vec![
            Span::styled("─".repeat(start), FAINT),
            Span::styled("━".repeat(filled), color),
            Span::styled("─".repeat(width - start - filled), FAINT),
        ])
    }

    fn draw_waiting(&self, frame: &mut Frame, area: Rect, running: &[Ticket], waiting: &[Ticket]) {
        // How long until each one's turn, as far as every run before it has a usual time. Assumes
        // that as many go on running side by side as now.
        let mut lanes: Option<Vec<u64>> = running
            .iter()
            .map(|ticket| {
                let elapsed = self.now.saturating_sub(ticket.started_at?);
                Some(self.usual(ticket)?.saturating_sub(elapsed))
            })
            .collect();
        if running.is_empty() {
            lanes = Some(vec![0]);
        }
        let wide = area.width >= WIDE;
        let shown = area.height.saturating_sub(2) as usize;
        let selected = waiting.iter().position(|ticket| Some(ticket.seq) == self.selected);
        let skip = selected.map_or(0, |at| (at + 1).saturating_sub(shown));
        let mut rows = Vec::new();
        for (index, ticket) in waiting.iter().enumerate() {
            let mut start = String::from("—");
            if let Some(lane) = lanes.as_mut().and_then(|lanes| lanes.iter_mut().min()) {
                start = format!("约 {}后", duration(*lane));
                match self.usual(ticket) {
                    Some(time) => *lane += time,
                    None => lanes = None,
                }
            }
            let mut cells = vec![
                Cell::from(Line::from(vec![self.marker(ticket), Span::styled(format!("{:>2}", index + 1), Color::Yellow)])),
                Cell::from(ticket.project.as_str().bold()),
                Cell::from(ticket.command.as_str()),
            ];
            if wide {
                cells.push(Cell::from(Span::styled(origin(ticket), FAINT)));
            }
            let waited = duration(self.now.saturating_sub(ticket.queued_at));
            cells.push(Cell::from(Line::raw(format!("已等 {waited}")).alignment(Alignment::Right)));
            cells.push(Cell::from(Line::styled(start, FAINT).alignment(Alignment::Right)));
            rows.push(Row::new(cells));
        }
        let mut widths = vec![Constraint::Length(4), self.project_width(), Constraint::Fill(1)];
        if wide {
            widths.push(Constraint::Length(8));
        }
        widths.extend([Constraint::Length(11), Constraint::Length(11)]);
        let block = panel("排队", Some(waiting.len())).padding(Padding::horizontal(1));
        let table = Table::new(rows.into_iter().skip(skip), widths).column_spacing(1).block(block);
        frame.render_widget(table, area);
    }

    fn draw_history(&self, frame: &mut Frame, area: Rect) {
        if area.height < 3 {
            return;
        }
        let block = panel("今日完成", None).padding(Padding::horizontal(1));
        if self.history.is_empty() {
            frame.render_widget(Paragraph::new(Line::styled("今天还没有记录", FAINT)).centered().block(block), area);
            return;
        }
        let wide = area.width >= WIDE;
        let rows = self.history.iter().rev().take(area.height as usize - 2).map(|run| {
            let (mark, color) = match run.code {
                Some(0) => ("✓", Color::Green),
                Some(_) => ("✗", Color::Red),
                None => ("■", Color::Yellow),
            };
            let waited = run.ticket.started_at.unwrap_or(run.ended_at).saturating_sub(run.ticket.queued_at);
            let mut cells = vec![
                Cell::from(Span::styled(format!("  {mark}"), color)),
                Cell::from(run.ticket.project.as_str()),
                Cell::from(Span::styled(run.ticket.command.as_str(), FAINT)),
            ];
            if wide {
                let waited = if waited < 1000 { String::new() } else { format!("等 {}", duration(waited)) };
                cells.push(Cell::from(Line::styled(waited, FAINT).alignment(Alignment::Right)));
            }
            cells.push(Cell::from(Line::raw(duration(run.ran())).alignment(Alignment::Right)));
            cells.push(Cell::from(Line::styled(ago(self.now, run.ended_at), FAINT).alignment(Alignment::Right)));
            Row::new(cells)
        });
        let mut widths = vec![Constraint::Length(4), self.project_width(), Constraint::Fill(1)];
        if wide {
            widths.push(Constraint::Length(9));
        }
        widths.extend([Constraint::Length(7), Constraint::Length(9)]);
        frame.render_widget(Table::new(rows, widths).column_spacing(1).block(block), area);
    }

    fn draw_footer(&self, frame: &mut Frame, area: Rect) {
        let asked = self.tickets.iter().find(|ticket| Some(ticket.seq) == self.confirm);
        let line = if let Some(ticket) = asked {
            let what = if ticket.started_at.is_some() { "终止" } else { "取消排队" };
            Line::from(vec![
                format!(" {what} ").red().bold(),
                format!("{}: {}？  ", ticket.project, fit(&ticket.command, area.width as usize / 2)).into(),
                "y".bold(),
                Span::styled(" 确认   ", FAINT),
                "其他键".bold(),
                Span::styled(" 返回", FAINT),
            ])
        } else {
            let mut keys = Vec::new();
            if !self.tickets.is_empty() {
                keys.extend([" ↑↓".bold(), Span::styled(" 选择   ", FAINT), "x".bold(), Span::styled(" 终止   ", FAINT)]);
            } else {
                keys.push(" ".into());
            }
            keys.extend(["q".bold(), Span::styled(" 退出", FAINT)]);
            Line::from(keys)
        };
        frame.render_widget(line, area);
    }

    fn marker(&self, ticket: &Ticket) -> Span<'static> {
        if Some(ticket.seq) == self.selected { "▌ ".cyan() } else { "  ".into() }
    }

    /// One width for both tables, so that their columns line up.
    fn project_width(&self) -> Constraint {
        let names = self.tickets.iter().chain(self.history.iter().rev().take(30).map(|run| &run.ticket));
        let widest = names.map(|ticket| Line::raw(ticket.project.as_str()).width()).max().unwrap_or(0);
        Constraint::Length(widest.clamp(8, 18) as u16)
    }
}

fn panel(title: &'static str, count: Option<usize>) -> Block<'static> {
    let mut line = vec![" ".into(), title.add_modifier(Modifier::BOLD), " ".into()];
    if let Some(count) = count {
        line.push(Span::styled(format!("{count} "), Color::Yellow));
    }
    Block::bordered().border_type(BorderType::Rounded).border_style(FAINT).title(Line::from(line))
}

fn key(ticket: &Ticket) -> (String, String) {
    (ticket.cwd.to_string_lossy().into_owned(), ticket.command.clone())
}

fn origin(ticket: &Ticket) -> String {
    match &ticket.session {
        // Session ids start with a timestamp; only the end tells them apart.
        Some(id) => format!("omp {}", id.get(id.len().saturating_sub(4)..).unwrap_or(id)),
        None => "终端".into(),
    }
}

fn fit(text: &str, width: usize) -> String {
    if Line::raw(text).width() <= width {
        return text.to_owned();
    }
    let mut kept = String::new();
    for char in text.chars() {
        kept.push(char);
        if Line::raw(kept.as_str()).width() >= width {
            kept.pop();
            break;
        }
    }
    kept + "…"
}

fn ago(now: u64, then: u64) -> String {
    match now.saturating_sub(then) / 60_000 {
        0 => "刚刚".into(),
        minutes @ 1..60 => format!("{minutes} 分钟前"),
        minutes => format!("{} 小时前", minutes / 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    fn ticket(seq: u64, project: &str, command: &str, queued: u64, started: Option<u64>) -> Ticket {
        Ticket {
            seq,
            pid: 4000 + seq as u32,
            command: command.into(),
            cwd: format!("/code/{project}").into(),
            project: project.into(),
            target: format!("/code/{project}/target").into(),
            session: (seq % 2 == 0).then(|| "01a2a04a-3e36-7172-969f-fad3d348e7ad".into()),
            queued_at: queued,
            grant: None,
            started_at: started,
            child: None,
        }
    }

    fn screen(view: &View, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| view.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let mut text = String::new();
        for y in 0..height {
            let mut x = 0;
            while x < width {
                let symbol = buffer[(x, y)].symbol();
                text.push_str(symbol);
                x += Line::raw(symbol).width().max(1) as u16;
            }
            text.push('\n');
        }
        println!("{text}");
        text
    }

    fn busy() -> View {
        let now = 10_000_000;
        let mut view = View { now, load: 6.2, selected: Some(8), ..View::default() };
        let done = |seq, project, command, ran, code| Finished {
            ticket: ticket(seq, project, command, now - 900_000, Some(now - 880_000)),
            ended_at: now - 880_000 + ran,
            code,
        };
        view.set_history(vec![
            done(1, "roostd", "cargo nextest run --release", 120_000, Some(0)),
            done(2, "Sims", "cargo build", 60_000, Some(0)),
            done(3, "roostd", "cargo clippy --all-targets", 9_000, Some(101)),
            done(4, "office预览", "cargo test", 30_000, None),
        ]);
        view.tickets = vec![
            ticket(7, "roostd", "cargo nextest run --release", now - 80_000, Some(now - 30_000)),
            ticket(8, "Sims", "cargo build", now - 25_000, None),
            ticket(9, "office预览", "cargo test --workspace --all-features -- --nocapture", now - 5_000, None),
            ticket(10, "roostd", "cargo clippy", now - 1_000, None),
        ];
        view
    }

    #[test]
    fn waiting_time_adds_up_what_runs_before_and_stops_at_an_unknown_run() {
        let text = screen(&busy(), 100, 24);
        let line = |needle: &str| text.lines().find(|line| line.contains(needle)).unwrap().to_owned();
        assert!(line("30s /").contains("约 2m00s"));
        assert!(line("cargo build  ").contains("约 1m30s后"));
        assert!(line("--workspace").contains("约 2m30s后"));
        assert!(line("cargo clippy  ").contains("—"));
    }

    #[test]
    fn waiting_time_follows_the_run_that_ends_first() {
        let mut view = busy();
        let started = Some(view.now - 50_000);
        view.tickets.insert(1, ticket(11, "Sims", "cargo build", view.now - 50_000, started));
        let text = screen(&view, 100, 28);
        let line = |needle: &str| text.lines().find(|line| line.contains(needle)).unwrap().to_owned();
        assert!(line("已等 25s").contains("约 10s后"));
        assert!(line("--workspace").contains("约 1m10s后"));
    }

    #[test]
    fn small_terminals_do_not_panic() {
        for (width, height) in [(60, 20), (40, 10), (12, 5), (1, 1)] {
            screen(&busy(), width, height);
            screen(&View::default(), width, height);
        }
    }
}
