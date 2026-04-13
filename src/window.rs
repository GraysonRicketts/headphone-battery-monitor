use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW};
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Accessibility::HWINEVENTHOOK;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::PCWSTR;

use crate::bluetooth;
use crate::models::BtDevice;
use crate::native_interop::{self, Color, TIMER_POLL, WM_APP_BT_UPDATED};
use crate::theme;

/// Wrapper to make HWND sendable across threads (safe for PostMessage usage)
#[derive(Clone, Copy)]
struct SendHwnd(isize);

unsafe impl Send for SendHwnd {}

impl SendHwnd {
    fn from_hwnd(hwnd: HWND) -> Self {
        Self(hwnd.0 as isize)
    }
    fn to_hwnd(self) -> HWND {
        HWND(self.0 as *mut _)
    }
}

/// Shared application state
struct AppState {
    hwnd: SendHwnd,
    taskbar_hwnd: Option<HWND>,
    tray_notify_hwnd: Option<HWND>,
    win_event_hook: Option<HWINEVENTHOOK>,
    is_dark: bool,
    embedded: bool,

    devices: Vec<BtDevice>,
    pinned_id: Option<String>,
    poll_interval_ms: u32, // default 60_000

    tray_offset: i32,
    dragging: bool,
    drag_start_mouse_x: i32,
    drag_start_offset: i32,
}

const IDM_START_WITH_WINDOWS: u16 = 20;
const IDM_RESET_POSITION: u16 = 30;
const IDM_DEVICE_BASE: u16 = 100;

const DIVIDER_HIT_ZONE: i32 = 13; // LEFT_DIVIDER_W + DIVIDER_RIGHT_MARGIN

const WM_DPICHANGED_MSG: u32 = 0x02E0;

/// Current system DPI (96 = 100% scaling, 144 = 150%, 192 = 200%, etc.)
static CURRENT_DPI: AtomicU32 = AtomicU32::new(96);

/// Scale a base pixel value (designed at 96 DPI) to the current DPI.
fn sc(px: i32) -> i32 {
    let dpi = CURRENT_DPI.load(Ordering::Relaxed);
    (px as f64 * dpi as f64 / 96.0).round() as i32
}

/// Re-query the monitor DPI for our window and update the cached value.
fn refresh_dpi() {
    let hwnd = {
        let state = lock_state();
        state.as_ref().map(|s| s.hwnd.to_hwnd())
    };
    if let Some(hwnd) = hwnd {
        let dpi = unsafe { GetDpiForWindow(hwnd) };
        if dpi > 0 {
            CURRENT_DPI.store(dpi, Ordering::Relaxed);
        }
    }
}

unsafe impl Send for AppState {}

static STATE: Mutex<Option<AppState>> = Mutex::new(None);

/// Lock STATE safely, recovering from poisoned mutex
fn lock_state() -> MutexGuard<'static, Option<AppState>> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

fn settings_path() -> PathBuf {
    let appdata = std::env::var("APPDATA").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(appdata)
        .join("HeadphoneBatteryMonitor")
        .join("settings.json")
}

fn parse_json_i32(content: &str, key: &str) -> Option<i32> {
    let needle = format!("\"{}\"", key);
    let pos = content.find(&needle)?;
    let rest = &content[pos + needle.len()..];
    let colon = rest.find(':')?;
    let num_str: String = rest[colon + 1..]
        .trim()
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '-')
        .collect();
    num_str.parse().ok()
}

fn parse_json_str(content: &str, key: &str) -> Option<String> {
    let needle = format!("\"{}\"", key);
    let pos = content.find(&needle)?;
    let rest = &content[pos + needle.len()..];
    let colon = rest.find(':')?;
    let after_colon = rest[colon + 1..].trim();
    if after_colon.starts_with('"') {
        let inner = &after_colon[1..];
        let end = inner.find('"')?;
        Some(inner[..end].to_string())
    } else {
        None
    }
}

fn load_settings() -> (i32, Option<String>) {
    let content = match std::fs::read_to_string(settings_path()) {
        Ok(c) => c,
        Err(_) => return (0, None),
    };
    let tray_offset = parse_json_i32(&content, "tray_offset").unwrap_or(0);
    let pinned_id = parse_json_str(&content, "pinned_device_id");
    (tray_offset, pinned_id)
}

fn save_settings(tray_offset: i32, pinned_id: &Option<String>) {
    let path = settings_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let pinned_json = match pinned_id {
        Some(id) => format!("\"{}\"", id.replace('"', "\\\"")),
        None => "null".to_string(),
    };
    let json = format!(
        "{{\n  \"tray_offset\": {},\n  \"pinned_device_id\": {}\n}}",
        tray_offset, pinned_json
    );
    let _ = std::fs::write(path, json);
}

fn save_state_settings() {
    let state = lock_state();
    if let Some(s) = state.as_ref() {
        save_settings(s.tray_offset, &s.pinned_id);
    }
}

const STARTUP_REGISTRY_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const STARTUP_REGISTRY_KEY: &str = "HeadphoneBatteryMonitor";

/// Returns true only if the startup registry value points to this executable.
fn is_startup_enabled() -> bool {
    unsafe {
        let path = native_interop::wide_str(STARTUP_REGISTRY_PATH);
        let key_name = native_interop::wide_str(STARTUP_REGISTRY_KEY);

        let mut hkey = HKEY::default();
        let result = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR::from_raw(path.as_ptr()),
            0,
            KEY_READ,
            &mut hkey,
        );
        if result.is_err() {
            return false;
        }

        let mut data_size: u32 = 0;
        let result = RegQueryValueExW(
            hkey,
            PCWSTR::from_raw(key_name.as_ptr()),
            None,
            None,
            None,
            Some(&mut data_size),
        );
        if result.is_err() || data_size == 0 {
            let _ = RegCloseKey(hkey);
            return false;
        }

        let mut buf = vec![0u8; data_size as usize];
        let result = RegQueryValueExW(
            hkey,
            PCWSTR::from_raw(key_name.as_ptr()),
            None,
            None,
            Some(buf.as_mut_ptr()),
            Some(&mut data_size),
        );
        let _ = RegCloseKey(hkey);
        if result.is_err() {
            return false;
        }

        let wide_slice = std::slice::from_raw_parts(
            buf.as_ptr() as *const u16,
            data_size as usize / 2,
        );
        let reg_value = String::from_utf16_lossy(wide_slice)
            .trim_end_matches('\0')
            .to_string();

        let mut exe_buf = [0u16; 260];
        let len = GetModuleFileNameW(None, &mut exe_buf) as usize;
        if len == 0 {
            return false;
        }
        let current_exe = String::from_utf16_lossy(&exe_buf[..len]);

        reg_value.eq_ignore_ascii_case(&current_exe)
    }
}

fn set_startup_enabled(enable: bool) {
    unsafe {
        let path = native_interop::wide_str(STARTUP_REGISTRY_PATH);

        let mut hkey = HKEY::default();
        let result = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR::from_raw(path.as_ptr()),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        );
        if result.is_err() {
            return;
        }

        let key_name = native_interop::wide_str(STARTUP_REGISTRY_KEY);

        if enable {
            let mut exe_buf = [0u16; 260];
            let len = GetModuleFileNameW(None, &mut exe_buf) as usize;
            if len > 0 {
                let byte_len = ((len + 1) * 2) as u32;
                let _ = RegSetValueExW(
                    hkey,
                    PCWSTR::from_raw(key_name.as_ptr()),
                    0,
                    REG_SZ,
                    Some(std::slice::from_raw_parts(
                        exe_buf.as_ptr() as *const u8,
                        byte_len as usize,
                    )),
                );
            }
        } else {
            let _ = RegDeleteValueW(hkey, PCWSTR::from_raw(key_name.as_ptr()));
        }

        let _ = RegCloseKey(hkey);
    }
}

// Widget dimensions — single row, tighter layout
const SEGMENT_W: i32 = 10;
const SEGMENT_H: i32 = 13;
const SEGMENT_GAP: i32 = 1;
const SEGMENT_COUNT: i32 = 10;
const CORNER_RADIUS: i32 = 2;

const LEFT_DIVIDER_W: i32 = 3;
const DIVIDER_RIGHT_MARGIN: i32 = 10;
const LABEL_WIDTH: i32 = 90;
const TEXT_WIDTH: i32 = 36;
const BAR_RIGHT_MARGIN: i32 = 4;
const RIGHT_MARGIN: i32 = 1;
const WIDGET_HEIGHT: i32 = 30;

fn total_widget_width() -> i32 {
    sc(LEFT_DIVIDER_W)
        + sc(DIVIDER_RIGHT_MARGIN)
        + sc(LABEL_WIDTH)
        + (sc(SEGMENT_W) + sc(SEGMENT_GAP)) * SEGMENT_COUNT
        - sc(SEGMENT_GAP)
        + sc(BAR_RIGHT_MARGIN)
        + sc(TEXT_WIDTH)
        + sc(RIGHT_MARGIN)
}

pub fn run() {
    // Enable Per-Monitor DPI Awareness V2 for crisp rendering at any scale factor
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        CURRENT_DPI.store(GetDpiForSystem(), Ordering::Relaxed);
    }

    // Single-instance guard: silently exit if another instance is running
    let mutex_name = native_interop::wide_str("Global\\HeadphoneBatteryMonitor");
    let _mutex = unsafe {
        let handle = CreateMutexW(None, false, PCWSTR::from_raw(mutex_name.as_ptr()));
        match handle {
            Ok(h) => {
                if GetLastError() == ERROR_ALREADY_EXISTS {
                    return;
                }
                h
            }
            Err(_) => return,
        }
    };

    let class_name = native_interop::wide_str("HeadphoneBatteryMonitor");

    unsafe {
        let hinstance = GetModuleHandleW(PCWSTR::null()).unwrap();

        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            hInstance: HINSTANCE(hinstance.0),
            hCursor: LoadCursorW(HINSTANCE::default(), IDC_ARROW).unwrap_or_default(),
            hbrBackground: HBRUSH(std::ptr::null_mut()),
            lpszClassName: PCWSTR::from_raw(class_name.as_ptr()),
            ..Default::default()
        };

        RegisterClassExW(&wc);

        // Create as layered popup (will be reparented into taskbar)
        let title = native_interop::wide_str("Headphone Battery Monitor");
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_NOACTIVATE,
            PCWSTR::from_raw(class_name.as_ptr()),
            PCWSTR::from_raw(title.as_ptr()),
            WS_POPUP,
            0,
            0,
            total_widget_width(),
            sc(WIDGET_HEIGHT),
            HWND::default(),
            HMENU::default(),
            hinstance,
            None,
        )
        .unwrap();

        let is_dark = theme::is_dark_mode();
        let mut embedded = false;
        let (saved_offset, saved_pinned_id) = load_settings();

        {
            let mut state = lock_state();
            *state = Some(AppState {
                hwnd: SendHwnd::from_hwnd(hwnd),
                taskbar_hwnd: None,
                tray_notify_hwnd: None,
                win_event_hook: None,
                is_dark,
                embedded: false,
                devices: vec![],
                pinned_id: saved_pinned_id,
                poll_interval_ms: 60_000,
                tray_offset: saved_offset,
                dragging: false,
                drag_start_mouse_x: 0,
                drag_start_offset: 0,
            });
        }

        // Try to embed in taskbar
        if let Some(taskbar_hwnd) = native_interop::find_taskbar() {
            native_interop::embed_in_taskbar(hwnd, taskbar_hwnd);
            embedded = true;

            let mut state = lock_state();
            let s = state.as_mut().unwrap();
            s.taskbar_hwnd = Some(taskbar_hwnd);
            s.embedded = true;

            let tray_notify = native_interop::find_child_window(taskbar_hwnd, "TrayNotifyWnd");
            s.tray_notify_hwnd = tray_notify;

            if let Some(tray_hwnd) = tray_notify {
                let thread_id = native_interop::get_window_thread_id(tray_hwnd);
                let hook =
                    native_interop::set_tray_event_hook(thread_id, on_tray_location_changed);
                s.win_event_hook = hook;
            }
        }

        // If not embedded, fall back to topmost popup with SetLayeredWindowAttributes
        if !embedded {
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }

        // Position and show
        position_at_taskbar();
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);

        // Initial render
        render_layered();

        // Poll timer: 60 seconds
        SetTimer(hwnd, TIMER_POLL, 60_000, None);

        // Initial poll
        let send_hwnd = SendHwnd::from_hwnd(hwnd);
        std::thread::spawn(move || {
            do_poll(send_hwnd);
        });

        // Initial theme check
        check_theme_change();

        // Message loop
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Render widget content and push to the layered window via UpdateLayeredWindow.
fn render_layered() {
    refresh_dpi();
    let (hwnd_val, is_dark, embedded, devices, pinned_id) = {
        let state = lock_state();
        match state.as_ref() {
            Some(s) => (
                s.hwnd,
                s.is_dark,
                s.embedded,
                s.devices.clone(),
                s.pinned_id.clone(),
            ),
            None => return,
        }
    };

    let hwnd = hwnd_val.to_hwnd();

    // For non-embedded fallback, just invalidate and let WM_PAINT handle it
    if !embedded {
        unsafe {
            let _ = InvalidateRect(hwnd, None, false);
        }
        return;
    }

    let width = total_widget_width();
    let height = sc(WIDGET_HEIGHT);

    let text_color = if is_dark {
        Color::from_hex("#888888")
    } else {
        Color::from_hex("#404040")
    };
    let bg_color = if is_dark {
        Color::from_hex("#1C1C1C")
    } else {
        Color::from_hex("#F3F3F3")
    };

    unsafe {
        let screen_dc = GetDC(hwnd);

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: 0, // BI_RGB
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let mem_dc = CreateCompatibleDC(screen_dc);
        let dib = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
            .unwrap_or_default();

        if dib.is_invalid() || bits.is_null() {
            let _ = DeleteDC(mem_dc);
            ReleaseDC(hwnd, screen_dc);
            return;
        }

        let old_bmp = SelectObject(mem_dc, dib);
        let pixel_count = (width * height) as usize;

        paint_content(mem_dc, width, height, is_dark, &bg_color, &text_color, &devices, &pinned_id);

        // Background pixels → alpha 1; content pixels → fully opaque
        let bg_bgr = bg_color.to_colorref();
        let pixel_data = std::slice::from_raw_parts_mut(bits as *mut u32, pixel_count);
        for px in pixel_data.iter_mut() {
            let rgb = *px & 0x00FFFFFF;
            if rgb == bg_bgr {
                *px = 0x01000000;
            } else {
                *px = rgb | 0xFF000000;
            }
        }

        let pt_src = POINT { x: 0, y: 0 };
        let sz = SIZE {
            cx: width,
            cy: height,
        };
        let blend = BLENDFUNCTION {
            BlendOp: 0,    // AC_SRC_OVER
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: 1, // AC_SRC_ALPHA
        };

        let _ = UpdateLayeredWindow(
            hwnd,
            screen_dc,
            None,
            Some(&sz),
            mem_dc,
            Some(&pt_src),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        );

        SelectObject(mem_dc, old_bmp);
        let _ = DeleteObject(dib);
        let _ = DeleteDC(mem_dc);
        ReleaseDC(hwnd, screen_dc);
    }
}

/// Returns battery bar color based on charge level and theme.
fn battery_color(pct: u8, _is_dark: bool) -> Color {
    if pct >= 60 {
        Color::from_hex("#4CAF50") // green
    } else if pct >= 30 {
        Color::from_hex("#FF9800") // amber
    } else {
        Color::from_hex("#E53935") // red
    }
}

/// Paint all widget content onto a DC.
fn paint_content(
    hdc: HDC,
    width: i32,
    height: i32,
    is_dark: bool,
    bg: &Color,
    text_color: &Color,
    devices: &[BtDevice],
    pinned_id: &Option<String>,
) {
    unsafe {
        let client_rect = RECT {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };

        let bg_brush = CreateSolidBrush(COLORREF(bg.to_colorref()));
        FillRect(hdc, &client_rect, bg_brush);
        let _ = DeleteObject(bg_brush);

        // Left divider
        let divider_h = sc(25);
        let divider_top = (height - divider_h) / 2;
        let divider_bottom = divider_top + divider_h;

        let (div_left, div_right) = if is_dark {
            ((80u8, 80u8, 80u8), (40u8, 40u8, 40u8))
        } else {
            ((160u8, 160u8, 160u8), (230u8, 230u8, 230u8))
        };

        let left_brush = CreateSolidBrush(COLORREF(native_interop::colorref(div_left.0, div_left.1, div_left.2)));
        let left_rect = RECT {
            left: 0,
            top: divider_top,
            right: sc(2),
            bottom: divider_bottom,
        };
        FillRect(hdc, &left_rect, left_brush);
        let _ = DeleteObject(left_brush);

        let right_brush = CreateSolidBrush(COLORREF(native_interop::colorref(div_right.0, div_right.1, div_right.2)));
        let right_rect = RECT {
            left: sc(2),
            top: divider_top,
            right: sc(3),
            bottom: divider_bottom,
        };
        FillRect(hdc, &right_rect, right_brush);
        let _ = DeleteObject(right_brush);

        let content_x = sc(LEFT_DIVIDER_W) + sc(DIVIDER_RIGHT_MARGIN);
        let row_y = (height - sc(SEGMENT_H)) / 2;

        let _ = SetBkMode(hdc, TRANSPARENT);
        let _ = SetTextColor(hdc, COLORREF(text_color.to_colorref()));

        let font_name = native_interop::wide_str("Segoe UI");
        let font = CreateFontW(
            sc(-12),
            0,
            0,
            0,
            FW_MEDIUM.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            OUT_TT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32,
            CLEARTYPE_QUALITY.0 as u32,
            (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
            PCWSTR::from_raw(font_name.as_ptr()),
        );
        let old_font = SelectObject(hdc, font);

        // Find the pinned device (or first connected device as fallback)
        let pinned = pinned_id
            .as_ref()
            .and_then(|id| devices.iter().find(|d| &d.id == id))
            .or_else(|| devices.first());

        match pinned {
            Some(dev) => {
                let name = truncate_name(&dev.name, 13);
                let bar_color = dev
                    .battery
                    .map(|b| battery_color(b, is_dark))
                    .unwrap_or_else(|| Color::from_hex("#888888"));
                let track = if is_dark {
                    Color::from_hex("#444444")
                } else {
                    Color::from_hex("#AAAAAA")
                };
                let pct_text = dev
                    .battery
                    .map(|b| format!("{b}%"))
                    .unwrap_or_else(|| "--".to_string());
                draw_row(hdc, content_x, row_y, &name, dev.battery, &bar_color, &track, &pct_text);
            }
            None => {
                let no_data = Color::from_hex("#888888");
                let track = if is_dark {
                    Color::from_hex("#444444")
                } else {
                    Color::from_hex("#AAAAAA")
                };
                draw_row(hdc, content_x, row_y, "No device", None, &no_data, &track, "--");
            }
        }

        SelectObject(hdc, old_font);
        let _ = DeleteObject(font);
    }
}

/// Truncate a device name to at most `max_chars` chars, appending "…" if needed.
fn truncate_name(name: &str, max_chars: usize) -> String {
    let chars: Vec<char> = name.chars().collect();
    if chars.len() <= max_chars {
        name.to_string()
    } else {
        chars[..max_chars - 1].iter().collect::<String>() + "…"
    }
}

fn do_poll(send_hwnd: SendHwnd) {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(bluetooth::scan());
    });
    let devices = rx.recv_timeout(Duration::from_secs(45)).unwrap_or_default();

    {
        let mut state = lock_state();
        if let Some(s) = state.as_mut() {
            s.devices = devices;
        }
    }

    unsafe {
        let _ = PostMessageW(
            send_hwnd.to_hwnd(),
            WM_APP_BT_UPDATED,
            WPARAM(0),
            LPARAM(0),
        );
    }
}

fn check_theme_change() {
    let new_dark = theme::is_dark_mode();
    let changed = {
        let mut state = lock_state();
        if let Some(s) = state.as_mut() {
            if s.is_dark != new_dark {
                s.is_dark = new_dark;
                true
            } else {
                false
            }
        } else {
            false
        }
    };
    if changed {
        render_layered();
    }
}

fn position_at_taskbar() {
    refresh_dpi();
    let state = lock_state();
    let s = match state.as_ref() {
        Some(s) => s,
        None => return,
    };

    if s.dragging {
        return;
    }

    let hwnd = s.hwnd.to_hwnd();
    let embedded = s.embedded;
    let tray_offset = s.tray_offset;

    let taskbar_hwnd = match s.taskbar_hwnd {
        Some(h) => h,
        None => return,
    };

    let taskbar_rect = match native_interop::get_taskbar_rect(taskbar_hwnd) {
        Some(r) => r,
        None => return,
    };

    let taskbar_height = taskbar_rect.bottom - taskbar_rect.top;
    let mut tray_left = taskbar_rect.right;

    if let Some(tray_hwnd) = native_interop::find_child_window(taskbar_hwnd, "TrayNotifyWnd") {
        if let Some(tray_rect) = native_interop::get_window_rect_safe(tray_hwnd) {
            tray_left = tray_rect.left;
        }
    }

    let widget_width = total_widget_width();
    let widget_height = sc(WIDGET_HEIGHT);

    if embedded {
        let x = tray_left - taskbar_rect.left - widget_width - tray_offset;
        let y = (taskbar_height - widget_height) / 2;
        native_interop::move_window(hwnd, x, y, widget_width, widget_height);
    } else {
        let x = tray_left - widget_width - tray_offset;
        let y = taskbar_rect.top + (taskbar_height - widget_height) / 2;
        native_interop::move_window(hwnd, x, y, widget_width, widget_height);
    }
}

/// WinEvent callback for tray icon location changes
unsafe extern "system" fn on_tray_location_changed(
    _hook: HWINEVENTHOOK,
    _event: u32,
    hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _thread: u32,
    _time: u32,
) {
    static LAST_REPOSITION: Mutex<Option<std::time::Instant>> = Mutex::new(None);

    let is_tray = {
        let state = lock_state();
        state
            .as_ref()
            .and_then(|s| s.tray_notify_hwnd)
            .map(|h| h == hwnd)
            .unwrap_or(false)
    };

    if is_tray {
        let should_reposition = {
            let mut last = LAST_REPOSITION.lock().unwrap_or_else(|e| e.into_inner());
            let now = std::time::Instant::now();
            if last
                .map(|t| now.duration_since(t).as_millis() > 500)
                .unwrap_or(true)
            {
                *last = Some(now);
                true
            } else {
                false
            }
        };
        if should_reposition {
            position_at_taskbar();
            render_layered();
        }
    }
}

/// Main window procedure
unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            let embedded = {
                let state = lock_state();
                state.as_ref().map(|s| s.embedded).unwrap_or(false)
            };
            if embedded {
                let mut ps = PAINTSTRUCT::default();
                let _ = BeginPaint(hwnd, &mut ps);
                let _ = EndPaint(hwnd, &ps);
            } else {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                paint(hdc, hwnd);
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_DISPLAYCHANGE | WM_DPICHANGED_MSG | WM_SETTINGCHANGE => {
            if msg == WM_DPICHANGED_MSG {
                let new_dpi = (wparam.0 & 0xFFFF) as u32;
                CURRENT_DPI.store(new_dpi, Ordering::Relaxed);
            }
            refresh_dpi();
            position_at_taskbar();
            render_layered();
            LRESULT(0)
        }
        WM_TIMER => {
            let timer_id = wparam.0;
            if timer_id == TIMER_POLL {
                let sh = SendHwnd::from_hwnd(hwnd);
                std::thread::spawn(move || {
                    do_poll(sh);
                });
            }
            LRESULT(0)
        }
        WM_APP_BT_UPDATED => {
            // Auto-pin first device if nothing pinned yet
            {
                let mut state = lock_state();
                if let Some(s) = state.as_mut() {
                    if s.pinned_id.is_none() && !s.devices.is_empty() {
                        s.pinned_id = Some(s.devices[0].id.clone());
                        save_settings(s.tray_offset, &s.pinned_id.clone());
                    }
                }
            }
            check_theme_change();
            render_layered();
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let is_dragging = {
                let state = lock_state();
                state.as_ref().map(|s| s.dragging).unwrap_or(false)
            };
            let hit_test = (lparam.0 & 0xFFFF) as u16;
            if is_dragging {
                let cursor = LoadCursorW(HINSTANCE::default(), IDC_SIZEWE)
                    .unwrap_or_default();
                SetCursor(cursor);
                return LRESULT(1);
            }
            if hit_test == 1 {
                // HTCLIENT
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                let _ = ScreenToClient(hwnd, &mut pt);
                if pt.x < sc(DIVIDER_HIT_ZONE) {
                    let cursor = LoadCursorW(HINSTANCE::default(), IDC_SIZEWE)
                        .unwrap_or_default();
                    SetCursor(cursor);
                    return LRESULT(1);
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_LBUTTONDOWN => {
            let client_x = (lparam.0 & 0xFFFF) as i16 as i32;
            if client_x < sc(DIVIDER_HIT_ZONE) {
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                let mut state = lock_state();
                if let Some(s) = state.as_mut() {
                    s.dragging = true;
                    s.drag_start_mouse_x = pt.x;
                    s.drag_start_offset = s.tray_offset;
                }
                SetCapture(hwnd);
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let is_dragging = {
                let state = lock_state();
                state.as_ref().map(|s| s.dragging).unwrap_or(false)
            };
            if is_dragging {
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);

                let mut state = lock_state();
                let s = match state.as_mut() {
                    Some(s) => s,
                    None => return LRESULT(0),
                };

                let delta = s.drag_start_mouse_x - pt.x;
                let mut new_offset = s.drag_start_offset + delta;

                if new_offset < 0 {
                    new_offset = 0;
                }

                if let Some(taskbar_hwnd) = s.taskbar_hwnd {
                    if let Some(taskbar_rect) = native_interop::get_taskbar_rect(taskbar_hwnd) {
                        let mut tray_left = taskbar_rect.right;
                        if let Some(tray_hwnd) =
                            native_interop::find_child_window(taskbar_hwnd, "TrayNotifyWnd")
                        {
                            if let Some(tray_rect) =
                                native_interop::get_window_rect_safe(tray_hwnd)
                            {
                                tray_left = tray_rect.left;
                            }
                        }
                        let widget_width = total_widget_width();
                        let max_offset = tray_left - taskbar_rect.left - widget_width;
                        if new_offset > max_offset {
                            new_offset = max_offset;
                        }
                    }
                }

                s.tray_offset = new_offset;

                let hwnd_val = s.hwnd.to_hwnd();
                if let Some(taskbar_hwnd) = s.taskbar_hwnd {
                    if let Some(taskbar_rect) = native_interop::get_taskbar_rect(taskbar_hwnd) {
                        let taskbar_height = taskbar_rect.bottom - taskbar_rect.top;
                        let mut tray_left = taskbar_rect.right;
                        if let Some(tray_hwnd) =
                            native_interop::find_child_window(taskbar_hwnd, "TrayNotifyWnd")
                        {
                            if let Some(tray_rect) =
                                native_interop::get_window_rect_safe(tray_hwnd)
                            {
                                tray_left = tray_rect.left;
                            }
                        }
                        let widget_width = total_widget_width();
                        let widget_height = sc(WIDGET_HEIGHT);
                        if s.embedded {
                            let x =
                                tray_left - taskbar_rect.left - widget_width - new_offset;
                            let y = (taskbar_height - widget_height) / 2;
                            native_interop::move_window(hwnd_val, x, y, widget_width, widget_height);
                        } else {
                            let x = tray_left - widget_width - new_offset;
                            let y = taskbar_rect.top
                                + (taskbar_height - widget_height) / 2;
                            native_interop::move_window(hwnd_val, x, y, widget_width, widget_height);
                        }
                    }
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let was_dragging = {
                let mut state = lock_state();
                if let Some(s) = state.as_mut() {
                    if s.dragging {
                        s.dragging = false;
                        Some(s.tray_offset)
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            if was_dragging.is_some() {
                let _ = ReleaseCapture();
                save_state_settings();
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            show_context_menu(hwnd);
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = wparam.0 as u16;
            match id {
                // Refresh Now
                1 => {
                    let sh = SendHwnd::from_hwnd(hwnd);
                    std::thread::spawn(move || {
                        do_poll(sh);
                    });
                }
                // Exit
                2 => {
                    let hook = {
                        let state = lock_state();
                        state.as_ref().and_then(|s| s.win_event_hook)
                    };
                    if let Some(h) = hook {
                        native_interop::unhook_win_event(h);
                    }
                    PostQuitMessage(0);
                }
                IDM_START_WITH_WINDOWS => {
                    set_startup_enabled(!is_startup_enabled());
                }
                IDM_RESET_POSITION => {
                    {
                        let mut state = lock_state();
                        if let Some(s) = state.as_mut() {
                            s.tray_offset = 0;
                        }
                    }
                    save_state_settings();
                    position_at_taskbar();
                }
                id if id >= IDM_DEVICE_BASE => {
                    let idx = (id - IDM_DEVICE_BASE) as usize;
                    let new_pinned = {
                        let state = lock_state();
                        state
                            .as_ref()
                            .and_then(|s| s.devices.get(idx))
                            .map(|d| d.id.clone())
                    };
                    if let Some(device_id) = new_pinned {
                        {
                            let mut state = lock_state();
                            if let Some(s) = state.as_mut() {
                                s.pinned_id = Some(device_id);
                                save_settings(s.tray_offset, &s.pinned_id.clone());
                            }
                        }
                        render_layered();
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            let hook = {
                let state = lock_state();
                state.as_ref().and_then(|s| s.win_event_hook)
            };
            if let Some(h) = hook {
                native_interop::unhook_win_event(h);
            }
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn show_context_menu(hwnd: HWND) {
    unsafe {
        let (devices, pinned_id) = {
            let state = lock_state();
            match state.as_ref() {
                Some(s) => (s.devices.clone(), s.pinned_id.clone()),
                None => return,
            }
        };

        let menu = CreatePopupMenu().unwrap();

        // Device list
        if devices.is_empty() {
            let no_dev_str = native_interop::wide_str("No devices connected");
            let _ = AppendMenuW(menu, MF_GRAYED, 0, PCWSTR::from_raw(no_dev_str.as_ptr()));
        } else {
            for (i, dev) in devices.iter().enumerate() {
                let label = if let Some(b) = dev.battery {
                    format!("{}  ({}%)", truncate_name(&dev.name, 22), b)
                } else {
                    format!("{}  (--)", truncate_name(&dev.name, 22))
                };
                let is_pinned = pinned_id.as_deref() == Some(dev.id.as_str());
                let flags = if is_pinned { MF_CHECKED } else { MENU_ITEM_FLAGS(0) };
                let label_wide = native_interop::wide_str(&label);
                let _ = AppendMenuW(
                    menu,
                    flags,
                    (IDM_DEVICE_BASE as usize) + i,
                    PCWSTR::from_raw(label_wide.as_ptr()),
                );
            }
        }

        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());

        let refresh_str = native_interop::wide_str("Refresh Now");
        let _ = AppendMenuW(menu, MENU_ITEM_FLAGS(0), 1, PCWSTR::from_raw(refresh_str.as_ptr()));

        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());

        let startup_str = native_interop::wide_str("Start with Windows");
        let startup_flags = if is_startup_enabled() { MF_CHECKED } else { MENU_ITEM_FLAGS(0) };
        let _ = AppendMenuW(
            menu,
            startup_flags,
            IDM_START_WITH_WINDOWS as usize,
            PCWSTR::from_raw(startup_str.as_ptr()),
        );

        let reset_str = native_interop::wide_str("Reset Position");
        let _ = AppendMenuW(
            menu,
            MENU_ITEM_FLAGS(0),
            IDM_RESET_POSITION as usize,
            PCWSTR::from_raw(reset_str.as_ptr()),
        );

        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());

        let exit_str = native_interop::wide_str("Exit");
        let _ = AppendMenuW(menu, MENU_ITEM_FLAGS(0), 2, PCWSTR::from_raw(exit_str.as_ptr()));

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let _ = TrackPopupMenu(menu, TPM_RIGHTBUTTON, pt.x, pt.y, 0, hwnd, None);
        let _ = DestroyMenu(menu);
    }
}

/// Paint for non-embedded fallback (normal WM_PAINT path)
fn paint(hdc: HDC, hwnd: HWND) {
    let (is_dark, devices, pinned_id) = {
        let state = lock_state();
        match state.as_ref() {
            Some(s) => (s.is_dark, s.devices.clone(), s.pinned_id.clone()),
            None => return,
        }
    };

    let text_color = if is_dark {
        Color::from_hex("#888888")
    } else {
        Color::from_hex("#404040")
    };
    let bg_color = if is_dark {
        Color::from_hex("#1C1C1C")
    } else {
        Color::from_hex("#F3F3F3")
    };

    unsafe {
        let mut client_rect = RECT::default();
        let _ = GetClientRect(hwnd, &mut client_rect);
        let width = client_rect.right - client_rect.left;
        let height = client_rect.bottom - client_rect.top;

        if width <= 0 || height <= 0 {
            return;
        }

        let mem_dc = CreateCompatibleDC(hdc);
        let mem_bmp = CreateCompatibleBitmap(hdc, width, height);
        let old_bmp = SelectObject(mem_dc, mem_bmp);

        paint_content(mem_dc, width, height, is_dark, &bg_color, &text_color, &devices, &pinned_id);

        let _ = BitBlt(hdc, 0, 0, width, height, mem_dc, 0, 0, SRCCOPY);

        SelectObject(mem_dc, old_bmp);
        let _ = DeleteObject(mem_bmp);
        let _ = DeleteDC(mem_dc);
    }
}

fn draw_row(
    hdc: HDC,
    x: i32,
    y: i32,
    label: &str,
    battery: Option<u8>,
    bar_color: &Color,
    track: &Color,
    text: &str,
) {
    let seg_w = sc(SEGMENT_W);
    let seg_h = sc(SEGMENT_H);
    let seg_gap = sc(SEGMENT_GAP);
    let corner_r = sc(CORNER_RADIUS);

    unsafe {
        // Device name label
        let mut label_wide: Vec<u16> = label.encode_utf16().collect();
        let mut label_rect = RECT {
            left: x,
            top: y,
            right: x + sc(LABEL_WIDTH),
            bottom: y + seg_h,
        };
        let _ = DrawTextW(
            hdc,
            &mut label_wide,
            &mut label_rect,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );

        let bar_x = x + sc(LABEL_WIDTH);

        // Battery segments (integer pct — all-or-nothing per segment)
        let filled_segments = battery
            .map(|b| ((b as i32 * SEGMENT_COUNT + 99) / 100).min(SEGMENT_COUNT))
            .unwrap_or(0);

        for i in 0..SEGMENT_COUNT {
            let seg_x = bar_x + i * (seg_w + seg_gap);
            let seg_rect = RECT {
                left: seg_x,
                top: y,
                right: seg_x + seg_w,
                bottom: y + seg_h,
            };
            let color = if i < filled_segments { bar_color } else { track };
            draw_rounded_rect(hdc, &seg_rect, color, corner_r);
        }

        // Percentage text
        let text_x = bar_x + SEGMENT_COUNT * (seg_w + seg_gap) - seg_gap + sc(BAR_RIGHT_MARGIN);
        let mut text_wide: Vec<u16> = text.encode_utf16().collect();
        let mut text_rect = RECT {
            left: text_x,
            top: y,
            right: text_x + sc(TEXT_WIDTH),
            bottom: y + seg_h,
        };
        let _ = DrawTextW(
            hdc,
            &mut text_wide,
            &mut text_rect,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );
    }
}

fn draw_rounded_rect(hdc: HDC, rect: &RECT, color: &Color, radius: i32) {
    unsafe {
        let brush = CreateSolidBrush(COLORREF(color.to_colorref()));
        let rgn = CreateRoundRectRgn(
            rect.left,
            rect.top,
            rect.right + 1,
            rect.bottom + 1,
            radius * 2,
            radius * 2,
        );
        let _ = FillRgn(hdc, rgn, brush);
        let _ = DeleteObject(rgn);
        let _ = DeleteObject(brush);
    }
}
