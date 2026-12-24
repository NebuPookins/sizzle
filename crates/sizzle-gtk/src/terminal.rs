use std::cell::{Cell, RefCell};
use std::io;
use std::num::NonZeroU32;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gtk4::gdk;
use gtk4::glib;
use gtk4::pango;
use gtk4::prelude::*;
use gtk4::{
    DrawingArea, EventControllerFocus, EventControllerKey, EventControllerMotion,
    EventControllerScroll, EventControllerScrollFlags, GestureClick, GestureDrag, Popover,
    Scrollbar,
};

use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::event_loop::{EventLoop, EventLoopSender, Msg};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::tty;
use alacritty_terminal::vte::ansi::{Color, NamedColor};

use sizzle_core::claude_hooks::{HookLaunch, SessionHandle};
use sizzle_core::claude_status::TypedKey;
use sizzle_core::AgentCommand;

pub const CELL_W: f64 = 8.0;
pub const CELL_H: f64 = 17.0;
const FONT_PT: f64 = 11.0;
const DEFAULT_SCROLLBACK_LINES: usize = 500;
const MAX_SCROLLBACK_LINES: usize = 10_000;
const SEL_BG: (f64, f64, f64) = (0.30, 0.30, 0.65);
const SEL_FG: (f64, f64, f64) = (0.95, 0.95, 1.0);

pub struct TermSize {
    pub cols: usize,
    pub rows: usize,
}

impl Dimensions for TermSize {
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

fn scrollback_lines() -> usize {
    std::env::var("SIZZLE_TERMINAL_SCROLLBACK")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .map(|value| value.min(MAX_SCROLLBACK_LINES))
        .unwrap_or(DEFAULT_SCROLLBACK_LINES)
}

#[derive(Clone)]
pub struct DirtyFlag {
    pub dirty: Arc<AtomicBool>,
    last_write_time: Arc<Mutex<Instant>>,
    on_exit: Arc<Mutex<Option<Box<dyn Fn() + Send>>>>,
    write_fn: Arc<Mutex<Option<Box<dyn Fn(Vec<u8>) + Send>>>>,
}

impl DirtyFlag {
    pub fn new() -> Self {
        Self {
            dirty: Arc::new(AtomicBool::new(true)),
            last_write_time: Arc::new(Mutex::new(Instant::now())),
            on_exit: Arc::new(Mutex::new(None)),
            write_fn: Arc::new(Mutex::new(None)),
        }
    }

    /// `f` is consumed when the child exits, so it runs at most once.
    fn set_on_exit<F: Fn() + Send + 'static>(&self, f: F) {
        *self.on_exit.lock().unwrap() = Some(Box::new(f));
    }

    pub fn set_write_fn<F: Fn(Vec<u8>) + Send + 'static>(&self, f: F) {
        *self.write_fn.lock().unwrap() = Some(Box::new(f));
    }
}

impl EventListener for DirtyFlag {
    fn send_event(&self, event: Event) {
        self.dirty.store(true, Ordering::Release);
        match event {
            Event::ChildExit(_) => {
                if let Some(cb) = self.on_exit.lock().unwrap().take() {
                    cb();
                }
            }
            Event::PtyWrite(text) => {
                *self.last_write_time.lock().unwrap() = Instant::now();
                if let Some(ref wf) = *self.write_fn.lock().unwrap() {
                    wf(text.into_bytes());
                }
            }
            _ => {}
        }
    }
}

fn with_context(error: io::Error, context: &str) -> io::Error {
    io::Error::new(error.kind(), format!("{context}: {error}"))
}

fn check_directory(dir: &str) -> io::Result<()> {
    let context = format!("cannot use working directory {dir:?}");
    let metadata = std::fs::metadata(dir).map_err(|e| with_context(e, &context))?;
    if metadata.is_dir() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            format!("{context}: not a directory"),
        ))
    }
}

/// What to run in a new terminal.
pub enum Launch {
    /// The user's shell.
    Shell,
    /// A program and its arguments.
    Command(AgentCommand),
    /// Claude Code, reporting its status back to Sizzle through hooks.
    Claude { command: AgentCommand, hooks: HookLaunch },
}

#[derive(Clone)]
pub struct TerminalHandle {
    da: glib::WeakRef<DrawingArea>,
    last_activity: Arc<Mutex<Option<Instant>>>,
    focused: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    child_pid: u32,
    claude: Option<SessionHandle>,
}

impl TerminalHandle {
    /// `None` unless this is a Claude terminal with status hooks.
    pub fn claude(&self) -> Option<&SessionHandle> {
        self.claude.as_ref()
    }

    /// The widget that draws the terminal, while it exists.
    pub fn widget(&self) -> Option<gtk4::Widget> {
        self.da.upgrade().map(|da| da.upcast())
    }

    pub fn focus(&self) {
        if let Some(da) = self.da.upgrade() {
            da.grab_focus();
        }
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    pub fn last_activity(&self) -> Arc<Mutex<Option<Instant>>> {
        self.last_activity.clone()
    }

    pub fn set_focused(&self, focused: bool) {
        self.focused.store(focused, Ordering::Release);
        if let Some(da) = self.da.upgrade() {
            da.queue_draw();
        }
    }

    pub fn child_pid(&self) -> u32 {
        self.child_pid
    }
}

#[derive(Clone)]
pub struct TerminalWidget {
    pub container: gtk4::Box,
    da: DrawingArea,
    term: Arc<FairMutex<Term<DirtyFlag>>>,
    sender: EventLoopSender,
    child_pid: u32,
    dirty: Arc<AtomicBool>,
    cols: Arc<AtomicUsize>,
    rows: Arc<AtomicUsize>,
    adjustment: gtk4::Adjustment,
    last_activity: Arc<Mutex<Option<Instant>>>,
    focused: Arc<AtomicBool>,
    timer_stopped: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    claude: Option<SessionHandle>,
}

impl TerminalWidget {
    /// Starts `launch` in `working_dir`. Fails if the directory isn't usable or
    /// the process can't be started; nothing is left running in that case.
    ///
    /// `on_exit` runs once, on the terminal's I/O thread, when the process exits.
    /// It is required up front because a process can exit before `new` returns.
    pub fn new(
        working_dir: Option<&str>,
        launch: Launch,
        on_exit: impl Fn() + Send + 'static,
    ) -> io::Result<Self> {
        // The PTY layer ignores a failed `chdir`, which would silently start
        // the program in Sizzle's own directory.
        if let Some(dir) = working_dir {
            check_directory(dir)?;
        }

        let cols = 80usize;
        let rows = 24usize;
        let scrolling_history = scrollback_lines();

        let dirty_flag = DirtyFlag::new();
        let dirty = dirty_flag.dirty.clone();

        let win_size = WindowSize {
            num_cols: cols as u16,
            num_lines: rows as u16,
            cell_width: CELL_W as u16,
            cell_height: CELL_H as u16,
        };

        let term = Arc::new(FairMutex::new(Term::new(
            Config { scrolling_history, ..Config::default() },
            &TermSize { cols, rows },
            dirty_flag.clone(),
        )));

        let (cmd, args, env, claude) = match launch {
            Launch::Shell => (
                std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".into()),
                Vec::new(),
                Default::default(),
                None,
            ),
            Launch::Command(command) => {
                let (program, args) = command.into_parts_with(Vec::new());
                (program, args, Default::default(), None)
            }
            Launch::Claude { command, hooks } => {
                // Ahead of the user's arguments, which may end in `--` or a prompt.
                let (program, args) = command.into_parts_with(hooks.args);
                (program, args, hooks.env, Some(hooks.session))
            }
        };

        let pty_opts = tty::Options {
            shell: Some(tty::Shell::new(cmd, args)),
            working_directory: working_dir.map(std::path::PathBuf::from),
            drain_on_exit: false,
            env,
        };

        let pty = tty::new(&pty_opts, win_size, 0)
            .map_err(|e| with_context(e, "could not start the process"))?;
        let child_pid = pty.child().id();
        let ev_loop = EventLoop::new(term.clone(), dirty_flag.clone(), pty, false, false)
            .map_err(|e| with_context(e, "could not start the terminal event loop"))?;
        let sender = ev_loop.channel();
        let last_activity = Arc::new(Mutex::new(None::<Instant>));
        let last_activity_clone = last_activity.clone();
        dirty_flag.set_write_fn({
            let sender = sender.clone();
            move |bytes| {
                *last_activity_clone.lock().unwrap() = Some(Instant::now());
                let _ = sender.send(Msg::Input(bytes.into()));
            }
        });
        let alive = Arc::new(AtomicBool::new(true));
        dirty_flag.set_on_exit({
            let alive = alive.clone();
            move || {
                alive.store(false, Ordering::Release);
                on_exit();
            }
        });
        ev_loop.spawn();

        let da = DrawingArea::new();
        da.set_hexpand(true);
        da.set_vexpand(true);
        da.set_focusable(true);

        // Shared adjustment between scrollbar and internal scrolling
        let adjustment = gtk4::Adjustment::new(0.0, 0.0, rows as f64, 1.0, 3.0, rows as f64);

        let scrollbar = Scrollbar::new(gtk4::Orientation::Vertical, Some(&adjustment));
        scrollbar.set_valign(gtk4::Align::Fill);

        let container = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        container.set_hexpand(true);
        container.set_vexpand(true);
        container.append(&da);
        container.append(&scrollbar);

        let cols_a = Arc::new(AtomicUsize::new(cols));
        let rows_a = Arc::new(AtomicUsize::new(rows));

        let widget = Self {
            container,
            da,
            term,
            sender,
            child_pid,
            dirty,
            cols: cols_a,
            rows: rows_a,
            adjustment,
            last_activity,
            focused: Arc::new(AtomicBool::new(false)),
            timer_stopped: Arc::new(AtomicBool::new(false)),
            alive,
            claude,
        };
        widget.setup_draw();
        widget.setup_keyboard();
        widget.setup_context_menu();
        widget.setup_selection();
        widget.setup_click_to_focus();
        widget.setup_focus_events();
        widget.setup_scroll();
        widget.setup_redraw_timer();
        widget.setup_resize();
        Ok(widget)
    }

    fn setup_draw(&self) {
        let term_draw = self.term.clone();
        let cols = self.cols.clone();
        let rows = self.rows.clone();
        let focused = self.focused.clone();
        self.da.set_draw_func(move |_da, cr, _w, _h| {
            draw_term(
                &term_draw,
                cr,
                cols.load(Ordering::Relaxed),
                rows.load(Ordering::Relaxed),
                focused.load(Ordering::Acquire),
            );
        });
    }

    fn setup_keyboard(&self) {
        let sender = self.sender.clone();
        let term = self.term.clone();
        let adj = self.adjustment.clone();
        let da = self.da.clone();
        let claude = self.claude.clone();
        let ctrl = EventControllerKey::new();
        ctrl.connect_key_pressed(move |_, kv, _, mods| {
            let ctrl = mods.contains(gdk::ModifierType::CONTROL_MASK);
            let shift = mods.contains(gdk::ModifierType::SHIFT_MASK);

            // Paste
            if kv == gdk::Key::v && ctrl && shift {
                paste_from_clipboard(sender.clone(), term.clone());
                return glib::Propagation::Stop;
            }

            // Copy selection
            if (kv == gdk::Key::c && ctrl && shift) || (kv == gdk::Key::Insert && ctrl) {
                copy_selection(term.clone());
                return glib::Propagation::Stop;
            }

            // Shift+PageUp / Shift+PageDown → scroll terminal history by one page
            if shift {
                let page_lines = {
                    let t = term.lock();
                    t.grid().screen_lines() as i32
                };
                match kv {
                    gdk::Key::Page_Up if page_lines > 0 => {
                        scroll_history(&term, &adj, &da, page_lines);
                        return glib::Propagation::Stop;
                    }
                    gdk::Key::Page_Down if page_lines > 0 => {
                        scroll_history(&term, &adj, &da, -page_lines);
                        return glib::Propagation::Stop;
                    }
                    _ => {}
                }
            }

            // Jump to bottom on any key press if scrolled back
            {
                let t = term.lock();
                if t.grid().display_offset() > 0 {
                    let hist =
                        t.grid()
                            .total_lines()
                            .saturating_sub(t.grid().screen_lines()) as f64;
                    drop(t);
                    term.lock().scroll_display(Scroll::Bottom);
                    adj.set_value(hist);
                    da.queue_draw();
                }
            }

            // Clear selection on any other key press
            {
                let mut t = term.lock();
                if t.selection.is_some() {
                    t.selection = None;
                    da.queue_draw();
                }
            }

            let bytes = {
                let t = term.lock();
                let mode = *t.mode();
                key_to_bytes(kv, mods, mode)
            };
            // Only typed keys count: the terminal's own PtyWrite replies and
            // focus reports don't come through here. Done before sending, so
            // that hooks triggered by this key are stamped later.
            if let Some(claude) = &claude {
                let modified = mods
                    .intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK);
                if let Some(key) = typed_key(kv) {
                    claude.typed(key, modified);
                }
            }
            if !bytes.is_empty() {
                let _ = sender.send(Msg::Input(bytes.into()));
            }
            glib::Propagation::Stop
        });
        self.da.add_controller(ctrl);
    }

    fn setup_context_menu(&self) {
        let sender = self.sender.clone();
        let term = self.term.clone();
        let container = self.container.clone();

        let gesture = GestureClick::new();
        gesture.set_button(3);
        gesture.connect_pressed(move |_, _, x, y| {
            let popover = Popover::new();
            popover.set_has_arrow(false);

            let copy_btn = gtk4::Button::with_label("Copy");
            copy_btn.set_has_frame(false);
            copy_btn.add_css_class("menu");
            {
                let t = term.clone();
                let popover = popover.clone();
                copy_btn.connect_clicked(move |_| {
                    copy_selection(t.clone());
                    popover.popdown();
                });
            }

            let paste_btn = gtk4::Button::with_label("Paste");
            paste_btn.set_has_frame(false);
            paste_btn.add_css_class("menu");
            let s = sender.clone();
            let t = term.clone();
            paste_btn.connect_clicked({
                let popover = popover.clone();
                move |_| {
                    paste_from_clipboard(s.clone(), t.clone());
                    popover.popdown();
                }
            });

            let vbox = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
            vbox.add_css_class("menu");
            vbox.append(&copy_btn);
            vbox.append(&paste_btn);

            popover.set_child(Some(&vbox));
            let rect = gdk::Rectangle::new(x as i32, y as i32, 1, 1);
            popover.set_pointing_to(Some(&rect));
            popover.set_parent(&container);
            let p = popover.clone();
            popover.connect_closed(move |_| { p.unparent(); });
            popover.popup();
        });
        self.container.add_controller(gesture);
    }

    fn setup_selection(&self) {
        let term = self.term.clone();
        let da = self.da.clone();
        let dirty = self.dirty.clone();

        let start_state: Rc<RefCell<Option<(f64, f64, usize)>>> = Rc::new(RefCell::new(None));

        let drag = GestureDrag::new();
        {
            let t = term.clone();
            let d = da.clone();
            let dirty = dirty.clone();
            let start = start_state.clone();
            drag.connect_drag_begin(move |_, start_x, start_y| {
                let mut term = t.lock();
                let doff = term.grid().display_offset();
                let col = (start_x.max(0.0) / CELL_W) as usize;
                let screen_row = (start_y.max(0.0) / CELL_H) as i32;
                let grid_line = Line(screen_row - doff as i32);
                term.selection = Some(Selection::new(
                    SelectionType::Simple,
                    Point::new(grid_line, Column(col)),
                    Side::Left,
                ));
                *start.borrow_mut() = Some((start_x, start_y, doff));
                dirty.store(true, Ordering::Release);
                d.queue_draw();
            });
        }
        {
            let t = term.clone();
            let d = da.clone();
            let dirty = dirty.clone();
            let start = start_state.clone();
            drag.connect_drag_update(move |_, offset_x, offset_y| {
                let (sx, sy, doff) = match *start.borrow() {
                    Some(v) => v,
                    None => return,
                };
                let cur_x = sx + offset_x;
                let cur_y = sy + offset_y;
                let col = (cur_x.max(0.0) / CELL_W) as usize;
                let screen_row = (cur_y.max(0.0) / CELL_H) as i32;
                let grid_line = Line(screen_row - doff as i32);
                let mut term = t.lock();
                if let Some(ref mut sel) = term.selection {
                    sel.update(Point::new(grid_line, Column(col)), Side::Right);
                    dirty.store(true, Ordering::Release);
                    d.queue_draw();
                }
            });
        }
        {
            let t = term.clone();
            let d = da.clone();
            let dirty = dirty.clone();
            drag.connect_drag_end(move |_, _, _| {
                let mut term = t.lock();
                let should_clear = term.selection.as_ref().map_or(false, |s| s.is_empty());
                if should_clear {
                    term.selection = None;
                }
                dirty.store(true, Ordering::Release);
                d.queue_draw();
            });
        }
        self.da.add_controller(drag);
    }

    fn setup_click_to_focus(&self) {
        let da = self.da.clone();
        let gesture = GestureClick::new();
        gesture.connect_pressed(move |_, _, _, _| {
            da.grab_focus();
        });
        self.da.add_controller(gesture);
    }

    fn setup_focus_events(&self) {
        let sender = self.sender.clone();
        let term = self.term.clone();
        let focus_ctrl = EventControllerFocus::new();
        focus_ctrl.connect_enter(move |_| {
            if term.lock().mode().contains(TermMode::FOCUS_IN_OUT) {
                let _ = sender.send(Msg::Input(b"\x1b[I".to_vec().into()));
            }
        });
        let sender = self.sender.clone();
        let term = self.term.clone();
        focus_ctrl.connect_leave(move |_| {
            if term.lock().mode().contains(TermMode::FOCUS_IN_OUT) {
                let _ = sender.send(Msg::Input(b"\x1b[O".to_vec().into()));
            }
        });
        self.da.add_controller(focus_ctrl);
    }

    fn setup_scroll(&self) {
        let term = self.term.clone();
        let adj = self.adjustment.clone();

        // Scroll events carry no coordinates, so remember where the pointer is.
        let pointer = Rc::new(Cell::new((0.0_f64, 0.0_f64)));
        let motion_ctrl = EventControllerMotion::new();
        let track = {
            let pointer = pointer.clone();
            move |_: &EventControllerMotion, x: f64, y: f64| pointer.set((x, y))
        };
        motion_ctrl.connect_enter(track.clone());
        motion_ctrl.connect_motion(track);
        self.da.add_controller(motion_ctrl);

        // Mouse wheel / touchpad scroll
        let scroll_ctrl = EventControllerScroll::new(EventControllerScrollFlags::VERTICAL);
        let t = term.clone();
        let a = adj.clone();
        let da = self.da.clone();
        let sender = self.sender.clone();
        let cols = self.cols.clone();
        let rows = self.rows.clone();
        let child_pid = self.child_pid;
        let remainder = Cell::new(0.0_f64);
        scroll_ctrl.connect_scroll(move |ctrl, _dx, dy| {
            let (steps, rest) = wheel_steps(remainder.get(), dy, ctrl.unit());
            remainder.set(rest);
            let Some(steps) = steps else {
                return glib::Propagation::Stop;
            };
            let (x, y) = pointer.get();
            let pos = grid_pos(
                x,
                y,
                cols.load(Ordering::Relaxed),
                rows.load(Ordering::Relaxed),
            );
            let (mode, display_offset) = {
                let locked = t.lock();
                (*locked.mode(), locked.grid().display_offset())
            };
            match wheel_action(steps, pos, ctrl.current_event_state(), mode, display_offset) {
                WheelAction::ScrollHistory => {
                    scroll_history(&t, &a, &da, steps.history_delta());
                }
                WheelAction::Send(bytes) => {
                    if t.lock().selection.take().is_some() {
                        da.queue_draw();
                    }
                    // Not `claude.typed`: the wheel doesn't answer a prompt.
                    let len = bytes.len();
                    if let Err(e) = sender.send(Msg::Input(bytes.into())) {
                        log::warn!(
                            "could not send {len} bytes of mouse wheel input to \
                             terminal process {child_pid} ({steps:?}, {pos:?}, {mode:?}): {e}"
                        );
                    }
                }
                WheelAction::Swallow => {}
            }
            glib::Propagation::Stop
        });
        self.da.add_controller(scroll_ctrl);

        // Scrollbar drag / click — scroll to absolute position
        let t = term.clone();
        let da_sb = self.da.clone();
        adj.connect_value_changed(move |adj| {
            let gtk_val = adj.value() as usize;
            let (doff, total, screen) = {
                let locked = t.lock();
                let g = locked.grid();
                (g.display_offset(), g.total_lines(), g.screen_lines())
            };
            let hist = total.saturating_sub(screen);
            // doff = history - gtk_value, clamp to valid range
            let target_doff = hist.saturating_sub(gtk_val);
            if target_doff != doff {
                t.lock().selection = None;
                t.lock().scroll_display(Scroll::Bottom);
                t.lock().scroll_display(Scroll::Delta(target_doff as i32));
                da_sb.queue_draw();
            }
        });
    }

    fn setup_redraw_timer(&self) {
        let dirty_flag = self.dirty.clone();
        let da_weak = self.da.downgrade();
        let term = self.term.clone();
        let adj = self.adjustment.clone();
        let rows = self.rows.clone();
        let stopped = self.timer_stopped.clone();
        glib::timeout_add_local(Duration::from_millis(16), move || {
            if stopped.load(Ordering::Acquire) {
                return glib::ControlFlow::Break;
            }
            // Read terminal state under lock, then drop before touching GTK
            // (which can fire value-changed → lock the same term = deadlock)
            let (doff, history) = {
                let t = term.lock();
                let total = t.grid().total_lines();
                let screen = t.grid().screen_lines();
                let h = total.saturating_sub(screen) as f64;
                (t.grid().display_offset(), h)
            };
            let rows_f = rows.load(Ordering::Relaxed) as f64;
            // GTK adjustment: value=0 at top, value=upper-page_size at bottom.
            // display_offset=0 (bottom) ↔ gtk_value = history
            // display_offset=history (top) ↔ gtk_value = 0
            let gtk_value = (history - doff as f64).max(0.0);
            let cur_upper = adj.upper();
            let cur_page = adj.page_size();
            let target_upper = history + rows_f;
            if (cur_upper - target_upper).abs() > 0.5 || (cur_page - rows_f).abs() > 0.5 {
                adj.configure(gtk_value, 0.0, target_upper, 1.0, 3.0, rows_f);
            } else {
                adj.set_value(gtk_value);
            }

            if dirty_flag.swap(false, Ordering::AcqRel) {
                if let Some(da) = da_weak.upgrade() {
                    da.queue_draw();
                }
            }
            glib::ControlFlow::Continue
        });
    }

    fn setup_resize(&self) {
        let term = self.term.clone();
        let sender = self.sender.clone();
        let cols = self.cols.clone();
        let rows = self.rows.clone();
        self.da.connect_resize(move |_da, w, h| {
            let new_cols = ((w as f64 / CELL_W) as usize).max(2);
            let new_rows = ((h as f64 / CELL_H) as usize).max(2);
            let old_cols = cols.swap(new_cols, Ordering::Relaxed);
            let old_rows = rows.swap(new_rows, Ordering::Relaxed);
            if new_cols != old_cols || new_rows != old_rows {
                term.lock().resize(TermSize {
                    cols: new_cols,
                    rows: new_rows,
                });
                let _ = sender.send(Msg::Resize(WindowSize {
                    num_cols: new_cols as u16,
                    num_lines: new_rows as u16,
                    cell_width: CELL_W as u16,
                    cell_height: CELL_H as u16,
                }));
            }
        });
    }

    pub fn focus(&self) {
        self.da.grab_focus();
    }

    pub fn handle(&self) -> TerminalHandle {
        TerminalHandle {
            da: self.da.downgrade(),
            last_activity: self.last_activity.clone(),
            focused: self.focused.clone(),
            alive: self.alive.clone(),
            child_pid: self.child_pid,
            claude: self.claude.clone(),
        }
    }

    pub fn shutdown(&self) {
        self.timer_stopped.store(true, Ordering::Release);
        self.alive.store(false, Ordering::Release);
        let _ = self.sender.send(Msg::Shutdown);
    }

    /// Returns `true` while the child process is (presumably) still running.
    /// Once the child exits or [`shutdown`] is called this returns `false`.
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    /// Process ID for the root child process attached to this PTY.
    pub fn child_pid(&self) -> u32 {
        self.child_pid
    }

    /// Returns a shared reference to the timestamp of the last PTY output.
    pub fn last_activity(&self) -> Arc<Mutex<Option<Instant>>> {
        self.last_activity.clone()
    }

    /// Mark this terminal as focused or unfocused, causing a visual dim when unfocused.
    pub fn set_focused(&self, focused: bool) {
        self.focused.store(focused, Ordering::Release);
        self.da.queue_draw();
    }

    /// Returns whether this terminal currently has focus.
    #[allow(dead_code)]
    pub fn is_focused(&self) -> bool {
        self.focused.load(Ordering::Acquire)
    }

    /// Connect a callback for when this terminal gains focus.
    pub fn connect_focus_in<F: Fn() + 'static>(&self, f: F) {
        let focus_ctrl = EventControllerFocus::new();
        focus_ctrl.connect_enter(move |_| {
            f();
        });
        self.da.add_controller(focus_ctrl);
    }

    pub fn connect_key_pressed_capture<F: Fn(gdk::Key, gdk::ModifierType) -> bool + 'static>(
        &self,
        f: F,
    ) {
        let ctrl = EventControllerKey::new();
        ctrl.set_propagation_phase(gtk4::PropagationPhase::Capture);
        ctrl.connect_key_pressed(move |_, kv, _, mods| {
            if f(kv, mods) {
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        self.da.add_controller(ctrl);
    }
}

fn draw_term(
    term: &Arc<FairMutex<Term<DirtyFlag>>>,
    cr: &gtk4::cairo::Context,
    cols: usize,
    rows: usize,
    focused: bool,
) {
    let term = term.lock();
    let content = term.renderable_content();
    let colors = content.colors;
    let cursor_pt = content.cursor.point;
    let display_offset = content.display_offset;
    let selection = content.selection;
    let cursor_shape = content.cursor.shape;

    cr.set_source_rgb(0.08, 0.08, 0.08);
    cr.paint().ok();

    let pctx = pangocairo::functions::create_context(cr);
    let layout = pango::Layout::new(&pctx);
    let base_font = pango::FontDescription::from_string(&format!("Monospace {FONT_PT}"));
    layout.set_font_description(Some(&base_font));

    // Collect cells so we can do two-pass rendering (backgrounds first,
    // then text) — this prevents descenders from being painted over by
    // the next row's background fill.
    let cells: Vec<_> = content.display_iter.collect();

    // First pass: backgrounds
    for ic in &cells {
        let col = ic.point.column.0;
        let row = ic.point.line.0;
        let screen_row = row + display_offset as i32;
        if screen_row < 0 || screen_row >= rows as i32 {
            continue;
        }
        if col >= cols {
            continue;
        }

        let x = col as f64 * CELL_W;
        let y = screen_row as f64 * CELL_H;
        let cell = &ic.cell;
        let on_cursor = ic.point == cursor_pt && display_offset == 0;

        let is_selected = !on_cursor
            && selection
                .as_ref()
                .map_or(false, |sel| sel.contains_cell(&ic, ic.point, cursor_shape));

        let (br, bg, bb) = if on_cursor {
            (0.85, 0.85, 0.85)
        } else if is_selected {
            SEL_BG
        } else {
            resolve(cell.bg, false, colors)
        };
        cr.set_source_rgb(br, bg, bb);
        cr.rectangle(x, y, CELL_W, CELL_H);
        cr.fill().ok();
    }

    // Second pass: foreground text, drawn on top of all backgrounds
    for ic in &cells {
        let col = ic.point.column.0;
        let row = ic.point.line.0;
        let screen_row = row + display_offset as i32;
        if screen_row < 0 || screen_row >= rows as i32 {
            continue;
        }
        if col >= cols {
            continue;
        }

        let x = col as f64 * CELL_W;
        let y = screen_row as f64 * CELL_H;
        let cell = &ic.cell;
        let on_cursor = ic.point == cursor_pt && display_offset == 0;

        let is_selected = !on_cursor
            && selection
                .as_ref()
                .map_or(false, |sel| sel.contains_cell(&ic, ic.point, cursor_shape));

        let ch = cell.c;
        if ch == ' ' || ch == '\0' {
            continue;
        }

        let (fr, fg, fb) = if on_cursor {
            (0.08, 0.08, 0.08)
        } else if is_selected {
            SEL_FG
        } else {
            resolve(cell.fg, true, colors)
        };

        let flags = cell.flags;
        let bold = flags.contains(alacritty_terminal::term::cell::Flags::BOLD);
        let italic = flags.contains(alacritty_terminal::term::cell::Flags::ITALIC);

        let mut f = base_font.clone();
        if bold {
            f.set_weight(pango::Weight::Bold);
        }
        if italic {
            f.set_style(pango::Style::Italic);
        }
        layout.set_font_description(Some(&f));
        layout.set_text(&ch.to_string());

        cr.set_source_rgb(fr, fg, fb);
        cr.move_to(x, y);
        pangocairo::functions::show_layout(cr, &layout);

        if bold || italic {
            layout.set_font_description(Some(&base_font));
        }
    }

    // Dim unfocused terminals with a semi-transparent overlay
    if !focused {
        let w = cols as f64 * CELL_W;
        let h = rows as f64 * CELL_H;
        cr.set_source_rgba(0.0, 0.0, 0.0, 0.35);
        cr.rectangle(0.0, 0.0, w, h);
        cr.fill().ok();
    }
}

fn resolve(
    color: Color,
    is_fg: bool,
    colors: &alacritty_terminal::term::color::Colors,
) -> (f64, f64, f64) {
    match color {
        Color::Named(nc) => {
            if let Some(rgb) = colors[nc] {
                return rgb_f(rgb);
            }
            named_fb(nc, is_fg)
        }
        Color::Spec(rgb) => rgb_f(rgb),
        Color::Indexed(idx) => {
            if let Some(rgb) = colors[idx as usize] {
                return rgb_f(rgb);
            }
            idx_fb(idx)
        }
    }
}

fn rgb_f(rgb: alacritty_terminal::vte::ansi::Rgb) -> (f64, f64, f64) {
    (
        rgb.r as f64 / 255.0,
        rgb.g as f64 / 255.0,
        rgb.b as f64 / 255.0,
    )
}

fn named_fb(nc: NamedColor, is_fg: bool) -> (f64, f64, f64) {
    match nc {
        NamedColor::Black => (0.07, 0.07, 0.07),
        NamedColor::Red => (0.80, 0.12, 0.12),
        NamedColor::Green => (0.16, 0.70, 0.16),
        NamedColor::Yellow => (0.85, 0.76, 0.0),
        NamedColor::Blue => (0.22, 0.44, 0.80),
        NamedColor::Magenta => (0.76, 0.18, 0.76),
        NamedColor::Cyan => (0.08, 0.68, 0.74),
        NamedColor::White => (0.75, 0.75, 0.75),
        NamedColor::BrightBlack => (0.40, 0.40, 0.40),
        NamedColor::BrightRed => (1.0, 0.33, 0.33),
        NamedColor::BrightGreen => (0.33, 0.94, 0.33),
        NamedColor::BrightYellow => (1.0, 1.0, 0.33),
        NamedColor::BrightBlue => (0.45, 0.62, 1.0),
        NamedColor::BrightMagenta => (1.0, 0.45, 1.0),
        NamedColor::BrightCyan => (0.33, 0.90, 1.0),
        NamedColor::BrightWhite => (1.0, 1.0, 1.0),
        NamedColor::Foreground | NamedColor::BrightForeground | NamedColor::DimForeground => {
            if is_fg {
                (0.90, 0.90, 0.90)
            } else {
                (0.07, 0.07, 0.07)
            }
        }
        NamedColor::Background => {
            if is_fg {
                (0.90, 0.90, 0.90)
            } else {
                (0.07, 0.07, 0.07)
            }
        }
        NamedColor::Cursor => (0.90, 0.90, 0.90),
        _ => {
            if is_fg {
                (0.90, 0.90, 0.90)
            } else {
                (0.07, 0.07, 0.07)
            }
        }
    }
}

fn idx_fb(idx: u8) -> (f64, f64, f64) {
    if idx < 16 {
        named_fb(
            [
                NamedColor::Black,
                NamedColor::Red,
                NamedColor::Green,
                NamedColor::Yellow,
                NamedColor::Blue,
                NamedColor::Magenta,
                NamedColor::Cyan,
                NamedColor::White,
                NamedColor::BrightBlack,
                NamedColor::BrightRed,
                NamedColor::BrightGreen,
                NamedColor::BrightYellow,
                NamedColor::BrightBlue,
                NamedColor::BrightMagenta,
                NamedColor::BrightCyan,
                NamedColor::BrightWhite,
            ][idx as usize],
            false,
        )
    } else if idx < 232 {
        let i = idx - 16;
        let b = i % 6;
        let g = (i / 6) % 6;
        let r = i / 36;
        let v = |x: u8| {
            if x == 0 {
                0.0
            } else {
                (55.0 + x as f64 * 40.0) / 255.0
            }
        };
        (v(r), v(g), v(b))
    } else {
        let x = (idx - 232) as f64 / 23.0 * 0.88 + 0.03;
        (x, x, x)
    }
}

/// What a key press means to a Claude session, if anything. Special keys are
/// matched by name because `to_unicode` has no character for some of them.
fn typed_key(kv: gdk::Key) -> Option<TypedKey> {
    match kv {
        gdk::Key::Return | gdk::Key::KP_Enter | gdk::Key::ISO_Enter => Some(TypedKey::Enter),
        gdk::Key::Escape => Some(TypedKey::Escape),
        gdk::Key::KP_0
        | gdk::Key::KP_1
        | gdk::Key::KP_2
        | gdk::Key::KP_3
        | gdk::Key::KP_4
        | gdk::Key::KP_5
        | gdk::Key::KP_6
        | gdk::Key::KP_7
        | gdk::Key::KP_8
        | gdk::Key::KP_9 => Some(TypedKey::Choice),
        _ => kv
            .to_unicode()
            .filter(|c| matches!(c, '0'..='9' | 'y' | 'Y' | 'n' | 'N'))
            .map(|_| TypedKey::Choice),
    }
}

pub fn key_to_bytes(kv: gdk::Key, mods: gdk::ModifierType, mode: TermMode) -> Vec<u8> {
    let ctrl = mods.contains(gdk::ModifierType::CONTROL_MASK);
    let shift = mods.contains(gdk::ModifierType::SHIFT_MASK);

    if ctrl {
        if let Some(c) = kv.to_unicode() {
            let b = c as u8;
            if b.is_ascii_alphabetic() {
                return vec![b & 0x1f];
            }
        }
        match kv {
            gdk::Key::bracketleft => return vec![0x1b],
            gdk::Key::backslash => return vec![0x1c],
            gdk::Key::bracketright => return vec![0x1d],
            gdk::Key::grave => return vec![0x00],
            _ => {}
        }
    }

    match kv {
        gdk::Key::Return | gdk::Key::KP_Enter | gdk::Key::ISO_Enter => vec![b'\r'],
        gdk::Key::BackSpace => vec![0x7f],
        gdk::Key::Tab => {
            if shift {
                b"\x1b[Z".to_vec()
            } else {
                vec![b'\t']
            }
        }
        gdk::Key::Escape => vec![0x1b],
        gdk::Key::Up => {
            if mode.contains(TermMode::APP_CURSOR) {
                b"\x1bOA".to_vec()
            } else {
                b"\x1b[A".to_vec()
            }
        }
        gdk::Key::Down => {
            if mode.contains(TermMode::APP_CURSOR) {
                b"\x1bOB".to_vec()
            } else {
                b"\x1b[B".to_vec()
            }
        }
        gdk::Key::Right => {
            if mode.contains(TermMode::APP_CURSOR) {
                b"\x1bOC".to_vec()
            } else {
                b"\x1b[C".to_vec()
            }
        }
        gdk::Key::Left => {
            if mode.contains(TermMode::APP_CURSOR) {
                b"\x1bOD".to_vec()
            } else {
                b"\x1b[D".to_vec()
            }
        }
        gdk::Key::Home => b"\x1b[H".to_vec(),
        gdk::Key::End => b"\x1b[F".to_vec(),
        gdk::Key::Page_Up => b"\x1b[5~".to_vec(),
        gdk::Key::Page_Down => b"\x1b[6~".to_vec(),
        gdk::Key::Insert => b"\x1b[2~".to_vec(),
        gdk::Key::Delete => b"\x1b[3~".to_vec(),
        gdk::Key::F1 => b"\x1bOP".to_vec(),
        gdk::Key::F2 => b"\x1bOQ".to_vec(),
        gdk::Key::F3 => b"\x1bOR".to_vec(),
        gdk::Key::F4 => b"\x1bOS".to_vec(),
        gdk::Key::F5 => b"\x1b[15~".to_vec(),
        gdk::Key::F6 => b"\x1b[17~".to_vec(),
        gdk::Key::F7 => b"\x1b[18~".to_vec(),
        gdk::Key::F8 => b"\x1b[19~".to_vec(),
        gdk::Key::F9 => b"\x1b[20~".to_vec(),
        gdk::Key::F10 => b"\x1b[21~".to_vec(),
        gdk::Key::F11 => b"\x1b[23~".to_vec(),
        gdk::Key::F12 => b"\x1b[24~".to_vec(),
        _ => kv
            .to_unicode()
            .map(|c| {
                let mut buf = [0u8; 4];
                c.encode_utf8(&mut buf).as_bytes().to_vec()
            })
            .unwrap_or_default(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WheelDirection {
    Up,
    Down,
}

/// At least one whole step of the mouse wheel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WheelSteps {
    direction: WheelDirection,
    count: NonZeroU32,
}

impl WheelSteps {
    /// Lines to scroll the history by; positive goes back in time.
    fn history_delta(self) -> i32 {
        let lines = i32::try_from(self.count.get()).unwrap_or(i32::MAX);
        match self.direction {
            WheelDirection::Up => lines,
            WheelDirection::Down => -lines,
        }
    }
}

/// A 0-based cell of the visible screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GridPos {
    col: usize,
    row: usize,
}

/// The cell under a point of the drawing area, kept within a `cols` x `rows` screen.
fn grid_pos(x: f64, y: f64, cols: usize, rows: usize) -> GridPos {
    GridPos {
        col: ((x.max(0.0) / CELL_W) as usize).min(cols.saturating_sub(1)),
        row: ((y.max(0.0) / CELL_H) as usize).min(rows.saturating_sub(1)),
    }
}

/// Adds a scroll movement (positive `dy` is down) to the fraction of a step left
/// over from earlier ones, returning the whole steps and the new left-over.
/// Changing direction discards the left-over.
fn wheel_steps(remainder: f64, dy: f64, unit: gdk::ScrollUnit) -> (Option<WheelSteps>, f64) {
    let moved = if unit == gdk::ScrollUnit::Surface {
        dy / CELL_H
    } else {
        dy
    };
    let carried = if remainder * moved < 0.0 { 0.0 } else { remainder };
    let total = carried + moved;
    // Fractions of a notch such as 1/6 can add up to just under a whole step.
    let nearest = total.round();
    let whole = if (total - nearest).abs() < 1e-6 {
        nearest
    } else {
        total.trunc()
    };
    let direction = if whole < 0.0 {
        WheelDirection::Up
    } else {
        WheelDirection::Down
    };
    let steps = NonZeroU32::new(whole.abs() as u32).map(|count| WheelSteps { direction, count });
    (steps, total - whole)
}

#[derive(Debug, PartialEq, Eq)]
enum WheelAction {
    /// Scroll the terminal's own history.
    ScrollHistory,
    /// Give the program these bytes.
    Send(Vec<u8>),
    /// Do nothing: the program wants the wheel, but the position can't be reported.
    Swallow,
}

fn wheel_action(
    steps: WheelSteps,
    pos: GridPos,
    mods: gdk::ModifierType,
    mode: TermMode,
    display_offset: usize,
) -> WheelAction {
    // Shift is the conventional way to bypass the program. While scrolled back,
    // the program's screen isn't what the pointer is over, and the wheel has to
    // be able to return to it.
    if mods.contains(gdk::ModifierType::SHIFT_MASK) || display_offset > 0 {
        return WheelAction::ScrollHistory;
    }
    let repeat = |bytes: Vec<u8>| WheelAction::Send(bytes.repeat(steps.count.get() as usize));

    if mode.intersects(TermMode::MOUSE_MODE) {
        wheel_report(steps.direction, pos, mods, mode).map_or(WheelAction::Swallow, repeat)
    } else if mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) {
        let key = match steps.direction {
            WheelDirection::Up => gdk::Key::Up,
            WheelDirection::Down => gdk::Key::Down,
        };
        repeat(key_to_bytes(key, gdk::ModifierType::empty(), mode))
    } else {
        WheelAction::ScrollHistory
    }
}

/// The mouse report for one wheel step, or `None` if the position is too far
/// out for the encoding the program asked for.
fn wheel_report(
    direction: WheelDirection,
    pos: GridPos,
    mods: gdk::ModifierType,
    mode: TermMode,
) -> Option<Vec<u8>> {
    let base: u8 = match direction {
        WheelDirection::Up => 64,
        WheelDirection::Down => 65,
    };
    let alt = if mods.contains(gdk::ModifierType::ALT_MASK) { 8 } else { 0 };
    let ctrl = if mods.contains(gdk::ModifierType::CONTROL_MASK) { 16 } else { 0 };
    let button = base + alt + ctrl;
    let (col, row) = (pos.col + 1, pos.row + 1);

    if mode.contains(TermMode::SGR_MOUSE) {
        return Some(format!("\x1b[<{button};{col};{row}M").into_bytes());
    }

    // Legacy reports offset every value by 32.
    let encode = |coordinate: usize| -> Option<Vec<u8>> {
        let value = u32::try_from(coordinate).ok()?.checked_add(32)?;
        if mode.contains(TermMode::UTF8_MOUSE) {
            // Limited to what fits in two bytes of UTF-8.
            let c = char::from_u32(value).filter(|c| c.len_utf8() <= 2)?;
            Some(c.to_string().into_bytes())
        } else {
            u8::try_from(value).ok().map(|byte| vec![byte])
        }
    };
    Some([vec![0x1b, b'[', b'M', 32 + button], encode(col)?, encode(row)?].concat())
}

/// Scrolls the terminal's own history by `delta` lines (positive goes back in
/// time), clearing the selection and moving the scrollbar to match.
fn scroll_history(
    term: &FairMutex<Term<DirtyFlag>>,
    adj: &gtk4::Adjustment,
    da: &DrawingArea,
    delta: i32,
) {
    // Unlock before touching the adjustment: its value-changed handler locks too.
    let (doff, history) = {
        let mut t = term.lock();
        t.selection = None;
        t.scroll_display(Scroll::Delta(delta));
        let g = t.grid();
        (
            g.display_offset(),
            g.total_lines().saturating_sub(g.screen_lines()) as f64,
        )
    };
    // gtk_value = history - display_offset, so
    //   at bottom (doff=0): gtk = history
    //   at top   (doff=hist): gtk = 0
    adj.set_value((history - doff as f64).max(0.0));
    da.queue_draw();
}

fn copy_selection(term: Arc<FairMutex<Term<DirtyFlag>>>) {
    let text = term.lock().selection_to_string();
    if let Some(text) = text {
        if let Some(display) = gdk::Display::default() {
            display.clipboard().set_text(&text);
        }
    }
}

fn paste_from_clipboard(sender: EventLoopSender, term: Arc<FairMutex<Term<DirtyFlag>>>) {
    let display = match gdk::Display::default() {
        Some(d) => d,
        None => return,
    };
    let clipboard = display.clipboard();
    clipboard.read_text_async(None::<&gtk4::gio::Cancellable>, move |result| {
        let text = match result {
            Ok(Some(t)) => t,
            _ => return,
        };
        let use_bracketed = {
            let t = term.lock();
            t.mode().contains(TermMode::BRACKETED_PASTE)
        };
        let mut data = Vec::new();
        if use_bracketed {
            data.extend_from_slice(b"\x1b[200~");
        }
        let text = text.replace("\r\n", "\n").replace("\n", "\r");
        data.extend_from_slice(text.as_bytes());
        if use_bracketed {
            data.extend_from_slice(b"\x1b[201~");
        }
        let _ = sender.send(Msg::Input(data.into()));
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    #[test]
    fn keys_that_matter_to_claude_are_recognised() {
        let cases = [
            (gdk::Key::Return, Some(TypedKey::Enter)),
            (gdk::Key::KP_Enter, Some(TypedKey::Enter)),
            (gdk::Key::ISO_Enter, Some(TypedKey::Enter)),
            (gdk::Key::Escape, Some(TypedKey::Escape)),
            (gdk::Key::_1, Some(TypedKey::Choice)),
            (gdk::Key::KP_1, Some(TypedKey::Choice)),
            (gdk::Key::y, Some(TypedKey::Choice)),
            (gdk::Key::N, Some(TypedKey::Choice)),
            (gdk::Key::a, None),
            (gdk::Key::Tab, None),
            (gdk::Key::Up, None),
            (gdk::Key::space, None),
        ];
        for (key, expected) in cases {
            assert_eq!(typed_key(key), expected, "{key:?}");
        }
    }

    #[test]
    fn pty_write_forwards_to_write_fn() {
        let flag = DirtyFlag::new();
        let written = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        flag.set_write_fn({
            let w = Arc::clone(&written);
            move |bytes| {
                w.lock().unwrap().push(bytes);
            }
        });

        flag.send_event(Event::PtyWrite("hello".to_string()));
        let guard = written.lock().unwrap();
        assert_eq!(guard.len(), 1);
        assert_eq!(guard[0], b"hello");
    }

    #[test]
    fn child_exit_does_not_forward() {
        let flag = DirtyFlag::new();
        // If write_fn is called, the test fails
        flag.set_write_fn(|_| panic!("write_fn must not be called for ChildExit"));
        flag.send_event(Event::ChildExit(std::process::ExitStatus::from_raw(0)));
    }

    #[test]
    fn any_event_sets_dirty_flag() {
        let flag = DirtyFlag::new();
        flag.dirty.store(false, Ordering::Release);
        flag.send_event(Event::PtyWrite("test".to_string()));
        assert!(flag.dirty.load(Ordering::Acquire));
    }

    fn steps(direction: WheelDirection, count: u32) -> WheelSteps {
        WheelSteps {
            direction,
            count: NonZeroU32::new(count).unwrap(),
        }
    }

    fn send(bytes: &[u8]) -> WheelAction {
        WheelAction::Send(bytes.to_vec())
    }

    #[test]
    fn wheel_goes_to_the_program_or_the_history() {
        use gdk::ModifierType as Mods;
        use WheelDirection::{Down, Up};

        let none = Mods::empty();
        let click = TermMode::MOUSE_REPORT_CLICK;
        let sgr = click | TermMode::SGR_MOUSE;
        let utf8 = click | TermMode::UTF8_MOUSE;
        let alt_screen = TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL;
        let at = |col, row| GridPos { col, row };

        let cases = [
            (Up, 1, at(0, 0), none, sgr, send(b"\x1b[<64;1;1M")),
            (Down, 1, at(4, 9), none, sgr, send(b"\x1b[<65;5;10M")),
            (Up, 3, at(1, 2), none, sgr, send(b"\x1b[<64;2;3M\x1b[<64;2;3M\x1b[<64;2;3M")),
            (Up, 1, at(0, 0), Mods::ALT_MASK, sgr, send(b"\x1b[<72;1;1M")),
            (Up, 1, at(0, 0), Mods::CONTROL_MASK, sgr, send(b"\x1b[<80;1;1M")),
            (Down, 1, at(0, 0), Mods::ALT_MASK | Mods::CONTROL_MASK, sgr, send(b"\x1b[<89;1;1M")),
            (Up, 1, at(299, 0), none, sgr, send(b"\x1b[<64;300;1M")),
            // Each tracking flag turns reporting on, even on the alternate screen.
            (Up, 1, at(0, 0), none, click, send(b"\x1b[M`!!")),
            (Up, 1, at(0, 0), none, TermMode::MOUSE_DRAG, send(b"\x1b[M`!!")),
            (Up, 1, at(0, 0), none, TermMode::MOUSE_MOTION, send(b"\x1b[M`!!")),
            (Up, 1, at(0, 0), none, click | alt_screen, send(b"\x1b[M`!!")),
            (Down, 2, at(1, 2), none, click, send(b"\x1b[Ma\"#\x1b[Ma\"#")),
            (Up, 1, at(222, 222), none, click, send(b"\x1b[M`\xff\xff")),
            (Up, 1, at(223, 0), none, click, WheelAction::Swallow),
            (Up, 2, at(0, 223), none, click, WheelAction::Swallow),
            (Up, 1, at(94, 95), none, utf8, send(b"\x1b[M`\x7f\xc2\x80")),
            (Up, 1, at(2014, 0), none, utf8, send(b"\x1b[M`\xdf\xbf!")),
            (Up, 1, at(2015, 0), none, utf8, WheelAction::Swallow),
            (Up, 1, at(0, 2015), none, utf8, WheelAction::Swallow),
            (Up, 1, at(0, 0), none, alt_screen, send(b"\x1b[A")),
            (Down, 2, at(0, 0), none, alt_screen, send(b"\x1b[B\x1b[B")),
            (Up, 1, at(0, 0), none, alt_screen | TermMode::APP_CURSOR, send(b"\x1bOA")),
            (Down, 1, at(0, 0), none, alt_screen | TermMode::APP_CURSOR, send(b"\x1bOB")),
            (Up, 1, at(0, 0), Mods::CONTROL_MASK, alt_screen, send(b"\x1b[A")),
            (Up, 1, at(0, 0), Mods::SHIFT_MASK, sgr, WheelAction::ScrollHistory),
            (Up, 1, at(0, 0), Mods::SHIFT_MASK, alt_screen, WheelAction::ScrollHistory),
            (Up, 1, at(0, 0), none, TermMode::default(), WheelAction::ScrollHistory),
            (Up, 1, at(0, 0), none, TermMode::ALT_SCREEN, WheelAction::ScrollHistory),
            (Up, 1, at(0, 0), none, TermMode::SGR_MOUSE, WheelAction::ScrollHistory),
        ];
        for (direction, count, pos, mods, mode, expected) in cases {
            assert_eq!(
                wheel_action(steps(direction, count), pos, mods, mode, 0),
                expected,
                "{direction:?} x{count} at {pos:?}, {mods:?}, {mode:?}"
            );
        }
    }

    #[test]
    fn wheel_moves_the_history_while_scrolled_back() {
        let mode = TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE;
        for direction in [WheelDirection::Up, WheelDirection::Down] {
            assert_eq!(
                wheel_action(
                    steps(direction, 1),
                    GridPos { col: 0, row: 0 },
                    gdk::ModifierType::empty(),
                    mode,
                    1,
                ),
                WheelAction::ScrollHistory,
                "{direction:?}"
            );
        }
    }

    #[test]
    fn a_notch_split_into_equal_parts_is_one_step() {
        for parts in 1..=120_u32 {
            for (sign, direction) in [(1.0, WheelDirection::Down), (-1.0, WheelDirection::Up)] {
                let dy = sign / f64::from(parts);
                // Several notches, so that rounding errors get a chance to build up.
                let (total, _) = (0..parts * 10).fold((0, 0.0), |(total, remainder), i| {
                    let (moved, rest) = wheel_steps(remainder, dy, gdk::ScrollUnit::Wheel);
                    let expected = ((i + 1) % parts == 0).then(|| steps(direction, 1));
                    assert_eq!(moved, expected, "event {i} of 1/{parts}, {direction:?}");
                    (total + moved.map_or(0, |s| s.count.get()), rest)
                });
                assert_eq!(total, 10, "1/{parts}, {direction:?}");
            }
        }
    }

    #[test]
    fn fractions_of_a_wheel_step_add_up() {
        use gdk::ScrollUnit::{Surface, Wheel};
        use WheelDirection::{Down, Up};

        // Each case is a series of movements and the steps each one produces.
        let cases: [(gdk::ScrollUnit, &[(f64, Option<WheelSteps>)]); 5] = [
            (Wheel, &[(1.0, Some(steps(Down, 1))), (-2.0, Some(steps(Up, 2)))]),
            (
                Wheel,
                &[
                    (0.25, None),
                    (0.25, None),
                    (0.25, None),
                    (0.25, Some(steps(Down, 1))),
                    (0.25, None),
                ],
            ),
            (Wheel, &[(-1.5, Some(steps(Up, 1))), (0.0, None), (-0.5, Some(steps(Up, 1)))]),
            // Reversing drops what was left over.
            (Wheel, &[(0.75, None), (-0.5, None), (-0.5, Some(steps(Up, 1)))]),
            (
                Surface,
                &[(CELL_H / 2.0, None), (CELL_H / 2.0, Some(steps(Down, 1)))],
            ),
        ];
        for (unit, movements) in cases {
            movements.iter().fold(0.0, |remainder, &(dy, expected)| {
                let (actual, rest) = wheel_steps(remainder, dy, unit);
                assert_eq!(actual, expected, "{dy} in {movements:?}");
                rest
            });
        }
    }

    #[test]
    fn pty_write_without_write_fn_does_not_panic() {
        let flag = DirtyFlag::new();
        // No write_fn set — should be a no-op, not a panic
        flag.send_event(Event::PtyWrite("test".to_string()));
    }
}
