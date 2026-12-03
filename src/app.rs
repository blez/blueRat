//! Application state and key/message handling.

use std::time::{Duration, Instant};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::bt::{self, Device, Discovered, DiscoveredGroup};
use crate::worker::{Cmd, Msg, Tone};
use crate::zoom::ZoomRequest;

/// Info/Ok log entries disappear this long after being pushed. Warn/Err
/// entries stay until the next operation starts (their instructions remain
/// actionable until the user acts again).
const LOG_TTL: Duration = Duration::from_secs(8);
/// At most this many event-log lines are kept (pub: the UI derives the
/// bottom-log area height from it).
pub const LOG_MAX: usize = 4;

pub enum View {
    DeviceList,
    ScanResults {
        /// Every discovered address, kept raw so a pair failure can reopen
        /// the picker unchanged. The rows the user sees are
        /// `bt::group_discovered(items)` — one per device name.
        items: Vec<Discovered>,
        selected: usize,
    },
    ConfirmRemove {
        mac: String,
        name: String,
    },
    Details {
        name: String,
        text: String,
        /// First wrapped row shown; the renderer clamps it to the content.
        scroll: u16,
    },
    PairPrompt {
        pin: bool,
        passkey: String,
        input: String,
    },
}

pub struct App {
    pub devices: Vec<Device>,
    /// Selection index into the *visible* (filtered) device list.
    pub selected: usize,
    pub view: View,
    pub busy: Option<String>,
    /// Live narration of the running operation, shown on the spinner line.
    pub progress: Option<String>,
    /// Banner-console-style event log: newest last.
    pub log: Vec<(String, Tone, Instant)>,
    /// Fuzzy filter over device names; empty = show all.
    pub filter: String,
    /// True while the user is typing the filter query.
    pub filtering: bool,
    /// Operations sent to the worker that haven't OpDone'd yet. Includes
    /// silent auto-refreshes, which carry no busy label.
    pub pending: u32,
    /// When the worker last went idle — drives the auto-refresh cadence.
    pub last_done: Instant,
    /// The key-binding popup, shown by `?`. It is an overlay rather than a
    /// `View`: it can appear over any of them, and replacing the view would
    /// throw away its state — a running scan's results, loaded device info,
    /// a pending remove confirmation.
    pub help: bool,
    /// First row of the help list on screen; the renderer clamps it.
    pub help_scroll: u16,
    /// Request to end the running scan, for the main loop to pass on. Kept
    /// as state rather than acted on here so key handling touches nothing
    /// outside the app — which is also what keeps its tests self-contained.
    pub cancel_scan: bool,
    /// A font-zoom key was pressed, for the main loop to act on. Like
    /// `cancel_scan`, kept as state so key handling stays self-contained.
    pub zoom_request: Option<ZoomRequest>,
    /// The zoom line currently in the log, if any; see `note_zoom`.
    zoom_note: Option<String>,
    pub tick: u64,
    pub quit: bool,
}

impl App {
    pub fn new() -> Self {
        Self {
            devices: Vec::new(),
            selected: 0,
            view: View::DeviceList,
            busy: None,
            progress: None,
            log: Vec::new(),
            filter: String::new(),
            filtering: false,
            pending: 0,
            last_done: Instant::now(),
            help: false,
            help_scroll: 0,
            cancel_scan: false,
            zoom_request: None,
            zoom_note: None,
            tick: 0,
            quit: false,
        }
    }

    pub fn on_tick(&mut self) {
        self.tick = self.tick.wrapping_add(1);
        // Warn/Err survive the TTL; they expire in begin() instead.
        self.log
            .retain(|(_, t, at)| matches!(t, Tone::Warn | Tone::Err) || at.elapsed() <= LOG_TTL);
    }

    /// Append a finished event to the log. Live progress goes through
    /// `Msg::Progress` instead and never lands here. A repeat of the newest
    /// entry (e.g. the same error from consecutive auto-refreshes) only
    /// refreshes its timestamp.
    pub fn push_log(&mut self, s: String, tone: Tone) {
        if let Some(last) = self.log.last_mut()
            && last.0 == s
            && last.1 == tone
        {
            last.2 = Instant::now();
            return;
        }
        self.log.push((s, tone, Instant::now()));
        if self.log.len() > LOG_MAX {
            self.log.remove(0);
        }
    }

    /// Show the outcome of a zoom key in the log. It replaces the previous
    /// zoom line rather than adding to it, and is always the kind that
    /// expires: a few presses of `+` must not push a pinned warning — the
    /// one with instructions still to act on — out of a four-line log, nor
    /// leave "limit reached" sitting there until the next operation.
    pub fn note_zoom(&mut self, line: String) {
        if let Some(old) = self.zoom_note.take() {
            self.log
                .retain(|(s, tone, _)| !(*tone == Tone::Info && *s == old));
        }
        self.zoom_note = Some(line.clone());
        self.push_log(line, Tone::Info);
    }

    /// Mark a user-visible operation as started. The user is acting again,
    /// so warnings and errors that outlived their TTL stop being pinned.
    pub fn begin(&mut self, label: &str) {
        self.busy = Some(label.to_string());
        self.progress = None;
        self.log.retain(|(_, _, at)| at.elapsed() <= LOG_TTL);
    }

    /// Indices into `devices` that pass the current filter.
    pub fn visible(&self) -> Vec<usize> {
        if self.filter.is_empty() {
            return (0..self.devices.len()).collect();
        }
        self.devices
            .iter()
            .enumerate()
            .filter(|(_, d)| fuzzy_match(&d.name, &self.filter))
            .map(|(i, _)| i)
            .collect()
    }

    /// The device under the cursor, honoring the filter.
    pub fn current(&self) -> Option<&Device> {
        self.visible().get(self.selected).map(|&i| &self.devices[i])
    }

    /// Rows shown in the scan picker: one per device name, however many
    /// addresses it advertises.
    pub fn scan_groups(&self) -> Vec<DiscoveredGroup> {
        match &self.view {
            View::ScanResults { items, .. } => bt::group_discovered(items),
            _ => Vec::new(),
        }
    }

    pub fn handle_msg(&mut self, msg: Msg) {
        match msg {
            Msg::Devices(mut devices) => {
                // Connected devices first, then alphabetical; keep the cursor
                // on the same device across refreshes.
                devices.sort_by_cached_key(|d| (!d.connected, d.name.to_lowercase()));
                let anchor = self.current().map(|d| d.mac.clone());
                self.devices = devices;
                let vis = self.visible();
                self.selected = anchor
                    .and_then(|mac| vis.iter().position(|&i| self.devices[i].mac == mac))
                    .unwrap_or(0)
                    .min(vis.len().saturating_sub(1));
            }
            Msg::ScanStarted => {
                self.view = View::ScanResults {
                    items: Vec::new(),
                    selected: 0,
                };
            }
            Msg::Found(d) => {
                if let View::ScanResults { items, selected } = &mut self.view {
                    match items.iter_mut().find(|i| i.mac == d.mac) {
                        Some(existing) => {
                            existing.name = d.name;
                            existing.addr = d.addr;
                            existing.le_audio = d.le_audio;
                        }
                        None => items.push(d),
                    }
                    // A rename can merge two rows, shrinking the grouped list
                    // under the cursor; an out-of-range selection renders as a
                    // "3/2" counter with no highlight and a dead Enter.
                    let rows = bt::group_discovered(items).len();
                    *selected = (*selected).min(rows.saturating_sub(1));
                }
            }
            Msg::ScanResults(new_items) => {
                // A scan's final list only refreshes the picker it belongs
                // to. If the user closed it, or already picked a device,
                // there is nothing to refresh and it must not be reopened.
                // Judged from the view itself rather than a "drop the next
                // list" flag: a flag set when no list was coming would eat
                // the pair-failure reopen instead.
                let View::ScanResults { items, selected } = &self.view else {
                    return;
                };
                if new_items.is_empty() {
                    if items.is_empty() {
                        // Empty scan, empty picker: nothing to choose from.
                        self.view = View::DeviceList;
                    }
                    return;
                }
                // The final list arrives in bluetoothd cache order, not
                // stream order — re-anchor the cursor so it stays on the
                // device the user highlighted. By address, not by name: two
                // devices of one model are two rows with the same name, and
                // landing on the first of them would aim Enter at the wrong
                // one.
                let anchor = bt::group_discovered(items)
                    .get(*selected)
                    .map(|g| g.macs.clone());
                let selected = anchor
                    .and_then(|macs| {
                        bt::group_discovered(&new_items)
                            .iter()
                            .position(|g| g.macs.iter().any(|m| macs.contains(m)))
                    })
                    .unwrap_or(0);
                self.view = View::ScanResults {
                    items: new_items,
                    selected,
                };
            }
            Msg::PickerReopen(items) => {
                // Explicitly asked for, so it opens whatever the view is.
                self.view = View::ScanResults { items, selected: 0 };
            }
            Msg::Status(s, tone) => self.push_log(s, tone),
            Msg::Progress(s) => self.progress = Some(s),
            Msg::PairPrompt { pin, passkey } => {
                // The prompt blocks the pairing until it is answered, so it
                // takes the screen back from the help overlay.
                self.help = false;
                self.view = View::PairPrompt {
                    pin,
                    passkey,
                    input: String::new(),
                };
            }
            Msg::Details { name, text } => {
                self.view = View::Details {
                    name,
                    text,
                    scroll: 0,
                };
            }
            Msg::OpDone => {
                self.pending = self.pending.saturating_sub(1);
                if self.pending == 0 {
                    self.busy = None;
                    self.progress = None;
                    self.last_done = Instant::now();
                }
            }
        }
    }

    /// Returns a command for the worker, if the key triggers one.
    /// The Ctrl- variants from the script (Ctrl-s/t/x/r) arrive as the same
    /// `KeyCode::Char` with a modifier, so the plain-letter arms cover both.
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<Cmd> {
        // Ctrl-C always quits — raw mode delivers it as a plain 'c' keypress.
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.quit = true;
            return None;
        }

        // Pairing prompts answer while busy (the pairing op is running).
        if let View::PairPrompt { pin, input, .. } = &mut self.view {
            let pin = *pin;
            match key.code {
                KeyCode::Esc => {
                    self.view = View::DeviceList;
                    // "no" is a valid decline for yes/no prompts, but a PIN
                    // prompt would take it as the literal PIN — an empty
                    // reply tells the worker to abort the session instead.
                    let ans = if pin { String::new() } else { "no".into() };
                    return Some(Cmd::PairReply(ans));
                }
                KeyCode::Char('y') | KeyCode::Char('Y') if !pin => {
                    self.view = View::DeviceList;
                    return Some(Cmd::PairReply("yes".into()));
                }
                KeyCode::Char('n') | KeyCode::Char('N') if !pin => {
                    self.view = View::DeviceList;
                    return Some(Cmd::PairReply("no".into()));
                }
                KeyCode::Enter if pin => {
                    // An empty submit would read as a cancel — require input.
                    if input.is_empty() {
                        return None;
                    }
                    let ans = input.clone();
                    self.view = View::DeviceList;
                    return Some(Cmd::PairReply(ans));
                }
                KeyCode::Backspace if pin => {
                    input.pop();
                }
                KeyCode::Char(c) if pin && c.is_ascii_alphanumeric() => {
                    input.push(c);
                }
                _ => {}
            }
            return None;
        }

        // Zoom works mid-operation and over the other popups, so it is
        // handled ahead of the help overlay, the busy gate and the remove
        // popup (which would otherwise take any key but `y` as "no"). Text
        // entry comes first, though: `-` and digits belong in a filter, and
        // the pairing prompt above keeps the keyboard to itself. Plain keys
        // only — Ctrl/Alt chords with these are the terminal's own zoom, and
        // answering them too would zoom twice.
        if !self.filtering
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            let request = match key.code {
                KeyCode::Char('+') | KeyCode::Char('=') => Some(ZoomRequest::In),
                KeyCode::Char('-') => Some(ZoomRequest::Out),
                KeyCode::Char('0') => Some(ZoomRequest::Reset),
                _ => None,
            };
            if request.is_some() {
                self.zoom_request = request;
                return None;
            }
        }

        // The help overlay swallows keys while it is up, ahead of the busy
        // gate below — otherwise j/k would scroll nothing and quietly move the
        // device cursor hidden behind the popup instead.
        if self.help {
            match key.code {
                KeyCode::Char('?') | KeyCode::Char('q') | KeyCode::Esc | KeyCode::Enter => {
                    self.help = false;
                }
                KeyCode::Char('j') | KeyCode::Down => {
                    self.help_scroll = self.help_scroll.saturating_add(1);
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    self.help_scroll = self.help_scroll.saturating_sub(1);
                }
                KeyCode::Char('g') => self.help_scroll = 0,
                KeyCode::Char('G') => self.help_scroll = u16::MAX,
                _ => {}
            }
            return None;
        }

        // It answers "what were the other keys?", so it opens from anywhere
        // except text entry — including mid-operation, where the border row
        // has the fewest chips left.
        if !self.filtering && key.code == KeyCode::Char('?') {
            self.help = true;
            self.help_scroll = 0;
            return None;
        }

        // Filter input mode captures typing.
        if self.filtering {
            match key.code {
                KeyCode::Esc => {
                    self.filtering = false;
                    self.filter.clear();
                    self.selected = 0;
                }
                KeyCode::Enter => self.filtering = false,
                KeyCode::Backspace => {
                    self.filter.pop();
                    self.selected = 0;
                }
                KeyCode::Char(c) => {
                    self.filter.push(c);
                    self.selected = 0;
                }
                _ => {}
            }
            return None;
        }

        // While an operation runs, allow navigation, back, quit — and Enter
        // in the scan picker, so streamed-in devices are pairable the moment
        // they appear instead of only after the 10s scan ends.
        if self.busy.is_some() {
            match key.code {
                KeyCode::Char('q') | KeyCode::Esc => match self.view {
                    View::DeviceList => {
                        // Same semantics as when idle: Esc peels the filter
                        // before it means quit.
                        if key.code == KeyCode::Esc && !self.filter.is_empty() {
                            self.filter.clear();
                            self.selected = 0;
                        } else {
                            self.quit = true;
                        }
                    }
                    View::ScanResults { .. } => {
                        // Leaving the picker ends the scan behind it; left
                        // running, it would keep every other key locked for
                        // the rest of its ten seconds.
                        self.cancel_scan = true;
                        self.view = View::DeviceList;
                    }
                    _ => self.view = View::DeviceList,
                },
                KeyCode::Enter => {
                    let groups = self.scan_groups();
                    if let View::ScanResults { items, selected } = &self.view
                        && let Some(g) = groups.get(*selected)
                    {
                        let cmd = Cmd::PairConnect {
                            candidates: g.macs.clone(),
                            name: g.name.clone(),
                            others: items.clone(),
                        };
                        self.view = View::DeviceList;
                        self.begin("Pairing…");
                        // Cut the running scan short; the worker then moves
                        // straight on to the queued pair. Harmless when the
                        // scan has in fact already ended (the picker stays
                        // "busy" for a moment after): the request is dropped
                        // when the next scan begins.
                        self.cancel_scan = true;
                        return Some(cmd);
                    }
                }
                KeyCode::Char('j') | KeyCode::Down => self.move_sel(1),
                KeyCode::Char('k') | KeyCode::Up => self.move_sel(-1),
                _ => {}
            }
            return None;
        }

        match &mut self.view {
            View::DeviceList => match key.code {
                KeyCode::Char('q') => self.quit = true,
                KeyCode::Esc => {
                    // Esc peels the filter first, then quits.
                    if self.filter.is_empty() {
                        self.quit = true;
                    } else {
                        self.filter.clear();
                        self.selected = 0;
                    }
                }
                KeyCode::Char('j') | KeyCode::Down => self.move_sel(1),
                KeyCode::Char('k') | KeyCode::Up => self.move_sel(-1),
                KeyCode::Char('g') => self.selected = 0,
                KeyCode::Char('G') => {
                    self.selected = self.visible().len().saturating_sub(1);
                }
                KeyCode::Char('/') => self.filtering = true,
                KeyCode::Enter => {
                    let d = self.current()?;
                    let cmd = Cmd::ToggleConnect {
                        mac: d.mac.clone(),
                        name: d.name.clone(),
                    };
                    // The worker re-checks live state and picks the action.
                    self.begin("Toggling connection…");
                    return Some(cmd);
                }
                KeyCode::Char('s') => {
                    self.begin("Scanning ~10s…");
                    return Some(Cmd::Scan);
                }
                KeyCode::Char('t') => {
                    let d = self.current()?;
                    let cmd = Cmd::ToggleTrust { mac: d.mac.clone() };
                    self.begin("Updating trust…");
                    return Some(cmd);
                }
                KeyCode::Char('a') => {
                    let d = self.current()?;
                    let cmd = Cmd::ToggleProfile {
                        mac: d.mac.clone(),
                        name: d.name.clone(),
                    };
                    self.begin("Switching audio profile…");
                    return Some(cmd);
                }
                KeyCode::Char('i') => {
                    let d = self.current()?;
                    let cmd = Cmd::Details {
                        mac: d.mac.clone(),
                        name: d.name.clone(),
                    };
                    self.begin("Loading info…");
                    return Some(cmd);
                }
                KeyCode::Char('x') | KeyCode::Delete => {
                    let d = self.current()?;
                    self.view = View::ConfirmRemove {
                        mac: d.mac.clone(),
                        name: d.name.clone(),
                    };
                }
                KeyCode::Char('r') => {
                    self.begin("Refreshing…");
                    return Some(Cmd::Refresh);
                }
                KeyCode::Char('d') => {
                    // Diagnostics work with no device selected too — a missing
                    // audio backend is a host problem, not a device one.
                    let device = self.current().map(|d| (d.mac.clone(), d.name.clone()));
                    self.begin("Running diagnostics…");
                    return Some(Cmd::Doctor { device });
                }
                _ => {}
            },
            View::ScanResults { .. } => {
                let groups = self.scan_groups();
                let View::ScanResults { items, selected } = &mut self.view else {
                    unreachable!("matched above")
                };
                match key.code {
                    KeyCode::Char('q') | KeyCode::Esc => {
                        self.view = View::DeviceList;
                    }
                    KeyCode::Char('j') | KeyCode::Down => {
                        *selected = (*selected + 1).min(groups.len().saturating_sub(1));
                    }
                    KeyCode::Char('k') | KeyCode::Up => *selected = selected.saturating_sub(1),
                    KeyCode::Char('g') => *selected = 0,
                    KeyCode::Char('G') => *selected = groups.len().saturating_sub(1),
                    KeyCode::Enter => {
                        let g = groups.get(*selected)?;
                        let cmd = Cmd::PairConnect {
                            candidates: g.macs.clone(),
                            name: g.name.clone(),
                            // Hand the list to the worker so a pair failure can
                            // reopen the picker without another 10s scan.
                            others: items.clone(),
                        };
                        self.view = View::DeviceList;
                        self.begin("Pairing…");
                        return Some(cmd);
                    }
                    _ => {}
                }
            }
            View::ConfirmRemove { mac, .. } => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    let cmd = Cmd::Remove { mac: mac.clone() };
                    self.view = View::DeviceList;
                    self.begin("Removing…");
                    return Some(cmd);
                }
                // Default is No, like the script's `[y/N]`.
                _ => self.view = View::DeviceList,
            },
            View::Details { scroll, .. } => match key.code {
                KeyCode::Char('q') | KeyCode::Esc | KeyCode::Char('i') | KeyCode::Enter => {
                    self.view = View::DeviceList;
                }
                // The renderer clamps to the actual wrapped content, which
                // only it knows (depends on the popup width).
                KeyCode::Char('j') | KeyCode::Down => *scroll = scroll.saturating_add(1),
                KeyCode::Char('k') | KeyCode::Up => *scroll = scroll.saturating_sub(1),
                KeyCode::Char('g') => *scroll = 0,
                KeyCode::Char('G') => *scroll = u16::MAX,
                _ => {}
            },
            View::PairPrompt { .. } => unreachable!("handled above"),
        }
        None
    }

    fn move_sel(&mut self, delta: i64) {
        let len = match &self.view {
            // The picker shows one row per group, not per address.
            View::ScanResults { .. } => self.scan_groups().len(),
            _ => self.visible().len(),
        };
        if len == 0 {
            return;
        }
        let sel = match &mut self.view {
            View::ScanResults { selected, .. } => selected,
            _ => &mut self.selected,
        };
        *sel = (*sel as i64 + delta).clamp(0, len as i64 - 1) as usize;
    }
}

/// Case-insensitive subsequence match, fzf-style: every needle char must
/// appear in the haystack in order.
fn fuzzy_match(haystack: &str, needle: &str) -> bool {
    let hay = haystack.to_lowercase();
    let mut it = hay.chars();
    needle
        .to_lowercase()
        .chars()
        .all(|n| it.by_ref().any(|h| h == n))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn app_with_devices() -> App {
        let mut app = App::new();
        app.handle_msg(Msg::Devices(vec![Device {
            mac: "AA:BB:CC:DD:EE:FF".into(),
            name: "Fake Headphones".into(),
            connected: true,
            trusted: true,
            battery: Some(80),
        }]));
        app
    }

    #[test]
    fn fuzzy_matches_subsequences() {
        assert!(fuzzy_match("WH-1000XM4", "wh4"));
        assert!(fuzzy_match("JBL Flip 5", "jblf5"));
        assert!(fuzzy_match("Anything", ""));
        assert!(!fuzzy_match("WH-1000XM4", "xm5"));
        assert!(!fuzzy_match("abc", "cba"));
    }

    #[test]
    fn slash_enters_filter_mode_and_enter_leaves_it() {
        let mut app = app_with_devices();
        assert!(app.handle_key(key(KeyCode::Char('/'))).is_none());
        assert!(app.filtering);
        app.handle_key(key(KeyCode::Char('f')));
        assert_eq!(app.filter, "f");
        assert_eq!(app.visible().len(), 1);
        app.handle_key(key(KeyCode::Enter));
        assert!(!app.filtering);
        assert_eq!(app.filter, "f");
        // Esc clears the filter before quitting.
        app.handle_key(key(KeyCode::Esc));
        assert!(!app.quit);
        assert!(app.filter.is_empty());
        app.handle_key(key(KeyCode::Esc));
        assert!(app.quit);
    }

    #[test]
    fn filter_with_no_matches_blocks_actions_safely() {
        let mut app = app_with_devices();
        app.handle_key(key(KeyCode::Char('/')));
        app.handle_key(key(KeyCode::Char('z')));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.visible().len(), 0);
        assert!(app.handle_key(key(KeyCode::Enter)).is_none());
        assert!(app.busy.is_none());
    }

    /// A device's stable (classic) address.
    fn disc(mac: &str, name: &str) -> Discovered {
        Discovered {
            mac: mac.into(),
            name: name.into(),
            addr: bt::AddrKind::Public,
            le_audio: false,
        }
    }

    /// One of the rotating LE addresses the same unit also advertises.
    fn disc_le(mac: &str, name: &str) -> Discovered {
        Discovered {
            mac: mac.into(),
            name: name.into(),
            addr: bt::AddrKind::Random,
            le_audio: false,
        }
    }

    fn scanning_app() -> App {
        let mut app = app_with_devices();
        app.begin("Scanning ~10s…");
        app.pending = 1;
        app.handle_msg(Msg::ScanStarted);
        app.handle_msg(Msg::Found(disc("11:11:11:11:11:11", "Buds A")));
        app.handle_msg(Msg::Found(disc("22:22:22:22:22:22", "Buds B")));
        app
    }

    #[test]
    fn scan_results_reanchor_selection_by_mac() {
        let mut app = scanning_app();
        // Cursor onto "Buds B" (index 1 in stream order).
        app.handle_key(key(KeyCode::Char('j')));
        // Authoritative list arrives reordered: B is now index 0.
        app.handle_msg(Msg::ScanResults(vec![
            disc("22:22:22:22:22:22", "Buds B"),
            disc("11:11:11:11:11:11", "Buds A"),
        ]));
        match &app.view {
            View::ScanResults { items, selected } => {
                assert_eq!(items[*selected].mac, "22:22:22:22:22:22");
            }
            _ => panic!("picker should stay open"),
        }
    }

    #[test]
    fn final_results_keep_the_cursor_on_the_same_device_among_namesakes() {
        // Two headsets of one model: same name, unrelated addresses.
        let mut app = app_with_devices();
        app.begin("Scanning ~10s…");
        app.pending = 1;
        app.handle_msg(Msg::ScanStarted);
        app.handle_msg(Msg::Found(disc("11:11:11:11:11:11", "Buds")));
        app.handle_msg(Msg::Found(disc("22:22:22:22:22:22", "Buds")));
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_msg(Msg::ScanResults(vec![
            disc("11:11:11:11:11:11", "Buds"),
            disc("22:22:22:22:22:22", "Buds"),
        ]));
        match app.handle_key(key(KeyCode::Enter)) {
            Some(Cmd::PairConnect { candidates, .. }) => {
                assert_eq!(candidates, vec!["22:22:22:22:22:22"]);
            }
            _ => panic!("Enter should pair the highlighted row"),
        }
    }

    #[test]
    fn dismissed_picker_is_not_reopened_by_final_results() {
        let mut app = scanning_app();
        app.handle_key(key(KeyCode::Esc));
        assert!(matches!(app.view, View::DeviceList));
        assert!(app.cancel_scan, "leaving the picker must end its scan");
        // Not once, and not on a second delivery either.
        for _ in 0..2 {
            app.handle_msg(Msg::ScanResults(vec![disc("11:11:11:11:11:11", "Buds A")]));
            assert!(matches!(app.view, View::DeviceList));
        }
    }

    #[test]
    fn enter_pairs_mid_scan_and_suppresses_the_final_list() {
        let mut app = scanning_app();
        let cmd = app.handle_key(key(KeyCode::Enter));
        assert!(matches!(cmd, Some(Cmd::PairConnect { ref candidates, .. })
                if candidates == &["11:11:11:11:11:11"]));
        assert!(matches!(app.view, View::DeviceList));
        assert!(
            app.cancel_scan,
            "the queued pairing must not wait out the scan"
        );
        // The scan's own final list is dropped; the pairing runs next.
        app.handle_msg(Msg::ScanResults(vec![disc("11:11:11:11:11:11", "Buds A")]));
        assert!(matches!(app.view, View::DeviceList));
        // …and when that pairing fails, the picker comes back.
        app.handle_msg(Msg::PickerReopen(vec![disc("11:11:11:11:11:11", "Buds A")]));
        assert!(matches!(app.view, View::ScanResults { .. }));
    }

    /// The scan has ended and delivered its list, but the picker is still
    /// "busy" for a moment while the device list refreshes. Enter there used
    /// to arm a drop-the-next-list flag with no list coming, which then ate
    /// the pair-failure reopen: the log said "pick a device to retry, Esc to
    /// leave", no picker appeared, and Esc quit the app.
    #[test]
    fn a_failed_pairing_started_after_the_scan_ended_reopens_the_picker() {
        let mut app = scanning_app();
        let found = vec![disc("11:11:11:11:11:11", "Buds A")];
        app.handle_msg(Msg::ScanResults(found.clone()));
        assert!(app.busy.is_some(), "no OpDone yet");
        assert!(app.handle_key(key(KeyCode::Enter)).is_some());
        assert!(matches!(app.view, View::DeviceList));
        app.handle_msg(Msg::PickerReopen(found));
        assert!(matches!(app.view, View::ScanResults { .. }));
    }

    /// Same window, one step later: Enter on a picker that a failed pairing
    /// just reopened, before that operation has reported done.
    #[test]
    fn retrying_from_a_reopened_picker_can_reopen_it_again() {
        let mut app = scanning_app();
        let found = vec![disc("11:11:11:11:11:11", "Buds A")];
        app.handle_msg(Msg::ScanResults(found.clone()));
        app.handle_key(key(KeyCode::Enter));
        app.handle_msg(Msg::PickerReopen(found.clone()));
        assert!(app.busy.is_some());
        assert!(app.handle_key(key(KeyCode::Enter)).is_some());
        assert!(matches!(app.view, View::DeviceList));
        app.handle_msg(Msg::PickerReopen(found));
        assert!(matches!(app.view, View::ScanResults { .. }));
    }

    #[test]
    fn closing_an_idle_picker_stays_closed() {
        let mut app = scanning_app();
        app.handle_msg(Msg::ScanResults(vec![disc("11:11:11:11:11:11", "Buds A")]));
        app.handle_msg(Msg::OpDone);
        assert!(app.busy.is_none());
        app.handle_key(key(KeyCode::Esc));
        assert!(matches!(app.view, View::DeviceList));
        assert!(!app.quit);
        assert!(!app.cancel_scan, "no scan is running behind an idle picker");
    }

    /// One pair of earbuds advertising three addresses must be one row, and
    /// pairing it must hand the worker every address to try.
    #[test]
    fn picker_collapses_one_device_advertising_many_addresses() {
        let mut app = app_with_devices();
        app.begin("Scanning ~10s…");
        app.pending = 1;
        app.handle_msg(Msg::ScanStarted);
        app.handle_msg(Msg::Found(disc("40:7E:72:67:25:64", "Buds3 Pro")));
        app.handle_msg(Msg::Found(disc_le("7C:AF:C1:52:DC:A8", "Buds3 Pro")));
        app.handle_msg(Msg::Found(disc_le("A0:B0:BD:F3:BA:41", "Buds3 Pro")));
        app.handle_msg(Msg::Found(disc("78:C1:1D:12:D4:96", "Phone")));

        let groups = app.scan_groups();
        assert_eq!(groups.len(), 2, "three addresses, one device");
        assert_eq!(groups[0].macs.len(), 3);

        match app.handle_key(key(KeyCode::Enter)) {
            Some(Cmd::PairConnect {
                candidates, name, ..
            }) => {
                assert_eq!(name, "Buds3 Pro");
                assert_eq!(candidates.len(), 3, "worker gets every address to try");
            }
            _ => panic!("Enter should pair the highlighted group"),
        }
    }

    /// Navigation must step over rows, not over raw addresses — otherwise
    /// `j` appears to do nothing while the cursor walks a collapsed group.
    #[test]
    fn picker_navigation_steps_over_groups() {
        let mut app = app_with_devices();
        app.begin("Scanning ~10s…");
        app.pending = 1;
        app.handle_msg(Msg::ScanStarted);
        app.handle_msg(Msg::Found(disc("40:7E:72:67:25:64", "Buds3 Pro")));
        app.handle_msg(Msg::Found(disc_le("7C:AF:C1:52:DC:A8", "Buds3 Pro")));
        app.handle_msg(Msg::Found(disc("78:C1:1D:12:D4:96", "Phone")));

        app.handle_key(key(KeyCode::Char('j')));
        match app.handle_key(key(KeyCode::Enter)) {
            Some(Cmd::PairConnect { name, .. }) => assert_eq!(name, "Phone"),
            _ => panic!("one j should land on the second group"),
        }
    }

    #[test]
    fn doctor_key_works_with_no_device_selected() {
        let mut app = App::new();
        match app.handle_key(key(KeyCode::Char('d'))) {
            Some(Cmd::Doctor { device }) => assert!(device.is_none()),
            _ => panic!("d should run host-only diagnostics"),
        }
    }

    #[test]
    fn zoom_keys_ask_for_a_zoom_and_nothing_else() {
        let mut app = app_with_devices();
        for (code, want) in [
            (KeyCode::Char('+'), ZoomRequest::In),
            // Same key without Shift on most layouts.
            (KeyCode::Char('='), ZoomRequest::In),
            (KeyCode::Char('-'), ZoomRequest::Out),
            (KeyCode::Char('0'), ZoomRequest::Reset),
        ] {
            assert!(app.handle_key(key(code)).is_none());
            assert_eq!(app.zoom_request.take(), Some(want));
        }
        assert!(matches!(app.view, View::DeviceList));
        assert!(!app.quit);
    }

    #[test]
    fn zoom_feedback_replaces_itself_and_leaves_pinned_warnings_alone() {
        let mut app = app_with_devices();
        app.push_log("Pairing failed: Buds — pick a device".into(), Tone::Err);
        app.push_log("no audio sink: …".into(), Tone::Warn);
        for n in 1..=6 {
            app.note_zoom(format!("Zoom +{n}"));
        }
        let lines: Vec<&str> = app.log.iter().map(|(s, _, _)| s.as_str()).collect();
        assert_eq!(
            lines,
            vec![
                "Pairing failed: Buds — pick a device",
                "no audio sink: …",
                "Zoom +6"
            ]
        );
        // Even "limit reached" is the expiring kind.
        app.note_zoom("Zoom limit reached".into());
        assert!(
            app.log
                .iter()
                .any(|(s, tone, _)| s == "Zoom limit reached" && *tone == Tone::Info)
        );
        assert!(!app.log.iter().any(|(s, _, _)| s == "Zoom +6"));
    }

    #[test]
    fn terminal_zoom_chords_are_not_answered_twice() {
        let mut app = app_with_devices();
        for modifiers in [KeyModifiers::CONTROL, KeyModifiers::ALT] {
            for c in ['-', '=', '+', '0'] {
                app.handle_key(KeyEvent::new(KeyCode::Char(c), modifiers));
                assert_eq!(app.zoom_request, None, "{modifiers:?}-{c}");
            }
        }
        // Shift is how `+` is typed on most layouts.
        app.handle_key(KeyEvent::new(KeyCode::Char('+'), KeyModifiers::SHIFT));
        assert_eq!(app.zoom_request.take(), Some(ZoomRequest::In));
    }

    #[test]
    fn zoom_works_mid_operation_and_over_popups() {
        // Busy: the gate that drops unknown keys must not drop these.
        let mut app = app_with_devices();
        app.begin("Updating trust…");
        app.handle_key(key(KeyCode::Char('+')));
        assert_eq!(app.zoom_request.take(), Some(ZoomRequest::In));

        // The remove popup takes any key but `y` as "no" — except these.
        let mut app = app_with_devices();
        app.handle_key(key(KeyCode::Char('x')));
        app.handle_key(key(KeyCode::Char('-')));
        assert_eq!(app.zoom_request.take(), Some(ZoomRequest::Out));
        assert!(matches!(app.view, View::ConfirmRemove { .. }));

        // Over the help overlay, which stays up.
        let mut app = app_with_devices();
        app.handle_key(key(KeyCode::Char('?')));
        app.handle_key(key(KeyCode::Char('+')));
        assert_eq!(app.zoom_request.take(), Some(ZoomRequest::In));
        assert!(app.help);
    }

    #[test]
    fn zoom_keys_are_text_where_text_is_being_typed() {
        // A device name can contain a dash or a digit.
        let mut app = app_with_devices();
        app.handle_key(key(KeyCode::Char('/')));
        for c in ['-', '0', '+', '='] {
            app.handle_key(key(KeyCode::Char(c)));
        }
        assert_eq!(app.filter, "-0+=");
        assert_eq!(app.zoom_request, None);

        // And a PIN is made of digits.
        let mut app = app_with_devices();
        app.begin("Pairing…");
        app.handle_msg(Msg::PairPrompt {
            pin: true,
            passkey: String::new(),
        });
        app.handle_key(key(KeyCode::Char('0')));
        assert_eq!(app.zoom_request, None);
        match &app.view {
            View::PairPrompt { input, .. } => assert_eq!(input, "0"),
            _ => panic!("the prompt should still be up"),
        }
    }

    #[test]
    fn question_mark_toggles_the_help_popup() {
        let mut app = app_with_devices();
        assert!(app.handle_key(key(KeyCode::Char('?'))).is_none());
        assert!(app.help);
        app.handle_key(key(KeyCode::Char('?')));
        assert!(!app.help);
    }

    #[test]
    fn help_opens_while_busy() {
        // Exactly when it is needed most: mid-operation the border row is at
        // its shortest, so the dropped keys have to be reachable some way.
        let mut app = app_with_devices();
        app.begin("Scanning ~10s…");
        app.handle_key(key(KeyCode::Char('?')));
        assert!(app.help);
        app.handle_key(key(KeyCode::Esc));
        assert!(!app.help);
        assert!(!app.quit, "Esc should close the popup, not quit");
    }

    #[test]
    fn help_scrolls_while_busy_without_moving_the_hidden_cursor() {
        // j/k must reach the overlay, not the device list underneath it.
        let mut app = app_with_devices();
        app.handle_msg(Msg::Devices(vec![
            Device {
                mac: "AA:BB:CC:DD:EE:FF".into(),
                name: "A".into(),
                connected: false,
                trusted: false,
                battery: None,
            },
            Device {
                mac: "11:22:33:44:55:66".into(),
                name: "B".into(),
                connected: false,
                trusted: false,
                battery: None,
            },
        ]));
        app.begin("Scanning ~10s…");
        app.handle_key(key(KeyCode::Char('?')));
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.help_scroll, 1);
        assert_eq!(app.selected, 0, "the list behind the popup must not move");
        app.handle_key(key(KeyCode::Char('k')));
        assert_eq!(app.help_scroll, 0);
        app.handle_key(key(KeyCode::Char('G')));
        assert_eq!(app.help_scroll, u16::MAX, "renderer clamps this");
    }

    #[test]
    fn help_preserves_the_view_underneath() {
        // Opening help over a running scan must not drop the picker: its
        // items would stop accumulating and closing help would strand the
        // user on the device list.
        let mut app = scanning_app();
        app.handle_key(key(KeyCode::Char('?')));
        assert!(app.help);
        assert!(matches!(app.view, View::ScanResults { .. }));
        // Devices found while help is up still land in the picker.
        app.handle_msg(Msg::Found(disc("33:33:33:33:33:33", "Buds C")));
        app.handle_key(key(KeyCode::Char('?')));
        assert!(!app.help);
        match &app.view {
            View::ScanResults { items, .. } => assert_eq!(items.len(), 3),
            _ => panic!("should return to the picker it was opened over"),
        }
    }

    #[test]
    fn help_over_a_confirmation_does_not_answer_it() {
        // y/n belong to the overlay while it is up; the pending remove must
        // survive untouched.
        let mut app = app_with_devices();
        app.handle_key(key(KeyCode::Char('x')));
        assert!(matches!(app.view, View::ConfirmRemove { .. }));
        app.handle_key(key(KeyCode::Char('?')));
        assert!(app.handle_key(key(KeyCode::Char('y'))).is_none());
        assert!(matches!(app.view, View::ConfirmRemove { .. }));
        app.handle_key(key(KeyCode::Esc));
        assert!(!app.help);
        assert!(matches!(app.view, View::ConfirmRemove { .. }));
    }

    #[test]
    fn a_pairing_prompt_takes_the_screen_back_from_help() {
        let mut app = app_with_devices();
        app.begin("Pairing…");
        app.handle_key(key(KeyCode::Char('?')));
        assert!(app.help);
        app.handle_msg(Msg::PairPrompt {
            pin: false,
            passkey: "461829".into(),
        });
        assert!(!app.help, "the prompt blocks pairing until answered");
        assert!(matches!(app.view, View::PairPrompt { .. }));
    }

    #[test]
    fn question_mark_is_filter_text_not_a_shortcut() {
        let mut app = app_with_devices();
        app.handle_key(key(KeyCode::Char('/')));
        app.handle_key(key(KeyCode::Char('?')));
        assert_eq!(app.filter, "?");
        assert!(matches!(app.view, View::DeviceList));
    }

    #[test]
    fn help_does_not_hijack_a_pairing_prompt() {
        // A PIN can legitimately contain '?'; answering the prompt wins.
        let mut app = app_with_devices();
        app.begin("Pairing…");
        app.handle_msg(Msg::PairPrompt {
            pin: true,
            passkey: String::new(),
        });
        app.handle_key(key(KeyCode::Char('?')));
        assert!(matches!(app.view, View::PairPrompt { .. }));
        assert!(!app.help);
    }

    #[test]
    fn esc_while_busy_clears_filter_before_quitting() {
        let mut app = app_with_devices();
        app.handle_key(key(KeyCode::Char('/')));
        app.handle_key(key(KeyCode::Char('f')));
        app.handle_key(key(KeyCode::Enter));
        app.begin("Updating trust…");
        app.handle_key(key(KeyCode::Esc));
        assert!(!app.quit);
        assert!(app.filter.is_empty());
        app.handle_key(key(KeyCode::Esc));
        assert!(app.quit);
    }

    #[test]
    fn esc_on_pin_prompt_sends_cancel_not_a_pin() {
        let mut app = app_with_devices();
        app.begin("Pairing…");
        app.handle_msg(Msg::PairPrompt {
            pin: true,
            passkey: String::new(),
        });
        // Empty submit is a no-op, not an accidental cancel.
        assert!(app.handle_key(key(KeyCode::Enter)).is_none());
        assert!(matches!(app.view, View::PairPrompt { .. }));
        match app.handle_key(key(KeyCode::Esc)) {
            Some(Cmd::PairReply(ans)) => assert!(ans.is_empty()),
            other => panic!("expected empty PairReply, got {:?}", other.is_some()),
        }
    }
}
