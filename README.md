# blueRat

![blueRat banner](assets/banner.png)

**blueRat** is a TUI Bluetooth manager for Linux built with [ratatui](https://ratatui.rs/).
It wraps `bluetoothctl` and `pactl`, so there are no D-Bus bindings and no daemon —
just the tools you already have, with a fast keyboard-driven interface on top.

## Features

- Paired-device list with live connected / trusted state, battery level,
  connected devices first — auto-refreshed every few seconds
- Enter toggles connect / disconnect
- Live scan & pair: discovered devices stream into the picker in real time,
  including devices that need passkey confirmation or PIN entry
- Trust / untrust and remove (with confirmation)
- Automatic audio routing: a freshly connected audio device becomes the
  default sink and existing streams move to it (PipeWire and PulseAudio) —
  and when no sink appears, blueRat says why instead of failing silently
- One row per device in the scan picker: earbuds that advertise several
  addresses at once are collapsed, and blueRat pairs the address that
  actually carries audio
- Audio profile toggle: switch a headset between high-quality playback
  (A2DP or LE Audio) and HFP/HSP (microphone enabled)
- Built-in doctor (`d`, or `--doctor`) for the classic "connected but sound
  still comes out of the speakers" case
- Fuzzy filter, device details popup, banner-style event log
- All blocking operations run on a worker thread — the UI never freezes

## Keys

| Key                    | Action                                                        |
|------------------------|---------------------------------------------------------------|
| `j` / `k` / arrows     | navigate                                                      |
| `Enter`                | connect / disconnect (in scan picker: pair + trust + connect) |
| `s`                    | scan & pair new device (live picker)                          |
| `a`                    | toggle audio profile (A2DP ↔ headset/mic)                     |
| `i`                    | device details popup (`j`/`k` scroll)                         |
| `/`                    | fuzzy filter the device list                                  |
| `t`                    | toggle trust                                                  |
| `x` / `Del`            | remove device (confirmation)                                  |
| `d`                    | audio diagnostics for the host + selected device               |
| `r`                    | refresh                                                       |
| `+` / `-` / `0`        | zoom the terminal font in / out / back to normal (remembered) |
| `?`                    | all key bindings                                              |
| `q` / `Esc` / `Ctrl-C` | quit / back (Esc clears the filter first)                     |

The bottom border shows as many of these as fit; on a narrow window the least
important chips drop out, and `?` opens the full list.

Zoom works by asking the terminal itself, which only some allow: GNOME
Terminal and Alacritty, on X11 (it needs `xprop`, plus `gdbus` for GNOME
Terminal). Elsewhere `+` says so, and the terminal's own zoom keys still work.
The level is kept in `~/.config/bluerat/zoom`.

## Requirements

- `bluetoothctl` (bluez) — required
- a [Nerd Font](https://www.nerdfonts.com/) in your terminal — the icons are
  Nerd Font glyphs and show as empty boxes without one
- `pactl` (pulseaudio-utils / pipewire-pulse) — optional, for audio routing
- `stdbuf` (coreutils) — optional, lets devices appear in the scan picker
  as they are found instead of all at once when the scan ends
- `busctl` (systemd) — optional, used to connect a headset's A2DP profile
  directly; without it blueRat falls back to plain `bluetoothctl connect`
- a Bluetooth audio backend — this is the one people miss, because without
  it devices pair and connect normally and simply never produce a sink:
  - **Debian/Ubuntu** — `libspa-0.2-bluetooth`
  - **Fedora** — `pipewire-audio`
  - **Arch** — included in `pipewire`
  - **PulseAudio (not PipeWire)** — `pulseaudio-module-bluetooth`

Run `bluerat --doctor` to check all of the above at once.

## Troubleshooting: it connects, but audio still goes to the speakers

Press `d` in blueRat (or run `bluerat --doctor [MAC]`). The usual causes:

**The audio backend is missing.** The device connects, but no `bluez_card`
is ever created. Install the package for your distribution from the list
above and restart the session manager
(`systemctl --user restart wireplumber pipewire`).

**You paired the wrong address.** Modern earbuds advertise on several
addresses at once — a classic (BR/EDR) one that carries A2DP audio, plus
rotating LE addresses that carry only control services. They all show the
same name, so pairing the one you happen to see first is a coin flip; the LE
one connects happily and plays nothing.

blueRat collapses these into a single picker row and prefers the classic
address, so scanning and pairing from inside blueRat avoids the problem. The
two buds of a set share a row as well: two fixed addresses that differ only in
the last octet, at least one of them advertising LE Audio. If the first of
them to pair turns out to play nothing, blueRat goes on to pair the other. Two
identical headsets in the same room still keep a row each and stay separately
pairable. If you
already paired the wrong one, remove it with `x`, put the device back in
pairing mode, and pair again from the scan picker.

**It connected over the wrong radio, or something else holds the link.**
BlueZ calls a device "connected" as soon as any link exists. For dual-mode
earbuds that also advertise LE Audio, a plain `bluetoothctl connect` often
opens the LE link, which carries no A2DP; a companion app holding a serial
connection looks the same. blueRat therefore connects the A2DP profile by
name, and pressing `Enter` on a device that is connected without audio
connects its audio instead of disconnecting it. If that fails, `Enter` once
more disconnects.

**The device is LE Audio only.** Some devices offer no classic A2DP at all.
LE Audio needs three things: a kernel that permits ISO sockets,
`Experimental = true` and `KernelExperimental = true` under `[General]` in
`/etc/bluetooth/main.conf`, and a session manager with BAP support. `--doctor`
probes the socket directly rather than trusting the config, so it can tell you
when the kernel is the blocker. A kernel that passes is not proof the rest
works: for an LE-Audio-only device, the check only goes green once a card for
it actually exists. If none appears, pair the device's classic address instead.

## Build & install

Needs Rust 1.88 or newer.

```sh
make release          # build target/release/bluerat
make install          # install binary, icon and .desktop to ~/.local
make PREFIX=/usr/local install   # system-wide instead
make install LAUNCHER='gnome-terminal --hide-menubar --'   # launcher opens this terminal
make test             # unit tests
```

## CLI flags

```sh
bluerat                 # the TUI
bluerat --doctor        # host audio diagnostics
bluerat --doctor MAC    # host + one device, for bug reports
bluerat --help
```
