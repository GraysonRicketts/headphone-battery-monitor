# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Commands

```bash
# Rust app — build and run
cargo build
cargo build --release
./target/release/headphone-battery-monitor.exe

# Python prototype — install deps and run
pip install -r requirements.txt
python monitor.py

# Test Bluetooth enumeration only (Python, no GUI)
python bluetooth.py
```

There is no automated test suite. The README describes a manual testing procedure.

## Architecture

Two implementations of the same app share the same AQS filter and battery logic.

### Rust (primary) — Win32 layered window

**`src/bluetooth.rs`** — data layer. `scan()` runs two concurrent threads: one enumerates Bluetooth AEPs (for names + connection status), one enumerates all PnP Device-kind nodes (for battery). Battery comes from DEVPKEY `{104EA319-6EE2-4701-BD47-8DDBF425BBE5}` PID 2, which Windows populates for: Classic BT headphones (HFP AT+CIND), BLE devices (GATT 0x180F read by OS). MACs are extracted from device IDs: `BTHLE\Dev_AABBCCDDEEFF\` and `BTHENUM\...\..._AABBCCDDEEFF_C00000000` patterns. Requires `RoInitialize(RO_INIT_MULTITHREADED)` on each thread (S_FALSE is acceptable).

**`src/window.rs`** — all UI and app lifecycle. Key design points:
- **Threading model**: UI runs on the main thread in a Win32 message loop. Bluetooth polling runs in a `std::thread::spawn`; it posts `WM_APP_BT_UPDATED` back to the window when done. `STATE: Mutex<Option<AppState>>` is the shared data; never hold the lock across blocking calls.
- **Rendering**: The window is created as `WS_EX_LAYERED | WS_POPUP`, then reparented into the taskbar (`Shell_TrayWnd`) as a child window. Content is rendered into a DIB via GDI, background pixels get alpha=1 (still hittable for right-click), content pixels get alpha=255, then pushed via `UpdateLayeredWindow`. Non-embedded fallback uses normal `WM_PAINT`.
- **Taskbar positioning**: `position_at_taskbar()` reads `TrayNotifyWnd` rect via `SHAppBarMessage(ABM_GETTASKBARPOS)`, then places the widget immediately left of the tray. `tray_offset` (saved to settings) shifts it further left. A `WinEventHook` on the tray thread fires when tray icons shift.
- **DPI**: `SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)` at startup. All pixel constants are base-96 values scaled through `sc(px)` at render time. `CURRENT_DPI: AtomicU32` is updated by `WM_DPICHANGED` and `refresh_dpi()`.
- **Polling**: 60-second `SetTimer(TIMER_POLL)`. Each tick spawns a thread calling `do_poll()` which wraps `bluetooth::scan()` in a channel with `recv_timeout(45s)`.
- **Config**: `%APPDATA%\HeadphoneBatteryMonitor\settings.json` stores `tray_offset` (i32) and `pinned_device_id` (string|null). Parsed with small hand-rolled helpers (`parse_json_i32`, `parse_json_str`) — no serde needed for two fields.
- **Single instance**: Named mutex `Global\HeadphoneBatteryMonitor`; silently exits if already running.
- **Startup registry**: `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\HeadphoneBatteryMonitor`.

**`src/native_interop.rs`** — Win32 helpers: taskbar/child window lookup, `embed_in_taskbar`, `get_taskbar_rect`, `set_tray_event_hook`, `wide_str`, `Color`, `colorref`. Constants: `TIMER_POLL`, `WM_APP_BT_UPDATED`.

**`src/theme.rs`** — reads `SystemUsesLightTheme` from the registry to detect dark/light mode.

**`src/models.rs`** — `BtDevice { id, name, battery: Option<u8> }` and `AppData`.

### Python (prototype/debugging tool)

**`bluetooth.py`** — async, uses `winsdk`. Same AQS filter as Rust. Can be run standalone to verify BT enumeration without the GUI.

**`monitor.py`** — tkinter widget. Threading model: tkinter on main thread, asyncio event loop on a daemon thread; `root.after(0, callback)` is the only thread-safe way to push updates to tkinter. Config at `~/.headphone-battery-monitor/config.json`.

## Battery strategy

`BatteryPlusCharging` (the obvious AEP property) is always null. Battery comes from enumerating `DeviceInformationKind::Device` nodes and reading `{104EA319-6EE2-4701-BD47-8DDBF425BBE5} 2` (DEVPKEY format, no canonical name). Windows populates this for BLE (cached GATT 0x180F) and Classic BT HFP devices. A single Device-kind pass covers all ~300 PnP devices; only ~4 will have the property set.

`DeviceInformationKind::AssociationEndpoint` with **empty** AQS filter hangs indefinitely (triggers active scanning across all protocols). Always pass a BT protocol filter for AEP enumerations.
