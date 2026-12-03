//! Font zoom from inside the app, remembered between runs.
//!
//! A terminal program cannot change its own font size: there is no escape
//! sequence for it. What some terminals do offer is a side door, and this
//! module knows two of them:
//!
//! - **GNOME Terminal** exports each window's menu actions on D-Bus, among
//!   them `zoom-in` / `zoom-out`.
//! - **Alacritty** takes a font size over its IPC socket (`alacritty msg`).
//!
//! Both need to know *which window* is ours, and the environment cannot be
//! trusted for that: `ALACRITTY_WINDOW_ID` and friends are inherited by
//! whatever is started from that shell, another terminal included. So the
//! window is identified on X11 itself: the app briefly gives its terminal a
//! title no other window has, and the active window must be showing exactly
//! that. Anywhere the chain does not hold (Wayland, tmux, an unknown
//! terminal, a window that is not in front) zoom reports itself unavailable
//! rather than guess, because a wrong guess resizes somebody else's window.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

/// Window title shown while the app runs.
pub const WINDOW_TITLE: &str = "blueRat";

/// Save the terminal's title and set ours / put the saved one back (xterm
/// title stack, which VTE and Alacritty both implement).
pub fn title_on() -> String {
    format!("\x1b[22;0t{}", title_seq(WINDOW_TITLE))
}
pub const TITLE_OFF: &str = "\x1b[23;0t";

fn title_seq(title: &str) -> String {
    format!("\x1b]2;{title}\x07")
}

/// A title only this process uses, shown for the moment it takes to find
/// its own window. The plain title would also match a second instance of
/// the app that happens to be in front.
fn handshake_title() -> String {
    format!("{WINDOW_TITLE} #{}", std::process::id())
}

fn emit(seq: &str) {
    let mut out = std::io::stdout();
    let _ = out.write_all(seq.as_bytes());
    let _ = out.flush();
}

/// Every helper here runs on the UI thread, so none may hang it.
const HELPER_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a key press waits for the window to show the handshake title.
const KEY_WAIT: Duration = Duration::from_millis(500);
/// The same, per attempt, while applying the remembered level at start-up —
/// short, because it is retried and the UI is already on screen.
const STARTUP_WAIT: Duration = Duration::from_millis(60);
/// How long a zoom step may take to show up in the terminal's size.
const RESIZE_WAIT: Duration = Duration::from_millis(700);

/// GNOME Terminal zoom steps on either side of the window's starting size.
/// Each is ×1.2. The range sits inside what the terminal itself allows for a
/// window that starts unzoomed (checked: −5 … +7 all take effect).
const GNOME_MIN: i32 = -4;
const GNOME_MAX: i32 = 6;

/// Alacritty font sizes, in points.
const ALACRITTY_MIN: f32 = 5.0;
const ALACRITTY_MAX: f32 = 40.0;
/// Sizes tried, in turn, to work out what the window's own size is; see
/// `Zoom::alacritty_base`. Two, because a window already at the first one
/// would show no change and so nothing to measure by.
const ALACRITTY_PROBES: [f32; 2] = [12.0, 16.0];

const UNAVAILABLE: &str = "Zoom isn't available in this terminal — use its own zoom keys";
const LIMIT: &str = "Zoom limit reached";

/// What a key press asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZoomRequest {
    In,
    Out,
    Reset,
}

/// The terminal window this app runs in, and how to zoom it.
#[derive(Debug, Clone, PartialEq)]
enum Backend {
    /// D-Bus object path of the window, e.g. `/org/gnome/Terminal/window/3`.
    Gnome { path: String },
    /// X window id, which is also Alacritty's own id for the window.
    Alacritty { window: String },
}

/// Why no backend could be chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NoBackend {
    /// The active window is not this app's (yet): worth asking again.
    NotOurs,
    /// It is ours, in a terminal with no side door — or there is no X to
    /// ask at all. Asking again won't help.
    Unsupported,
}

/// The properties of an X window that decide all this.
#[derive(Debug, Default, PartialEq)]
struct WindowInfo {
    title: Option<String>,
    gtk_app: Option<String>,
    gtk_path: Option<String>,
    class: Vec<String>,
}

/// Zoom levels as remembered between runs, one per terminal: a GNOME step
/// and an Alacritty point size are not the same kind of number.
#[derive(Debug, Clone, Default, PartialEq)]
struct Saved {
    /// Steps from the window's own size; 0 = untouched.
    gnome: i32,
    /// Absolute font size; None = the terminal's own.
    alacritty: Option<f32>,
}

/// What this run has done to its window and so owes it back. Kept outside
/// `Zoom` so a panic hook, which has no access to it, can still undo.
struct Undo {
    /// Window object path and the steps applied to it.
    gnome: Option<(String, i32)>,
    /// Window whose font size was overridden.
    alacritty: Option<String>,
}

static UNDO: Mutex<Undo> = Mutex::new(Undo {
    gnome: None,
    alacritty: None,
});

/// Put the window back as it was found, without a `Zoom` at hand. For the
/// panic hook: a window left zoomed would be zoomed *again* by the next run,
/// since the remembered level is relative to how the window is found.
pub fn undo_all() {
    let (gnome, alacritty) = {
        let mut undo = UNDO.lock().unwrap_or_else(|e| e.into_inner());
        (undo.gnome.take(), undo.alacritty.take())
    };
    if let Some((path, applied)) = gnome {
        let action = if applied > 0 { "zoom-out" } else { "zoom-in" };
        for _ in 0..applied.unsigned_abs() {
            if gnome_action(&path, action).is_err() {
                break;
            }
        }
    }
    if let Some(window) = alacritty {
        let _ = run("alacritty", &["msg", "config", "-w", &window, "--reset"]);
    }
}

pub struct Zoom {
    /// Where levels are remembered; None when no config directory is known.
    file: Option<PathBuf>,
    saved: Saved,
    /// Our window (X id) and how to zoom it, once found.
    backend: Option<(u64, Backend)>,
    /// GNOME steps applied to this window in this run, to undo on exit.
    gnome_applied: i32,
    /// Alacritty's size was overridden in this run, to undo on exit.
    alacritty_touched: bool,
    /// The remembered level has been applied to this window (or there was
    /// none to apply).
    restored: bool,
    /// Attempts left at doing that on its own after start-up. The window
    /// may not be in front on the first pass of the main loop.
    startup_tries: u8,
    last_try: Instant,
}

impl Zoom {
    /// Read the remembered levels. Touches neither X nor the terminal.
    pub fn load() -> Self {
        let file = config_file(|k| std::env::var(k).ok());
        let saved = file
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|text| parse_saved(&text))
            .unwrap_or_default();
        // Nothing remembered, nothing to apply: don't even look for the
        // window until the user asks for a zoom.
        let nothing_saved = saved == Saved::default();
        Self {
            file,
            saved,
            backend: None,
            gnome_applied: 0,
            alacritty_touched: false,
            restored: nothing_saved,
            startup_tries: if nothing_saved { 0 } else { 20 },
            last_try: Instant::now(),
        }
    }

    /// Call on every pass of the main loop. Applies the remembered level
    /// once the window can be identified, and gives up quietly if it can't.
    pub fn startup_tick(&mut self) {
        if self.startup_tries == 0 || self.last_try.elapsed() < Duration::from_millis(250) {
            return;
        }
        self.last_try = Instant::now();
        self.startup_tries -= 1;
        match self.detect(STARTUP_WAIT) {
            Ok(_) => {
                let _ = self.restore_saved();
                self.startup_tries = 0;
            }
            Err(NoBackend::Unsupported) => self.startup_tries = 0,
            // Not in front yet (launchers hand focus over a moment after the
            // window appears): try again on a later pass.
            Err(NoBackend::NotOurs) => {}
        }
    }

    /// Bring the window to the remembered level, once per run.
    fn restore_saved(&mut self) -> Result<(), String> {
        if self.restored {
            return Ok(());
        }
        match self.backend.as_ref().map(|(_, b)| b) {
            Some(Backend::Gnome { .. }) => {
                self.gnome_to(self.saved.gnome, true)?;
                // The window may not have had room for all of it (it was
                // found already zoomed): remember what it really got.
                self.saved.gnome = self.gnome_applied;
            }
            Some(Backend::Alacritty { .. }) => {
                if let Some(size) = self.saved.alacritty {
                    self.alacritty_set(size)?;
                }
            }
            None => return Err(UNAVAILABLE.into()),
        }
        self.restored = true;
        Ok(())
    }

    /// Act on a key press. Ok carries a line for the log; Err one too, for
    /// when nothing could be done.
    pub fn change(&mut self, req: ZoomRequest) -> Result<String, String> {
        // The user is asking now; a pending start-up restore would only
        // fight with it.
        self.startup_tries = 0;
        let backend = self
            .current(KEY_WAIT)
            .map_err(|_| UNAVAILABLE.to_string())?;
        if req == ZoomRequest::Reset {
            // Going back to normal needs no detour through the remembered
            // level — applying it only to undo it again is just flicker.
            self.restored = true;
        } else {
            // If start-up never got to it (the window wasn't in front yet),
            // the step asked for now is a step from the remembered level,
            // not from scratch.
            self.restore_saved()?;
        }
        let line = match backend {
            Backend::Gnome { .. } => {
                let target = match req {
                    ZoomRequest::In => self.gnome_applied + 1,
                    ZoomRequest::Out => self.gnome_applied - 1,
                    ZoomRequest::Reset => 0,
                };
                if !(GNOME_MIN..=GNOME_MAX).contains(&target) {
                    return Err(LIMIT.into());
                }
                let moved = self.gnome_to(target, true);
                self.saved.gnome = self.gnome_applied;
                self.save();
                moved?;
                match self.gnome_applied {
                    0 => "Zoom reset".to_string(),
                    n => format!("Zoom {n:+}"),
                }
            }
            Backend::Alacritty { .. } => match req {
                ZoomRequest::Reset => {
                    self.alacritty_reset()?;
                    self.saved.alacritty = None;
                    self.save();
                    "Zoom reset".to_string()
                }
                ZoomRequest::In | ZoomRequest::Out => {
                    // With nothing remembered the starting point has to be
                    // measured, which leaves a probe size on the window.
                    // Whatever goes wrong after that must take it off again.
                    let probed = self.saved.alacritty.is_none();
                    let stepped = self.alacritty_step(req == ZoomRequest::In);
                    if stepped.is_err() && probed {
                        let _ = self.alacritty_reset();
                    }
                    let size = stepped?;
                    self.saved.alacritty = Some(size);
                    self.save();
                    format!("Font size {size}")
                }
            },
        };
        Ok(line)
    }

    fn alacritty_step(&mut self, bigger: bool) -> Result<f32, String> {
        let current = match self.saved.alacritty {
            Some(size) => size,
            None => self.alacritty_base()?,
        };
        let target = current + if bigger { 1.0 } else { -1.0 };
        if !(ALACRITTY_MIN..=ALACRITTY_MAX).contains(&target) {
            return Err(LIMIT.into());
        }
        self.alacritty_set(target)?;
        Ok(target)
    }

    /// Put the window back as it was found. For a terminal that outlives the
    /// app — a shell the user ran it from — leaving it zoomed would be
    /// leaving a mess; the level is remembered in the file, not the window.
    pub fn restore(&mut self) {
        self.startup_tries = 0;
        // Make sure the undo goes to the window the tab is in now. If that
        // can't be confirmed, the window it was last known to be in is still
        // the best there is.
        let _ = self.current(STARTUP_WAIT);
        if self.gnome_applied != 0 {
            // Unverified steps: exit should not wait on the window resizing.
            let _ = self.gnome_to(0, false);
        }
        if self.alacritty_touched {
            let _ = self.alacritty_reset();
        }
        self.publish();
    }

    /// The backend for our window as it stands now. Once found it is
    /// reused, but only while that window is still the active one — a tab
    /// can be dragged into another window, and the cached target would then
    /// be somebody else's tab. A key press came from our window by
    /// definition, so when the active window has changed, find it afresh.
    fn current(&mut self, wait: Duration) -> Result<Backend, NoBackend> {
        if let Some((window, backend)) = &self.backend
            && active_window() == Ok(*window)
        {
            return Ok(backend.clone());
        }
        self.detect(wait)
    }

    /// Find our window: show a title no other window has, and accept the
    /// active window only if it is showing it.
    fn detect(&mut self, wait: Duration) -> Result<Backend, NoBackend> {
        if std::env::var("DISPLAY").map_or(true, |d| d.is_empty()) {
            return Err(NoBackend::Unsupported);
        }
        let token = handshake_title();
        emit(&title_seq(&token));
        let deadline = Instant::now() + wait;
        let found = loop {
            match probe_active(&token) {
                Err(NoBackend::NotOurs) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(15));
                }
                other => break other,
            }
        };
        emit(&title_seq(WINDOW_TITLE));
        let (window, backend) = found?;
        self.backend = Some((window, backend.clone()));
        self.publish();
        Ok(backend)
    }

    /// Mirror what is owed to the window into `UNDO`, for `undo_all`.
    fn publish(&self) {
        let mut undo = UNDO.lock().unwrap_or_else(|e| e.into_inner());
        undo.gnome = match &self.backend {
            Some((_, Backend::Gnome { path })) if self.gnome_applied != 0 => {
                Some((path.clone(), self.gnome_applied))
            }
            _ => None,
        };
        undo.alacritty = match &self.backend {
            Some((_, Backend::Alacritty { window })) if self.alacritty_touched => {
                Some(window.clone())
            }
            _ => None,
        };
    }

    /// Step a GNOME Terminal window to `target` steps from where it started.
    ///
    /// With `verify`, each step must show up in the terminal's size before
    /// it is counted. The terminal accepts a zoom action at its own limit
    /// and simply does nothing — and a window found already zoomed reaches
    /// that limit sooner than the range here allows for. Counting such a
    /// step would have the exit undo take the window *past* where it
    /// started. `gnome_applied` is always left at what really happened.
    fn gnome_to(&mut self, target: i32, verify: bool) -> Result<(), String> {
        let Some((_, Backend::Gnome { path })) = self.backend.clone() else {
            return Err(UNAVAILABLE.into());
        };
        let mut result = Ok(());
        while self.gnome_applied != target {
            let (action, step) = if target > self.gnome_applied {
                ("zoom-in", 1)
            } else {
                ("zoom-out", -1)
            };
            let before = verify.then(window_metrics);
            if let Err(e) = gnome_action(&path, action) {
                result = Err(e);
                break;
            }
            if let Some(before) = before
                && !changed_from(before)
            {
                result = Err(LIMIT.into());
                break;
            }
            self.gnome_applied += step;
        }
        self.publish();
        result
    }

    fn alacritty(&self, args: &[&str]) -> Result<(), String> {
        let Some((_, Backend::Alacritty { window })) = &self.backend else {
            return Err(UNAVAILABLE.into());
        };
        let mut argv = vec!["msg", "config", "-w", window.as_str()];
        argv.extend_from_slice(args);
        run("alacritty", &argv)
            .map(|_| ())
            .map_err(|_| "Zoom failed: Alacritty did not answer".to_string())
    }

    fn alacritty_set(&mut self, size: f32) -> Result<(), String> {
        self.alacritty(&[&format!("font.size={size}")])?;
        self.alacritty_touched = true;
        self.publish();
        Ok(())
    }

    fn alacritty_reset(&mut self) -> Result<(), String> {
        self.alacritty(&["--reset"])?;
        self.alacritty_touched = false;
        self.publish();
        Ok(())
    }

    /// The font size the window is using on its own. Alacritty can be told a
    /// size but not asked for one, and its config may come from any number
    /// of imported files — so measure instead: at a known size, the number
    /// of rows that fit tells what the unknown size must have been.
    ///
    /// The measurement is only trusted once the grid has actually changed.
    /// Reading it too early (or at a probe size the window already had)
    /// gives "same as before", which would be taken for "the size is the
    /// probe size" and jump the font there.
    fn alacritty_base(&mut self) -> Result<f32, String> {
        let before = window_metrics();
        for probe in ALACRITTY_PROBES {
            self.alacritty_set(probe)?;
            if changed_from(before) {
                let after = window_metrics();
                return Ok(base_from_probe(probe, before.1, after.1));
            }
        }
        Err("Zoom failed: couldn't measure the current font size".into())
    }

    fn save(&self) {
        let Some(file) = &self.file else { return };
        if let Some(dir) = file.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        // Written on every change rather than on exit: closing the terminal
        // window ends the app without giving it the chance.
        let _ = std::fs::write(file, render_saved(&self.saved));
    }
}

/// Columns, rows and pixel size of the terminal. A zoom changes at least
/// one of them: the grid in a window of fixed size, the pixels in a terminal
/// that resizes its window to keep the grid.
fn window_metrics() -> (u16, u16, u16, u16) {
    use ratatui::crossterm::terminal;
    match terminal::window_size() {
        Ok(s) => (s.columns, s.rows, s.width, s.height),
        Err(_) => {
            let (columns, rows) = terminal::size().unwrap_or((0, 0));
            (columns, rows, 0, 0)
        }
    }
}

/// Wait for the terminal's size to differ from `before`. False when it
/// never did within `RESIZE_WAIT`.
fn changed_from(before: (u16, u16, u16, u16)) -> bool {
    let deadline = Instant::now() + RESIZE_WAIT;
    loop {
        if window_metrics() != before {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(15));
    }
}

/// Font size that gave `before` rows, given that `probe` points give `after`
/// in the same window. Rows are inversely proportional to the size; the
/// answer is rounded to the half point, which is as fine as the grid's own
/// rounding lets it be known.
fn base_from_probe(probe: f32, before: u16, after: u16) -> f32 {
    if before == 0 || after == 0 {
        // No grid to measure by: Alacritty's built-in default.
        return 11.0;
    }
    let exact = probe * f32::from(after) / f32::from(before);
    ((exact * 2.0).round() / 2.0).clamp(ALACRITTY_MIN, ALACRITTY_MAX)
}

/// `$XDG_CONFIG_HOME/bluerat/zoom`, or under `~/.config`.
fn config_file(env: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let dir = env("XDG_CONFIG_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env("HOME")
                .filter(|h| !h.is_empty())
                .map(|h| PathBuf::from(h).join(".config"))
        })?;
    Some(dir.join("bluerat").join("zoom"))
}

/// One `terminal=level` per line. Anything unreadable or out of range is
/// ignored, so a damaged file means "no zoom", never a broken start.
fn parse_saved(text: &str) -> Saved {
    let mut saved = Saved::default();
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key.trim() {
            "gnome-terminal" => {
                if let Ok(n) = value.trim().parse::<i32>()
                    && (GNOME_MIN..=GNOME_MAX).contains(&n)
                {
                    saved.gnome = n;
                }
            }
            "alacritty" => {
                if let Ok(size) = value.trim().parse::<f32>()
                    && (ALACRITTY_MIN..=ALACRITTY_MAX).contains(&size)
                {
                    saved.alacritty = Some(size);
                }
            }
            _ => {}
        }
    }
    saved
}

fn render_saved(saved: &Saved) -> String {
    let mut out = format!("gnome-terminal={}\n", saved.gnome);
    if let Some(size) = saved.alacritty {
        out.push_str(&format!("alacritty={size}\n"));
    }
    out
}

/// The X window that has focus. `NotOurs` when there is none right now
/// (which passes), `Unsupported` when X cannot be asked at all.
fn active_window() -> Result<u64, NoBackend> {
    match run("xprop", &["-root", "_NET_ACTIVE_WINDOW"]) {
        Ok(out) => parse_active_window(&out).ok_or(NoBackend::NotOurs),
        Err(RunError::Missing) => Err(NoBackend::Unsupported),
        Err(RunError::Failed) => Err(NoBackend::NotOurs),
    }
}

/// Look at the active window and decide whether, and how, it can be zoomed.
fn probe_active(title: &str) -> Result<(u64, Backend), NoBackend> {
    let active = active_window()?;
    let props = run(
        "xprop",
        &[
            "-id",
            &format!("0x{active:x}"),
            "_NET_WM_NAME",
            "_GTK_APPLICATION_ID",
            "_GTK_WINDOW_OBJECT_PATH",
            "WM_CLASS",
        ],
    )
    // The window may have gone between the two calls: ask again.
    .map_err(|_| NoBackend::NotOurs)?;
    let backend = choose_backend(active, &parse_window_info(&props), title, |k| {
        std::env::var(k).ok()
    })?;
    Ok((active, backend))
}

/// `_NET_ACTIVE_WINDOW(WINDOW): window id # 0x6400006` → 0x6400006.
fn parse_active_window(out: &str) -> Option<u64> {
    let hex = out.trim().rsplit(' ').next()?.strip_prefix("0x")?;
    // 0x0 is X's way of saying no window is active.
    u64::from_str_radix(hex, 16).ok().filter(|id| *id != 0)
}

/// From `xprop -id … NAME…` output: `NAME(TYPE) = "value"[, "value"]`, or
/// `NAME:  not found.` for a property the window does not have.
fn parse_window_info(out: &str) -> WindowInfo {
    let mut info = WindowInfo::default();
    for line in out.lines() {
        let Some((name, value)) = line.split_once(" = ") else {
            continue;
        };
        let name = name.split('(').next().unwrap_or(name).trim();
        let values = quoted(value);
        match name {
            "_NET_WM_NAME" => info.title = values.into_iter().next(),
            "_GTK_APPLICATION_ID" => info.gtk_app = values.into_iter().next(),
            "_GTK_WINDOW_OBJECT_PATH" => info.gtk_path = values.into_iter().next(),
            "WM_CLASS" => info.class = values,
            _ => {}
        }
    }
    info
}

/// The double-quoted strings in an xprop value, with its `\"` and `\\`
/// escapes undone.
fn quoted(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current: Option<String> = None;
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        match (&mut current, c) {
            (None, '"') => current = Some(String::new()),
            (None, _) => {}
            (Some(_), '"') => out.extend(current.take()),
            (Some(s), '\\') => s.extend(chars.next()),
            (Some(s), c) => s.push(c),
        }
    }
    out
}

/// Decide how to zoom the active window — or that it must be left alone.
/// `title` is what our own window is showing at this moment.
fn choose_backend(
    active: u64,
    info: &WindowInfo,
    title: &str,
    env: impl Fn(&str) -> Option<String>,
) -> Result<Backend, NoBackend> {
    // Not carrying our title means it is not (yet) our window, whatever the
    // environment claims. This is the check that keeps a stale or inherited
    // `ALACRITTY_WINDOW_ID`, or a moment without focus at start-up, from
    // resizing some other window.
    if info.title.as_deref() != Some(title) {
        return Err(NoBackend::NotOurs);
    }
    if info.gtk_app.as_deref() == Some("org.gnome.Terminal")
        && let Some(path) = &info.gtk_path
    {
        return Ok(Backend::Gnome { path: path.clone() });
    }
    if info.class.iter().any(|c| c == "Alacritty")
        && env("ALACRITTY_SOCKET").is_some_and(|s| !s.is_empty())
        && env("ALACRITTY_WINDOW_ID").as_deref() == Some(active.to_string().as_str())
    {
        return Ok(Backend::Alacritty {
            window: active.to_string(),
        });
    }
    Err(NoBackend::Unsupported)
}

/// Activate one of a GNOME Terminal window's actions over D-Bus.
fn gnome_action(path: &str, action: &str) -> Result<(), String> {
    run(
        "gdbus",
        &[
            "call",
            "--session",
            "--timeout",
            "2",
            "--dest",
            "org.gnome.Terminal",
            "--object-path",
            path,
            "--method",
            "org.gtk.Actions.Activate",
            action,
            "[]",
            "{}",
        ],
    )
    .map(|_| ())
    .map_err(|_| "Zoom failed: GNOME Terminal did not answer".to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunError {
    /// The helper is not installed.
    Missing,
    /// It ran and failed, or had to be cut off.
    Failed,
}

/// Run a helper, bounded.
fn run(bin: &str, args: &[&str]) -> Result<String, RunError> {
    run_within(bin, args, HELPER_TIMEOUT)
}

fn run_within(bin: &str, args: &[&str], timeout: Duration) -> Result<String, RunError> {
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                RunError::Missing
            } else {
                RunError::Failed
            }
        })?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            // These helpers print a line or two: far below a pipe buffer, so
            // reading after exit cannot have blocked them.
            Ok(Some(status)) => {
                let out = child.wait_with_output().map_err(|_| RunError::Failed)?;
                return if status.success() {
                    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
                } else {
                    Err(RunError::Failed)
                };
            }
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(3)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(RunError::Failed);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GNOME_PROPS: &str = "_NET_WM_NAME(UTF8_STRING) = \"blueRat #4242\"\n\
        _GTK_APPLICATION_ID(UTF8_STRING) = \"org.gnome.Terminal\"\n\
        _GTK_WINDOW_OBJECT_PATH(UTF8_STRING) = \"/org/gnome/Terminal/window/1\"\n\
        WM_CLASS(STRING) = \"gnome-terminal-server\", \"Gnome-terminal\"\n";

    const ALACRITTY_PROPS: &str = "_NET_WM_NAME(UTF8_STRING) = \"blueRat #4242\"\n\
        _GTK_APPLICATION_ID:  not found.\n\
        _GTK_WINDOW_OBJECT_PATH:  not found.\n\
        WM_CLASS(STRING) = \"Alacritty\", \"Alacritty\"\n";

    /// The handshake title of the process in the fixtures above.
    const TOKEN: &str = "blueRat #4242";

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |key| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn reads_the_active_window_id() {
        assert_eq!(
            parse_active_window("_NET_ACTIVE_WINDOW(WINDOW): window id # 0x6400006\n"),
            Some(0x6400006)
        );
        // No window focused, or no such property at all.
        assert_eq!(
            parse_active_window("_NET_ACTIVE_WINDOW(WINDOW): window id # 0x0\n"),
            None
        );
        assert_eq!(
            parse_active_window("_NET_ACTIVE_WINDOW:  not found.\n"),
            None
        );
    }

    #[test]
    fn reads_window_properties() {
        let info = parse_window_info(GNOME_PROPS);
        assert_eq!(info.title.as_deref(), Some(TOKEN));
        assert_eq!(info.gtk_app.as_deref(), Some("org.gnome.Terminal"));
        assert_eq!(
            info.gtk_path.as_deref(),
            Some("/org/gnome/Terminal/window/1")
        );
        assert_eq!(info.class, vec!["gnome-terminal-server", "Gnome-terminal"]);

        let info = parse_window_info(ALACRITTY_PROPS);
        assert_eq!(info.gtk_app, None);
        assert_eq!(info.class, vec!["Alacritty", "Alacritty"]);
        // A title with quotes and commas in it is still one title.
        let info = parse_window_info("_NET_WM_NAME(UTF8_STRING) = \"a \\\"b\\\", c\"\n");
        assert_eq!(info.title.as_deref(), Some("a \"b\", c"));
    }

    #[test]
    fn picks_gnome_terminal_by_what_the_window_says() {
        let info = parse_window_info(GNOME_PROPS);
        assert_eq!(
            choose_backend(0x6400006, &info, TOKEN, env(&[])),
            Ok(Backend::Gnome {
                path: "/org/gnome/Terminal/window/1".into()
            })
        );
        // Started from an Alacritty shell, so its variables came along. The
        // window is GNOME Terminal's all the same.
        let inherited = [
            ("ALACRITTY_WINDOW_ID", "50331651"),
            ("ALACRITTY_SOCKET", "/run/user/1000/Alacritty.sock"),
        ];
        assert!(matches!(
            choose_backend(0x6400006, &info, TOKEN, env(&inherited)),
            Ok(Backend::Gnome { .. })
        ));
    }

    #[test]
    fn picks_alacritty_only_when_the_environment_agrees_with_the_window() {
        let info = parse_window_info(ALACRITTY_PROPS);
        let ours = [
            ("ALACRITTY_WINDOW_ID", "88080387"),
            ("ALACRITTY_SOCKET", "/run/user/1000/Alacritty.sock"),
        ];
        assert_eq!(
            choose_backend(88080387, &info, TOKEN, env(&ours)),
            Ok(Backend::Alacritty {
                window: "88080387".into()
            })
        );
        // The id names another window: the variables are somebody else's.
        assert_eq!(
            choose_backend(88080999, &info, TOKEN, env(&ours)),
            Err(NoBackend::Unsupported)
        );
        // No socket, no way to talk to it.
        assert_eq!(
            choose_backend(
                88080387,
                &info,
                TOKEN,
                env(&[("ALACRITTY_WINDOW_ID", "88080387")])
            ),
            Err(NoBackend::Unsupported)
        );
    }

    #[test]
    fn a_window_not_showing_our_title_is_never_touched() {
        let all = [
            ("ALACRITTY_WINDOW_ID", "88080387"),
            ("ALACRITTY_SOCKET", "/run/user/1000/Alacritty.sock"),
        ];
        for props in [GNOME_PROPS, ALACRITTY_PROPS] {
            // The user's shell, while this app is still starting elsewhere.
            let mut info = parse_window_info(props);
            info.title = Some("pkasko@host: ~".into());
            assert_eq!(
                choose_backend(88080387, &info, TOKEN, env(&all)),
                Err(NoBackend::NotOurs)
            );
            // Another instance of this very app, which happens to be in
            // front: same name, different process.
            info.title = Some(WINDOW_TITLE.into());
            assert_eq!(
                choose_backend(88080387, &info, TOKEN, env(&all)),
                Err(NoBackend::NotOurs)
            );
            info.title = Some("blueRat #4243".into());
            assert_eq!(
                choose_backend(88080387, &info, TOKEN, env(&all)),
                Err(NoBackend::NotOurs)
            );
            info.title = None;
            assert_eq!(
                choose_backend(88080387, &info, TOKEN, env(&all)),
                Err(NoBackend::NotOurs)
            );
        }
        // Ours, but a terminal with no way in.
        let info = parse_window_info(
            "_NET_WM_NAME(UTF8_STRING) = \"blueRat #4242\"\nWM_CLASS(STRING) = \"kitty\", \"kitty\"\n",
        );
        assert_eq!(
            choose_backend(1, &info, TOKEN, env(&[])),
            Err(NoBackend::Unsupported)
        );
    }

    #[test]
    fn the_handshake_title_is_this_process_alone() {
        let token = handshake_title();
        assert!(token.starts_with(WINDOW_TITLE));
        assert!(token.ends_with(&std::process::id().to_string()));
        assert_ne!(token, WINDOW_TITLE);
    }

    #[test]
    fn remembers_levels_per_terminal() {
        let saved = Saved {
            gnome: 2,
            alacritty: Some(12.5),
        };
        assert_eq!(parse_saved(&render_saved(&saved)), saved);
        assert_eq!(
            parse_saved(&render_saved(&Saved::default())),
            Saved::default()
        );
        assert_eq!(parse_saved(""), Saved::default());
        // Damage and out-of-range values mean "no zoom", not a broken start
        // or a window zoomed past what can be stepped back.
        assert_eq!(
            parse_saved("gnome-terminal=99\nalacritty=900\ngarbage\nx=1\n"),
            Saved::default()
        );
        assert_eq!(
            parse_saved("gnome-terminal = -3\nalacritty = nope\n"),
            Saved {
                gnome: -3,
                alacritty: None
            }
        );
    }

    #[test]
    fn finds_the_config_file() {
        assert_eq!(
            config_file(env(&[("XDG_CONFIG_HOME", "/x/cfg"), ("HOME", "/home/u")])),
            Some(PathBuf::from("/x/cfg/bluerat/zoom"))
        );
        assert_eq!(
            config_file(env(&[("XDG_CONFIG_HOME", ""), ("HOME", "/home/u")])),
            Some(PathBuf::from("/home/u/.config/bluerat/zoom"))
        );
        assert_eq!(config_file(env(&[])), None);
    }

    #[test]
    fn works_out_the_font_size_from_a_probe() {
        // 48 rows at the window's own 8pt would be 32 rows at 12pt.
        assert_eq!(base_from_probe(12.0, 48, 32), 8.0);
        assert_eq!(base_from_probe(16.0, 48, 24), 8.0);
        // The grid rounds, so the answer is only good to half a point.
        assert!((base_from_probe(12.0, 48, 33) - 8.0).abs() <= 0.5);
        // Nothing to measure by.
        assert_eq!(base_from_probe(12.0, 0, 30), 11.0);
        assert_eq!(base_from_probe(12.0, 30, 0), 11.0);
    }

    #[test]
    fn helpers_are_bounded_and_missing_ones_are_told_apart() {
        let start = Instant::now();
        assert_eq!(
            run_within("sleep", &["30"], Duration::from_millis(150)),
            Err(RunError::Failed)
        );
        assert!(start.elapsed() < Duration::from_secs(3));
        // Not installed: no point asking again.
        assert_eq!(run("bluerat-no-such-helper", &[]), Err(RunError::Missing));
        assert_eq!(run("false", &[]), Err(RunError::Failed));
        assert_eq!(run("echo", &["ok"]).as_deref(), Ok("ok\n"));
    }
}
