# Mouse Emulator

Mouse emulation from the keyboard for X11: **Win+1/2/3** press the mouse buttons, **Win+4** toggles a scroll mode driven by cursor movement. A background program with a system tray icon, written in Rust and requiring no native libraries.

The goal is to control mouse clicks using the keyboard: single clicks, holding the button, double‑clicking, and scrolling (the mouse is needed only to control the cursor position). Events are generated via the XTest extension at the X‑server level, so applications perceive them as a real mouse (as opposed to emulation at the application level).

## Features

- **Win+1** — left button (LMB):
  - a quick tap — a single click;
  - two quick taps in a row — a double click;
  - holding the key — the mouse button stays pressed until the key is released.
- **Win+2** — middle (MMB).
- **Win+3** — right (RMB).
- **Win+4** — toggle scroll mode: an anchor is placed at the current cursor position, then scrolling follows the vertical deviation from the anchor. Inside a circle of ~28 px radius there is a dead zone; beyond it the speed grows linearly with the distance (0.25 "notches"/s per pixel, at most 60 "notches"/s).
- A system tray icon (the StatusNotifierItem protocol over D-Bus) with a single menu item — "Quit". Without a tray the program still runs: exit with **Ctrl+C**.
- An overlay — the `scroll.png` image at the anchor point, so the center of scrolling is visible. If the PNG is not found, a textual warning is drawn there instead, and scrolling works as usual.
- Hotkeys are intercepted globally (XGrabKey) and work whatever the CapsLock/NumLock state.
- A clean exit: all pressed buttons and modifiers are released, all grabs are removed — nothing gets "stuck".

## How it works

Key interception uses two channels at once. A passive `XGrabKey` (Win+digit on the root window) catches presses in the regular mode; XInput 2 raw events are the second channel, which keeps working when the passive grab does not activate (for example, while the keyboard is actively grabbed by an open menu). Duplicate events from the two channels are suppressed by state flags.

Clicks are generated with `XTestFakeInput`. Before a click the program temporarily lifts the physically held modifiers (Win/Super above all), so the click goes out without Mod4 in the state — as from a real mouse — and suppresses a "lone Win tap" with an empty NoSymbol key, so the desktop environment does not open its application menu on the Win release. The echo of our own synthetic events is told apart from physical presses by the source device (the virtual XTEST keyboard) and the log of the requests we sent.

Holding a key does not turn into a series of clicks thanks to XKB *detectable auto-repeat*. Edge cases are handled separately: a modifier stuck on the server (the digit is then forwarded to the application instead of being "eaten"), and Whisker Menu opening/closing in XFCE while Win is held (the grabs are moved in time onto the menu's focus window, so the click reaches the menu item and the menu does not close from a FocusOut).

## Hotkeys

| Keys | Action |
| --- | --- |
| `Win+1` | LMB: tap — click, two taps — double click, hold — press and hold |
| `Win+2` | MMB: same |
| `Win+3` | RMB: same |
| `Win+4` | Toggle scroll mode (move the cursor up/down from the entry point) |
| `Ctrl+C` or the tray menu | Exit |

## Requirements

- An **X.org server** with the **XTest**, **XInput ≥ 2.1** and **XKB** (detectable auto-repeat) extensions — present in any modern X.Org. Wayland is not supported.
- A **Super (Win)** key and the digits 1–4 in the first group of the current layout.
- A **D-Bus session bus** — for the tray icon.
- A **tray host with StatusNotifierItem support** (KDE Plasma, Xfce with a status tray, `xembed-sni-proxy`, etc.) — optional: without it the program runs without an icon, exit with Ctrl+C.
- A **compositing manager** — optional: it gives the overlay true transparency through the ARGB32 visual; without it the pixels are blended with white.

## Dependencies

There are no native (C) libraries — every dependency is pure Rust; only the Rust toolchain is needed.

| Crate | Version | Purpose |
| --- | --- | --- |
| `x11rb` | 0.14 (features: `xkb`, `xtest`, `xinput`, `shape`) | X11 protocol client: key grabs, XTest, XI2 raw events, overlay shape masks |
| `ksni` | 0.3 (feature: `blocking`) | tray icon via the StatusNotifierItem protocol (through `zbus` 5) |
| `ctrlc` | 3 | clean exit on Ctrl+C |
| `png` | 0.17 | decoding `icon.png` and `scroll.png` |

Toolchain: **Rust (cargo), edition 2021**. With a fresh dependency resolution `ksni` 0.3.8 pulls `zbus` 5.19, which needs Rust ≥ 1.87 (verified with Rust 1.100). Exact versions are in `Cargo.toml`.

## Building

```sh
git clone https://github.com/OWNER/mouse-emulator.git
cd mouse-emulator
cargo build --release
```

The binary is `target/release/mouse-emulator` (the release profile is already configured: LTO, strip, `codegen-units = 1`).

## Data files (icons)

`icon.png` (the tray icon) and `scroll.png` (the scroll overlay) are looked up in turn:

1. next to the executable (for example, `target/release/`);
2. in `~/.config/mouse-emulator/`.

If the files are missing the program still works: the tray falls back to the standard `input-mouse` icon from the theme, and a textual warning is drawn in place of the overlay.

## Running

```sh
./target/release/mouse-emulator
```

The program runs in the background and prints the key reference to stderr.
To autostart it, copy `mouse_emulator_autostart.desktop` to `~/.config/autostart/` and adjust the `Exec=`/`Path=` paths to the actual location of your binary.
To manual start it, copy `mouse_emulator.desktop` to `~/.local/share/applications/` and adjust the `Exec=`/`Path=` paths to the actual location of your binary.

## Project structure

```
src/
  main.rs    — main loop, X event thread, hotkey and grab handling
  x11.rs     — connecting to X, global interception of Win+1/2/3/4
  logic.rs   — tap/hold/double-click for the buttons
  mouse.rs   — button and wheel emulation via XTest, modifier handling
  scroll.rs  — the Win+4 scroll mode (anchor, dead zone, speed)
  overlay.rs — the scroll.png overlay (ARGB32, shape, fallback warning)
  icon.rs    — loading icon.png for the tray
  tray.rs    — the StatusNotifierItem icon and the "Quit" menu
```

## License

MIT
