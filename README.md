# Headphone Battery Monitor

A compact widget that sits **on your Windows taskbar** and shows the battery level of a connected Bluetooth device — no more clicking through Bluetooth menus.

```
┌────────────────────────────────────────────────────────────┐
│ [Start] [Apps...]   [WH-1000XM5  ██████░░  75%]  [tray]  │
└────────────────────────────────────────────────────────────┘
```

The widget matches the taskbar's height and position exactly. Drag it left or right to place it wherever you want.

---

## Requirements

- **Windows 10** (build 1803+) or **Windows 11**
- A Bluetooth adapter with at least one device connected

No runtime dependencies — the Rust binary is self-contained.

---

## Quick Start

Build with [Rust](https://rustup.rs/) and run:

```
cargo build --release
.\target\release\headphone-battery-monitor.exe
```

The widget appears on your taskbar immediately.

---

## Usage

| Action | What it does |
|--------|--------------|
| **Drag** left divider | Move the widget along the taskbar |
| **Right-click** anywhere on widget | Open device selection / settings menu |
| **Click a device name** in the menu | Pin that device (its battery always shows) |
| **Refresh Now** in the menu | Force an immediate battery update |
| **Start with Windows** in the menu | Toggle auto-launch on login |
| **Reset Position** in the menu | Move widget back to default position |
| **Exit** in the menu | Close the monitor |

**Battery bar colors:**
- Green — 60% and above
- Amber — 30–59%
- Red — below 30%
- Gray — no battery data

The widget auto-refreshes every **60 seconds**. Your pinned device and widget position are remembered across restarts.

---

## Testing

### Step 1 — Verify Bluetooth enumeration works
```
python bluetooth.py
```
You should see your connected Bluetooth devices listed with their battery percentages. If nothing shows, see [Troubleshooting](#troubleshooting).

### Step 2 — Launch the full app
```
.\target\release\headphone-battery-monitor.exe
```
The widget appears on the taskbar. Look for it left of the system clock.

### Step 3 — Select a device
Right-click the widget → click your headphone/headset name. A checkmark appears next to it and the battery % shows in the widget.

### Step 4 — Test persistence
Exit via the right-click menu, then relaunch. The widget should appear at the same position with the same device pinned.

### Step 5 — Test disconnect behavior
Turn off your headphones. On the next refresh (or click "Refresh Now"), the widget shows `--` for the battery. Turn them back on and refresh — the battery reading restores.

### Step 6 — Test "no devices"
Turn off all Bluetooth devices, then right-click the widget. The menu should show "No devices connected".

---

## Troubleshooting

**Widget doesn't appear on the taskbar**  
Run from a terminal to see any error output. If the taskbar embedding fails, the widget falls back to a topmost popup window.

**No devices shown**  
Your device must be **connected**, not just paired. Check Bluetooth settings — it should say "Connected". Some devices take a moment after pairing; wait 10 seconds and try Refresh Now.

**Battery shows `--` for my device**  
Your device doesn't expose battery level via the Windows Bluetooth API. This is common for gaming mice/keyboards and some older headsets. Sony, Bose, and Jabra headphones almost always work.

**Widget position is wrong after changing resolution or DPI**  
Delete `%APPDATA%\HeadphoneBatteryMonitor\settings.json` and relaunch.

---

## Configuration

Settings are stored at:
```
%APPDATA%\HeadphoneBatteryMonitor\settings.json
```

Contents: `tray_offset` (pixels left of the system tray) and `pinned_device_id`. Delete this file to reset everything.

---

## Python prototype

A Python version using tkinter + winsdk is also included (`monitor.py` / `bluetooth.py`). It requires Python 3.10+ and `pip install -r requirements.txt`. The `bluetooth.py` script can be run standalone to debug device enumeration issues independently of the UI.

---

## Uninstall

1. Exit the monitor (right-click → Exit)
2. Delete the project folder
3. Delete `%APPDATA%\HeadphoneBatteryMonitor\`
4. If "Start with Windows" was enabled, it will be removed automatically on exit — or delete `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\HeadphoneBatteryMonitor` from the registry manually
