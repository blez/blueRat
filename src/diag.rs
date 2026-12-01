//! Self-diagnosis for the "device is connected but audio still goes to the
//! speakers" case — by far the most common way Bluetooth audio fails, and the
//! hardest to reason about from the outside, because every layer reports
//! success: the device pairs, connects, and simply never grows a sink.
//!
//! The checks here mirror the order you'd debug it by hand: is the daemon up,
//! does the audio backend exist, can this kernel carry LE Audio at all, and
//! finally what does this one device actually offer.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::audio;
use crate::bt::{self, AddrKind, AudioKind};

/// Library roots to search for PipeWire's bluez backend. Every immediate
/// subdirectory is searched too, which covers all multiarch triplets without
/// enumerating them. Its absence is a silent killer: PipeWire runs fine and
/// simply never builds a bluez card.
const LIB_ROOTS: [&str; 5] = [
    "/usr/lib",
    "/usr/lib64",
    "/usr/local/lib",
    "/usr/local/lib64",
    "/run/current-system/sw/lib",
];

/// Path of the plugin relative to a library root.
const SPA_BLUEZ_SUFFIX: &str = "spa-0.2/bluez5/libspa-bluez5.so";

/// A wedged bluetoothd (D-Bus not answering) makes `bluetoothctl show` block
/// for ~20 minutes. A diagnostic that hangs is worse than one that reports the
/// hang, so every probe here is bounded.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

const AF_BLUETOOTH: i32 = 31;
const SOCK_SEQPACKET: i32 = 5;
/// BTPROTO_ISO — the isochronous transport every LE Audio stream rides on.
/// 8 per the kernel's include/net/bluetooth/bluetooth.h. (6 is BTPROTO_HIDP,
/// which rejects SOCK_SEQPACKET everywhere and so reads as "no ISO support"
/// on every machine.)
const BTPROTO_ISO: i32 = 8;

unsafe extern "C" {
    fn socket(domain: i32, ty: i32, protocol: i32) -> i32;
    fn close(fd: i32) -> i32;
}

/// What asking the kernel for an ISO socket found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IsoProbe {
    Supported,
    /// The kernel knows Bluetooth but will not open an ISO socket.
    Refused,
    /// No Bluetooth socket family at all (module not loaded).
    NoBluetooth,
    /// Not allowed to ask — a sandbox or container. Says nothing about the
    /// kernel, so it must not be reported as the kernel refusing.
    Denied,
    /// Some other OS error, kept so the report can show it.
    Other(i32),
}

// errno values of the generic Linux ABI (x86, arm, riscv, …). On the few
// architectures that number them differently these simply never match, and
// the probe falls through to `Other`, which prints the OS's own text.
const EINVAL: i32 = 22;
const EPROTONOSUPPORT: i32 = 93;
const ESOCKTNOSUPPORT: i32 = 94;
const EAFNOSUPPORT: i32 = 97;

fn classify_socket_error(err: &std::io::Error) -> IsoProbe {
    if err.kind() == std::io::ErrorKind::PermissionDenied {
        return IsoProbe::Denied;
    }
    match err.raw_os_error() {
        // EINVAL is what a kernel from before ISO sockets existed answers:
        // the protocol number is simply out of its range.
        Some(EPROTONOSUPPORT | ESOCKTNOSUPPORT | EINVAL) => IsoProbe::Refused,
        Some(EAFNOSUPPORT) => IsoProbe::NoBluetooth,
        other => IsoProbe::Other(other.unwrap_or(0)),
    }
}

/// Can this kernel open an ISO socket? Enabling LE Audio in
/// `/etc/bluetooth/main.conf` is not enough — the kernel must also accept the
/// socket family, so probe rather than trust the config.
///
/// `Supported` is necessary, not sufficient: bluetoothd must also run with
/// its experimental LE Audio support and the session manager must speak BAP.
/// Only a bluez card for the device proves the whole chain works.
pub fn iso_probe() -> IsoProbe {
    // Creating and immediately closing an unbound socket touches no hardware.
    unsafe {
        let fd = socket(AF_BLUETOOTH, SOCK_SEQPACKET, BTPROTO_ISO);
        if fd < 0 {
            // Read before anything else can overwrite errno.
            return classify_socket_error(&std::io::Error::last_os_error());
        }
        close(fd);
        IsoProbe::Supported
    }
}

impl IsoProbe {
    /// Is LE Audio definitely impossible on this host? Only when the kernel
    /// itself said no. A probe that could not be carried out (`Denied`,
    /// `Other`) proves nothing, and must not be acted on as if it had.
    pub fn rules_out_le_audio(self) -> bool {
        matches!(self, IsoProbe::Refused | IsoProbe::NoBluetooth)
    }
}

/// Has the kernel ruled LE Audio out? See `IsoProbe::rules_out_le_audio`.
pub fn le_audio_ruled_out() -> bool {
    iso_probe().rules_out_le_audio()
}

fn have(bin: &str) -> bool {
    Command::new(bin)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
}

/// Run a command, killing it if it outlives `PROBE_TIMEOUT`. Returns None if
/// it could not be started, timed out, or exited non-zero. Output is small
/// enough here that the pipe cannot fill while we poll.
fn probe(bin: &str, args: &[&str]) -> Option<String> {
    probe_within(bin, args, PROBE_TIMEOUT)
}

fn probe_within(bin: &str, args: &[&str], timeout: Duration) -> Option<String> {
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                let out: Output = child.wait_with_output().ok()?;
                return Some(String::from_utf8_lossy(&out.stdout).into_owned());
            }
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
            // Timed out, or the wait itself failed.
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// Search the library roots (and their immediate subdirectories, which is
/// where multiarch triplets live) for PipeWire's bluez plugin. A hardcoded
/// path list reports "not installed" on any layout it doesn't know about,
/// which is exactly the wrong answer from a diagnostic.
fn spa_bluez_plugin() -> Option<String> {
    // PipeWire's own override wins when it is set.
    if let Ok(dir) = std::env::var("SPA_PLUGIN_DIR") {
        let p = Path::new(&dir).join("bluez5/libspa-bluez5.so");
        if p.exists() {
            return Some(p.display().to_string());
        }
    }
    for root in LIB_ROOTS {
        let root = Path::new(root);
        let direct = root.join(SPA_BLUEZ_SUFFIX);
        if direct.exists() {
            return Some(direct.display().to_string());
        }
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        let mut found: Option<PathBuf> = None;
        for e in entries.flatten() {
            let candidate = e.path().join(SPA_BLUEZ_SUFFIX);
            if candidate.exists() {
                found = Some(candidate);
                break;
            }
        }
        if let Some(p) = found {
            return Some(p.display().to_string());
        }
    }
    None
}

/// Last few path components — the full plugin path is too wide for the popup
/// and the leading /usr/lib/<arch>/ carries no diagnostic value.
fn short_path(path: &str) -> String {
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    // Nothing to cut: say so by not pretending there was.
    if parts.len() <= 3 {
        return path.to_string();
    }
    format!(".../{}", parts[parts.len() - 3..].join("/"))
}

/// Does PulseAudio proper have its bluez module loaded?
fn pulse_bluez_module() -> bool {
    probe("pactl", &["list", "short", "modules"]).is_some_and(|o| o.contains("bluez5"))
}

/// Is a bluez card present right now? The one unambiguous positive: whatever
/// the file layout, a card can only exist if the backend is working.
fn bluez_card_present() -> bool {
    probe("pactl", &["list", "short", "cards"]).is_some_and(|o| o.contains("bluez"))
}

/// One line of the report: a status glyph, a label, a value, and an optional
/// indented remedy.
struct Check {
    ok: Status,
    label: &'static str,
    value: String,
    hint: Option<String>,
}

#[derive(PartialEq, Eq)]
enum Status {
    Ok,
    Warn,
    Fail,
}

impl Check {
    fn ok(label: &'static str, value: impl Into<String>) -> Self {
        Self {
            ok: Status::Ok,
            label,
            value: value.into(),
            hint: None,
        }
    }
    fn warn(label: &'static str, value: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            ok: Status::Warn,
            label,
            value: value.into(),
            hint: Some(hint.into()),
        }
    }
    fn fail(label: &'static str, value: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            ok: Status::Fail,
            label,
            value: value.into(),
            hint: Some(hint.into()),
        }
    }

    fn render(&self, into: &mut String) {
        let glyph = match self.ok {
            Status::Ok => "✓",
            Status::Warn => "!",
            Status::Fail => "✗",
        };
        into.push_str(&format!("  {glyph} {:<20} {}\n", self.label, self.value));
        if let Some(hint) = &self.hint {
            for line in wrap(hint, HINT_WIDTH) {
                into.push_str(&format!("      → {line}\n"));
            }
        }
    }
}

/// Columns of hint text per line. With the "      → " prefix that keeps every
/// report line within ~61 columns, so the content-sized details popup stays
/// compact and `--doctor` fits an 80-column terminal. Hints are written as
/// flowing prose and wrapped here, so they never break mid-word.
const HINT_WIDTH: usize = 53;

/// Greedy word wrap. Explicit newlines in the input start a new paragraph.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut out = Vec::new();
    for para in text.lines() {
        let mut line = String::new();
        for word in para.split_whitespace() {
            let extra = if line.is_empty() { 0 } else { 1 };
            if !line.is_empty() && line.chars().count() + extra + word.chars().count() > width {
                out.push(std::mem::take(&mut line));
            }
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
        }
        // A word longer than the width still gets its own line rather than
        // being dropped.
        if !line.is_empty() {
            out.push(line);
        }
    }
    out
}

/// Everything the host report needs from the outside world. Gathering is
/// separated from judging so the report can be exercised without a Bluetooth
/// stack, a sound server, or a 20-minute wait on a wedged daemon.
struct HostProbe {
    /// `bluetoothctl show` output; None when it failed or timed out.
    show: Option<String>,
    pactl: bool,
    server: Option<String>,
    bluez_card: bool,
    spa_plugin: Option<String>,
    pulse_module: bool,
    iso: IsoProbe,
}

fn probe_host() -> HostProbe {
    // Cleaned like every other bluetoothctl answer (see `bt::btctl`); this
    // one is fetched here only for the sake of the bounded probe.
    let show = probe("bluetoothctl", &["show"]).map(|out| bt::clean_output(&out));
    let pactl = have("pactl");
    // Skip the sound-server questions entirely when pactl is missing: every
    // one of them would just be a slower way of saying so.
    let (server, bluez_card, pulse_module) = if pactl {
        (audio::server_name(), bluez_card_present(), {
            // Only meaningful as a fallback; probing costs a subprocess.
            pulse_bluez_module()
        })
    } else {
        (None, false, false)
    };
    HostProbe {
        show,
        pactl,
        server,
        bluez_card,
        spa_plugin: spa_bluez_plugin(),
        pulse_module,
        iso: iso_probe(),
    }
}

fn host_checks(p: &HostProbe) -> Vec<Check> {
    let mut checks = Vec::new();

    match &p.show {
        Some(text) => {
            checks.push(Check::ok("bluetoothd", "running"));
            if text.contains("Powered: yes") {
                checks.push(Check::ok("adapter", "powered on"));
            } else {
                checks.push(Check::fail(
                    "adapter",
                    "powered off",
                    "Press r to power it on, or check `rfkill list`.",
                ));
            }
        }
        None => checks.push(Check::fail(
            "bluetoothd",
            "not reachable",
            "Start it: systemctl start bluetooth\n\
             (a daemon that is up but not answering D-Bus looks the same here)",
        )),
    }

    if !p.pactl {
        checks.push(Check::fail(
            "sound server",
            "pactl not found",
            "Install pulseaudio-utils (or pipewire-pulse). Without it blueRat \
             cannot route audio at all.",
        ));
    } else {
        match &p.server {
            Some(name) => checks.push(Check::ok("sound server", name.clone())),
            None => checks.push(Check::fail(
                "sound server",
                "not responding",
                // The command gets a paragraph to itself: wrapped into the
                // prose it can be split mid-command and stop being copyable.
                "pactl is installed but no server answered. Is the user session \
                 running? Check:\n\
                 systemctl --user status pipewire",
            )),
        }

        // The bluez backend is what turns a connected device into a card+sink.
        // An existing card proves it works whatever the file layout says.
        let pipewire = p.server.as_deref().is_some_and(|s| s.contains("PipeWire"));
        if p.bluez_card {
            checks.push(Check::ok(
                "bluez audio backend",
                "active (bluez card present)",
            ));
        } else if p.pulse_module {
            checks.push(Check::ok("bluez audio backend", "module-bluez5 loaded"));
        } else if let Some(path) = &p.spa_plugin {
            checks.push(Check::ok("bluez audio backend", short_path(path)));
        } else if pipewire {
            checks.push(Check::warn(
                "bluez audio backend",
                "libspa-bluez5.so not found",
                "PipeWire is running but its Bluetooth plugin was not found. \
                 Install libspa-0.2-bluetooth (Debian/Ubuntu), pipewire-audio \
                 (Fedora) or pipewire (Arch). If it is installed somewhere \
                 unusual, set SPA_PLUGIN_DIR.",
            ));
        } else {
            checks.push(Check::warn(
                "bluez audio backend",
                "not detected",
                "No bluez audio module found. Bluetooth devices will connect but \
                 never produce a sink.",
            ));
        }
    }

    checks.push(iso_check(p.iso));

    checks
}

/// The "LE Audio (ISO)" row. Kernel side only — see `iso_probe`. Whether a
/// given device actually plays is judged per device, by its card.
fn iso_check(probe: IsoProbe) -> Check {
    const LABEL: &str = "LE Audio (ISO)";
    const SCOPE: &str = "Only affects LE-Audio-only devices; classic A2DP is unaffected.";
    match probe {
        IsoProbe::Supported => Check::ok(LABEL, "kernel accepts ISO sockets"),
        IsoProbe::Refused => Check::warn(
            LABEL,
            "kernel refuses ISO sockets",
            format!(
                "{SCOPE} Needs Experimental=true and KernelExperimental=true \
                 under [General] in /etc/bluetooth/main.conf, and a kernel \
                 built with ISO socket support."
            ),
        ),
        IsoProbe::NoBluetooth => Check::warn(
            LABEL,
            "no Bluetooth sockets available",
            "Either a sandbox hides the Bluetooth socket family from blueRat, \
             or the kernel has no Bluetooth support loaded. For the latter:\n\
             sudo modprobe bluetooth",
        ),
        IsoProbe::Denied => Check::warn(
            LABEL,
            "could not check (permission denied)",
            format!(
                "{SCOPE} Something — a sandbox or container — stopped blueRat \
                 from opening a Bluetooth socket, so this says nothing about \
                 the kernel. Run the doctor outside the sandbox to find out."
            ),
        ),
        IsoProbe::Other(errno) => Check::warn(
            LABEL,
            "could not check",
            format!(
                "{SCOPE} Opening the socket failed with: {}",
                std::io::Error::from_raw_os_error(errno)
            ),
        ),
    }
}

fn device_checks(mac: &str) -> Vec<Check> {
    let mut checks = Vec::new();
    let info = match bt::info(mac) {
        Ok(i) => i,
        Err(e) => {
            checks.push(Check::fail("device", "cannot read state", e));
            return checks;
        }
    };

    match info.addr {
        AddrKind::Public => checks.push(Check::ok("address", "public")),
        AddrKind::Random => checks.push(Check::warn(
            "address",
            "random (LE only)",
            "A random address never carries classic audio. If this device also \
             has a classic address, pair that one instead.",
        )),
        AddrKind::Unknown => checks.push(Check::ok("address", "unknown")),
    }

    // Looked up once: it is both its own row below and the only real proof
    // that an LE-Audio-only device can play on this host.
    let card = if info.connected {
        audio::card_for(mac)
    } else {
        None
    };

    match info.audio {
        AudioKind::Classic => checks.push(Check::ok("audio profile", "A2DP (classic)")),
        AudioKind::LeAudioOnly => checks.push(le_audio_check(iso_probe(), card.is_some())),
        AudioKind::None => checks.push(Check::warn(
            "audio profile",
            "none advertised",
            "Not an audio device — or its services haven't been probed yet.",
        )),
    }

    if info.connected {
        checks.push(Check::ok("connected", "yes"));
    } else {
        checks.push(Check::warn(
            "connected",
            "no",
            "Connect it first; cards and sinks only exist while connected.",
        ));
        return checks;
    }

    match card {
        Some(card) => checks.push(Check::ok("audio card", card)),
        None if info.audio.routable() => checks.push(Check::fail(
            "audio card",
            "missing",
            card_missing_hint(info.audio, bt::audio_link(mac).map(|l| l.transport)),
        )),
        None => checks.push(Check::ok("audio card", "n/a (not an audio device)")),
    }

    match audio::sink_for(mac) {
        Some(sink) => checks.push(Check::ok("sink", sink)),
        None if info.audio.routable() => checks.push(Check::fail(
            "sink",
            "missing",
            "Nothing to route audio to. If a card exists but no sink does, the \
             selected profile failed to start — press a to switch it.",
        )),
        None => checks.push(Check::ok("sink", "n/a")),
    }

    if let Some(profile) = audio::active_profile(mac) {
        checks.push(Check::ok("active profile", profile));
    }

    checks
}

/// Why a connected audio device has no card. `transport` is BlueZ's side of
/// the story (None when its object tree could not be read): a classic device
/// with no media transport is connected without its audio profile, which is a
/// different problem from a backend that failed to build a card.
fn card_missing_hint(audio: AudioKind, transport: Option<bool>) -> &'static str {
    if audio == AudioKind::Classic && transport == Some(false) {
        "Connected, but not its audio profile. If the bluez audio backend \
         row above is not green, fix that first: without it no audio profile \
         can start. Otherwise BlueZ picked the LE radio or another app holds \
         the link — press Enter on the device in blueRat to connect A2DP."
    } else {
        "Connected, but the audio backend built no card for it. That is the \
         bluez-backend or LE-Audio problem above, not the device."
    }
}

/// The "audio profile" row for a device that offers LE Audio and no A2DP.
/// An ISO-capable kernel is only the first of three requirements, so the row
/// goes green on the evidence of a card, never on the kernel probe alone.
fn le_audio_check(iso: IsoProbe, card_present: bool) -> Check {
    if iso.rules_out_le_audio() {
        Check::fail(
            "audio profile",
            "LE Audio only",
            "This device offers no classic A2DP, and this kernel cannot carry \
             LE Audio — so it will connect but never play sound. Put it in \
             pairing mode and pair its classic address instead; many earbuds \
             expose a separate BR/EDR address.",
        )
    } else if card_present {
        Check::ok("audio profile", "LE Audio (BAP)")
    } else {
        let kernel = if iso == IsoProbe::Supported {
            "The kernel side is fine;"
        } else {
            "The kernel side could not be checked from here;"
        };
        Check::warn(
            "audio profile",
            "LE Audio only",
            format!(
                "No classic A2DP, so it plays only if the whole LE Audio chain \
                 works. {kernel} bluetoothd must also run with \
                 Experimental=true ([General] in /etc/bluetooth/main.conf) and \
                 the session manager must support BAP. If no audio card \
                 appears once it is connected, pair its classic address \
                 instead; many earbuds expose a separate BR/EDR address."
            ),
        )
    }
}

/// Full report. `device` is an optional (mac, name) to inspect on top of the
/// host-wide checks.
pub fn report(device: Option<(&str, &str)>) -> String {
    let mut out = String::from("Host\n");
    for c in host_checks(&probe_host()) {
        c.render(&mut out);
    }
    if let Some((mac, name)) = device {
        out.push_str(&format!("\nDevice — {name} ({mac})\n"));
        for c in device_checks(mac) {
            c.render(&mut out);
        }
    }
    out
}

/// One-line explanation for a device that connected but produced no sink.
/// This is what turns the silent failure into something the user can act on.
pub fn routing_failure_hint(mac: &str, audio: AudioKind) -> String {
    routing_hint(
        audio,
        !le_audio_ruled_out(),
        audio::sink_for(mac).is_some(),
        audio::card_for(mac).is_some(),
    )
    .into()
}

/// The judging half of `routing_failure_hint`, separated from the probing so
/// every branch can be tested on any machine.
/// `iso`: the kernel has not ruled LE Audio out (see `le_audio_ruled_out`).
fn routing_hint(audio: AudioKind, iso: bool, sink: bool, card: bool) -> &'static str {
    if audio == AudioKind::LeAudioOnly && !iso {
        return "no audio sink: device is LE-Audio-only and this kernel has no \
                ISO support — pair its classic address instead (d for details)";
    }
    // The sink exists, so routing failed at the last step rather than never
    // having anything to route to — a very different thing to go fix.
    if sink {
        return "sink exists but could not be made the default output — another \
                tool may be managing it (d for details)";
    }
    // The kernel could carry it, yet nothing built a card. For an LE-only
    // device that points at the LE Audio userspace, not at a missing bluez
    // plugin — which is what the generic branch below would send them to fix.
    if audio == AudioKind::LeAudioOnly && !card {
        return "no audio sink: device is LE-Audio-only and no LE Audio card \
                appeared — bluetoothd needs Experimental=true and the session \
                manager BAP support, or pair its classic address (d for details)";
    }
    if audio.routable() && !card {
        return "no audio sink: the audio backend built no card — bluez plugin \
                missing? (d for details)";
    }
    "no audio sink appeared — audio stays on the current output (d for details)"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_probe_does_not_panic() {
        // Either answer is legitimate; the point is that the FFI call is safe
        // to make on any machine, including one with no adapter at all.
        let _ = iso_probe();
    }

    fn healthy_probe() -> HostProbe {
        HostProbe {
            show: Some("Controller 00:11:22:33:44:55\n\tPowered: yes\n".into()),
            pactl: true,
            server: Some("PulseAudio (on PipeWire 1.0.5)".into()),
            bluez_card: true,
            spa_plugin: None,
            pulse_module: false,
            iso: IsoProbe::Supported,
        }
    }

    fn render(checks: Vec<Check>) -> String {
        let mut s = String::new();
        for c in checks {
            c.render(&mut s);
        }
        s
    }

    #[test]
    fn healthy_host_reports_every_section() {
        let text = render(host_checks(&healthy_probe()));
        assert!(text.contains("✓ bluetoothd"));
        assert!(text.contains("✓ adapter"));
        assert!(text.contains("✓ sound server"));
        assert!(text.contains("✓ bluez audio backend"));
        assert!(text.contains("✓ LE Audio (ISO)"));
        // The host row vouches for the kernel only, not for LE Audio as a whole.
        assert!(text.contains("kernel accepts ISO sockets"));
    }

    #[test]
    fn missing_pactl_still_reports_the_kernel_check() {
        // The early return this replaced skipped every later check, so a host
        // without pactl never learned anything about its kernel.
        let probe = HostProbe {
            pactl: false,
            server: None,
            bluez_card: false,
            iso: IsoProbe::Refused,
            ..healthy_probe()
        };
        let text = render(host_checks(&probe));
        assert!(text.contains("✗ sound server"));
        assert!(text.contains("pactl not found"));
        assert!(text.contains("LE Audio (ISO)"));
    }

    #[test]
    fn unreachable_daemon_is_a_failure_not_a_hang() {
        let probe = HostProbe {
            show: None,
            ..healthy_probe()
        };
        let text = render(host_checks(&probe));
        assert!(text.contains("✗ bluetoothd"));
        assert!(text.contains("not reachable"));
    }

    #[test]
    fn an_existing_card_outranks_a_missing_plugin_file() {
        // The plugin lives somewhere the path search doesn't know, but a card
        // exists — the backend demonstrably works, so don't tell the user to
        // install what they already have.
        let probe = HostProbe {
            spa_plugin: None,
            bluez_card: true,
            ..healthy_probe()
        };
        let text = render(host_checks(&probe));
        assert!(text.contains("✓ bluez audio backend"));
        assert!(!text.contains("libspa-0.2-bluetooth"));
    }

    #[test]
    fn pipewire_without_any_backend_says_what_to_install() {
        let probe = HostProbe {
            bluez_card: false,
            spa_plugin: None,
            pulse_module: false,
            ..healthy_probe()
        };
        let text = render(host_checks(&probe));
        assert!(text.contains("! bluez audio backend"));
        assert!(text.contains("libspa-0.2-bluetooth"));
    }

    #[test]
    fn probe_gives_up_instead_of_blocking() {
        // `sleep 30` stands in for a wedged bluetoothd, which really does
        // block `bluetoothctl show` for ~20 minutes.
        let start = Instant::now();
        assert_eq!(
            probe_within("sleep", &["30"], Duration::from_millis(200)),
            None
        );
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn probe_returns_output_of_a_fast_command() {
        let out = probe("echo", &["hello"]).expect("echo should succeed");
        assert_eq!(out.trim(), "hello");
        // A non-zero exit is "no answer", not an empty answer.
        assert_eq!(probe("false", &[]), None);
    }

    #[test]
    fn a_missing_card_is_blamed_on_the_right_layer() {
        // No transport on a classic device: the audio profile never
        // connected, so reinstalling the backend would be the wrong errand.
        let hint = card_missing_hint(AudioKind::Classic, Some(false));
        assert!(hint.contains("press Enter"));
        // …but a missing backend looks identical from here, so it must not
        // be ruled out.
        assert!(hint.contains("audio backend"));
        // A transport exists and still no card: that is the backend.
        for (kind, transport) in [
            (AudioKind::Classic, Some(true)),
            (AudioKind::Classic, None),
            (AudioKind::LeAudioOnly, Some(false)),
        ] {
            let hint = card_missing_hint(kind, transport);
            assert!(hint.contains("built no card"));
            assert!(!hint.contains("press Enter"));
        }
    }

    #[test]
    fn hint_calls_out_le_audio_devices() {
        // No kernel support: nothing userspace can do, so only the workaround.
        let hint = routing_hint(AudioKind::LeAudioOnly, false, false, false);
        assert!(hint.contains("no ISO support"));
        assert!(hint.contains("classic address"));
    }

    #[test]
    fn le_only_device_with_iso_but_no_card_is_not_blamed_on_the_plugin() {
        // An ISO-capable kernel is not a working LE Audio stack. Sending this
        // user to reinstall the bluez plugin would be the wrong errand.
        let hint = routing_hint(AudioKind::LeAudioOnly, true, false, false);
        assert!(hint.contains("Experimental=true"));
        assert!(hint.contains("classic address"));
        assert!(!hint.contains("plugin"));
    }

    #[test]
    fn classic_device_without_a_card_still_points_at_the_plugin() {
        let hint = routing_hint(AudioKind::Classic, true, false, false);
        assert!(hint.contains("bluez plugin"));
    }

    #[test]
    fn an_existing_sink_is_a_routing_problem_whatever_the_transport() {
        for kind in [AudioKind::Classic, AudioKind::LeAudioOnly] {
            assert!(routing_hint(kind, true, true, true).contains("sink exists"));
        }
    }

    #[test]
    fn le_audio_row_is_green_only_on_the_evidence_of_a_card() {
        // The kernel probe alone must never produce a green row: it says
        // nothing about bluetoothd or the session manager.
        // Asserted on the checks themselves: rendered hints are word-wrapped,
        // which can split a phrase across lines.
        let unproven = le_audio_check(IsoProbe::Supported, false);
        assert!(unproven.ok == Status::Warn);
        let hint = unproven.hint.as_deref().unwrap();
        assert!(hint.contains("Experimental=true"));
        assert!(hint.contains("classic address"));

        let working = le_audio_check(IsoProbe::Supported, true);
        assert!(working.ok == Status::Ok);
        assert_eq!(working.value, "LE Audio (BAP)");

        let no_kernel = le_audio_check(IsoProbe::Refused, false);
        assert!(no_kernel.ok == Status::Fail);
        assert!(
            no_kernel
                .hint
                .as_deref()
                .unwrap()
                .contains("classic address")
        );

        // A probe that could not run is not a verdict: no "cannot carry",
        // and no claim that the kernel is fine either.
        for unknown in [IsoProbe::Denied, IsoProbe::Other(24)] {
            assert!(!unknown.rules_out_le_audio());
            let check = le_audio_check(unknown, false);
            assert!(check.ok == Status::Warn);
            let hint = check.hint.as_deref().unwrap();
            assert!(hint.contains("could not be checked"));
            assert!(!hint.contains("kernel side is fine"));
            assert!(le_audio_check(unknown, true).ok == Status::Ok);
        }
        assert!(IsoProbe::NoBluetooth.rules_out_le_audio());
        assert!(!IsoProbe::Supported.rules_out_le_audio());
    }

    #[test]
    fn hints_wrap_inside_the_popup() {
        let long = "This device offers no classic A2DP, and this system cannot carry \
                    LE Audio — so it will connect but never play sound.";
        let lines = wrap(long, HINT_WIDTH);
        assert!(lines.len() > 1);
        for l in &lines {
            assert!(l.chars().count() <= HINT_WIDTH, "too wide: {l:?}");
        }
        // No text is lost to wrapping.
        assert_eq!(
            lines.join(" "),
            long.split_whitespace().collect::<Vec<_>>().join(" ")
        );
    }

    #[test]
    fn wrap_keeps_overlong_words() {
        let lines = wrap(
            "short /a/very/long/path/that/exceeds/the/width/entirely end",
            10,
        );
        assert!(lines.iter().any(|l| l.contains("/a/very/long")));
        assert!(lines.last().unwrap().contains("end"));
    }

    #[test]
    fn shortens_plugin_paths() {
        assert_eq!(
            short_path("/usr/lib/x86_64-linux-gnu/spa-0.2/bluez5/libspa-bluez5.so"),
            ".../spa-0.2/bluez5/libspa-bluez5.so"
        );
        // Three components or fewer: nothing was cut, so no "...".
        assert_eq!(
            short_path("/opt/bluez5/libspa-bluez5.so"),
            "/opt/bluez5/libspa-bluez5.so"
        );
        // A doubled slash is not a component.
        assert_eq!(
            short_path("/a//b/c/bluez5/libspa-bluez5.so"),
            ".../c/bluez5/libspa-bluez5.so"
        );
    }

    #[test]
    fn a_blocked_probe_is_not_blamed_on_the_kernel() {
        use std::io::Error;
        assert_eq!(
            classify_socket_error(&Error::from_raw_os_error(EPROTONOSUPPORT)),
            IsoProbe::Refused
        );
        assert_eq!(
            classify_socket_error(&Error::from_raw_os_error(EAFNOSUPPORT)),
            IsoProbe::NoBluetooth
        );
        // A kernel older than ISO sockets rejects the number itself.
        assert_eq!(
            classify_socket_error(&Error::from_raw_os_error(EINVAL)),
            IsoProbe::Refused
        );
        // EPERM (1) and EACCES (13): a sandbox, not the kernel's verdict.
        for errno in [1, 13] {
            assert_eq!(
                classify_socket_error(&Error::from_raw_os_error(errno)),
                IsoProbe::Denied
            );
        }
        assert_eq!(
            classify_socket_error(&Error::from_raw_os_error(24)),
            IsoProbe::Other(24)
        );

        let denied = iso_check(IsoProbe::Denied);
        assert!(denied.ok == Status::Warn);
        assert!(!denied.value.contains("kernel refuses"));
        assert!(!denied.hint.as_deref().unwrap().contains("main.conf"));
        let refused = iso_check(IsoProbe::Refused);
        assert!(refused.hint.as_deref().unwrap().contains("main.conf"));
        assert!(iso_check(IsoProbe::Supported).ok == Status::Ok);
    }

    #[test]
    fn commands_in_hints_stay_on_one_line() {
        let probe = HostProbe {
            server: None,
            iso: IsoProbe::NoBluetooth,
            ..healthy_probe()
        };
        let text = render(host_checks(&probe));
        for command in [
            "systemctl --user status pipewire",
            "sudo modprobe bluetooth",
        ] {
            assert!(
                text.lines()
                    .any(|l| l.trim_end().ends_with(&format!("→ {command}"))),
                "{command:?} was split or merged into prose:\n{text}"
            );
        }
    }

    #[test]
    fn checks_render_with_hints() {
        let mut s = String::new();
        Check::fail("sink", "missing", "do a thing").render(&mut s);
        assert!(s.contains("✗ sink"));
        assert!(s.contains("→ do a thing"));
    }
}
