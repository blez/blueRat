//! Thin wrappers around `bluetoothctl`, mirroring blue-tui.sh.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub mac: String,
    pub name: String,
    pub connected: bool,
    pub trusted: bool,
    /// Battery percentage, when the device reports one (usually only while
    /// connected).
    pub battery: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Discovered {
    pub mac: String,
    pub name: String,
    /// Public or random, which decides whether this address may be folded
    /// into a same-named group. Filled in by `fill_addr_kinds`; `Unknown`
    /// until then, and treated as stable (its own row) when it stays that way.
    pub addr: AddrKind,
    /// Advertises an LE Audio stream service. Filled in alongside `addr`;
    /// part of what marks two neighbouring addresses as buds of one set.
    pub le_audio: bool,
}

/// One physical device as offered in the scan picker. Modern earbuds announce
/// themselves on several addresses at once (a classic BR/EDR one plus rotating
/// LE private ones), all under the same name; pairing the wrong one yields a
/// connection with no audio sink. The picker shows one row per name and the
/// worker picks the address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredGroup {
    pub name: String,
    pub macs: Vec<String>,
}

/// How a device's address was assigned. Random addresses are LE-only; a
/// classic (audio-capable) radio always uses a public one.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum AddrKind {
    Public,
    Random,
    #[default]
    Unknown,
}

/// Which audio transport a device offers, as advertised in its UUID list.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum AudioKind {
    /// No audio profile at all (mouse, keyboard, phone).
    #[default]
    None,
    /// A2DP Audio Sink (0000110b) — classic audio. Works with any
    /// PipeWire/PulseAudio bluez backend.
    Classic,
    /// Only LE Audio (BAP) services, no A2DP. Routing these needs a kernel
    /// ISO socket *and* a BAP-capable session manager; without both, the
    /// device connects happily and no sink ever appears.
    LeAudioOnly,
}

impl AudioKind {
    /// Worth waiting on a sink for after connecting.
    pub fn routable(self) -> bool {
        !matches!(self, AudioKind::None)
    }
}

/// Live state of one device, from `bluetoothctl info`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Info {
    pub connected: bool,
    pub trusted: bool,
    /// Which audio transport the device offers, if any.
    pub audio: AudioKind,
    pub addr: AddrKind,
    /// Advertises LE Audio's stream service at all — weaker than
    /// `audio == LeAudioOnly`, and all an unpaired device may show yet.
    pub le_audio: bool,
    pub battery: Option<u8>,
}

/// An agent prompt raised during interactive pairing.
pub enum PairEvent {
    /// "Confirm passkey NNNNNN (yes/no)" — the string is the passkey, empty
    /// for generic yes/no authorization prompts.
    ConfirmPasskey(String),
    /// "Enter PIN code:" / "Enter passkey:".
    RequestPin,
}

/// PIDs of every helper process currently alive. Several can be at once (a
/// scan with a device lookup running inside it), so a single "current child"
/// slot is not enough — the lookup would overwrite the scan's entry and leave
/// the scan unkillable.
static CHILDREN: Mutex<Vec<u32>> = Mutex::new(Vec::new());

/// Keeps a child in `CHILDREN` for as long as it is alive. Create it right
/// after spawning and let it drop only once the child has been reaped.
struct Tracked(u32);

impl Tracked {
    /// Start a helper and register it in one step, under the same lock the
    /// exit path takes. Checking for shutdown, spawning and registering
    /// separately would leave a gap in which a helper starts just after the
    /// exit path has taken its list of what to kill — and outlives the app.
    fn spawn(cmd: &mut Command) -> std::io::Result<(Child, Self)> {
        let mut pids = CHILDREN.lock().unwrap_or_else(|e| e.into_inner());
        if SHUTDOWN.load(Ordering::SeqCst) {
            return Err(std::io::Error::other("shutting down"));
        }
        let child = cmd.spawn()?;
        pids.push(child.id());
        let tracked = Tracked(child.id());
        Ok((child, tracked))
    }
}

impl Drop for Tracked {
    fn drop(&mut self) {
        let mut pids = CHILDREN.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = pids.iter().position(|p| *p == self.0) {
            pids.swap_remove(i);
        }
    }
}

/// Kill every helper still running. Called on exit, where the worker gets no
/// further turn to clean up after itself: without it a scan keeps the adapter
/// in discovery mode, and a connect keeps paging, after the app is gone.
pub fn kill_running_children() {
    let pids: Vec<String> = {
        let pids = CHILDREN.lock().unwrap_or_else(|e| e.into_inner());
        // Under the lock, so no helper can start between this and the list
        // being taken. The worker keeps running until the process is gone
        // and would otherwise go on to its next step (the next address of a
        // pairing, the relist after an op).
        SHUTDOWN.store(true, Ordering::SeqCst);
        pids.iter().map(u32::to_string).collect()
    };
    if !pids.is_empty() {
        let _ = Command::new("kill").args(&pids).status();
    }
}

/// Set on the way out; no helper is started after it. See
/// `kill_running_children` and `Tracked::spawn`.
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

fn shutting_down() -> bool {
    SHUTDOWN.load(Ordering::SeqCst)
}

/// How long a question to bluetoothd may take. A healthy daemon answers in
/// milliseconds; one that is down or wedged never does, and bluetoothctl
/// then waits for it indefinitely.
const QUERY_TIMEOUT: Duration = Duration::from_secs(5);
/// How long an action (connect, pair, …) may take. It has to outlast BlueZ's
/// own limit for paging a device, which is about 25 s.
const ACTION_TIMEOUT: Duration = Duration::from_secs(45);
/// Present in the error text of every timed-out call; see `is_timeout`.
const TIMEOUT_MARK: &str = "did not answer within";

/// Did this error come from a call that was cut off, rather than one that
/// answered with a failure? Retrying or trying an alternative spelling is
/// pointless then — each attempt would only wait out the full limit again.
pub fn is_timeout(err: &str) -> bool {
    err.contains(TIMEOUT_MARK)
}

/// Ask the daemon something through `bin`. A healthy daemon answers at once,
/// so running out of time here means it is not there to answer.
fn query(bin: &str, args: &[&str]) -> (bool, String, String) {
    let (ok, out, mut err) = run(bin, args, QUERY_TIMEOUT);
    if is_timeout(&err) {
        err.push_str(" — is bluetoothd running? (systemctl status bluetooth)");
    }
    (ok, out, err)
}

/// Ask bluetoothctl something; returns (exit success, stdout, stderr).
///
/// The output is cleaned of colour codes here, once, rather than in each
/// parser: bluetoothctl colours some lines even through a pipe (a connected
/// device comes back wrapped in a grey SGR pair), and any parser that forgot
/// would silently stop matching on exactly those.
fn btctl(args: &[&str]) -> (bool, String, String) {
    let (ok, out, err) = query("bluetoothctl", args);
    (ok, clean_output(&out), clean_output(&err))
}

/// Have bluetoothctl do something that involves the radio.
fn btctl_action(args: &[&str]) -> (bool, String, String) {
    let (ok, out, err) = run("bluetoothctl", args, ACTION_TIMEOUT);
    (ok, clean_output(&out), clean_output(&err))
}

/// Run a helper to completion, or kill it once `timeout` has passed.
/// Returns (exit success, stdout, stderr); a timeout reads as a failure whose
/// stderr satisfies `is_timeout`.
fn run(bin: &str, args: &[&str], timeout: Duration) -> (bool, String, String) {
    let (mut child, _tracked) = match Tracked::spawn(
        Command::new(bin)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    ) {
        Ok(started) => started,
        Err(e) => return (false, String::new(), e.to_string()),
    };
    // Drain both pipes while waiting, not after: output larger than a pipe
    // buffer (BlueZ's object tree easily is) would otherwise block the child
    // until the timeout and turn a good answer into a failure.
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    match wait_within(&mut child, timeout) {
        Ok(Some(ok)) => (ok, collect(stdout), collect(stderr)),
        // The readers are left to finish on their own rather than joined: if
        // anything else still holds the pipe, joining would wait on it and
        // undo the very limit that just fired.
        Ok(None) => (
            false,
            String::new(),
            format!("{bin} {TIMEOUT_MARK} {}s", timeout.as_secs_f32()),
        ),
        Err(e) => (false, String::new(), format!("{bin}: {e}")),
    }
}

fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    })
}

fn collect(reader: thread::JoinHandle<Vec<u8>>) -> String {
    String::from_utf8_lossy(&reader.join().unwrap_or_default()).into_owned()
}

/// Wait for a child to exit: Ok(Some(success)) when it did, Ok(None) when it
/// had to be killed for outliving `timeout`, Err when it could not even be
/// polled (also killed). In every case it has been reaped.
fn wait_within(child: &mut Child, timeout: Duration) -> std::io::Result<Option<bool>> {
    let deadline = Instant::now() + timeout;
    // Most calls finish in a few milliseconds; back off only for slow ones.
    let mut nap = Duration::from_millis(1);
    loop {
        let stop = match child.try_wait() {
            Ok(Some(status)) => return Ok(Some(status.success())),
            Ok(None) if Instant::now() < deadline => {
                thread::sleep(nap);
                nap = (nap * 2).min(Duration::from_millis(20));
                continue;
            }
            Ok(None) => Ok(None),
            // Not a timeout, and must not be reported as one.
            Err(e) => Err(e),
        };
        let _ = child.kill();
        let _ = child.wait();
        return stop;
    }
}

/// First non-empty diagnostic out of stderr/stdout, else a generic hint.
fn error_text(parts: &[&str]) -> String {
    parts
        .iter()
        .map(|s| s.trim())
        .find(|s| !s.is_empty())
        .unwrap_or("bluetoothctl failed (is bluetoothd running?)")
        .to_string()
}

fn has_device_lines(out: &str) -> bool {
    out.lines().any(|l| parse_device_line(l).is_some())
}

/// Paired-device listing with a fallback for older bluez, where the command
/// is `paired-devices` instead of `devices Paired`.
fn list_paired_output() -> Result<String, String> {
    let (ok, out, err) = btctl(&["devices", "Paired"]);
    if ok {
        // Some older bluetoothctl versions exit 0 while not understanding the
        // filter; if we got no device lines, cross-check the legacy command.
        if !has_device_lines(&out) {
            let (ok2, out2, _) = btctl(&["paired-devices"]);
            if ok2 && has_device_lines(&out2) {
                return Ok(out2);
            }
        }
        return Ok(out);
    }
    // A daemon that did not answer won't answer the legacy spelling either.
    if is_timeout(&err) {
        return Err(err);
    }
    let (ok2, out2, err2) = btctl(&["paired-devices"]);
    if ok2 {
        return Ok(out2);
    }
    Err(error_text(&[&err, &err2, &out, &out2]))
}

/// Power the adapter on if it isn't already. Cheap; run before radio ops.
pub fn adapter_up() -> Result<(), String> {
    let (ok, show, err) = btctl(&["show"]);
    if !ok {
        return Err(format!(
            "Bluetooth adapter unavailable: {}",
            error_text(&[&err, &show])
        ));
    }
    if show.contains("Powered: yes") {
        return Ok(());
    }
    let (ok2, out2, err2) = btctl_action(&["power", "on"]);
    if !ok2 {
        return Err(format!(
            "Failed to power on adapter (rfkill blocked?): {}",
            error_text(&[&err2, &out2])
        ));
    }
    Ok(())
}

/// Live state for a MAC. Err means the query itself failed — callers must
/// not treat that as "disconnected".
pub fn info(mac: &str) -> Result<Info, String> {
    Ok(parse_info(&info_raw(mac)?))
}

/// Raw `bluetoothctl info` output for the details popup.
pub fn info_raw(mac: &str) -> Result<String, String> {
    let (ok, out, err) = btctl(&["info", mac]);
    if !ok {
        return Err(error_text(&[&err, &out]));
    }
    Ok(out)
}

fn parse_info(out: &str) -> Info {
    Info {
        connected: out.contains("Connected: yes"),
        trusted: out.contains("Trusted: yes"),
        audio: parse_audio_kind(out),
        addr: parse_addr_kind(out),
        le_audio: out.contains(LE_AUDIO_SINK_UUIDS[0]),
        battery: parse_battery(out),
    }
}

/// Services an LE Audio *sink* hosts. A Unicast Server (earbuds, speaker)
/// publishes both: ASCS to carry the stream and PACS to describe what it can
/// play. bluetoothctl truncates long names to a fixed column
/// ("Published Audio Capabil.."), so these are matched as prefixes.
///
/// Requiring both matters: phones and watches advertise LE Audio *client*
/// services (Common Audio, Call Control, Media Control) without being able to
/// play anything, and treating those as audio sinks makes every connect wait
/// out the sink poll for nothing.
const LE_AUDIO_SINK_UUIDS: [&str; 2] = ["Audio Stream Control", "Published Audio Capabil"];

/// A2DP beats LE Audio when a device offers both: classic audio needs no
/// experimental kernel support, so it is the transport that actually works.
fn parse_audio_kind(out: &str) -> AudioKind {
    if out.contains("Audio Sink") {
        return AudioKind::Classic;
    }
    if LE_AUDIO_SINK_UUIDS.iter().all(|u| out.contains(u)) {
        return AudioKind::LeAudioOnly;
    }
    AudioKind::None
}

/// "Device AA:BB:CC:DD:EE:FF (public)" → Public.
fn parse_addr_kind(out: &str) -> AddrKind {
    let Some(line) = out.lines().find(|l| l.starts_with("Device ")) else {
        return AddrKind::Unknown;
    };
    if line.contains("(public)") {
        AddrKind::Public
    } else if line.contains("(random)") {
        AddrKind::Random
    } else {
        AddrKind::Unknown
    }
}

/// "Battery Percentage: 0x50 (80)" → 80.
fn parse_battery(out: &str) -> Option<u8> {
    let line = out.lines().find(|l| l.contains("Battery Percentage"))?;
    let inside = line.rsplit('(').next()?.split(')').next()?;
    inside.trim().parse().ok()
}

pub fn paired_devices() -> Result<Vec<Device>, String> {
    let pairs: Vec<(String, String)> = list_paired_output()?
        .lines()
        .filter_map(parse_device_line)
        .collect();

    // Two whole-list queries beat one `info` subprocess per device.
    // A timeout here must end the listing: the fallback below would repeat
    // it once per device.
    let (okc, conn, errc) = btctl(&["devices", "Connected"]);
    if is_timeout(&errc) {
        return Err(errc);
    }
    let (okt, trust, errt) = btctl(&["devices", "Trusted"]);
    if is_timeout(&errt) {
        return Err(errt);
    }
    let mut devices: Vec<Device> = if okc && okt {
        let connected: Vec<String> = conn
            .lines()
            .filter_map(parse_device_line)
            .map(|(mac, _)| mac)
            .collect();
        let trusted: Vec<String> = trust
            .lines()
            .filter_map(parse_device_line)
            .map(|(mac, _)| mac)
            .collect();
        pairs
            .into_iter()
            .map(|(mac, name)| Device {
                connected: connected.contains(&mac),
                trusted: trusted.contains(&mac),
                mac,
                name,
                battery: None,
            })
            .collect()
    } else {
        // Older bluez without `devices <filter>`: one info call per device.
        let mut devices = Vec::with_capacity(pairs.len());
        for (mac, name) in pairs {
            let i = match info(&mac) {
                Ok(i) => i,
                // Unanswered: every remaining device would wait as long.
                Err(e) if is_timeout(&e) => return Err(e),
                Err(_) => Info::default(),
            };
            devices.push(Device {
                mac,
                name,
                connected: i.connected,
                trusted: i.trusted,
                battery: i.battery,
            });
        }
        devices
    };

    // Battery is only reported while connected; one extra info call per
    // connected device (usually 0-2) is cheap.
    for d in devices.iter_mut().filter(|d| d.connected) {
        if d.battery.is_some() {
            continue;
        }
        match info(&d.mac) {
            Ok(i) => d.battery = i.battery,
            Err(e) if is_timeout(&e) => break,
            Err(_) => {}
        }
    }
    Ok(devices)
}

/// Set by the UI to end a running scan early; see `cancel_scan`.
static SCAN_CANCEL: AtomicBool = AtomicBool::new(false);

/// End the running scan as soon as possible. Safe to call when none is
/// running: the request is forgotten when the next scan is set up.
pub fn cancel_scan() {
    SCAN_CANCEL.store(true, Ordering::SeqCst);
}

/// Forget any earlier cancel request. Call once when a scan operation
/// begins — before the picker opens, so a cancel issued from the picker while
/// the scan is still being prepared is not lost.
pub fn scan_reset() {
    SCAN_CANCEL.store(false, Ordering::SeqCst);
}

fn scan_cancelled() -> bool {
    SCAN_CANCEL.load(Ordering::SeqCst)
}

/// Live scan: runs `bluetoothctl --timeout <secs> scan on` and reports
/// discovered unpaired named devices as their lines stream in. Blocks until
/// the scan ends. Ok(false) when it was cut short by `cancel_scan` (or the
/// app is exiting); Err when the scan could not be started at all, which
/// must not pass for a scan that found nothing.
pub fn scan_live(secs: u32, mut on_found: impl FnMut(Discovered)) -> Result<bool, String> {
    if scan_cancelled() || shutting_down() {
        return Ok(false);
    }
    let paired = paired_macs().unwrap_or_default();

    // bluetoothctl block-buffers its output when it is not a terminal, so
    // through a plain pipe every find arrives in one burst when the scan
    // ends — the "live" picker would sit empty for the whole scan. `stdbuf`
    // (coreutils) makes it flush per line; without it, fall back to the
    // burst rather than fail.
    let secs_arg = secs.to_string();
    let plain = ["bluetoothctl", "--timeout", secs_arg.as_str(), "scan", "on"];
    let line_buffered = [&["stdbuf", "-oL"], &plain[..]].concat();
    let mut last_error = String::from("could not start bluetoothctl");
    for (argv, is_wrapper) in [(&line_buffered[..], true), (&plain[..], false)] {
        // A first attempt that was killed (cancel, exit) must not be
        // mistaken for a broken wrapper and started over.
        if scan_cancelled() || shutting_down() {
            return Ok(false);
        }
        match scan_attempt(argv, secs, &paired, &scan_cancelled, &mut on_found) {
            // Could not be started (for the wrapper: usually not installed).
            Err(e) => last_error = format!("could not start {}: {e}", argv[0]),
            // A stdbuf that exists but cannot work (no libstdbuf.so) exits
            // at once with nothing read — that is not a scan that found
            // nothing, so run the plain one instead.
            Ok(end) if is_wrapper && end.died_at_once => {}
            Ok(end) => return Ok(end.completed && !scan_cancelled()),
        }
    }
    Err(last_error)
}

struct ScanEnd {
    /// Ran until bluetoothctl ended it, rather than being cancelled.
    completed: bool,
    /// Exited with an error almost immediately, without a line of output.
    died_at_once: bool,
}

/// One run of the scan command. Err when it could not be started.
fn scan_attempt(
    argv: &[&str],
    secs: u32,
    paired: &[String],
    cancelled: &impl Fn() -> bool,
    on_found: &mut impl FnMut(Discovered),
) -> std::io::Result<ScanEnd> {
    let (mut child, _tracked) = Tracked::spawn(
        Command::new(argv[0])
            .args(&argv[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null()),
    )?;
    let started = Instant::now();

    // Lines arrive over a channel so this loop can also watch the clock and
    // the cancel flag; a blocking read could do neither.
    let (tx, rx) = mpsc::channel::<String>();
    match child.stdout.take() {
        Some(stdout) => {
            thread::spawn(move || {
                let mut reader = BufReader::new(stdout);
                let mut raw = Vec::new();
                loop {
                    raw.clear();
                    match reader.read_until(b'\n', &mut raw) {
                        Ok(0) | Err(_) => break,
                        // Device names are arbitrary bytes; an undecodable
                        // one must not end the whole scan.
                        Ok(_) => {
                            if tx.send(String::from_utf8_lossy(&raw).into_owned()).is_err() {
                                break;
                            }
                        }
                    }
                }
            });
        }
        None => drop(tx),
    }

    // bluetoothctl ends the scan itself after `secs`; the margin only
    // matters when it is stuck.
    let deadline = started + Duration::from_secs(u64::from(secs) + 5);
    let mut completed = true;
    let mut lines = 0usize;
    loop {
        if cancelled() {
            completed = false;
            let _ = child.kill();
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            break;
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(line) => {
                lines += 1;
                if let Some((mac, name)) = parse_scan_event(&line)
                    && discoverable(paired, &mac, &name)
                {
                    on_found(Discovered {
                        mac,
                        name,
                        addr: AddrKind::Unknown,
                        le_audio: false,
                    });
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    // An error *exit*, specifically: a child that was killed has no exit
    // code, and being killed says nothing about whether it could work.
    let error_exit = child
        .wait()
        .is_ok_and(|status| status.code().is_some_and(|code| code != 0));
    Ok(ScanEnd {
        completed,
        died_at_once: completed
            && error_exit
            && lines == 0
            && started.elapsed() < Duration::from_secs(2),
    })
}

/// "[NEW] Device <mac> <name>" or "[CHG] Device <mac> Name: <name>" →
/// (mac, name). ANSI escapes and control characters are stripped first.
fn parse_scan_event(line: &str) -> Option<(String, String)> {
    let clean = strip_ansi(line);
    let clean = clean.trim();
    let is_new = clean.contains("[NEW]");
    let is_chg = clean.contains("[CHG]");
    if !is_new && !is_chg {
        return None;
    }
    // Anchor on the "] Device " that follows the [NEW]/[CHG] tag — a plain
    // split on "Device " would also fire inside names like "My Device Pro".
    let rest = &clean[clean.find("] Device ")? + "] Device ".len()..];
    let (mac, tail) = rest.split_once(' ')?;
    if is_chg {
        let name = tail.strip_prefix("Name: ")?;
        return Some((mac.to_string(), name.to_string()));
    }
    Some((mac.to_string(), tail.to_string()))
}

/// Remove ANSI escape sequences and stray control characters.
fn strip_ansi(s: &str) -> String {
    let mut carry = s.to_string();
    strip_ansi_stream(&mut carry)
}

/// Streaming `strip_ansi`: consumes `carry`, returns the cleaned text, and
/// leaves a trailing incomplete escape sequence back in `carry` so a code
/// split across two reads still gets stripped once the rest arrives.
fn strip_ansi_stream(carry: &mut String) -> String {
    strip_escapes(carry, |c| !c.is_control())
}

/// A whole command's output with escape sequences and stray control
/// characters removed but its shape kept: newlines separate the records the
/// parsers split on, and tabs are the indentation the details popup shows.
pub fn clean_output(s: &str) -> String {
    let mut carry = s.to_string();
    // Whatever is left in `carry` is an escape sequence cut off by the end
    // of the output: nothing worth keeping.
    strip_escapes(&mut carry, |c| c == '\n' || c == '\t' || !c.is_control())
}

/// Remove CSI escape sequences, keeping the other characters `keep` accepts.
/// An incomplete trailing sequence is left in `carry`.
fn strip_escapes(carry: &mut String, keep: impl Fn(char) -> bool) -> String {
    let s = std::mem::take(carry);
    let mut out = String::with_capacity(s.len());
    let mut chars = s.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if c == '\x1b' {
            match chars.peek() {
                // Skip a CSI sequence: parameter and intermediate bytes
                // (0x20–0x3F), then one final byte (0x40–0x7E).
                Some((_, '[')) => {
                    chars.next();
                    let mut ended = false;
                    while let Some(&(_, e)) = chars.peek() {
                        match e {
                            '\x20'..='\x3f' => {
                                chars.next();
                            }
                            '\x40'..='\x7e' => {
                                chars.next();
                                ended = true;
                                break;
                            }
                            // Anything else — a newline, say — cannot be
                            // part of the sequence: it was malformed. Stop
                            // here and leave that character to be handled
                            // normally. Skipping on to "the next letter"
                            // would swallow the line break and the start of
                            // the next record with it.
                            _ => {
                                ended = true;
                                break;
                            }
                        }
                    }
                    // Ran out of input mid-sequence: the rest may follow.
                    if !ended {
                        *carry = s[i..].to_string();
                        break;
                    }
                }
                // Input ends right at the ESC — sequence may continue in the
                // next chunk.
                None => {
                    *carry = s[i..].to_string();
                    break;
                }
                Some(_) => {} // lone ESC before ordinary text: drop it
            }
        } else if keep(c) {
            out.push(c);
        }
    }
    out
}

/// Longest a pairing session may go without reaching a verdict or a prompt
/// before it is abandoned — whether or not bluetoothctl keeps printing other
/// things meanwhile. BlueZ gives up on an unanswered pairing well within
/// this, so it only ends sessions that are genuinely stuck.
const PAIR_STALL: Duration = Duration::from_secs(90);

/// How an interactive pairing session ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairOutcome {
    Paired,
    /// The device, BlueZ or the user said no.
    Refused,
    /// No verdict within `PAIR_STALL`. Not a property of this address:
    /// trying the device's other addresses would stall the same way.
    Stalled,
}

/// Interactive pairing session that can answer BlueZ agent prompts (passkey
/// confirmation, PIN entry) via the `respond` callback. Returns Ok(success);
/// Err means the session could not be started (caller may fall back to the
/// one-shot `pair`).
pub fn pair_interactive(
    mac: &str,
    mut respond: impl FnMut(PairEvent) -> Option<String>,
) -> Result<PairOutcome, String> {
    let (mut child, _tracked) = Tracked::spawn(
        Command::new("bluetoothctl")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null()),
    )
    .map_err(|e| e.to_string())?;
    let (Some(mut stdin), Some(mut stdout)) = (child.stdin.take(), child.stdout.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("no pipes to bluetoothctl".into());
    };
    let _ = writeln!(stdin, "pair {mac}");

    // Output arrives over a channel so the loop below can give up on a
    // session that has gone silent; a blocking read would wait forever.
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    thread::spawn(move || {
        let mut buf = [0u8; 512];
        loop {
            match stdout.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    // Time allowed to reach the next verdict or prompt. It restarts whenever
    // the user answers one, so reading a passkey is never rushed.
    let mut deadline = Instant::now() + PAIR_STALL;

    // `clean` accumulates ANSI-stripped output; each chunk is stripped once
    // (a code split across reads waits in `carry`) instead of re-stripping
    // the whole session on every read. Answered prompts clear it so the same
    // prompt can't match twice.
    let mut clean = String::new();
    let mut carry = String::new();
    let mut success = false;
    // End the session by force rather than with "quit".
    let mut cancelled = false;
    let mut stalled = false;
    loop {
        let chunk = match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(chunk) => chunk,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            // Neither a verdict nor a prompt for too long: it is stuck.
            Err(mpsc::RecvTimeoutError::Timeout) => {
                stalled = true;
                break;
            }
        };
        carry.push_str(&String::from_utf8_lossy(&chunk));
        clean.push_str(&strip_ansi_stream(&mut carry));
        if clean.contains("Pairing successful") || clean.contains("AlreadyExists") {
            success = true;
            break;
        }
        if ["Failed to pair", "Authentication", "not available"]
            .iter()
            .any(|m| clean.contains(m))
        {
            break;
        }
        if clean.contains("Confirm passkey") && clean.contains("(yes/no)") {
            let pk = extract_passkey(&clean).unwrap_or_default();
            let ans = respond(PairEvent::ConfirmPasskey(pk)).unwrap_or_else(|| "no".into());
            let _ = writeln!(stdin, "{ans}");
            clean.clear();
            deadline = Instant::now() + PAIR_STALL;
        } else if clean.contains("(yes/no)") {
            let ans =
                respond(PairEvent::ConfirmPasskey(String::new())).unwrap_or_else(|| "no".into());
            let _ = writeln!(stdin, "{ans}");
            clean.clear();
            deadline = Instant::now() + PAIR_STALL;
        } else if clean.contains("Enter PIN code") || clean.contains("Enter passkey") {
            match respond(PairEvent::RequestPin) {
                Some(ans) if !ans.is_empty() => {
                    let _ = writeln!(stdin, "{ans}");
                    clean.clear();
                    deadline = Instant::now() + PAIR_STALL;
                }
                // Cancelled. bluetoothctl is sitting at an agent prompt that
                // would swallow "quit" as the PIN, so end the session by
                // force instead.
                _ => {
                    cancelled = true;
                    break;
                }
            }
        }
        // A pathological session (endless [CHG] chatter, never a prompt)
        // must not grow the buffer forever; the markers we look for always
        // sit in the recent tail.
        if clean.len() > 16 * 1024 {
            let target = clean.len() - 4096;
            let cut = match clean[..target].rfind('\n') {
                Some(i) => i + 1,
                None => {
                    let mut c = target;
                    while !clean.is_char_boundary(c) {
                        c -= 1;
                    }
                    c
                }
            };
            clean.drain(..cut);
        }
    }
    if cancelled || stalled {
        let _ = child.kill();
    } else {
        let _ = writeln!(stdin, "quit");
    }
    // The reader thread keeps draining stdout until bluetoothctl exits, so a
    // still-chatty session can't block on a full pipe. The reap is bounded
    // all the same: a session that ignores "quit" is killed.
    drop(stdin);
    let _ = wait_within(&mut child, Duration::from_secs(3));
    Ok(if success {
        PairOutcome::Paired
    } else if stalled {
        PairOutcome::Stalled
    } else {
        PairOutcome::Refused
    })
}

/// Digits following "Confirm passkey".
fn extract_passkey(text: &str) -> Option<String> {
    let after = text.split("Confirm passkey").nth(1)?;
    let digits: String = after
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    (!digits.is_empty()).then_some(digits)
}

/// MACs of all paired devices.
fn paired_macs() -> Result<Vec<String>, String> {
    Ok(list_paired_output()?
        .lines()
        .filter_map(parse_device_line)
        .map(|(mac, _)| mac)
        .collect())
}

/// Worth offering in the scan picker: not already paired, and carrying a
/// real name rather than its own MAC.
fn discoverable(paired: &[String], mac: &str, name: &str) -> bool {
    !paired.iter().any(|p| p == mac) && !name_is_mac(name, mac)
}

/// Discovered devices that aren't paired and have a real name.
pub fn discovered_unpaired() -> Result<Vec<Discovered>, String> {
    let paired = paired_macs()?;
    let (ok, all, err) = btctl(&["devices"]);
    if !ok {
        return Err(error_text(&[&err, &all]));
    }
    Ok(all
        .lines()
        .filter_map(parse_device_line)
        .filter(|(mac, name)| discoverable(&paired, mac, name))
        .map(|(mac, name)| Discovered {
            mac,
            name,
            addr: AddrKind::Unknown,
            le_audio: false,
        })
        .collect())
}

/// Collapse the addresses of one physical device into a single pickable row,
/// keeping first-seen order. One pair of earbuds routinely advertises three or
/// four addresses at once; showing them all invites pairing the one that
/// carries no audio.
///
/// Sharing a name is not enough to be the same device — two identical headsets
/// in one room announce the same name. So a row folds in:
/// - rotating LE (random) addresses, which are never a device of their own;
/// - a second fixed address only when it looks like the other bud of the same
///   set (see `same_set`).
///
/// Any other stable address starts its own row and stays pairable in its own
/// right.
pub fn group_discovered(items: &[Discovered]) -> Vec<DiscoveredGroup> {
    let mut groups: Vec<DiscoveredGroup> = Vec::new();
    // Parallel to `groups`: the first stable address each row owns, if any.
    let mut anchor: Vec<Option<&Discovered>> = Vec::new();
    for d in items {
        // An address already listed is the same address, whatever else it
        // would qualify for — check that before anything can split it off.
        if groups.iter().any(|g| g.macs.contains(&d.mac)) {
            continue;
        }
        let stable = d.addr != AddrKind::Random;
        let key = d.name.trim();
        let slot = groups
            .iter()
            .enumerate()
            .find(|(i, g)| {
                g.name.trim().eq_ignore_ascii_case(key)
                    && match (anchor[*i], stable) {
                        (Some(first), true) => same_set(first, d),
                        _ => true,
                    }
            })
            .map(|(i, _)| i);
        match slot {
            Some(i) => {
                groups[i].macs.push(d.mac.clone());
                if stable && anchor[i].is_none() {
                    anchor[i] = Some(d);
                }
            }
            None => {
                groups.push(DiscoveredGroup {
                    name: d.name.clone(),
                    macs: vec![d.mac.clone()],
                });
                anchor.push(stable.then_some(d));
            }
        }
    }
    groups
}

/// Are these two addresses the buds of one set? Judged conservatively, since
/// a wrong yes hides a device the user may want to pick:
/// - both are known to be fixed (public) addresses — nothing is assumed about
///   an address whose kind could not be read;
/// - they are neighbours (`same_unit`);
/// - at least one advertises LE Audio. That is what such a set is: one bud
///   carrying classic audio, the other LE Audio only. Two keyboards or
///   speakers bought together can be numbered just as close, and are two
///   devices.
fn same_set(a: &Discovered, b: &Discovered) -> bool {
    a.addr == AddrKind::Public
        && b.addr == AddrKind::Public
        && same_unit(&a.mac, &b.mac)
        && (a.le_audio || b.le_audio)
}

/// Do two addresses differ only in the last octet? The buds of a set are
/// numbered that close together.
pub fn same_unit(a: &str, b: &str) -> bool {
    match (a.rsplit_once(':'), b.rsplit_once(':')) {
        (Some((a, _)), Some((b, _))) => a.eq_ignore_ascii_case(b),
        _ => false,
    }
}

/// Look up each entry's address kind — one `bluetoothctl info` per address,
/// so it runs on the worker when a discovered list is assembled, never on the
/// UI thread. Without it every address looks stable and nothing groups.
pub fn fill_addr_kinds(items: &mut [Discovered]) {
    for d in items.iter_mut() {
        // Only ever runs on behalf of the scan picker; once the user has
        // left it, the remaining lookups are just time the UI stays locked.
        if scan_cancelled() {
            break;
        }
        if d.addr != AddrKind::Unknown {
            continue;
        }
        match info(&d.mac) {
            Ok(i) => {
                d.addr = i.addr;
                d.le_audio = i.le_audio;
            }
            // The daemon stopped answering; asking about the rest would
            // only wait out the limit once per address.
            Err(e) if is_timeout(&e) => break,
            Err(_) => {}
        }
    }
}

/// Order one group's addresses best-first for pairing. Costs one `info` call
/// per address, so it runs at pair time on a single group — never during the
/// scan.
pub fn rank_candidates(macs: &[String]) -> Vec<String> {
    let mut silent = false;
    let mut scored: Vec<(u8, usize, String)> = macs
        .iter()
        .enumerate()
        .map(|(i, mac)| {
            // Once the daemon has gone quiet, rank the rest as unknown
            // rather than wait out the limit for each.
            let info = if silent {
                Info::default()
            } else {
                info(mac).unwrap_or_else(|e| {
                    silent = is_timeout(&e);
                    Info::default()
                })
            };
            (candidate_rank(info.audio, info.addr), i, mac.clone())
        })
        .collect();
    // Stable on rank ties: keep discovery order as the tiebreak.
    scored.sort_by_key(|(rank, i, _)| (*rank, *i));
    scored.into_iter().map(|(_, _, mac)| mac).collect()
}

/// Lower is better. An unpaired classic device often hasn't been SDP-probed
/// yet and so advertises no UUIDs at all — a public address with no known
/// audio profile still outranks a confirmed LE-only one, because LE Audio
/// needs host support that classic audio does not.
fn candidate_rank(audio: AudioKind, addr: AddrKind) -> u8 {
    match (audio, addr) {
        (AudioKind::Classic, _) => 0,
        (AudioKind::None, AddrKind::Public) => 1,
        (AudioKind::LeAudioOnly, AddrKind::Public) => 2,
        (AudioKind::LeAudioOnly, _) => 3,
        (AudioKind::None, _) => 4,
    }
}

pub fn connect(mac: &str) -> bool {
    btctl_action(&["connect", mac]).0
}

/// A2DP Audio Sink — the profile that carries classic playback.
const A2DP_SINK_UUID: &str = "0000110b-0000-1000-8000-00805f9b34fb";
/// Hands-Free — the profile behind a headset's microphone mode.
const HFP_UUID: &str = "0000111e-0000-1000-8000-00805f9b34fb";

/// What BlueZ's object tree says about one device's audio link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioLink {
    /// D-Bus object path, e.g. `/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF`.
    pub path: String,
    /// A media transport exists, i.e. an audio profile is really connected.
    /// "Connected" alone does not say that: any link counts, including an
    /// LE one or another app's serial connection.
    pub transport: bool,
}

/// Look a device up in BlueZ's object tree. None when `busctl` is missing or
/// the device is unknown — callers then fall back to plain `bluetoothctl`.
pub fn audio_link(mac: &str) -> Option<AudioLink> {
    audio_link_checked(mac).ok().flatten()
}

/// `audio_link`, but an unanswered query is an Err rather than "unknown", for
/// callers that would otherwise keep asking.
fn audio_link_checked(mac: &str) -> Result<Option<AudioLink>, String> {
    let (ok, out, err) = query("busctl", &["--system", "--list", "tree", "org.bluez"]);
    if is_timeout(&err) {
        return Err(err);
    }
    Ok(if ok {
        parse_audio_link(&out, mac)
    } else {
        None
    })
}

/// From `busctl --list tree org.bluez` (one object path per line).
fn parse_audio_link(tree: &str, mac: &str) -> Option<AudioLink> {
    let node = format!("dev_{}", mac.replace(':', "_").to_ascii_uppercase());
    // Exact last component: `dev_…_41` must not match a path that merely
    // contains it.
    let mut links = tree
        .lines()
        .map(str::trim)
        .filter(|l| l.rsplit('/').next() == Some(node.as_str()))
        .map(|path| {
            let below = format!("{path}/");
            let transport = tree.lines().map(str::trim).any(|l| {
                l.strip_prefix(&below)
                    .and_then(|rest| rest.rsplit('/').next())
                    .is_some_and(is_transport_node)
            });
            AudioLink {
                path: path.to_string(),
                transport,
            }
        });
    // A device known to two adapters has a node under each; the one with a
    // transport is the live one. Otherwise the first, as bluetoothctl lists.
    let first = links.next()?;
    if first.transport {
        return Some(first);
    }
    Some(links.find(|l| l.transport).unwrap_or(first))
}

/// Media transports are published as `fd<N>` under the device (or under one
/// of its `sep<N>` endpoints).
fn is_transport_node(node: &str) -> bool {
    node.strip_prefix("fd")
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Connect a device's A2DP profile by name rather than "the device".
///
/// Plain `bluetoothctl connect` lets BlueZ pick the radio, and for dual-mode
/// earbuds that also advertise LE Audio it picks LE — which connects fine and
/// carries no A2DP, so no sink ever appears. A profile connect always goes
/// over classic Bluetooth. bluetoothctl has no command for it, hence busctl.
pub fn connect_a2dp(link: &AudioLink, mac: &str) -> Result<(), String> {
    if let Err(reason) = connect_profile(&link.path, A2DP_SINK_UUID) {
        // BlueZ refuses a second attempt while one is under way (it often
        // starts its own right after pairing). What matters is whether audio
        // came up, so give that attempt time to land before calling it.
        let mut up = false;
        if is_transient_connect_error(&reason) {
            for _ in 0..8 {
                std::thread::sleep(std::time::Duration::from_secs(1));
                match audio_link_checked(mac) {
                    Ok(Some(link)) if link.transport => {
                        up = true;
                        break;
                    }
                    Ok(_) => {}
                    // Unanswered: every further look would cost the full
                    // query limit, eight times over.
                    Err(_) => break,
                }
            }
        }
        if !up {
            return Err(reason);
        }
    }
    // A profile connect brings up that profile only, where a plain connect
    // asked for all of them. Most headsets open hands-free themselves; ask
    // anyway so the microphone profile is there for the `a` toggle. Best
    // effort: speakers have no such profile, and that is not a failure.
    let _ = connect_profile(&link.path, HFP_UUID);
    Ok(())
}

/// `Device1.ConnectProfile` on one device object. Err carries BlueZ's reason.
fn connect_profile(path: &str, uuid: &str) -> Result<(), String> {
    let (ok, out, err) = run(
        "busctl",
        &[
            "--system",
            "call",
            "org.bluez",
            path,
            "org.bluez.Device1",
            "ConnectProfile",
            "s",
            uuid,
        ],
        ACTION_TIMEOUT,
    );
    if ok {
        Ok(())
    } else {
        Err(connect_failure_reason(&err, &out))
    }
}

/// "Call failed: br-connection-busy" → "br-connection-busy", with a plain
/// hint for the one reason that has an obvious remedy.
fn connect_failure_reason(stderr: &str, stdout: &str) -> String {
    let raw = [stderr, stdout]
        .iter()
        .map(|s| s.trim())
        .find(|s| !s.is_empty())
        .unwrap_or("busctl call failed");
    let reason = raw.strip_prefix("Call failed: ").unwrap_or(raw).trim();
    if reason.eq_ignore_ascii_case("Host is down") {
        return "device not reachable — is it on / out of the case?".into();
    }
    reason.to_string()
}

fn is_transient_connect_error(reason: &str) -> bool {
    let r = reason.to_ascii_lowercase();
    r.contains("busy") || r.contains("progress") || r.contains("already")
}

/// The *host* cannot do A2DP at all (no audio backend registered an
/// endpoint) — as opposed to this attempt at it failing.
fn is_profile_unavailable(reason: &str) -> bool {
    let r = reason.to_ascii_lowercase();
    r.contains("profile-unavailable") || r.contains("notavailable") || r.contains("not available")
}

/// Connect a device the way that yields working audio: the A2DP profile for
/// classic audio devices when BlueZ's tree is reachable, plain `connect`
/// otherwise.
///
/// A failed profile connect is *not* retried as a plain connect — that is
/// exactly what opens the audio-less LE link. The one exception is a host
/// that cannot do A2DP at all (no audio backend): there the device should
/// still connect, so the routing step can say what is missing.
pub fn connect_for(mac: &str, audio: AudioKind, link: Option<&AudioLink>) -> Result<(), String> {
    if audio == AudioKind::Classic
        && let Some(link) = link
    {
        match connect_a2dp(link, mac) {
            Err(reason) if is_profile_unavailable(&reason) => {}
            other => return other,
        }
    }
    if connect(mac) {
        Ok(())
    } else {
        Err("is the device on / out of the case?".into())
    }
}

/// What Enter should do to a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToggleAction {
    Connect,
    Disconnect,
    /// Connected, offers A2DP, yet no audio transport exists: finish the
    /// job instead of tearing down a link the user wanted audio from.
    ConnectAudio,
}

/// `skip_audio`: don't offer to bring audio up — either the previous Enter on
/// this device already tried and failed, or the host cannot route audio at
/// all. Enter must then disconnect; otherwise a device whose audio can never
/// come up would be impossible to disconnect.
pub fn toggle_action(
    connected: bool,
    audio: AudioKind,
    link: Option<&AudioLink>,
    skip_audio: bool,
) -> ToggleAction {
    if !connected {
        return ToggleAction::Connect;
    }
    let audio_missing = audio == AudioKind::Classic && link.is_some_and(|l| !l.transport);
    if audio_missing && !skip_audio {
        ToggleAction::ConnectAudio
    } else {
        ToggleAction::Disconnect
    }
}

pub fn disconnect(mac: &str) -> bool {
    btctl_action(&["disconnect", mac]).0
}

pub fn pair(mac: &str) -> bool {
    btctl_action(&["pair", mac]).0
}

pub fn trust(mac: &str) -> bool {
    btctl_action(&["trust", mac]).0
}

pub fn untrust(mac: &str) -> bool {
    btctl_action(&["untrust", mac]).0
}

pub fn remove(mac: &str) -> bool {
    btctl_action(&["remove", mac]).0
}

/// "Device <MAC> <name>" → (mac, name). Other lines → None.
///
/// bluetoothctl colors some entries (a connected device comes back wrapped in
/// a grey SGR pair), so the escapes have to go before the prefix match — an
/// unstripped line fails `strip_prefix` and the device silently disappears
/// from the list.
fn parse_device_line(line: &str) -> Option<(String, String)> {
    let clean = strip_ansi(line);
    let rest = clean.trim().strip_prefix("Device ")?;
    let (mac, name) = rest.split_once(' ')?;
    let name = name.trim();
    if mac.is_empty() || name.is_empty() {
        return None;
    }
    Some((mac.to_string(), name.to_string()))
}

/// Nameless devices are reported with their MAC as the name (sometimes
/// dash-separated). Mirrors the rofi script's `grep -v "^Device .. ..$"` filter.
fn name_is_mac(name: &str, mac: &str) -> bool {
    name.replace('-', ":").eq_ignore_ascii_case(mac)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TREE: &str = "/org/bluez\n\
        /org/bluez/hci0\n\
        /org/bluez/hci0/dev_78_C1_1D_12_D4_96\n\
        /org/bluez/hci0/dev_A0_B0_BD_F3_BA_41\n\
        /org/bluez/hci0/dev_A0_B0_BD_F3_BA_41/sep1\n\
        /org/bluez/hci0/dev_A0_B0_BD_F3_BA_41/sep1/fd0\n\
        /org/bluez/hci0/dev_A0_B0_BD_F3_BA_41/sep2\n\
        /org/bluez/hci0/set_f3bdb0a07ebaf3bdb0a041baf3bdb0a0\n";

    #[test]
    fn a_silent_helper_is_cut_off_and_says_so() {
        // `sleep` stands in for bluetoothctl waiting on a daemon that never
        // answers.
        let start = Instant::now();
        let (ok, _, err) = run("sleep", &["30"], Duration::from_millis(200));
        assert!(!ok);
        assert!(is_timeout(&err), "got {err:?}");
        assert!(start.elapsed() < Duration::from_secs(5));
        // An ordinary failure is not a timeout.
        let (ok, _, err) = run("false", &[], Duration::from_secs(5));
        assert!(!ok);
        assert!(!is_timeout(&err));
        // Nor is a helper that could not be started.
        let (ok, _, err) = run("bluerat-no-such-helper", &[], Duration::from_secs(5));
        assert!(!ok);
        assert!(!is_timeout(&err));
    }

    #[test]
    fn a_scan_wrapper_that_dies_at_once_is_told_apart_from_an_empty_scan() {
        let never = || false;
        // `false` stands in for a stdbuf that exists but cannot load its
        // library: immediate error exit, nothing read.
        let end = scan_attempt(&["false"], 10, &[], &never, &mut |_| {}).unwrap();
        assert!(end.died_at_once);
        // A clean exit with no finds is a real, empty scan.
        let end = scan_attempt(&["true"], 10, &[], &never, &mut |_| {}).unwrap();
        assert!(end.completed && !end.died_at_once);
        // Not installed at all: nothing to judge, try the next spelling.
        assert!(scan_attempt(&["bluerat-no-such-helper"], 10, &[], &never, &mut |_| {}).is_err());
    }

    #[test]
    fn a_cancelled_scan_ends_promptly_and_says_so() {
        let start = Instant::now();
        let end = scan_attempt(&["sleep", "30"], 10, &[], &|| true, &mut |_| {}).unwrap();
        assert!(!end.completed);
        assert!(!end.died_at_once);
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn output_larger_than_a_pipe_buffer_is_not_a_timeout() {
        // 300 KiB, well past the 64 KiB a pipe holds: a runner that read
        // only after exit would stall here until the limit.
        let start = Instant::now();
        let (ok, out, _) = run(
            "sh",
            &["-c", "head -c 307200 /dev/zero | tr '\\0' x"],
            Duration::from_secs(20),
        );
        assert!(ok);
        assert_eq!(out.len(), 307_200);
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn finds_a_device_and_its_transport_in_the_tree() {
        // Captured with A2DP up: sep1 carries the transport.
        let link = parse_audio_link(TREE, "A0:B0:BD:F3:BA:41").unwrap();
        assert_eq!(link.path, "/org/bluez/hci0/dev_A0_B0_BD_F3_BA_41");
        assert!(link.transport);
        // bluetoothctl prints MACs upper-case, but don't depend on it.
        assert!(parse_audio_link(TREE, "a0:b0:bd:f3:ba:41").is_some());
    }

    #[test]
    fn a_connected_device_without_endpoints_has_no_transport() {
        // The reported failure: BlueZ says Connected, the tree has the bare
        // device node and nothing under it.
        let link = parse_audio_link(TREE, "78:C1:1D:12:D4:96").unwrap();
        assert!(!link.transport);
        assert_eq!(parse_audio_link(TREE, "00:00:00:00:00:00"), None);
    }

    #[test]
    fn prefers_the_adapter_that_carries_the_audio() {
        // Known to both adapters, playing on the second: the stale hci0 node
        // must not make a working device look audio-less.
        let tree = "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF\n\
                    /org/bluez/hci1/dev_AA_BB_CC_DD_EE_FF\n\
                    /org/bluez/hci1/dev_AA_BB_CC_DD_EE_FF/sep1/fd0\n";
        let link = parse_audio_link(tree, "AA:BB:CC:DD:EE:FF").unwrap();
        assert_eq!(link.path, "/org/bluez/hci1/dev_AA_BB_CC_DD_EE_FF");
        assert!(link.transport);
    }

    #[test]
    fn endpoints_alone_are_not_a_transport() {
        let tree = "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF\n\
                    /org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF/sep1\n\
                    /org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF/fdx\n\
                    /org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF_2/fd0\n";
        let link = parse_audio_link(tree, "AA:BB:CC:DD:EE:FF").unwrap();
        assert!(!link.transport, "another device's fd0 must not count");
        assert!(is_transport_node("fd12"));
        assert!(!is_transport_node("fd"));
    }

    fn link(transport: bool) -> AudioLink {
        AudioLink {
            path: "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF".into(),
            transport,
        }
    }

    #[test]
    fn enter_finishes_an_audio_less_connection_instead_of_dropping_it() {
        use ToggleAction::*;
        let (no_audio, with_audio) = (link(false), link(true));
        assert_eq!(
            toggle_action(true, AudioKind::Classic, Some(&no_audio), false),
            ConnectAudio
        );
        // Audio is up: Enter is a plain disconnect again.
        assert_eq!(
            toggle_action(true, AudioKind::Classic, Some(&with_audio), false),
            Disconnect
        );
        // The last attempt failed: the device must stay disconnectable.
        assert_eq!(
            toggle_action(true, AudioKind::Classic, Some(&no_audio), true),
            Disconnect
        );
        // No tree (no busctl): nothing to judge by, so the old toggle.
        assert_eq!(
            toggle_action(true, AudioKind::Classic, None, false),
            Disconnect
        );
        // Mice and LE-only devices never get the A2DP treatment.
        assert_eq!(
            toggle_action(true, AudioKind::None, Some(&no_audio), false),
            Disconnect
        );
        assert_eq!(
            toggle_action(true, AudioKind::LeAudioOnly, Some(&no_audio), false),
            Disconnect
        );
        assert_eq!(
            toggle_action(false, AudioKind::Classic, Some(&no_audio), true),
            Connect
        );
    }

    #[test]
    fn explains_profile_connect_failures() {
        assert_eq!(
            connect_failure_reason("Call failed: br-connection-busy\n", ""),
            "br-connection-busy"
        );
        assert!(
            connect_failure_reason("Call failed: Host is down\n", "").contains("out of the case")
        );
        // An empty failure must not be blamed on a tool that never ran.
        assert_eq!(connect_failure_reason("", " \n"), "busctl call failed");
        // No audio backend on the host: connect anyway, by other means.
        assert!(is_profile_unavailable("br-connection-profile-unavailable"));
        assert!(!is_profile_unavailable("br-connection-busy"));
        assert!(!is_profile_unavailable("Host is down"));
        assert!(is_transient_connect_error("br-connection-busy"));
        assert!(is_transient_connect_error("Operation already in progress"));
        assert!(!is_transient_connect_error(
            "br-connection-profile-unavailable"
        ));
    }

    #[test]
    fn parses_device_line() {
        assert_eq!(
            parse_device_line("Device AA:BB:CC:DD:EE:FF WH-1000XM4"),
            Some(("AA:BB:CC:DD:EE:FF".into(), "WH-1000XM4".into()))
        );
    }

    #[test]
    fn keeps_spaces_in_name() {
        assert_eq!(
            parse_device_line("Device 11:22:33:44:55:66 My Cool Speaker"),
            Some(("11:22:33:44:55:66".into(), "My Cool Speaker".into()))
        );
    }

    /// bluetoothctl dims connected devices; before this was handled they were
    /// dropped from the paired list entirely — the device you most want to see
    /// was the one that vanished.
    #[test]
    fn parses_colored_device_line() {
        assert_eq!(
            parse_device_line("\x1b[1;30mDevice A0:B0:BD:F3:BA:41 Pavel's Buds3 Pro\x1b[0m"),
            Some(("A0:B0:BD:F3:BA:41".into(), "Pavel's Buds3 Pro".into()))
        );
        assert!(has_device_lines(
            "\x1b[1;30mDevice A0:B0:BD:F3:BA:41 Buds\x1b[0m"
        ));
    }

    /// The same colouring on `info` output used to leave the address kind
    /// "unknown" (the header no longer started with "Device ") and put raw
    /// escape codes into the details popup.
    #[test]
    fn coloured_info_output_parses_like_plain() {
        let raw = "\x1b[1;30mDevice AA:BB:CC:DD:EE:FF (random)\x1b[0m\n\
                   \tName: Buds\n\
                   \t\x1b[0;92mConnected: yes\x1b[0m\n\
                   \tUUID: Audio Sink                (0000110b-0000-1000-8000-00805f9b34fb)\n";
        let clean = clean_output(raw);
        assert!(!clean.contains('\x1b'));
        // Shape survives: one record per line, tab-indented.
        assert_eq!(clean.lines().count(), 4);
        assert!(clean.contains("\n\tName: Buds\n"));
        let info = parse_info(&clean);
        assert_eq!(info.addr, AddrKind::Random);
        assert!(info.connected);
        assert_eq!(info.audio, AudioKind::Classic);
        // An escape cut off by the end of the output is dropped, not kept.
        assert_eq!(clean_output("ok\x1b[0"), "ok");
    }

    /// Device names are arbitrary bytes. One ending in a bare "ESC [" must
    /// not take the line break — and the next device — down with it.
    #[test]
    fn a_malformed_escape_does_not_eat_the_next_record() {
        let out = "Device AA:BB:CC:DD:EE:01 Foo\x1b[\nDevice AA:BB:CC:DD:EE:02 Buds\n";
        let devices: Vec<_> = clean_output(out)
            .lines()
            .filter_map(parse_device_line)
            .collect();
        assert_eq!(
            devices,
            vec![
                ("AA:BB:CC:DD:EE:01".to_string(), "Foo".to_string()),
                ("AA:BB:CC:DD:EE:02".to_string(), "Buds".to_string()),
            ]
        );
        // Well-formed sequences with parameters still go entirely.
        assert_eq!(clean_output("a\x1b[38;5;240mb\x1b[0mc"), "abc");
    }

    #[test]
    fn rejects_non_device_lines() {
        assert_eq!(parse_device_line(""), None);
        assert_eq!(
            parse_device_line("Controller 00:11:22:33:44:55 laptop"),
            None
        );
        assert_eq!(parse_device_line("Device AA:BB:CC:DD:EE:FF"), None);
    }

    #[test]
    fn detects_mac_as_name() {
        assert!(name_is_mac("AA:BB:CC:DD:EE:FF", "AA:BB:CC:DD:EE:FF"));
        assert!(name_is_mac("aa-bb-cc-dd-ee-ff", "AA:BB:CC:DD:EE:FF"));
        assert!(!name_is_mac("WH-1000XM4", "AA:BB:CC:DD:EE:FF"));
    }

    #[test]
    fn error_text_prefers_first_diagnostic() {
        assert_eq!(
            error_text(&["", "No default controller available"]),
            "No default controller available"
        );
        assert_eq!(
            error_text(&["", "  "]),
            "bluetoothctl failed (is bluetoothd running?)"
        );
    }

    #[test]
    fn detects_device_lines() {
        assert!(has_device_lines("Device AA:BB:CC:DD:EE:FF Buds"));
        assert!(!has_device_lines("Too many arguments"));
    }

    #[test]
    fn parses_info_output() {
        let out = "Device AA:BB:CC:DD:EE:FF (public)\n\
                   \tName: WH-1000XM4\n\
                   \tPaired: yes\n\
                   \tTrusted: yes\n\
                   \tConnected: no\n\
                   \tUUID: Audio Sink                (0000110b-0000-1000-8000-00805f9b34fb)\n\
                   \tBattery Percentage: 0x50 (80)\n";
        assert_eq!(
            parse_info(out),
            Info {
                connected: false,
                trusted: true,
                audio: AudioKind::Classic,
                addr: AddrKind::Public,
                le_audio: false,
                battery: Some(80),
            }
        );
        assert_eq!(parse_info(""), Info::default());
    }

    #[test]
    fn detects_le_audio_only_device() {
        // Real Buds3 Pro advertisement: BAP services, no A2DP Audio Sink.
        let out = "Device A0:B0:BD:F3:BA:7E (public)\n\
                   \tName: Buds3 Pro\n\
                   \tUUID: Volume Control           (00001844-0000-1000-8000-00805f9b34fb)\n\
                   \tUUID: Audio Stream Control     (0000184e-0000-1000-8000-00805f9b34fb)\n\
                   \tUUID: Published Audio Capabil.. (00001850-0000-1000-8000-00805f9b34fb)\n\
                   \tUUID: Common Audio             (00001853-0000-1000-8000-00805f9b34fb)\n";
        let info = parse_info(out);
        assert_eq!(info.audio, AudioKind::LeAudioOnly);
        assert!(info.audio.routable());
    }

    #[test]
    fn a2dp_wins_when_a_device_offers_both() {
        let out = "Device AA:BB:CC:DD:EE:FF (public)\n\
                   \tUUID: Audio Sink               (0000110b-0000-1000-8000-00805f9b34fb)\n\
                   \tUUID: Audio Stream Control     (0000184e-0000-1000-8000-00805f9b34fb)\n";
        assert_eq!(parse_info(out).audio, AudioKind::Classic);
    }

    #[test]
    fn le_audio_client_is_not_a_sink() {
        // A phone advertises LE Audio control services without being able to
        // play anything; treating it as a sink costs an 8s poll per connect
        // and produces a misleading warning.
        let phone = "Device AA:BB:CC:DD:EE:FF (public)\n\
                     \tUUID: Common Audio            (00001853-0000-1000-8000-00805f9b34fb)\n\
                     \tUUID: Call Control            (00001852-0000-1000-8000-00805f9b34fb)\n";
        assert_eq!(parse_audio_kind(phone), AudioKind::None);

        let earbuds = "Device AA:BB:CC:DD:EE:FF (random)\n\
                       \tUUID: Audio Stream Control    (0000184e-0000-1000-8000-00805f9b34fb)\n\
                       \tUUID: Published Audio Capabil (00001850-0000-1000-8000-00805f9b34fb)\n";
        assert_eq!(parse_audio_kind(earbuds), AudioKind::LeAudioOnly);
    }

    #[test]
    fn non_audio_device_is_not_routable() {
        let out = "Device AA:BB:CC:DD:EE:FF (random)\n\
                   \tUUID: Human Interface Device   (00001812-0000-1000-8000-00805f9b34fb)\n";
        let info = parse_info(out);
        assert_eq!(info.audio, AudioKind::None);
        assert_eq!(info.addr, AddrKind::Random);
        assert!(!info.audio.routable());
    }

    fn disc(mac: &str, name: &str, addr: AddrKind) -> Discovered {
        Discovered {
            mac: mac.into(),
            name: name.into(),
            addr,
            le_audio: false,
        }
    }

    /// An address that advertises LE Audio, as both buds of a set do.
    fn disc_la(mac: &str, name: &str, addr: AddrKind) -> Discovered {
        Discovered {
            le_audio: true,
            ..disc(mac, name, addr)
        }
    }

    #[test]
    fn groups_discovered_by_name() {
        let items = vec![
            disc("40:7E:72:67:25:64", "Pavel's Buds3 Pro", AddrKind::Public),
            disc("7C:AF:C1:52:DC:A8", "Pavel's Buds3 Pro", AddrKind::Random),
            disc("78:C1:1D:12:D4:96", "S26 Ultra", AddrKind::Public),
            // A duplicate address must not be listed twice.
            disc("40:7E:72:67:25:64", "Pavel's Buds3 Pro", AddrKind::Public),
        ];
        let groups = group_discovered(&items);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].name, "Pavel's Buds3 Pro");
        assert_eq!(groups[0].macs.len(), 2);
        assert_eq!(groups[1].macs, vec!["78:C1:1D:12:D4:96"]);
    }

    #[test]
    fn two_identical_devices_stay_separately_pairable() {
        // Two people with the same earbuds in one room: both announce the same
        // name on their own stable address. Merging them would hide one device
        // and aim a pairing attempt at a stranger's.
        let items = vec![
            disc("40:7E:72:67:25:64", "Galaxy Buds3 Pro", AddrKind::Public),
            disc("52:11:22:33:44:55", "Galaxy Buds3 Pro", AddrKind::Random),
            disc("AA:BB:CC:DD:EE:FF", "Galaxy Buds3 Pro", AddrKind::Public),
        ];
        let groups = group_discovered(&items);
        assert_eq!(groups.len(), 2);
        // The rotating LE address folds into the first unit, not the second.
        assert_eq!(groups[0].macs.len(), 2);
        assert_eq!(groups[1].macs, vec!["AA:BB:CC:DD:EE:FF"]);
    }

    /// The case that left a user with earbuds "connected, but without audio":
    /// the two buds of one set are two public addresses under one name, a
    /// last octet apart. Shown as two identical rows, picking the right one
    /// was a coin flip.
    #[test]
    fn the_two_buds_of_a_set_are_one_row() {
        let items = vec![
            disc_la("A0:B0:BD:F3:BA:7E", "Buds3 Pro", AddrKind::Public),
            disc_la("A0:B0:BD:F3:BA:41", "Buds3 Pro", AddrKind::Public),
            // Someone else's, same model: stays its own row.
            disc_la("A0:B0:BD:11:22:33", "Buds3 Pro", AddrKind::Public),
        ];
        let groups = group_discovered(&items);
        assert_eq!(groups.len(), 2);
        assert_eq!(
            groups[0].macs,
            vec!["A0:B0:BD:F3:BA:7E", "A0:B0:BD:F3:BA:41"]
        );
        assert_eq!(groups[1].macs, vec!["A0:B0:BD:11:22:33"]);
        assert!(same_unit("a0:b0:bd:f3:ba:41", "A0:B0:BD:F3:BA:7E"));
        assert!(!same_unit("A0:B0:BD:F3:BA:41", "A0:B0:BD:F3:BB:41"));
        // One of the two saying so is enough: the classic bud may not
        // advertise LE Audio at all.
        let items = vec![
            disc("A0:B0:BD:F3:BA:41", "Buds3 Pro", AddrKind::Public),
            disc_la("A0:B0:BD:F3:BA:7E", "Buds3 Pro", AddrKind::Public),
        ];
        assert_eq!(group_discovered(&items).len(), 1);
    }

    /// Neighbouring addresses alone prove nothing: two keyboards or speakers
    /// from one box are numbered the same way, and are two devices.
    #[test]
    fn neighbouring_addresses_without_le_audio_stay_separate() {
        let items = vec![
            disc("AA:BB:CC:DD:EE:10", "K380 Keyboard", AddrKind::Public),
            disc("AA:BB:CC:DD:EE:11", "K380 Keyboard", AddrKind::Public),
        ];
        assert_eq!(group_discovered(&items).len(), 2);
        // Nor is anything assumed about an address whose kind is unknown.
        let items = vec![
            disc_la("AA:BB:CC:DD:EE:10", "Buds", AddrKind::Unknown),
            disc_la("AA:BB:CC:DD:EE:11", "Buds", AddrKind::Unknown),
        ];
        assert_eq!(group_discovered(&items).len(), 2);
    }

    #[test]
    fn unknown_address_kinds_do_not_merge() {
        // Before `fill_addr_kinds` runs, nothing is known to rotate — stay on
        // the safe side and keep every address pickable.
        let items = vec![
            disc("40:7E:72:67:25:64", "Buds", AddrKind::Unknown),
            disc("7C:AF:C1:52:DC:A8", "Buds", AddrKind::Unknown),
        ];
        assert_eq!(group_discovered(&items).len(), 2);
    }

    #[test]
    fn ranks_classic_audio_above_le_only() {
        // The exact trap: an LE-only address must never be tried before a
        // classic one, and an unprobed public address beats a known LE one.
        assert!(
            candidate_rank(AudioKind::Classic, AddrKind::Public)
                < candidate_rank(AudioKind::LeAudioOnly, AddrKind::Public)
        );
        assert!(
            candidate_rank(AudioKind::None, AddrKind::Public)
                < candidate_rank(AudioKind::LeAudioOnly, AddrKind::Public)
        );
        assert!(
            candidate_rank(AudioKind::LeAudioOnly, AddrKind::Public)
                < candidate_rank(AudioKind::LeAudioOnly, AddrKind::Random)
        );
    }

    #[test]
    fn parses_scan_events() {
        assert_eq!(
            parse_scan_event("[NEW] Device AA:BB:CC:DD:EE:FF JBL Flip 5"),
            Some(("AA:BB:CC:DD:EE:FF".into(), "JBL Flip 5".into()))
        );
        assert_eq!(
            parse_scan_event("\x1b[0;92m[NEW]\x1b[0m Device AA:BB:CC:DD:EE:FF Buds"),
            Some(("AA:BB:CC:DD:EE:FF".into(), "Buds".into()))
        );
        assert_eq!(
            parse_scan_event("[CHG] Device AA:BB:CC:DD:EE:FF Name: Real Name"),
            Some(("AA:BB:CC:DD:EE:FF".into(), "Real Name".into()))
        );
        assert_eq!(
            parse_scan_event("[CHG] Device AA:BB:CC:DD:EE:FF RSSI: -60"),
            None
        );
        assert_eq!(parse_scan_event("Discovery started"), None);
    }

    #[test]
    fn scan_event_keeps_device_in_name() {
        assert_eq!(
            parse_scan_event("[NEW] Device AA:BB:CC:DD:EE:FF My Device Pro"),
            Some(("AA:BB:CC:DD:EE:FF".into(), "My Device Pro".into()))
        );
        assert_eq!(
            parse_scan_event("[CHG] Device AA:BB:CC:DD:EE:FF Name: My Device Pro"),
            Some(("AA:BB:CC:DD:EE:FF".into(), "My Device Pro".into()))
        );
    }

    #[test]
    fn strip_ansi_stream_carries_split_escape() {
        let mut carry = String::new();
        carry.push_str("foo\x1b[0");
        let mut out = strip_ansi_stream(&mut carry);
        assert_eq!(out, "foo");
        assert_eq!(carry, "\x1b[0");
        carry.push_str("1mbar");
        out.push_str(&strip_ansi_stream(&mut carry));
        assert_eq!(out, "foobar");
        assert!(carry.is_empty());
    }

    #[test]
    fn extracts_passkey() {
        assert_eq!(
            extract_passkey("[agent] Confirm passkey 461829 (yes/no):"),
            Some("461829".into())
        );
        assert_eq!(extract_passkey("Confirm passkey (yes/no)"), None);
    }
}
