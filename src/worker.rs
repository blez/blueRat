//! Background worker: runs all blocking bluetoothctl/pactl operations so the
//! UI thread never freezes.

use std::sync::mpsc::{Receiver, Sender};
use std::thread;
use std::time::Duration;

use crate::bt::{self, AudioKind, Device, Discovered, PairEvent, PairOutcome, ToggleAction};
use crate::{audio, diag};

pub enum Cmd {
    Refresh,
    /// Idle-cadence relist. Unlike `Refresh` it must never touch adapter
    /// power: it fires unattended, and re-powering a radio the user switched
    /// off elsewhere would override their intent every few seconds.
    AutoRefresh,
    ToggleConnect {
        mac: String,
        name: String,
    },
    Scan,
    PairConnect {
        /// Every address discovered under this name. Earbuds advertise
        /// several at once and only some carry audio, so the worker ranks
        /// them and works down the list instead of trusting the user to
        /// have picked the right row.
        candidates: Vec<String>,
        name: String,
        /// The full scan-result list, so a pair failure can reopen the picker
        /// instead of forcing another 10s scan.
        others: Vec<Discovered>,
    },
    ToggleTrust {
        mac: String,
    },
    Remove {
        mac: String,
    },
    ToggleProfile {
        mac: String,
        name: String,
    },
    Details {
        mac: String,
        name: String,
    },
    /// Host-wide (and optionally per-device) audio-routing diagnostics.
    Doctor {
        device: Option<(String, String)>,
    },
    /// The user's answer to a pairing agent prompt ("yes"/"no"/PIN). Consumed
    /// inside a running PairConnect; meaningless on its own.
    PairReply(String),
}

/// Severity of a status message, so the UI colors by meaning instead of
/// sniffing message text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Info,
    Ok,
    Warn,
    Err,
}

pub enum Msg {
    Devices(Vec<Device>),
    /// A scan began: open the (empty) picker; devices stream in as Found.
    ScanStarted,
    /// One device discovered mid-scan.
    Found(Discovered),
    /// Authoritative discovered list once the scan finished. Only ever
    /// refreshes a picker that is still open.
    ScanResults(Vec<Discovered>),
    /// A pairing did not go through: open the picker again on these
    /// devices, so the user can retry without sitting through another scan.
    PickerReopen(Vec<Discovered>),
    /// A finished event for the log.
    Status(String, Tone),
    /// Live narration of the running operation ("Connecting X…",
    /// "Waiting for audio sink… (3/8)"). Shown on the spinner line and
    /// replaced by the next progress message — never logged.
    Progress(String),
    /// A pairing agent prompt: pin=true asks for text entry, otherwise it's
    /// a yes/no passkey confirmation.
    PairPrompt {
        pin: bool,
        passkey: String,
    },
    /// Raw device info for the details popup.
    Details {
        name: String,
        text: String,
    },
    OpDone,
}

pub fn spawn(rx: Receiver<Cmd>, tx: Sender<Msg>, audio_available: bool) {
    thread::spawn(move || {
        // MAC of the device whose audio the last Enter tried and failed to
        // bring up; the next Enter on it disconnects instead of retrying.
        let mut audio_gave_up: Option<String> = None;
        // Sends fail only when the UI is gone; then we just stop.
        while let Ok(cmd) = rx.recv() {
            // A stray reply with no pairing in progress is a no-op and must
            // not produce an OpDone (the app doesn't count it as pending).
            if matches!(cmd, Cmd::PairReply(_)) {
                continue;
            }
            let mut daemon_down = false;
            let ok = run(
                cmd,
                &rx,
                &tx,
                audio_available,
                &mut audio_gave_up,
                &mut daemon_down,
            );
            // The op found the daemon unresponsive and has said so;
            // relisting would only hold the UI busy for another timeout.
            // Set only where the op stopped *because* of it — a timeout it
            // worked around must not cost a successful op its relist. (An
            // idle refresh never sets it, so it always relists, which is
            // how a daemon that came back is noticed.)
            if ok && daemon_down {
                let _ = tx.send(Msg::OpDone);
                continue;
            }
            // Refresh the list after every op; retry once so a transient
            // bluetoothd hiccup doesn't leave a stale list behind a
            // just-successful operation.
            let devices = bt::paired_devices().or_else(|e| {
                // …but not after a timeout: the daemon isn't answering, and
                // asking again only doubles the wait.
                if bt::is_timeout(&e) {
                    return Err(e);
                }
                thread::sleep(Duration::from_millis(300));
                bt::paired_devices()
            });
            match devices {
                Ok(devices) => {
                    // The "Enter again to disconnect" promise is about the
                    // link that failed. Once that device has dropped, a later
                    // reconnect deserves a fresh attempt at its audio.
                    if let Some(mac) = &audio_gave_up
                        && !devices.iter().any(|d| d.connected && &d.mac == mac)
                    {
                        audio_gave_up = None;
                    }
                    let _ = tx.send(Msg::Devices(devices));
                }
                Err(e) => {
                    let _ = tx.send(Msg::Status(
                        format!("Device list may be stale: {e}"),
                        Tone::Warn,
                    ));
                }
            }
            let _ = tx.send(Msg::OpDone);
            if !ok {
                break;
            }
        }
    });
}

/// Returns false when the UI side hung up.
fn run(
    cmd: Cmd,
    rx: &Receiver<Cmd>,
    tx: &Sender<Msg>,
    audio_available: bool,
    audio_gave_up: &mut Option<String>,
    daemon_down: &mut bool,
) -> bool {
    let status = |s: String, t: Tone| tx.send(Msg::Status(s, t)).is_ok();
    let progress = |s: String| {
        let _ = tx.send(Msg::Progress(s));
    };
    // Routing failure used to be silent, which is exactly the confusing case:
    // the device connects, nothing is said, and sound keeps coming out of the
    // speakers. Always report the outcome, and explain a failure. Returns
    // whether audio ended up on the device.
    let route = |mac: &str, kind: AudioKind| -> bool {
        if !audio_available {
            let _ = tx.send(Msg::Status(
                "Connected, but audio cannot be routed ('pactl' not found)".into(),
                Tone::Warn,
            ));
            return false;
        }
        // An LE-Audio-only device cannot grow a sink on a host whose kernel
        // refuses ISO sockets. Say so now rather than after an 8s poll that
        // can only fail.
        if kind == AudioKind::LeAudioOnly && !diag::iso_socket_available() {
            let _ = tx.send(Msg::Status(
                diag::routing_failure_hint(mac, kind),
                Tone::Warn,
            ));
            return false;
        }
        if audio::route_audio(mac, |s| {
            let _ = tx.send(Msg::Progress(s));
        }) {
            let _ = tx.send(Msg::Status("Audio routed".into(), Tone::Ok));
            true
        } else {
            let _ = tx.send(Msg::Status(
                diag::routing_failure_hint(mac, kind),
                Tone::Warn,
            ));
            false
        }
    };

    match cmd {
        Cmd::PairReply(_) => {} // handled inside PairConnect; ignore here
        Cmd::Refresh => {
            if let Err(e) = bt::adapter_up() {
                *daemon_down = bt::is_timeout(&e);
                status(e, Tone::Err);
            }
        }
        // The post-op relist in spawn() is the whole job.
        Cmd::AutoRefresh => {}
        Cmd::ToggleConnect { mac, name } => {
            if let Err(e) = bt::adapter_up() {
                *daemon_down = bt::is_timeout(&e);
                status(e, Tone::Err);
                return true;
            }
            // Query live state; an error must NOT be read as "disconnected",
            // or the toggle would run the opposite action.
            let info = match bt::info(&mac) {
                Ok(i) => i,
                Err(e) => {
                    *daemon_down = bt::is_timeout(&e);
                    status(format!("Cannot read state of {name}: {e}"), Tone::Err);
                    return true;
                }
            };
            // "Connected" is not "audio connected": BlueZ counts any link,
            // so for classic audio devices ask its object tree as well. One
            // extra subprocess, and only for devices that offer A2DP.
            let link = if info.audio == AudioKind::Classic {
                bt::audio_link(&mac)
            } else {
                None
            };
            // One-shot, and only for the device it was made about: Enter on
            // another device in between must not use the promise up.
            let gave_up = audio_gave_up.as_deref() == Some(mac.as_str());
            if gave_up {
                *audio_gave_up = None;
            }
            // Without pactl nothing can be routed, so there is no audio to
            // "finish connecting" — keep Enter a plain toggle.
            let skip_audio = gave_up || !audio_available;
            match bt::toggle_action(info.connected, info.audio, link.as_ref(), skip_audio) {
                ToggleAction::Disconnect => {
                    progress(format!("Disconnecting {name}…"));
                    if bt::disconnect(&mac) {
                        status(format!("Disconnected {name}"), Tone::Ok);
                    } else {
                        status(format!("Failed to disconnect {name}"), Tone::Err);
                    }
                }
                ToggleAction::Connect => {
                    progress(format!("Connecting {name}…"));
                    match bt::connect_for(&mac, info.audio, link.as_ref()) {
                        Ok(()) => {
                            // Only audio devices grow a sink — don't make mice
                            // and keyboards wait through the 8s sink poll.
                            if !info.audio.routable() || route(&mac, info.audio) {
                                status(format!("Connected {name}"), Tone::Ok);
                            } else {
                                // The reason is the warning just above; don't
                                // end on a green line that contradicts it.
                                status(format!("Connected {name}, but without audio"), Tone::Warn);
                            }
                        }
                        Err(e) => {
                            status(format!("Connect failed ({e})"), Tone::Err);
                        }
                    }
                }
                ToggleAction::ConnectAudio => {
                    // toggle_action only returns this with a link in hand.
                    let Some(link) = link.as_ref() else {
                        return true;
                    };
                    progress(format!(
                        "{name} is connected without audio — connecting A2DP…"
                    ));
                    let up = match bt::connect_a2dp(link, &mac) {
                        Ok(()) => {
                            let routed = route(&mac, info.audio);
                            if routed {
                                status(format!("Connected audio for {name}"), Tone::Ok);
                            }
                            routed
                        }
                        Err(e) => {
                            status(
                                format!("{name}: audio profile would not connect ({e})"),
                                Tone::Warn,
                            );
                            false
                        }
                    };
                    if !up {
                        // Keep the device disconnectable: the next Enter on
                        // it drops the link instead of trying this again.
                        *audio_gave_up = Some(mac.clone());
                        status(
                            format!("{name} is still connected — Enter again to disconnect"),
                            Tone::Info,
                        );
                    }
                }
            }
        }
        Cmd::Scan => {
            // Before the picker opens: a cancel from it must count even if
            // the scan itself hasn't started yet.
            bt::scan_reset();
            if let Err(e) = bt::adapter_up() {
                *daemon_down = bt::is_timeout(&e);
                status(e, Tone::Err);
                return true;
            }
            if tx.send(Msg::ScanStarted).is_err() {
                return false;
            }
            progress("Scanning ~10s — put the device in pairing mode…".into());
            // Seed the picker with devices already in bluetoothd's cache,
            // then stream new finds as the scan reports them. `seen` mirrors
            // what the picker shows, so a failed post-scan listing can still
            // hand back a usable list instead of wedging the picker.
            let mut seen: Vec<Discovered> = bt::discovered_unpaired().unwrap_or_default();
            // Address kinds decide which addresses belong to one physical
            // device, so they must be known before the picker groups rows.
            bt::fill_addr_kinds(&mut seen);
            for d in &seen {
                let _ = tx.send(Msg::Found(d.clone()));
            }
            let completed = bt::scan_live(10, |mut d| {
                match seen.iter_mut().find(|s| s.mac == d.mac) {
                    Some(s) => {
                        s.name = d.name.clone();
                        d.addr = s.addr;
                    }
                    None => {
                        // One info call per newly seen address, not per event.
                        bt::fill_addr_kinds(std::slice::from_mut(&mut d));
                        seen.push(d.clone());
                    }
                }
                let _ = tx.send(Msg::Found(d));
            });
            match completed {
                Ok(true) => {}
                // Cancelled: the user left the picker, so nobody is waiting
                // for a final list. Skip the relist (one lookup per address)
                // and free the UI — or start the queued pairing — at once.
                Ok(false) => return true,
                // Never ran. Say so, and leave the picker on what it has
                // rather than follow up with "Nothing new found".
                Err(e) => {
                    status(format!("Scan failed: {e}"), Tone::Err);
                    return tx.send(Msg::ScanResults(seen)).is_ok();
                }
            }
            match bt::discovered_unpaired() {
                Ok(mut found) => {
                    if found.is_empty() {
                        status("Nothing new found".into(), Tone::Info);
                    }
                    bt::fill_addr_kinds(&mut found);
                    return tx.send(Msg::ScanResults(found)).is_ok();
                }
                Err(e) => {
                    status(format!("Scan listing failed: {e}"), Tone::Err);
                    return tx.send(Msg::ScanResults(seen)).is_ok();
                }
            }
        }
        Cmd::PairConnect {
            candidates,
            name,
            others,
        } => {
            if let Err(e) = bt::adapter_up() {
                *daemon_down = bt::is_timeout(&e);
                status(e, Tone::Err);
                return true;
            }
            progress(format!("Pairing {name}…"));
            // Best address first: a classic A2DP one before an LE-only one.
            // Ranking costs an `info` call each, so it happens here and not
            // during the scan.
            let ranked = bt::rank_candidates(&candidates);
            let multi = ranked.len() > 1;

            // Set when the *user* declines a prompt (or the UI goes away), as
            // opposed to an address refusing us. Without the distinction, one
            // Esc would re-raise the same prompt for every remaining address.
            let mut aborted = false;
            // The session gave no verdict at all (see `PairOutcome::Stalled`).
            let mut stalled = false;
            let mut paired_mac = None;
            for (i, mac) in ranked.iter().enumerate() {
                if multi {
                    progress(format!(
                        "Pairing {name} — address {}/{}…",
                        i + 1,
                        ranked.len()
                    ));
                }
                // Interactive session so agent prompts (passkey/PIN) reach the
                // user; fall back to the one-shot pair if it can't start.
                let ok = match bt::pair_interactive(mac, |ev| {
                    let msg = match ev {
                        PairEvent::ConfirmPasskey(passkey) => Msg::PairPrompt {
                            pin: false,
                            passkey,
                        },
                        PairEvent::RequestPin => Msg::PairPrompt {
                            pin: true,
                            passkey: String::new(),
                        },
                    };
                    if tx.send(msg).is_err() {
                        aborted = true;
                        return None;
                    }
                    loop {
                        match rx.recv() {
                            Ok(Cmd::PairReply(ans)) => {
                                // Esc sends "" for a PIN and "no" for a
                                // yes/no prompt; either means "stop", not
                                // "this address said no".
                                if ans.is_empty() || ans == "no" {
                                    aborted = true;
                                }
                                return Some(ans);
                            }
                            Ok(_) => continue, // gated by busy; nothing else expected
                            Err(_) => {
                                aborted = true;
                                return None;
                            }
                        }
                    }
                }) {
                    Ok(PairOutcome::Paired) => true,
                    Ok(PairOutcome::Refused) => false,
                    Ok(PairOutcome::Stalled) => {
                        stalled = true;
                        false
                    }
                    Err(_) => bt::pair(mac),
                };
                if ok {
                    paired_mac = Some(mac.clone());
                    break;
                }
                // Not this address's doing; the others would stall alike,
                // each for the full limit.
                if stalled {
                    break;
                }
                if aborted {
                    break;
                }
                // A device that advertises several addresses usually only
                // accepts pairing on one of them; a rejection is expected, so
                // keep going instead of reporting failure.
                if multi && i + 1 < ranked.len() {
                    let _ = tx.send(Msg::Progress(format!(
                        "{name}: address {} refused, trying the next…",
                        i + 1
                    )));
                }
            }

            let Some(mac) = paired_mac else {
                if aborted {
                    status(format!("Pairing cancelled: {name}"), Tone::Info);
                } else if stalled {
                    status(
                        format!(
                            "Pairing stalled: {name} — no answer from the device or bluetoothd"
                        ),
                        Tone::Err,
                    );
                } else {
                    status(
                        format!("Pairing failed: {name} — pick a device to retry, Esc to leave"),
                        Tone::Err,
                    );
                }
                // Reopen the picker with the same scan results so the user
                // doesn't have to sit through another 10s scan.
                return tx.send(Msg::PickerReopen(others)).is_ok();
            };
            bt::trust(&mac);
            progress(format!("Connecting {name}…"));
            // Read the audio kind before connecting, not after: it decides
            // *how* to connect (see `bt::connect_a2dp`).
            let mut kind = bt::info(&mac).map(|i| i.audio).unwrap_or_default();
            let link = if kind == AudioKind::Classic {
                bt::audio_link(&mac)
            } else {
                None
            };
            match bt::connect_for(&mac, kind, link.as_ref()) {
                Ok(()) => {
                    // A just-paired device may not have had its services
                    // resolved yet, in which case it looked like a non-audio
                    // device and got a plain connect. Look again now that it
                    // is connected, and bring A2DP up if it turns out to
                    // have one.
                    if kind != AudioKind::Classic {
                        kind = bt::info(&mac).map(|i| i.audio).unwrap_or(kind);
                        if kind == AudioKind::Classic
                            && let Some(link) = bt::audio_link(&mac)
                            && !link.transport
                        {
                            let _ = bt::connect_a2dp(&link, &mac);
                        }
                    }
                    if !kind.routable() || route(&mac, kind) {
                        status(format!("Paired & connected {name}"), Tone::Ok);
                    } else {
                        status(
                            format!("Paired & connected {name}, but without audio"),
                            Tone::Warn,
                        );
                    }
                }
                Err(e) => {
                    status(
                        format!(
                            "Paired {name}, but connect failed ({e}) — press Enter on it to retry"
                        ),
                        Tone::Warn,
                    );
                }
            }
        }
        Cmd::ToggleTrust { mac } => {
            // Same live-state rule as ToggleConnect.
            let info = match bt::info(&mac) {
                Ok(i) => i,
                Err(e) => {
                    *daemon_down = bt::is_timeout(&e);
                    status(format!("Cannot read state of {mac}: {e}"), Tone::Err);
                    return true;
                }
            };
            if info.trusted {
                if bt::untrust(&mac) {
                    status(format!("Untrusted {mac}"), Tone::Ok);
                } else {
                    status(format!("Failed to untrust {mac}"), Tone::Err);
                }
            } else if bt::trust(&mac) {
                status(format!("Trusted {mac}"), Tone::Ok);
            } else {
                status(format!("Failed to trust {mac}"), Tone::Err);
            }
        }
        Cmd::Remove { mac } => {
            if bt::remove(&mac) {
                status("Removed".into(), Tone::Ok);
            } else {
                status(format!("Failed to remove {mac}"), Tone::Err);
            }
        }
        Cmd::ToggleProfile { mac, name } => {
            if !audio_available {
                status(
                    "pactl not available — cannot switch profiles".into(),
                    Tone::Err,
                );
                return true;
            }
            progress(format!("Switching audio profile of {name}…"));
            match audio::toggle_profile(&mac) {
                Ok(profile) => {
                    // Label from the profile that actually took effect —
                    // "a2dp" alone would call a BAP switch a headset switch.
                    let mode = audio::profile_label(&profile);
                    status(format!("{name}: switched to {mode}"), Tone::Ok);
                }
                Err(e) => {
                    status(format!("Profile switch failed: {e}"), Tone::Err);
                }
            }
        }
        Cmd::Details { mac, name } => match bt::info_raw(&mac) {
            Ok(text) => {
                let _ = tx.send(Msg::Details { name, text });
            }
            Err(e) => {
                *daemon_down = bt::is_timeout(&e);
                status(format!("Cannot read info of {name}: {e}"), Tone::Err);
            }
        },
        Cmd::Doctor { device } => {
            progress("Running diagnostics…".into());
            let text = diag::report(
                device
                    .as_ref()
                    .map(|(mac, name)| (mac.as_str(), name.as_str())),
            );
            let _ = tx.send(Msg::Details {
                name: "Audio diagnostics".into(),
                text,
            });
        }
    }
    true
}
