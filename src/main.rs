use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use crossterm::cursor;
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    MouseButton, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{self, EnterAlternateScreen, LeaveAlternateScreen};

use media_cli::{
    EditKind, EditOp, ExportProgress, SourceProxy, StagedVideo, Stream, TimeRange, Timeline, Video,
};

const TIMELINE_ROWS: u16 = 11;
const MAX_OP_ROWS: usize = 10;

const HELP_LINES: &[&str] = &[
    "Navigation",
    "  h / l      prev / next frame",
    "  [N]h / [N]l jump -/+ N frames",
    "  b / e      back / forward 1 second",
    "  [N]b / [N]e jump -/+ N seconds",
    "  gh / gl    prev / next boundary",
    "  j / k      select next / prev op row (scrolls)",
    "",
    "Selection & editing",
    "  v          set anchor / enter edit mode",
    "  dd         delete selected operation row",
    "  u          undo last applied edit",
    "  Esc        cancel selection",
    "",
    "Edit commands (edit mode)",
    "  :cut",
    "  :speed <factor>",
    "  :volume <gain_db>",
    "  :crop <x> <y> <width> <height>",
    "  :resize <height>          (width from aspect)",
    "  :resize <width> <height>",
    "",
    "Playback",
    "  Enter      play / stop preview",
    "",
    "Commands",
    "  :12 / :300        jump to seconds",
    "  :mm:ss            jump minutes:seconds",
    "  :hh:mm:ss         jump hours:minutes:seconds",
    "  :w <file>         export edited video",
    "  :wq <file>        export and quit",
    "  :help             show this help",
    "  :q                quit",
];
const PLAY_FPS: f64 = 15.0;

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = terminal::disable_raw_mode();
        let mut stdout = io::stdout();
        let _ = execute!(
            stdout,
            DisableMouseCapture,
            LeaveAlternateScreen,
            cursor::Show
        );
    }
}

#[derive(Debug, Clone, Copy)]
struct Layout {
    cols: u16,
    top_height: u16,
    info_width: u16,
    preview_left: u16,
    preview_width: u16,
    inner_cols: u16,
    inner_left: u16,
    video_rows: u16,
    timeline_start: u16,
    timeline_rows: u16,
    status_row: u16,
    command_row: u16,
}

fn terminal_layout(cols: u16, rows: u16) -> Layout {
    let cols = cols.max(1);
    let rows = rows.max(1);
    let timeline_rows = TIMELINE_ROWS.min(rows.saturating_sub(5)).max(1);
    let top_height = rows.saturating_sub(timeline_rows + 2).max(2);
    let timeline_start = top_height + 1;
    let status_row = timeline_start + timeline_rows;
    let command_row = status_row + 1;
    let max_preview_width = cols.saturating_sub(10).max(1);
    let preview_width = ((cols as u32 * 60 / 100) as u16)
        .max(10)
        .min(max_preview_width);
    let info_width = cols.saturating_sub(preview_width).max(1);
    let preview_width = cols.saturating_sub(info_width).max(1);
    let preview_left = info_width + 1;
    let inner_cols = preview_width.saturating_sub(2).max(1);
    let inner_left = preview_left + 1;
    let video_rows = top_height.saturating_sub(2).max(1);
    Layout {
        cols,
        top_height,
        info_width,
        preview_left,
        preview_width,
        inner_cols,
        inner_left,
        video_rows,
        timeline_start,
        timeline_rows,
        status_row,
        command_row,
    }
}

struct App {
    staged: StagedVideo,
    proxy: SourceProxy,
    source_width: u32,
    source_height: u32,
    source_duration: Duration,
    frame_duration: Duration,
    cursor: Duration,
    anchor: Option<Duration>,
    prompt: Option<String>,
    pending_g: bool,
    pending_d: bool,
    count_buffer: String,
    status: String,
    cache_key: Option<(Duration, usize, u32, u32)>,
    cache_png: Vec<u8>,
    undo_stack: Vec<StagedVideo>,
    timeline_scroll: usize,
    selected_op: Option<usize>,
    export_request: Option<(String, bool)>,
    exporting: bool,
    export_path: Option<String>,
    export_message: Option<String>,
    help_open: bool,
    help_scroll: usize,
    cell_width: u32,
    cell_height: u32,
    should_quit: bool,
}

impl App {
    fn new(
        staged: StagedVideo,
        proxy: SourceProxy,
        source_width: u32,
        source_height: u32,
        source_duration: Duration,
        fps: f64,
        cell_width: u32,
        cell_height: u32,
    ) -> Self {
        Self {
            staged,
            proxy,
            source_width,
            source_height,
            source_duration,
            frame_duration: Duration::from_secs_f64(1.0 / fps.max(1.0)),
            cursor: Duration::ZERO,
            anchor: None,
            prompt: None,
            pending_g: false,
            pending_d: false,
            count_buffer: String::new(),
            status: String::new(),
            cache_key: None,
            cache_png: Vec::new(),
            undo_stack: Vec::new(),
            timeline_scroll: 0,
            selected_op: None,
            export_request: None,
            exporting: false,
            export_path: None,
            export_message: None,
            help_open: false,
            help_scroll: 0,
            cell_width: cell_width.max(1),
            cell_height: cell_height.max(1),
            should_quit: false,
        }
    }

    fn consume_count(&mut self) -> u64 {
        let count = if self.count_buffer.is_empty() {
            1
        } else {
            self.count_buffer.parse::<u64>().unwrap_or(1).max(1)
        };
        self.count_buffer.clear();
        count
    }

    fn set_cursor_secs(&mut self, secs: f64) {
        let max = self.source_duration.as_secs_f64();
        self.cursor = Duration::from_secs_f64(secs.clamp(0.0, max));
        self.status.clear();
    }

    fn step_frames(&mut self, delta: i64) {
        let secs = self.cursor.as_secs_f64() + delta as f64 * self.frame_duration.as_secs_f64();
        self.set_cursor_secs(secs);
    }

    fn step_seconds(&mut self, delta: f64) {
        let secs = self.cursor.as_secs_f64() + delta;
        self.set_cursor_secs(secs);
    }

    fn effective_state_at(&self, at: Duration) -> Vec<EditKind> {
        let mut slots: [Option<&EditKind>; 5] = [None; 5];
        for op in self.staged.ops() {
            if op.range.start <= at && at < op.range.end {
                slots[kind_slot(&op.kind)] = Some(&op.kind);
            }
        }
        slots.into_iter().flatten().cloned().collect()
    }

    fn section_boundaries(&self) -> Vec<Duration> {
        let mut candidates = vec![Duration::ZERO, self.source_duration];
        for op in self.staged.ops() {
            candidates.push(op.range.start);
            candidates.push(op.range.end);
        }
        candidates.sort();
        candidates.dedup();

        let mut boundaries = Vec::new();
        for &t in &candidates {
            if t == Duration::ZERO || t >= self.source_duration {
                boundaries.push(t);
                continue;
            }
            let before = t.saturating_sub(Duration::from_nanos(1));
            if self.effective_state_at(before) != self.effective_state_at(t) {
                boundaries.push(t);
            }
        }
        boundaries
    }

    fn jump_previous_boundary(&mut self) {
        let boundaries = self.section_boundaries();
        if let Some(previous) = boundaries.iter().rev().find(|&&t| t < self.cursor) {
            self.cursor = *previous;
        }
        self.status.clear();
    }

    fn jump_next_boundary(&mut self) {
        let boundaries = self.section_boundaries();
        if let Some(next) = boundaries.iter().find(|&&t| t > self.cursor) {
            self.cursor = *next;
        }
        self.status.clear();
    }

    fn selection_range(&self) -> Option<TimeRange> {
        let anchor = self.anchor?;
        let start = anchor.min(self.cursor);
        let end = anchor.max(self.cursor);
        Some(TimeRange::new(start, end))
    }

    fn apply_edit(&mut self, kind: EditKind) {
        let Some(range) = self.selection_range() else {
            self.status = "No selection".into();
            return;
        };
        let label = kind_label(&kind);
        let op = EditOp::new(range, kind);
        match self.staged.clone().with_op(op) {
            Ok(staged) => {
                self.undo_stack.push(self.staged.clone());
                self.staged = staged;
                self.anchor = None;
                self.cache_key = None;
                self.timeline_scroll = self.max_timeline_scroll();
                self.selected_op = None;
                self.status = format!(
                    "Applied {} [{} .. {}]",
                    label,
                    fmt_time(range.start),
                    fmt_time(range.end)
                );
            }
            Err(err) => {
                self.status = format!("Error: {err}");
            }
        }
    }

    fn select_relative_op(&mut self, delta: isize) {
        let count = self.staged.ops().len();
        if count == 0 {
            self.selected_op = None;
            self.status = "No operations to select".into();
            return;
        }
        let next = match self.selected_op {
            Some(index) => (index as isize + delta).clamp(0, count as isize - 1) as usize,
            None => {
                if delta >= 0 {
                    0
                } else {
                    count - 1
                }
            }
        };
        self.selected_op = Some(next);
        if next < self.timeline_scroll {
            self.timeline_scroll = next;
        } else if next >= self.timeline_scroll + MAX_OP_ROWS {
            self.timeline_scroll = next + 1 - MAX_OP_ROWS;
        }
        self.status.clear();
    }

    fn select_op_at(&mut self, index: usize) {
        let count = self.staged.ops().len();
        if index < count {
            self.selected_op = Some(index);
            self.status.clear();
        }
    }

    fn delete_selected_op(&mut self) {
        let ops = self.staged.ops().to_vec();
        let Some(index) = self.selected_op else {
            self.status = "No operation selected (j/k or click row)".into();
            return;
        };
        let Some(op) = ops.get(index) else {
            self.selected_op = None;
            return;
        };
        let label = operation_label(&op.kind);
        let previous = self.staged.clone();
        let source = self.staged.source().clone();
        let mut rebuilt = StagedVideo::new(source);
        for (op_index, op) in ops.into_iter().enumerate() {
            if op_index == index {
                continue;
            }
            match rebuilt.with_op(op) {
                Ok(staged) => rebuilt = staged,
                Err(err) => {
                    self.status = format!("Delete failed: {err}");
                    return;
                }
            }
        }
        self.undo_stack.push(previous);
        self.staged = rebuilt;
        self.selected_op = None;
        self.cache_key = None;
        self.timeline_scroll = self.timeline_scroll.min(self.max_timeline_scroll());
        self.status = format!("Deleted {label} operation");
    }

    fn undo(&mut self) {
        match self.undo_stack.pop() {
            Some(previous) => {
                self.staged = previous;
                self.anchor = None;
                self.cache_key = None;
                self.timeline_scroll = self.timeline_scroll.min(self.max_timeline_scroll());
                self.selected_op = None;
                self.status = "Undid last edit".into();
            }
            None => {
                self.status = "Nothing to undo".into();
            }
        }
    }

    fn max_timeline_scroll(&self) -> usize {
        self.staged.ops().len().saturating_sub(MAX_OP_ROWS)
    }

    fn execute_command(&mut self, input: String) {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            self.status.clear();
            return;
        }
        if let Some(parsed) = parse_time_jump(trimmed) {
            match parsed {
                Ok(position) => {
                    self.cursor = position.min(self.source_duration);
                    self.status.clear();
                }
                Err(msg) => {
                    self.status = msg;
                }
            }
            return;
        }

        if trimmed.eq_ignore_ascii_case("help") {
            self.help_open = true;
            self.help_scroll = 0;
            self.status.clear();
            return;
        }

        let parts: Vec<&str> = trimmed.split_whitespace().collect();

        if self.anchor.is_some() {
            match parse_edit_kind(&parts, self.source_width, self.source_height) {
                Ok(kind) => self.apply_edit(kind),
                Err(msg) => self.status = msg,
            }
            return;
        }

        match parts[0] {
            "q" | "quit" => {
                self.should_quit = true;
            }
            "w" | "export" => {
                if parts.len() < 2 {
                    self.status = "Usage: :w <file>".into();
                    return;
                }
                if self.exporting {
                    self.status = "Export already in progress".into();
                    return;
                }
                let path = parts[1..].join(" ");
                self.export_path = Some(path.clone());
                self.export_message = Some(format!("Exporting {path}: starting..."));
                self.export_request = Some((path, false));
                self.exporting = true;
            }
            "wq" => {
                if parts.len() < 2 {
                    self.status = "Usage: :wq <file>".into();
                    return;
                }
                if self.exporting {
                    self.status = "Export already in progress".into();
                    return;
                }
                let path = parts[1..].join(" ");
                self.export_path = Some(path.clone());
                self.export_message = Some(format!("Exporting {path}: starting..."));
                self.export_request = Some((path, true));
                self.exporting = true;
            }
            "help" => {
                self.status =
                    "Normal: h/l frame, b/e 1s, gh/gl prev/next boundary, v select, Enter play, :w file, :q"
                        .into();
            }
            other => self.status = format!("Unknown command: {other}"),
        }
    }

    fn handle_key(&mut self, key: KeyEvent) -> Result<KeyOutcome> {
        if key.kind == KeyEventKind::Release {
            return Ok(KeyOutcome::default());
        }
        if key.code == KeyCode::Char('c')
            && key
                .modifiers
                .contains(crossterm::event::KeyModifiers::CONTROL)
        {
            self.should_quit = true;
            return Ok(KeyOutcome { redraw: true });
        }

        if self.exporting {
            return Ok(KeyOutcome { redraw: false });
        }

        if let Some(mut prompt) = self.prompt.take() {
            match key.code {
                KeyCode::Esc => {
                    self.status = "Command cancelled".into();
                }
                KeyCode::Enter => {
                    self.execute_command(prompt);
                }
                KeyCode::Backspace => {
                    prompt.pop();
                    self.prompt = Some(prompt);
                }
                KeyCode::Char(c) if !c.is_control() => {
                    prompt.push(c);
                    self.prompt = Some(prompt);
                }
                _ => {
                    self.prompt = Some(prompt);
                }
            }
            return Ok(KeyOutcome { redraw: true });
        }

        if self.help_open {
            self.count_buffer.clear();
            let (_cols, rows) = terminal::size()?;
            let visible = rows.saturating_sub(1).max(1) as usize;
            let max_scroll = HELP_LINES.len().saturating_sub(visible);
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    self.help_open = false;
                    self.status.clear();
                }
                KeyCode::Char('j') => {
                    self.help_scroll = (self.help_scroll + 1).min(max_scroll);
                }
                KeyCode::Char('k') => {
                    self.help_scroll = self.help_scroll.saturating_sub(1);
                }
                _ => {}
            }
            return Ok(KeyOutcome { redraw: true });
        }

        if self.pending_d {
            self.pending_d = false;
            self.count_buffer.clear();
            if key.code == KeyCode::Char('d') {
                self.delete_selected_op();
            } else {
                self.status.clear();
            }
            return Ok(KeyOutcome { redraw: true });
        }

        if self.pending_g {
            self.pending_g = false;
            self.count_buffer.clear();
            match key.code {
                KeyCode::Char('h') => self.jump_previous_boundary(),
                KeyCode::Char('l') => self.jump_next_boundary(),
                _ => {}
            }
            return Ok(KeyOutcome { redraw: true });
        }

        if let KeyCode::Char(c) = key.code {
            if c.is_ascii_digit() {
                if self.count_buffer.len() < 9 {
                    self.count_buffer.push(c);
                }
                self.status.clear();
                return Ok(KeyOutcome { redraw: true });
            }
        }
        let had_count = !self.count_buffer.is_empty();
        let is_count_motion = matches!(key.code, KeyCode::Char('h' | 'l' | 'b' | 'e'));
        if had_count && !is_count_motion {
            self.count_buffer.clear();
        }

        let mut outcome = KeyOutcome { redraw: true };
        match key.code {
            KeyCode::Char('g') => {
                self.pending_g = true;
            }
            KeyCode::Char('h') => {
                let count = self.consume_count();
                self.step_frames(-(count as i64));
            }
            KeyCode::Char('l') => {
                let count = self.consume_count();
                self.step_frames(count as i64);
            }
            KeyCode::Char('b') => {
                let count = self.consume_count();
                self.step_seconds(-(count as f64));
            }
            KeyCode::Char('e') => {
                let count = self.consume_count();
                self.step_seconds(count as f64);
            }
            KeyCode::Char(':') => {
                self.prompt = Some(String::new());
                self.status.clear();
            }
            KeyCode::Char('v') if self.anchor.is_none() => {
                self.anchor = Some(self.cursor);
                self.status = format!("Anchor set at {}", fmt_time(self.cursor));
            }
            KeyCode::Char('d') if self.anchor.is_none() => {
                self.pending_d = true;
                self.status = "Press d again to delete selected operation".into();
            }
            KeyCode::Char('d') if self.anchor.is_some() => {
                self.status = "Use :cut to cut in edit mode".into();
            }
            KeyCode::Char('u') if self.anchor.is_none() => {
                self.undo();
            }
            KeyCode::Char('j') => {
                self.select_relative_op(1);
            }
            KeyCode::Char('k') => {
                self.select_relative_op(-1);
            }
            KeyCode::Char('q') if self.anchor.is_none() => {
                self.should_quit = true;
                outcome.redraw = false;
            }
            KeyCode::Enter if self.anchor.is_none() => {
                self.play_preview()?;
            }
            KeyCode::Esc if self.anchor.is_some() => {
                self.anchor = None;
                self.status = "Selection cancelled".into();
            }
            _ => {
                outcome.redraw = had_count;
            }
        }
        Ok(outcome)
    }

    fn preview_canvas(&self, cols: u16, rows: u16) -> (u16, u16, u32, u32) {
        let layout = terminal_layout(cols, rows);
        let canvas_width = layout.inner_cols as u32 * self.cell_width;
        let canvas_height = layout.video_rows as u32 * self.cell_height;
        (
            layout.inner_cols,
            layout.video_rows,
            canvas_width,
            canvas_height,
        )
    }

    fn frame_key(&self, cols: u16, rows: u16) -> FrameKey {
        let (_, _, canvas_width, canvas_height) = self.preview_canvas(cols, rows);
        (
            self.cursor,
            self.staged.ops().len(),
            canvas_width,
            canvas_height,
        )
    }

    fn request_frame(&self, tx: &mpsc::Sender<FrameRequest>, cols: u16, rows: u16) -> FrameKey {
        let (_, _, canvas_width, canvas_height) = self.preview_canvas(cols, rows);
        let key = self.frame_key(cols, rows);
        let request = FrameRequest {
            key,
            staged: self.staged.clone(),
            proxy: self.proxy.clone(),
            source_dims: (self.source_width, self.source_height),
            cursor: self.cursor,
            source_duration: self.source_duration,
            canvas_width,
            canvas_height,
        };
        let _ = tx.send(request);
        key
    }

    fn draw(
        &self,
        out: &mut impl Write,
        png: &[u8],
        display_time: Option<Duration>,
        status_override: Option<&str>,
        playing: bool,
        clear_screen: bool,
        send_image: bool,
    ) -> Result<()> {
        let (cols, rows) = terminal::size()?;
        if self.help_open {
            let cols = cols.max(1);
            let rows = rows.max(1);
            let visible = rows.saturating_sub(1).max(1) as usize;
            let max_scroll = HELP_LINES.len().saturating_sub(visible);
            let scroll = self.help_scroll.min(max_scroll);
            let last = (scroll + visible).min(HELP_LINES.len());
            let header = if max_scroll > 0 {
                format!(
                    "HELP {}-{}/{} (j/k scroll, Esc/q close)",
                    scroll + 1,
                    last,
                    HELP_LINES.len()
                )
            } else {
                "HELP (Esc/q close)".to_string()
            };
            let mut buffer = String::new();
            buffer.push_str("\x1b[2J");
            buffer.push_str(&format!(
                "\x1b[1;1H\x1b[2K{}",
                section_header(&header, cols as usize)
            ));
            for (index, line) in HELP_LINES.iter().skip(scroll).take(visible).enumerate() {
                let row = index as u16 + 2;
                let padded = pad_line(line, cols as usize);
                buffer.push_str(&format!("\x1b[{row};1H\x1b[2K{padded}"));
            }
            buffer.push_str("\x1b[0m");
            out.write_all(buffer.as_bytes())?;
            out.flush()?;
            return Ok(());
        }
        let layout = terminal_layout(cols, rows);
        let cols = layout.cols;
        let inner_cols = layout.inner_cols as usize;
        let video_rows = layout.video_rows;
        let shown_cursor = display_time.unwrap_or(self.cursor);

        let mode = if playing {
            "PLAY"
        } else if self.help_open {
            "HELP"
        } else if self.prompt.is_some() {
            "COMMAND"
        } else if self.anchor.is_some() {
            "EDIT"
        } else {
            "NORMAL"
        };

        let info_width = layout.info_width as usize;
        let info_lines = self.info_panel_lines(info_width, layout.top_height as usize);
        let timeline_lines = self.timeline_lines(cols as usize, shown_cursor);

        let active_colors = self.section_colors(shown_cursor);
        let white_border = [(255u8, 255u8, 255u8)];
        let border_colors = if active_colors.is_empty() {
            white_border.to_vec()
        } else {
            active_colors
        };
        let border_ansi = "\x1b[38;2;255;255;255m";
        let top_line = border_top(
            layout.preview_width as usize,
            if playing {
                "PREVIEW - PLAYING"
            } else {
                "PREVIEW"
            },
            &white_border,
        );
        let bottom_line = border_bottom(layout.preview_width as usize, &border_colors);

        let mut buffer = String::new();
        if clear_screen {
            buffer.push_str("\x1b[2J");
        }

        // Left information panel.
        for row in 1..=layout.top_height {
            let text = info_lines
                .get((row - 1) as usize)
                .map(String::as_str)
                .unwrap_or("");
            let padded = pad_line(text, info_width);
            buffer.push_str(&format!("\x1b[{row};1H{padded}"));
        }

        // Right preview border.
        let preview_left = layout.preview_left;
        buffer.push_str(&format!("\x1b[1;{preview_left}H{top_line}"));
        buffer.push_str(&format!(
            "\x1b[{};{preview_left}H{bottom_line}",
            layout.top_height
        ));
        let preview_right = preview_left + layout.preview_width.saturating_sub(1);
        for row in 2..layout.top_height {
            buffer.push_str(&format!(
                "\x1b[{row};{preview_left}H{border_ansi}\u{2503}\x1b[0m\x1b[{row};{preview_right}H{border_ansi}\u{2503}\x1b[0m"
            ));
        }

        // Bottom timeline area (full width).
        let mut timeline_row = layout.timeline_start;
        for (lane_index, line) in timeline_lines.iter().enumerate() {
            if lane_index as u16 >= layout.timeline_rows {
                break;
            }
            buffer.push_str(&format!("\x1b[{timeline_row};1H\x1b[2K{line}"));
            timeline_row += 1;
        }

        // Neovim-style statusline bar above the command/message row.
        let mode_field = format!("{mode:<7}");
        let time_raw = format!(
            "{} / {}",
            fmt_time(shown_cursor),
            fmt_time(self.source_duration)
        );
        let time_field: String = time_raw.chars().take(19).collect::<String>();
        let time_field = format!("{time_field:<19}");
        let selection_field = self.anchor.map(|anchor| {
            let (start, end) = (anchor.min(self.cursor), anchor.max(self.cursor));
            format!(
                "A:{} C:{} [{}..{}]",
                fmt_time(anchor),
                fmt_time(self.cursor),
                fmt_time(start),
                fmt_time(end)
            )
        });
        let status_text = if let Some(selection) = selection_field {
            format!(" {mode_field} \u{2502} {time_field} \u{2502} {selection}")
        } else {
            format!(" {mode_field} \u{2502} {time_field}")
        };
        let status_padded = pad_line(&status_text, cols as usize);
        buffer.push_str(&format!(
            "\x1b[{};1H\x1b[2K\x1b[48;2;40;44;52m\x1b[38;2;230;230;230m{status_padded}\x1b[0m",
            layout.status_row
        ));

        let bottom_message = if let Some(prompt) = &self.prompt {
            Some(format!(":{prompt}\u{2588}"))
        } else if let Some(export) = &self.export_message {
            Some(export.clone())
        } else if let Some(status) = status_override {
            Some(status.to_string())
        } else if !self.count_buffer.is_empty() {
            let width = cols as usize;
            let count_len = self.count_buffer.chars().count();
            if width > count_len {
                Some(format!(
                    "{}{}",
                    " ".repeat(width - count_len),
                    self.count_buffer
                ))
            } else {
                Some(self.count_buffer.clone())
            }
        } else if !self.status.is_empty() {
            Some(self.status.clone())
        } else {
            None
        };
        let command_text = bottom_message.unwrap_or_default();
        let clipped: String = command_text.chars().take(cols as usize).collect();
        buffer.push_str(&format!("\x1b[{};1H\x1b[2K{clipped}", layout.command_row));

        if send_image && !png.is_empty() {
            let encoded = base64_encode(png);
            buffer.push_str(&format!(
                "\x1b[2;{}H\x1b]1337;File=inline=1;size={};width={inner_cols};height={video_rows};preserveAspectRatio=0;doNotMoveCursor=1:{encoded}\x07",
                layout.inner_left,
                png.len()
            ));
        }
        buffer.push_str("\x1b[0m");

        out.write_all(buffer.as_bytes())?;
        out.flush()?;
        Ok(())
    }

    fn section_colors(&self, at: Duration) -> Vec<(u8, u8, u8)> {
        let at = if at >= self.source_duration && !self.source_duration.is_zero() {
            self.source_duration
                .saturating_sub(Duration::from_millis(1))
        } else {
            at
        };
        let mut has_cut = false;
        let mut has_speed = false;
        let mut has_volume = false;
        let mut has_resize = false;
        let mut has_crop = false;
        for op in self.staged.ops() {
            if op.range.start <= at && at < op.range.end {
                match op.kind {
                    EditKind::Cut => has_cut = true,
                    EditKind::Speed { .. } => has_speed = true,
                    EditKind::Volume { .. } => has_volume = true,
                    EditKind::Resize { .. } => has_resize = true,
                    EditKind::Crop { .. } => has_crop = true,
                }
            }
        }
        let mut colors = Vec::new();
        if has_cut {
            colors.push((230, 80, 80));
        }
        if has_speed {
            colors.push((255, 180, 60));
        }
        if has_volume {
            colors.push((200, 120, 255));
        }
        if has_resize {
            colors.push((80, 180, 255));
        }
        if has_crop {
            colors.push((100, 220, 140));
        }
        colors
    }

    fn edit_color(&self, kind: &EditKind) -> (u8, u8, u8) {
        match kind {
            EditKind::Cut => (230, 80, 80),
            EditKind::Speed { factor } => speed_color(*factor),
            EditKind::Volume { gain_db } => {
                let t = ((*gain_db + 12.0) / 24.0).clamp(0.0, 1.0);
                shade_color((200, 120, 255), t)
            }
            EditKind::Resize { width, height } => {
                let sx = *width as f64 / self.source_width.max(1) as f64;
                let sy = *height as f64 / self.source_height.max(1) as f64;
                let ratio = (sx * sy).sqrt().max(0.001);
                let t = ((ratio.log2() + 1.0) / 3.0).clamp(0.0, 1.0);
                shade_color((80, 180, 255), t)
            }
            EditKind::Crop { width, height, .. } => {
                let area = (*width as f64 * *height as f64).max(1.0);
                let t = ((area.log10() - 2.5) / 4.0).clamp(0.0, 1.0);
                shade_color((100, 220, 140), t)
            }
        }
    }

    fn info_panel_lines(&self, width: usize, height: usize) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        let source = self.staged.source();

        lines.push(section_header("VIDEO", width));
        let file_name = source
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "video".to_string());
        lines.push(format!("File: {file_name}"));
        lines.push(format!(
            "Format: {}  Size: {}",
            source.format,
            format_size(source.bytes)
        ));
        let fps = 1.0 / self.frame_duration.as_secs_f64().max(0.0001);
        let video_codec = source
            .streams
            .iter()
            .find_map(|stream| match stream {
                Stream::Video { codec, .. } => Some(codec.as_str()),
                _ => None,
            })
            .unwrap_or("none");
        lines.push(format!(
            "Video: {}x{} @ {:.2}fps  {}",
            self.source_width, self.source_height, fps, video_codec
        ));
        let audio_codec = source
            .streams
            .iter()
            .find_map(|stream| match stream {
                Stream::Audio { codec, .. } => Some(codec.as_str()),
                _ => None,
            })
            .unwrap_or("none");
        lines.push(format!(
            "Audio: {}  Duration: {}",
            audio_codec,
            fmt_time(self.source_duration)
        ));
        lines.push(format!(
            "Bitrate: {}  Proxy: {}x{}",
            format_bitrate(source.bitrate),
            self.proxy.width,
            self.proxy.height
        ));
        lines.push(String::new());

        lines.push(section_header("EXPORT", width));
        let output_duration = self
            .staged
            .timeline()
            .map(|timeline| fmt_time(timeline.duration))
            .unwrap_or_else(|_| "--:--:--".to_string());
        lines.push(format!("Output: {output_duration}"));
        lines.push("Video: libx264  CRF 20  preset medium".to_string());
        let has_audio = source
            .streams
            .iter()
            .any(|stream| matches!(stream, Stream::Audio { .. }));
        lines.push(if has_audio {
            "Audio: AAC 160 kbps".to_string()
        } else {
            "Audio: none".to_string()
        });
        lines.push(format!("Effects: {} ops", self.staged.ops().len()));

        lines.truncate(height);
        while lines.len() < height {
            lines.push(String::new());
        }
        lines
    }

    fn timeline_lines(&self, width: usize, cursor: Duration) -> Vec<String> {
        if width == 0 {
            return vec![String::new(); 1 + MAX_OP_ROWS];
        }
        let gutter = 14usize;
        let timeline_width = width.saturating_sub(gutter).max(1);
        let duration = self.source_duration.as_secs_f64();
        let cursor_col = if duration > 0.0 {
            (((cursor.as_secs_f64() / duration) * (timeline_width.saturating_sub(1)) as f64).round()
                as usize)
                .min(timeline_width - 1)
        } else {
            0
        };
        let anchor_col = self.anchor.map(|anchor| {
            if duration > 0.0 {
                (((anchor.as_secs_f64() / duration) * (timeline_width.saturating_sub(1)) as f64)
                    .round() as usize)
                    .min(timeline_width - 1)
            } else {
                0
            }
        });

        let mut lines = Vec::with_capacity(1 + MAX_OP_ROWS);

        // Fixed master timeline row.
        let mut master_chars = vec!['\u{2500}'; timeline_width];
        let mut master_colors = vec![Some((120, 120, 120)); timeline_width];
        if cursor_col < timeline_width {
            master_chars[cursor_col] = '\u{2588}';
            master_colors[cursor_col] = Some((80, 220, 255));
        }
        if let Some(col) = anchor_col {
            if col < timeline_width && col != cursor_col {
                master_chars[col] = 'A';
                master_colors[col] = Some((255, 210, 80));
            }
        }
        let ops = self.staged.ops();
        let total_ops = ops.len();
        let (gutter_text, gutter_color) = if total_ops > MAX_OP_ROWS {
            let first = self.timeline_scroll + 1;
            let last = (self.timeline_scroll + MAX_OP_ROWS).min(total_ops);
            let can_scroll_up = self.timeline_scroll > 0;
            let can_scroll_down = self.timeline_scroll < self.max_timeline_scroll();
            let mut arrows = String::new();
            if can_scroll_up {
                arrows.push('\u{2191}');
            }
            if can_scroll_down {
                arrows.push('\u{2193}');
            }
            let indicator = format!("{arrows} {first}-{last}/{total_ops}");
            let clipped: String = indicator.chars().take(gutter).collect();
            (clipped, (255, 210, 80))
        } else {
            ("SRC".to_string(), (180, 180, 180))
        };
        let mut master_line = format!(
            "\x1b[38;2;{};{};{}m{:<width$}\x1b[0m",
            gutter_color.0,
            gutter_color.1,
            gutter_color.2,
            gutter_text,
            width = gutter
        );
        append_colored_cells(
            &mut master_line,
            &master_chars,
            &master_colors,
            &vec![false; timeline_width],
        );
        lines.push(master_line);

        // One row per operation; scrollable viewport.
        for row in 0..MAX_OP_ROWS {
            let op_index = self.timeline_scroll + row;
            let Some(op) = ops.get(op_index) else {
                lines.push(String::new());
                continue;
            };
            let kind = &op.kind;
            let range = op.range;
            let (r, g, b) = self.edit_color(kind);
            let symbol = operation_symbol(kind);
            let token = timeline_token(kind);
            let base_label = operation_label(kind);
            let gutter_label = if token.is_empty() {
                base_label.to_string()
            } else {
                format!("{base_label} {token}")
            };
            let selected = self.selected_op == Some(op_index);
            let marker = if selected { '>' } else { ' ' };
            let gutter_clipped: String = format!("{marker}{gutter_label}")
                .chars()
                .take(gutter)
                .collect();

            let mut chars = vec![' '; timeline_width];
            let mut colors = vec![None; timeline_width];
            let mut has_bg = vec![false; timeline_width];

            for col in 0..timeline_width {
                let frac = if timeline_width > 1 {
                    col as f64 / (timeline_width - 1) as f64
                } else {
                    0.0
                };
                let mut time_secs = duration * frac;
                if col == timeline_width - 1 && duration > 0.0 {
                    time_secs = (duration - 0.001).max(0.0);
                }
                let active =
                    range.start.as_secs_f64() <= time_secs && time_secs <= range.end.as_secs_f64();
                if col == cursor_col {
                    chars[col] = '\u{2588}';
                    colors[col] = Some((80, 220, 255));
                } else if anchor_col == Some(col) {
                    chars[col] = 'A';
                    colors[col] = Some((255, 210, 80));
                } else if active {
                    chars[col] = symbol.chars().next().unwrap_or(' ');
                    colors[col] = Some((r, g, b));
                    has_bg[col] = true;
                }
            }

            let gutter_style = if selected { "\x1b[48;2;70;70;90m" } else { "" };
            let mut line = format!(
                "{gutter_style}\x1b[38;2;{r};{g};{b}m{gutter_clipped:<width$}\x1b[0m",
                width = gutter
            );
            append_colored_cells(&mut line, &chars, &colors, &has_bg);
            lines.push(line);
        }
        lines
    }

    fn play_preview(&mut self) -> Result<()> {
        let timeline = self.staged.timeline()?;
        if timeline.duration.is_zero() {
            self.status = "Nothing to play".into();
            return Ok(());
        }
        let start_output = output_time_at_source(&timeline, self.cursor);
        if start_output >= timeline.duration {
            self.status = "Already at the end of preview".into();
            return Ok(());
        }
        let output_range = TimeRange::new(start_output, timeline.duration);
        let plan = match self.staged.preview_plan(output_range, &self.proxy) {
            Ok(plan) => plan,
            Err(err) => {
                self.status = format!("Preview error: {err}");
                return Ok(());
            }
        };

        let (cols, rows) = terminal::size()?;
        let (_, _, canvas_width, canvas_height) = self.preview_canvas(cols, rows);
        let mut graph = plan.filtergraph;
        graph.push_str(&format!(
            "[vout]scale={canvas_width}:{canvas_height}:force_original_aspect_ratio=decrease,pad={canvas_width}:{canvas_height}:(ow-iw)/2:(oh-ih)/2:color=black,fps={PLAY_FPS}[vplay];\n"
        ));
        if plan.has_audio {
            graph.push_str("[aout]anullsink;\n");
        }

        let mut cmd = Command::new("ffmpeg");
        cmd.arg("-v").arg("error");
        if !plan.seek.is_zero() {
            cmd.arg("-ss").arg(secs(plan.seek));
        }
        cmd.arg("-i")
            .arg(&self.proxy.path)
            .arg("-filter_complex")
            .arg(&graph)
            .arg("-map")
            .arg("[vplay]")
            .arg("-f")
            .arg("image2pipe")
            .arg("-vcodec")
            .arg("png")
            .arg("-")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                self.status = format!("Failed to start playback: {err}");
                return Ok(());
            }
        };
        let Some(mut stdout) = child.stdout.take() else {
            let _ = child.kill();
            return Ok(());
        };

        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(2);
        let reader = thread::spawn(move || {
            read_png_frames(&mut stdout, tx);
        });

        let mut out = io::stdout();
        let frame_time = Duration::from_secs_f64(1.0 / PLAY_FPS);
        let timeline_start_output = start_output;
        let mut next_frame = Instant::now();
        let mut stopped = false;
        let mut frame_index: u64 = 0;
        let mut last_shown_source: Option<Duration> = None;

        loop {
            let now = Instant::now();
            if next_frame > now {
                let wait = next_frame - now;
                if event::poll(wait)? {
                    if let Event::Key(key) = event::read()? {
                        if key.kind != KeyEventKind::Release {
                            stopped = true;
                            break;
                        }
                    }
                }
            }

            match rx.try_recv() {
                Ok(png) => {
                    let output_time = timeline_start_output
                        + Duration::from_secs_f64(frame_index as f64 / PLAY_FPS);
                    let shown_source = timeline.source_time_at(output_time).unwrap_or_else(|| {
                        timeline
                            .segments
                            .last()
                            .map(|segment| segment.source.end)
                            .unwrap_or(Duration::ZERO)
                    });
                    last_shown_source = Some(shown_source);
                    self.draw(
                        &mut out,
                        &png,
                        Some(shown_source),
                        Some("Playing preview... any key to stop"),
                        true,
                        false,
                        true,
                    )?;
                    frame_index += 1;
                    next_frame += frame_time;
                    if next_frame < Instant::now() {
                        next_frame = Instant::now();
                    }
                }
                Err(TryRecvError::Empty) => {
                    if event::poll(Duration::from_millis(5))? {
                        if let Event::Key(key) = event::read()? {
                            if key.kind != KeyEventKind::Release {
                                stopped = true;
                                break;
                            }
                        }
                    }
                }
                Err(TryRecvError::Disconnected) => break,
            }
        }

        let _ = child.kill();
        let _ = child.wait();
        drop(rx);
        let _ = reader.join();
        if let Some(source_time) = last_shown_source {
            self.cursor = source_time.min(self.source_duration);
        }
        self.cache_key = None;
        if stopped {
            self.status = format!("Preview stopped at {}", fmt_time(self.cursor));
        } else {
            self.status = format!("Preview finished at {}", fmt_time(self.cursor));
        }
        Ok(())
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct KeyOutcome {
    redraw: bool,
}

type FrameKey = (Duration, usize, u32, u32);

struct FrameRequest {
    key: FrameKey,
    staged: StagedVideo,
    proxy: SourceProxy,
    source_dims: (u32, u32),
    cursor: Duration,
    source_duration: Duration,
    canvas_width: u32,
    canvas_height: u32,
}

struct FrameResult {
    key: FrameKey,
    result: std::result::Result<Vec<u8>, String>,
}

enum ExportMessage {
    Progress(ExportProgress),
    Done {
        result: std::result::Result<(), String>,
        quit_after: bool,
        path: String,
    },
}

fn format_export_progress(path: &str, progress: ExportProgress) -> String {
    let percent = progress
        .percent
        .map(|p| format!("{p:5.1}%"))
        .unwrap_or_else(|| "  ?  ".to_string());
    let total = progress
        .total
        .map(fmt_time)
        .unwrap_or_else(|| "--:--:--".to_string());
    let frame = progress
        .frame
        .map(|frame| format!("  frame {frame}"))
        .unwrap_or_default();
    format!(
        "Exporting {path}: {percent}  {} / {total}{frame}",
        fmt_time(progress.out_time)
    )
}

fn frame_worker(rx: mpsc::Receiver<FrameRequest>, tx: mpsc::Sender<FrameResult>) {
    while let Ok(request) = rx.recv() {
        let result = fetch_frame_png(
            &request.staged,
            &request.proxy,
            request.source_dims,
            request.cursor,
            request.source_duration,
            request.canvas_width,
            request.canvas_height,
        )
        .map_err(|err| err.to_string());
        if tx
            .send(FrameResult {
                key: request.key,
                result,
            })
            .is_err()
        {
            break;
        }
    }
}

fn pad_line(text: &str, width: usize) -> String {
    let mut out: String = text.chars().take(width).collect();
    let len = out.chars().count();
    if len < width {
        out.push_str(&" ".repeat(width - len));
    }
    out
}

fn section_header(title: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let prefix = format!("\u{2500}\u{2500} {title} ");
    let length = prefix.chars().count();
    if length >= width {
        prefix.chars().take(width).collect()
    } else {
        format!("{prefix}{}", "\u{2500}".repeat(width - length))
    }
}

fn format_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let value = bytes as f64;
    if value >= GIB {
        format!("{:.2} GiB", value / GIB)
    } else if value >= MIB {
        format!("{:.2} MiB", value / MIB)
    } else if value >= KIB {
        format!("{:.2} KiB", value / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn format_bitrate(bitrate: Option<u64>) -> String {
    match bitrate {
        Some(bits) if bits >= 1_000_000 => format!("{:.2} Mbps", bits as f64 / 1_000_000.0),
        Some(bits) if bits >= 1_000 => format!("{:.1} kbps", bits as f64 / 1_000.0),
        Some(bits) => format!("{bits} bps"),
        None => "N/A".to_string(),
    }
}

fn kind_slot(kind: &EditKind) -> usize {
    match kind {
        EditKind::Cut => 0,
        EditKind::Speed { .. } => 1,
        EditKind::Volume { .. } => 2,
        EditKind::Resize { .. } => 3,
        EditKind::Crop { .. } => 4,
    }
}

fn kind_label(kind: &EditKind) -> &'static str {
    match kind {
        EditKind::Cut => "Cut",
        EditKind::Resize { .. } => "Resize",
        EditKind::Crop { .. } => "Crop",
        EditKind::Speed { .. } => "Speed",
        EditKind::Volume { .. } => "Volume",
    }
}

fn fmt_time(duration: Duration) -> String {
    let total_secs = duration.as_secs();
    let hours = total_secs / 3600;
    let minutes = (total_secs % 3600) / 60;
    let seconds = total_secs % 60;
    format!("{hours:02}:{minutes:02}:{seconds:02}")
}

fn secs(duration: Duration) -> String {
    format!("{:.6}", duration.as_secs_f64())
}

fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn read_png_frames<R: Read>(reader: &mut R, tx: mpsc::SyncSender<Vec<u8>>) {
    const END: &[u8] = b"IEND\xaeB`\x82";
    let mut buf = Vec::new();
    let mut chunk = [0u8; 65536];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                while let Some(pos) = find_subslice(&buf, END) {
                    let end = pos + END.len();
                    let frame: Vec<u8> = buf.drain(..end).collect();
                    if tx.send(frame).is_err() {
                        return;
                    }
                }
            }
        }
    }
}

fn parse_time_jump(input: &str) -> Option<Result<Duration, String>> {
    if input.is_empty() || !input.chars().all(|ch| ch.is_ascii_digit() || ch == ':') {
        return None;
    }
    let parts: Vec<&str> = input.split(':').collect();
    if parts.is_empty() || parts.len() > 3 {
        return Some(Err("Invalid time format".into()));
    }
    let mut numbers = Vec::with_capacity(parts.len());
    for part in parts {
        if part.is_empty() {
            return Some(Err("Invalid time format".into()));
        }
        match part.parse::<u64>() {
            Ok(value) => numbers.push(value),
            Err(_) => return Some(Err(format!("Invalid time component: {part}"))),
        }
    }
    let seconds = match numbers.as_slice() {
        [seconds] => *seconds,
        [minutes, seconds] => minutes.saturating_mul(60).saturating_add(*seconds),
        [hours, minutes, seconds] => hours
            .saturating_mul(3600)
            .saturating_add(minutes.saturating_mul(60))
            .saturating_add(*seconds),
        _ => return Some(Err("Invalid time format".into())),
    };
    Some(Ok(Duration::from_secs(seconds)))
}

fn parse_edit_kind(
    parts: &[&str],
    source_width: u32,
    source_height: u32,
) -> Result<EditKind, String> {
    match parts[0].to_ascii_lowercase().as_str() {
        "cut" | "c" => {
            if parts.len() != 1 {
                return Err("Usage: :cut".into());
            }
            Ok(EditKind::Cut)
        }
        "speed" | "s" => {
            if parts.len() != 2 {
                return Err("Usage: :speed <factor>".into());
            }
            let factor: f64 = parts[1]
                .parse()
                .map_err(|_| "Invalid speed factor".to_string())?;
            Ok(EditKind::Speed { factor })
        }
        "volume" | "vol" => {
            if parts.len() != 2 {
                return Err("Usage: :volume <gain_db>".into());
            }
            let gain_db: f64 = parts[1]
                .parse()
                .map_err(|_| "Invalid gain dB".to_string())?;
            Ok(EditKind::Volume { gain_db })
        }
        "crop" => {
            if parts.len() != 5 {
                return Err("Usage: :crop <x> <y> <width> <height>".into());
            }
            let x = parse_u32(parts[1], "x")?;
            let y = parse_u32(parts[2], "y")?;
            let width = parse_u32(parts[3], "width")?;
            let height = parse_u32(parts[4], "height")?;
            Ok(EditKind::Crop {
                x,
                y,
                width,
                height,
            })
        }
        "resize" => match parts.len() {
            2 => {
                let height = parse_u32(parts[1], "height")?;
                let ratio = source_width as f64 / source_height.max(1) as f64;
                let width = (((height as f64 * ratio).round() as u32).max(2)) & !1;
                Ok(EditKind::Resize { width, height })
            }
            3 => {
                let width = parse_u32(parts[1], "width")?;
                let height = parse_u32(parts[2], "height")?;
                Ok(EditKind::Resize { width, height })
            }
            _ => Err("Usage: :resize <height> | :resize <width> <height>".into()),
        },
        other => Err(format!("Unknown edit command: {other}")),
    }
}

fn parse_u32(raw: &str, name: &str) -> Result<u32, String> {
    raw.parse().map_err(|_| format!("Invalid {name}: {raw}"))
}

fn format_number(value: f64) -> String {
    if !value.is_finite() {
        return value.to_string();
    }
    let abs = value.abs();
    if abs == 0.0 {
        return "0".to_string();
    }
    let normal = format!("{value}");
    if abs >= 1e5 || abs < 1e-3 || normal.len() > 12 {
        let scientific = format!("{value:.2e}");
        if let Some((mantissa, exponent)) = scientific.split_once('e') {
            let mantissa = mantissa.trim_end_matches('0').trim_end_matches('.');
            return format!("{mantissa}e{exponent}");
        }
        return scientific;
    }
    normal
}

fn format_signed_number(value: f64) -> String {
    if !value.is_finite() {
        return value.to_string();
    }
    if value < 0.0 {
        format!("-{}", format_number(-value))
    } else {
        format!("+{}", format_number(value))
    }
}

fn timeline_token(kind: &EditKind) -> String {
    match kind {
        EditKind::Cut => String::new(),
        EditKind::Speed { factor } => format!("x{}", format_number(*factor)),
        EditKind::Volume { gain_db } => format!("{}dB", format_signed_number(*gain_db)),
        EditKind::Resize { width, height } => format!("{width}x{height}"),
        EditKind::Crop {
            x,
            y,
            width,
            height,
        } => format!("{width}x{height}@{x},{y}"),
    }
}

fn operation_label(kind: &EditKind) -> &'static str {
    match kind {
        EditKind::Cut => "CUT",
        EditKind::Speed { .. } => "SPD",
        EditKind::Volume { .. } => "VOL",
        EditKind::Resize { .. } => "RSZ",
        EditKind::Crop { .. } => "CRP",
    }
}

fn operation_symbol(kind: &EditKind) -> &'static str {
    match kind {
        EditKind::Cut => "x",
        EditKind::Speed { .. } => "\u{00bb}",
        EditKind::Volume { .. } => "\u{266a}",
        EditKind::Resize { .. } => "\u{2194}",
        EditKind::Crop { .. } => "\u{25a3}",
    }
}

fn lerp_color(a: (u8, u8, u8), b: (u8, u8, u8), t: f64) -> (u8, u8, u8) {
    let t = t.clamp(0.0, 1.0);
    (
        (a.0 as f64 + (b.0 as f64 - a.0 as f64) * t).round() as u8,
        (a.1 as f64 + (b.1 as f64 - a.1 as f64) * t).round() as u8,
        (a.2 as f64 + (b.2 as f64 - a.2 as f64) * t).round() as u8,
    )
}

fn speed_color(factor: f64) -> (u8, u8, u8) {
    const PALETTE: [(u8, u8, u8); 8] = [
        (95, 45, 20),
        (135, 70, 25),
        (185, 95, 30),
        (210, 105, 30),
        (255, 190, 70),
        (255, 215, 100),
        (255, 235, 150),
        (255, 252, 225),
    ];
    let log2 = factor.max(0.0001).log2();
    let t = ((log2 + 2.0) / 9.0).clamp(0.0, 1.0);
    let position = t * (PALETTE.len() - 1) as f64;
    let index = (position.floor() as usize).min(PALETTE.len() - 2);
    let frac = position - index as f64;
    lerp_color(PALETTE[index], PALETTE[index + 1], frac)
}

fn shade_color(base: (u8, u8, u8), intensity: f64) -> (u8, u8, u8) {
    let intensity = intensity.clamp(0.0, 1.0);
    let brightness = 0.45 + 0.55 * intensity;
    (
        (base.0 as f64 * brightness).round().clamp(0.0, 255.0) as u8,
        (base.1 as f64 * brightness).round().clamp(0.0, 255.0) as u8,
        (base.2 as f64 * brightness).round().clamp(0.0, 255.0) as u8,
    )
}

fn append_colored_cells(
    line: &mut String,
    chars: &[char],
    colors: &[Option<(u8, u8, u8)>],
    has_bg: &[bool],
) {
    for col in 0..chars.len() {
        if let Some((cr, cg, cb)) = colors[col] {
            if has_bg[col] {
                let (br, bg, bb) = (
                    (cr as f64 * 0.22) as u8,
                    (cg as f64 * 0.22) as u8,
                    (cb as f64 * 0.22) as u8,
                );
                line.push_str(&format!(
                    "\x1b[38;2;{cr};{cg};{cb}m\x1b[48;2;{br};{bg};{bb}m{}",
                    chars[col]
                ));
            } else {
                line.push_str(&format!("\x1b[38;2;{cr};{cg};{cb}m{}", chars[col]));
            }
            line.push_str("\x1b[0m");
        } else {
            line.push(' ');
        }
    }
}

fn colorize_border(chars: &[char], colors: &[(u8, u8, u8)]) -> String {
    if chars.is_empty() {
        return String::new();
    }
    let default_colors = [(100u8, 100u8, 100u8)];
    let colors = if colors.is_empty() {
        &default_colors[..]
    } else {
        colors
    };
    let segments = colors.len();
    let mut out = String::new();
    let mut current: Option<(u8, u8, u8)> = None;
    for (i, ch) in chars.iter().enumerate() {
        let segment = (i * segments / chars.len()).min(segments - 1);
        let color = colors[segment];
        if current != Some(color) {
            out.push_str(&format!("\x1b[38;2;{};{};{}m", color.0, color.1, color.2));
            current = Some(color);
        }
        out.push(*ch);
    }
    out.push_str("\x1b[0m");
    out
}

fn border_top(width: usize, title: &str, colors: &[(u8, u8, u8)]) -> String {
    if width == 0 {
        return String::new();
    }
    let mut chars = vec!['\u{2501}'; width];
    chars[0] = '\u{250f}';
    if width > 1 {
        chars[width - 1] = '\u{2513}';
    }
    if width > 4 {
        let label = format!(" {title} ");
        let mut idx = 2;
        for ch in label.chars() {
            if idx + 1 >= width {
                break;
            }
            chars[idx] = ch;
            idx += 1;
        }
    }
    colorize_border(&chars, colors)
}

fn border_bottom(width: usize, colors: &[(u8, u8, u8)]) -> String {
    if width == 0 {
        return String::new();
    }
    let mut chars = vec!['\u{2501}'; width];
    chars[0] = '\u{2517}';
    if width > 1 {
        chars[width - 1] = '\u{251b}';
    }
    colorize_border(&chars, colors)
}

fn source_dimensions(video: &Video) -> Option<(u32, u32)> {
    video.streams.iter().find_map(|stream| match stream {
        Stream::Video { width, height, .. } => Some((*width, *height)),
        _ => None,
    })
}

fn source_fps(video: &Video) -> f64 {
    video
        .streams
        .iter()
        .find_map(|stream| match stream {
            Stream::Video { fps, .. } => *fps,
            _ => None,
        })
        .unwrap_or(30.0)
}

fn output_time_at_source(timeline: &Timeline, source_time: Duration) -> Duration {
    if let Some(segment) = timeline
        .segments
        .iter()
        .find(|segment| segment.source.start <= source_time && source_time < segment.source.end)
    {
        let into_source = (source_time - segment.source.start).as_secs_f64();
        let into_output = into_source / segment.speed;
        return segment.output.start + Duration::from_secs_f64(into_output);
    }
    timeline
        .segments
        .iter()
        .find(|segment| segment.source.start >= source_time)
        .map(|segment| segment.output.start)
        .unwrap_or(Duration::ZERO)
}

fn fetch_frame_png(
    staged: &StagedVideo,
    proxy: &SourceProxy,
    source_dims: (u32, u32),
    cursor: Duration,
    source_duration: Duration,
    canvas_width: u32,
    canvas_height: u32,
) -> Result<Vec<u8>> {
    let (source_width, source_height) = source_dims;
    let time = if cursor >= source_duration {
        source_duration.saturating_sub(Duration::from_millis(1))
    } else {
        cursor
    };
    let sx = proxy.width as f64 / source_width.max(1) as f64;
    let sy = proxy.height as f64 / source_height.max(1) as f64;

    let mut crop = None;
    let mut resize = None;
    for op in staged.ops() {
        if op.range.start <= time && time < op.range.end {
            match &op.kind {
                EditKind::Crop {
                    x,
                    y,
                    width,
                    height,
                } => {
                    let scaled_width = ((*width as f64 * sx).round() as u32)
                        .max(1)
                        .min(proxy.width);
                    let scaled_height = ((*height as f64 * sy).round() as u32)
                        .max(1)
                        .min(proxy.height);
                    let scaled_x =
                        ((*x as f64 * sx).round() as u32).min(proxy.width - scaled_width);
                    let scaled_y =
                        ((*y as f64 * sy).round() as u32).min(proxy.height - scaled_height);
                    crop = Some((scaled_x, scaled_y, scaled_width, scaled_height));
                }
                EditKind::Resize { width, height } => {
                    let scaled_width = (((*width as f64 * sx).round() as u32) & !1).max(2);
                    let scaled_height = (((*height as f64 * sy).round() as u32) & !1).max(2);
                    resize = Some((scaled_width, scaled_height));
                }
                _ => {}
            }
        }
    }

    let mut filters = Vec::new();
    if let Some((x, y, width, height)) = crop {
        filters.push(format!("crop={width}:{height}:{x}:{y}"));
    }
    if let Some((width, height)) = resize {
        filters.push(format!("scale={width}:{height}"));
    }
    filters.push("format=rgb24".to_string());
    filters.push(format!(
        "scale={canvas_width}:{canvas_height}:force_original_aspect_ratio=decrease"
    ));
    filters.push(format!(
        "pad={canvas_width}:{canvas_height}:(ow-iw)/2:(oh-ih)/2:color=black"
    ));

    let retry_offsets = [
        Duration::ZERO,
        Duration::from_millis(50),
        Duration::from_millis(200),
        Duration::from_secs(1),
    ];
    let mut last_error = String::new();
    for offset in retry_offsets {
        let seek = time.saturating_sub(offset);
        let mut cmd = Command::new("ffmpeg");
        cmd.arg("-v")
            .arg("error")
            .arg("-ss")
            .arg(secs(seek))
            .arg("-i")
            .arg(&proxy.path)
            .arg("-frames:v")
            .arg("1");
        if !filters.is_empty() {
            cmd.arg("-vf").arg(filters.join(","));
        }
        cmd.arg("-f")
            .arg("image2pipe")
            .arg("-vcodec")
            .arg("png")
            .arg("-")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let output = cmd
            .output()
            .with_context(|| "failed to run ffmpeg for frame extraction")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            last_error = format!("ffmpeg frame extraction failed: {}", stderr.trim());
            continue;
        }
        if output.stdout.is_empty() {
            last_error = "ffmpeg returned an empty frame".to_string();
            continue;
        }
        return Ok(output.stdout);
    }
    bail!("{last_error}")
}

#[cfg(unix)]
fn query_cell_pixels() -> Option<(u32, u32)> {
    use std::os::unix::io::AsRawFd;

    let mut stdout = io::stdout();
    stdout.write_all(b"\x1b[16t").ok()?;
    stdout.flush().ok()?;

    let stdin_fd = io::stdin().as_raw_fd();
    let mut collected = Vec::new();
    let deadline = Instant::now() + Duration::from_millis(300);
    loop {
        let remaining = deadline.checked_duration_since(Instant::now())?;
        let timeout_ms = remaining.as_millis().min(i32::MAX as u128) as i32;
        let mut pollfd = libc::pollfd {
            fd: stdin_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pollfd, 1, timeout_ms) };
        if rc <= 0 {
            break;
        }
        if pollfd.revents & libc::POLLIN == 0 {
            continue;
        }
        let mut buf = [0u8; 128];
        let n = unsafe { libc::read(stdin_fd, buf.as_mut_ptr() as *mut _, buf.len()) };
        if n <= 0 {
            break;
        }
        collected.extend_from_slice(&buf[..n as usize]);
        if let Some(size) = parse_cell_size_response(&collected) {
            return Some(size);
        }
    }
    parse_cell_size_response(&collected)
}

#[cfg(not(unix))]
fn query_cell_pixels() -> Option<(u32, u32)> {
    None
}

fn parse_cell_size_response(buf: &[u8]) -> Option<(u32, u32)> {
    let text = String::from_utf8_lossy(buf);
    let idx = text.find("\x1b[6;")?;
    let rest = &text[idx + 4..];
    let end = rest.find('t')?;
    let mut parts = rest[..end].split(';');
    let first: u32 = parts.next()?.parse().ok()?;
    let second: u32 = parts.next()?.parse().ok()?;
    let width = first.min(second);
    let height = first.max(second);
    if width == 0 || height == 0 {
        None
    } else {
        Some((width, height))
    }
}

fn main() -> Result<()> {
    let video_path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "video.mp4".to_string());
    let proxy_height: u32 = std::env::args()
        .nth(2)
        .and_then(|raw| raw.parse().ok())
        .unwrap_or(720);
    let cache_dir = PathBuf::from(
        std::env::var("MEDIA_CLI_CACHE").unwrap_or_else(|_| ".media-cli-cache".to_string()),
    );

    let video = Video::new(&video_path).with_context(|| format!("failed to probe {video_path}"))?;
    let source_duration = video
        .duration
        .ok_or_else(|| anyhow!("source duration is unknown"))?;
    let (source_width, source_height) =
        source_dimensions(&video).ok_or_else(|| anyhow!("source has no video stream"))?;
    let fps = source_fps(&video);
    let staged = StagedVideo::new(video);

    eprintln!(
        "Preparing proxy for {video_path} (height <= {proxy_height}px, cached in {})...",
        cache_dir.display()
    );
    let proxy = staged
        .ensure_source_proxy(&cache_dir, proxy_height)
        .with_context(|| "failed to prepare source proxy")?;

    let mut stdout = io::stdout();
    terminal::enable_raw_mode()?;
    execute!(
        stdout,
        EnterAlternateScreen,
        EnableMouseCapture,
        cursor::Hide
    )?;
    let _guard = TerminalGuard;
    let (cell_width, cell_height) = query_cell_pixels().unwrap_or((8, 16));

    let mut app = App::new(
        staged,
        proxy,
        source_width,
        source_height,
        source_duration,
        fps,
        cell_width,
        cell_height,
    );

    let (request_tx, request_rx) = mpsc::channel::<FrameRequest>();
    let (result_tx, result_rx) = mpsc::channel::<FrameResult>();
    thread::spawn(move || frame_worker(request_rx, result_tx));

    let mut dirty = true;
    let mut clear_screen = true;
    let mut send_image = false;
    let mut image_updated = false;
    let mut frame_in_flight = false;
    let mut export_rx: Option<mpsc::Receiver<ExportMessage>> = None;
    loop {
        while let Ok(result) = result_rx.try_recv() {
            frame_in_flight = false;
            let (cols, rows) = terminal::size()?;
            let desired_key = app.frame_key(cols, rows);
            if result.key == desired_key {
                match result.result {
                    Ok(png) => {
                        app.cache_png = png;
                        app.cache_key = Some(result.key);
                    }
                    Err(err) => {
                        app.status = format!("Frame error: {err}");
                        app.cache_png.clear();
                        app.cache_key = Some(result.key);
                    }
                }
                image_updated = true;
                dirty = true;
            }
        }

        if let Some((path, quit_after)) = app.export_request.take() {
            let staged = app.staged.clone();
            let (export_tx, export_new_rx) = mpsc::channel::<ExportMessage>();
            thread::spawn(move || {
                let worker_path = path.clone();
                let result = staged
                    .export_with_progress(&worker_path, |progress| {
                        let _ = export_tx.send(ExportMessage::Progress(progress));
                    })
                    .map_err(|err| err.to_string());
                let _ = export_tx.send(ExportMessage::Done {
                    result,
                    quit_after,
                    path: worker_path,
                });
            });
            export_rx = Some(export_new_rx);
        }

        loop {
            let message = match export_rx.as_ref() {
                Some(rx) => match rx.try_recv() {
                    Ok(message) => Some(message),
                    Err(TryRecvError::Empty) => None,
                    Err(TryRecvError::Disconnected) => {
                        export_rx = None;
                        None
                    }
                },
                None => None,
            };
            let Some(message) = message else {
                break;
            };
            match message {
                ExportMessage::Progress(progress) => {
                    let path = app.export_path.as_deref().unwrap_or("export");
                    app.export_message = Some(format_export_progress(path, progress));
                    dirty = true;
                }
                ExportMessage::Done {
                    result,
                    quit_after,
                    path,
                } => {
                    app.exporting = false;
                    app.export_message = None;
                    export_rx = None;
                    match result {
                        Ok(()) => {
                            app.status = format!("Exported to {path}");
                            if quit_after {
                                app.should_quit = true;
                            }
                        }
                        Err(err) => {
                            app.status = format!("Export failed: {err}");
                        }
                    }
                    dirty = true;
                }
            }
        }

        let (cols, rows) = terminal::size()?;
        let desired_key = app.frame_key(cols, rows);
        if !frame_in_flight && app.cache_key != Some(desired_key) {
            app.request_frame(&request_tx, cols, rows);
            frame_in_flight = true;
        }

        if dirty {
            app.draw(
                &mut stdout,
                &app.cache_png,
                None,
                None,
                false,
                clear_screen,
                send_image || image_updated,
            )?;
            clear_screen = false;
            send_image = false;
            image_updated = false;
            dirty = false;
        }

        if app.should_quit {
            break;
        }

        if event::poll(Duration::from_millis(5))? {
            match event::read()? {
                Event::Key(key) => {
                    let was_help = app.help_open;
                    let outcome = app.handle_key(key)?;
                    if was_help != app.help_open {
                        clear_screen = true;
                        send_image = true;
                        dirty = true;
                    } else if outcome.redraw {
                        dirty = true;
                    }
                }
                Event::Resize(_, _) => {
                    clear_screen = true;
                    dirty = true;
                }
                Event::Mouse(mouse) if mouse.kind == MouseEventKind::Down(MouseButton::Left) => {
                    if !app.exporting && !app.help_open {
                        let (cols, rows) = terminal::size()?;
                        let layout = terminal_layout(cols, rows);
                        let clicked_row = mouse.row + 1;
                        let first_op_row = layout.timeline_start + 1;
                        let last_op_row = first_op_row + layout.timeline_rows.saturating_sub(1);
                        if clicked_row >= first_op_row && clicked_row < last_op_row {
                            let row_offset = (clicked_row - first_op_row) as usize;
                            app.select_op_at(app.timeline_scroll + row_offset);
                        } else if clicked_row == layout.timeline_start {
                            app.selected_op = None;
                        }
                        dirty = true;
                    }
                }
                _ => {}
            }
        }
    }

    Ok(())
}
