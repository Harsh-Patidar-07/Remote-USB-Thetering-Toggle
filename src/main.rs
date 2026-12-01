use std::collections::HashSet;
use std::env;
use std::ffi::CString;
use std::fs;
use std::net::{SocketAddr, TcpStream};
use std::os::raw::{c_char, c_int, c_ulong};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use x11_dl::xlib::{self, XButtonEvent, XClientMessageEvent, XEvent, Xlib};

#[derive(Clone, Debug, PartialEq)]
enum DeviceStatus {
    Unauthorized,
    Ready {
        tethering_on: bool,
        bat_level: Option<i32>,
        bat_temp_c: Option<f32>,
        mobile_data_on: Option<bool>,
        wifi_rssi: Option<i32>,
    },
}

#[derive(Clone, Debug, PartialEq)]
struct PhoneDevice {
    serial: String,
    status: DeviceStatus,
}

#[derive(Clone, Debug, PartialEq)]
struct NetStats {
    usb_iface: Option<String>,
    internet_online: bool,
    rx_bps: u64,
    tx_bps: u64,
}

struct AppState {
    devices: Vec<PhoneDevice>,
    selected_idx: usize,
    net: NetStats,
    auto_bridge: bool,
    manually_disabled: HashSet<String>,
    busy: bool,
    last_error: Option<String>,
    dirty: bool,
}

#[derive(Clone, Copy)]
struct Rect {
    x: i32,
    y: i32,
    w: u32,
    h: u32,
}

impl Rect {
    fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px <= self.x + self.w as i32 && py >= self.y && py <= self.y + self.h as i32
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() > 1 {
        handle_cli(&args[1]);
        return;
    }

    let initial_devices = poll_all_devices();
    let initial_net = poll_net_stats(None);

    let state = Arc::new(Mutex::new(AppState {
        devices: initial_devices,
        selected_idx: 0,
        net: initial_net,
        auto_bridge: false,
        manually_disabled: HashSet::new(),
        busy: false,
        last_error: None,
        dirty: true,
    }));

    // Background telemetry + auto-bridge worker
    let bg_state = Arc::clone(&state);
    thread::spawn(move || {
        let mut prev_bytes: Option<(String, u64, u64, Instant)> = None;

        loop {
            thread::sleep(Duration::from_millis(1500));

            let is_busy = bg_state.lock().map(|s| s.busy).unwrap_or(false);
            if is_busy {
                continue;
            }

            let devices = poll_all_devices();
            let net = poll_net_stats(prev_bytes.as_ref());

            if let Some(ref iface) = net.usb_iface {
                if let Some((rx, tx)) = read_iface_bytes(iface) {
                    prev_bytes = Some((iface.clone(), rx, tx, Instant::now()));
                }
            } else {
                prev_bytes = None;
            }

            let mut auto_target: Option<String> = None;

            if let Ok(mut s) = bg_state.lock() {
                // Prune disconnected serials from manual-off override list
                let active_serials: HashSet<String> =
                    devices.iter().map(|d| d.serial.clone()).collect();
                s.manually_disabled
                    .retain(|serial| active_serials.contains(serial));

                if s.selected_idx >= devices.len() {
                    s.selected_idx = 0;
                }

                // Check if Auto-Bridge should trigger on the selected ready device
                if s.auto_bridge && !s.busy {
                    if let Some(dev) = devices.get(s.selected_idx) {
                        if let DeviceStatus::Ready {
                            tethering_on: false,
                            ..
                        } = dev.status
                        {
                            if !s.manually_disabled.contains(&dev.serial) {
                                auto_target = Some(dev.serial.clone());
                                s.busy = true;
                            }
                        }
                    }
                }

                if s.devices != devices || s.net != net {
                    s.devices = devices;
                    s.net = net;
                    s.dirty = true;
                }
            }

            if let Some(serial) = auto_target {
                let err = set_usb_tethering(&serial, true).err();
                thread::sleep(Duration::from_millis(1200));
                let updated = poll_all_devices();
                if let Ok(mut s) = bg_state.lock() {
                    s.devices = updated;
                    s.last_error = err;
                    s.busy = false;
                    s.dirty = true;
                }
            }
        }
    });

    run_x11_gui(state);
}

fn handle_cli(flag: &str) {
    match flag {
        "--help" | "-h" => {
            println!("Usage: usb-net-toggle [--on | --off | --status]");
        }
        "--status" => {
            let devices = poll_all_devices();
            let net = poll_net_stats(None);
            println!(
                "Internet: {} | USB Interface: {}",
                if net.internet_online {
                    "ONLINE"
                } else {
                    "OFFLINE"
                },
                net.usb_iface.as_deref().unwrap_or("none")
            );
            for d in devices {
                println!("  {} -> {:?}", d.serial, d.status);
            }
        }
        "--on" | "--off" => {
            let enable = flag == "--on";
            let devices = poll_all_devices();
            if let Some(dev) = devices
                .iter()
                .find(|d| matches!(d.status, DeviceStatus::Ready { .. }))
            {
                match set_usb_tethering(&dev.serial, enable) {
                    Ok(()) => println!(
                        "USB tethering turned {} on {}",
                        if enable { "ON" } else { "OFF" },
                        dev.serial
                    ),
                    Err(e) => eprintln!("Error: {e}"),
                }
            } else {
                eprintln!("No authorized ADB device found.");
            }
        }
        _ => eprintln!("Unknown flag '{flag}'. Use --help."),
    }
}

fn run_x11_gui(state: Arc<Mutex<AppState>>) {
    let xlib = Xlib::open().expect("Failed to load libX11.so");

    unsafe {
        let display = (xlib.XOpenDisplay)(std::ptr::null());
        assert!(!display.is_null(), "Cannot open X11 display");

        let screen = (xlib.XDefaultScreen)(display);
        let root = (xlib.XRootWindow)(display, screen);

        let win_w: u32 = 440;
        let win_h: u32 = 285;

        let bg_color: c_ulong = 0x191724;
        let window = (xlib.XCreateSimpleWindow)(
            display, root, 200, 200, win_w, win_h, 0, bg_color, bg_color,
        );

        let title = CString::new("USB Net Bridge").unwrap();
        (xlib.XStoreName)(display, window, title.as_ptr());

        let wm_delete_name = CString::new("WM_DELETE_WINDOW").unwrap();
        let mut wm_delete = (xlib.XInternAtom)(display, wm_delete_name.as_ptr(), xlib::False);
        (xlib.XSetWMProtocols)(display, window, &mut wm_delete, 1);

        (xlib.XSelectInput)(display, window, xlib::ExposureMask | xlib::ButtonPressMask);
        (xlib.XMapWindow)(display, window);

        let gc = (xlib.XCreateGC)(display, window, 0, std::ptr::null_mut());

        for font_name in ["9x15bold", "10x20", "fixed"] {
            let c_font = CString::new(font_name).unwrap();
            let font = (xlib.XLoadQueryFont)(display, c_font.as_ptr());
            if !font.is_null() {
                (xlib.XSetFont)(display, gc, (*font).fid);
                break;
            }
        }

        // Row 1 buttons (Primary controls)
        let toggle_btn = Rect {
            x: 20,
            y: 162,
            w: 196,
            h: 44,
        };
        let refresh_btn = Rect {
            x: 226,
            y: 162,
            w: 92,
            h: 44,
        };
        let auto_btn = Rect {
            x: 328,
            y: 162,
            w: 92,
            h: 44,
        };

        // Row 2 buttons (Device utilities)
        let sleep_btn = Rect {
            x: 20,
            y: 218,
            w: 126,
            h: 40,
        };
        let kill_data_btn = Rect {
            x: 157,
            y: 218,
            w: 126,
            h: 40,
        };
        let next_dev_btn = Rect {
            x: 294,
            y: 218,
            w: 126,
            h: 40,
        };

        let mut last_draw = Instant::now();

        loop {
            while (xlib.XPending)(display) > 0 {
                let mut event: XEvent = std::mem::zeroed();
                (xlib.XNextEvent)(display, &mut event);

                match event.get_type() {
                    xlib::Expose => {
                        if let Ok(mut s) = state.lock() {
                            s.dirty = true;
                        }
                    }
                    xlib::ButtonPress => {
                        let btn = XButtonEvent::from(event);
                        if btn.button == 1 {
                            if toggle_btn.contains(btn.x, btn.y) {
                                trigger_toggle(Arc::clone(&state));
                            } else if refresh_btn.contains(btn.x, btn.y) {
                                trigger_refresh(Arc::clone(&state));
                            } else if auto_btn.contains(btn.x, btn.y) {
                                if let Ok(mut s) = state.lock() {
                                    s.auto_bridge = !s.auto_bridge;
                                    s.manually_disabled.clear();
                                    s.dirty = true;
                                }
                            } else if sleep_btn.contains(btn.x, btn.y) {
                                trigger_phone_cmd(Arc::clone(&state), PhoneAction::SleepScreen);
                            } else if kill_data_btn.contains(btn.x, btn.y) {
                                trigger_phone_cmd(Arc::clone(&state), PhoneAction::DisableData);
                            } else if next_dev_btn.contains(btn.x, btn.y) {
                                if let Ok(mut s) = state.lock() {
                                    if s.devices.len() > 1 {
                                        s.selected_idx = (s.selected_idx + 1) % s.devices.len();
                                        s.dirty = true;
                                    }
                                }
                            }
                        }
                    }
                    xlib::ClientMessage => {
                        let client_ev = XClientMessageEvent::from(event);
                        if client_ev.data.get_long(0) as c_ulong == wm_delete {
                            (xlib.XCloseDisplay)(display);
                            return;
                        }
                    }
                    _ => {}
                }
            }

            let should_draw = state.lock().map(|s| s.dirty).unwrap_or(false)
                || last_draw.elapsed() >= Duration::from_millis(500);

            if should_draw {
                let (devices, selected_idx, net, auto_bridge, busy, last_error) = {
                    let mut s = state.lock().unwrap();
                    s.dirty = false;
                    (
                        s.devices.clone(),
                        s.selected_idx,
                        s.net.clone(),
                        s.auto_bridge,
                        s.busy,
                        s.last_error.clone(),
                    )
                };

                draw_ui(
                    &xlib,
                    display,
                    window,
                    gc,
                    win_w,
                    win_h,
                    [
                        toggle_btn,
                        refresh_btn,
                        auto_btn,
                        sleep_btn,
                        kill_data_btn,
                        next_dev_btn,
                    ],
                    &devices,
                    selected_idx,
                    &net,
                    auto_bridge,
                    busy,
                    last_error.as_deref(),
                );
                last_draw = Instant::now();
            }

            thread::sleep(Duration::from_millis(40));
        }
    }
}

enum PhoneAction {
    SleepScreen,
    DisableData,
}

fn trigger_refresh(state: Arc<Mutex<AppState>>) {
    if let Ok(mut s) = state.lock() {
        if s.busy {
            return;
        }
        s.busy = true;
        s.last_error = None;
        s.dirty = true;
    }

    thread::spawn(move || {
        let devices = poll_all_devices();
        let net = poll_net_stats(None);
        if let Ok(mut s) = state.lock() {
            s.devices = devices;
            s.net = net;
            s.busy = false;
            s.dirty = true;
        }
    });
}

fn trigger_toggle(state: Arc<Mutex<AppState>>) {
    let job = {
        let mut s = state.lock().unwrap();
        if s.busy {
            return;
        }
        let target = match s.devices.get(s.selected_idx) {
            Some(PhoneDevice {
                serial,
                status: DeviceStatus::Ready { tethering_on, .. },
            }) => Some((serial.clone(), !tethering_on)),
            _ => None,
        };

        if let Some((serial, enable)) = target {
            if enable {
                s.manually_disabled.remove(&serial);
            } else {
                s.manually_disabled.insert(serial.clone());
            }
            s.busy = true;
            s.last_error = None;
            s.dirty = true;
            Some((serial, enable))
        } else {
            None
        }
    };

    if let Some((serial, enable)) = job {
        thread::spawn(move || {
            let err = set_usb_tethering(&serial, enable).err();
            thread::sleep(Duration::from_millis(1300));
            let devices = poll_all_devices();
            let net = poll_net_stats(None);

            if let Ok(mut s) = state.lock() {
                s.devices = devices;
                s.net = net;
                s.last_error = err;
                s.busy = false;
                s.dirty = true;
            }
        });
    }
}

fn trigger_phone_cmd(state: Arc<Mutex<AppState>>, action: PhoneAction) {
    let serial_opt = {
        let mut s = state.lock().unwrap();
        if s.busy {
            return;
        }
        match s.devices.get(s.selected_idx) {
            Some(PhoneDevice {
                serial,
                status: DeviceStatus::Ready { .. },
            }) => {
                let ser = serial.clone();
                s.busy = true;
                s.last_error = None;
                s.dirty = true;
                Some(ser)
            }
            _ => None,
        }
    };

    if let Some(serial) = serial_opt {
        thread::spawn(move || {
            let res = match action {
                PhoneAction::SleepScreen => {
                    run_adb(&serial, &["shell", "input", "keyevent", "223"])
                }
                PhoneAction::DisableData => run_adb(&serial, &["shell", "svc", "data", "disable"]),
            };
            let devices = poll_all_devices();
            if let Ok(mut s) = state.lock() {
                s.devices = devices;
                s.last_error = res.err();
                s.busy = false;
                s.dirty = true;
            }
        });
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_ui(
    xlib: &Xlib,
    display: *mut xlib::Display,
    window: c_ulong,
    gc: xlib::GC,
    win_w: u32,
    win_h: u32,
    btns: [Rect; 6],
    devices: &[PhoneDevice],
    selected_idx: usize,
    net: &NetStats,
    auto_bridge: bool,
    busy: bool,
    last_error: Option<&str>,
) {
    let [toggle_btn, refresh_btn, auto_btn, sleep_btn, kill_data_btn, next_dev_btn] = btns;

    // Background
    (xlib.XSetForeground)(display, gc, 0x191724);
    (xlib.XFillRectangle)(display, window, gc, 0, 0, win_w, win_h);

    // Header + Live RX/TX Speed
    draw_text(
        xlib,
        display,
        window,
        gc,
        20,
        30,
        0xE0DEF4,
        "USB Net Bridge",
    );
    let speed_str = format!(
        "RX:{}  TX:{}",
        format_rate(net.rx_bps),
        format_rate(net.tx_bps)
    );
    let speed_x = (win_w as i32 - (speed_str.len() as i32 * 9) - 20).max(170);
    draw_text(xlib, display, window, gc, speed_x, 30, 0x9CCFD8, &speed_str);

    // Divider line
    (xlib.XSetForeground)(display, gc, 0x26233A);
    (xlib.XDrawLine)(display, window, gc, 20, 42, (win_w - 20) as i32, 42);

    let current_dev = devices.get(selected_idx);

    let (
        status_color,
        status_line,
        dev_line,
        bat_line,
        bat_color,
        radio_line,
        radio_color,
        toggle_label,
        toggle_bg,
        dev_ready,
    ) = match current_dev {
        None => (
            0xEB6F92,
            String::from("STATUS: NO PHONE DETECTED"),
            String::from("Plug in phone with USB Debugging ON"),
            String::new(),
            0x908CAA,
            String::from("Waiting for ADB connection..."),
            0x6E6A86,
            "No Device",
            0x26233A,
            false,
        ),
        Some(PhoneDevice {
            serial,
            status: DeviceStatus::Unauthorized,
        }) => (
            0xF6C177,
            String::from("STATUS: UNAUTHORIZED"),
            format!(
                "Device [{}/{}]: {}",
                selected_idx + 1,
                devices.len(),
                serial
            ),
            String::new(),
            0x908CAA,
            String::from("Tap 'Always allow' on phone screen"),
            0xF6C177,
            "Unauthorized",
            0x26233A,
            false,
        ),
        Some(PhoneDevice {
            serial,
            status:
                DeviceStatus::Ready {
                    tethering_on,
                    bat_level,
                    bat_temp_c,
                    mobile_data_on,
                    wifi_rssi,
                },
        }) => {
            let (st_col, st_txt) = if *tethering_on && net.internet_online {
                (
                    0x9CCFD8,
                    format!(
                        "STATUS: ONLINE ({})",
                        net.usb_iface.as_deref().unwrap_or("usb")
                    ),
                )
            } else if *tethering_on {
                (0xF6C177, String::from("STATUS: USB LINKED (NO NET)"))
            } else {
                (0x908CAA, String::from("STATUS: INTERNET OFF"))
            };

            let d_line = format!("Dev [{}/{}]: {}", selected_idx + 1, devices.len(), serial);

            let (b_txt, b_col) = match (bat_level, bat_temp_c) {
                (Some(lvl), Some(tmp)) => {
                    let col = if *tmp >= 42.0 { 0xEB6F92 } else { 0x908CAA };
                    (format!("Bat: {lvl}% | {tmp:.1}C"), col)
                }
                (Some(lvl), None) => (format!("Bat: {lvl}%"), 0x908CAA),
                _ => (String::new(), 0x908CAA),
            };

            let wifi_txt = match wifi_rssi {
                Some(rssi) => format!("WiFi: {rssi} dBm"),
                None => String::from("WiFi: --"),
            };

            let (data_txt, r_col) = match mobile_data_on {
                Some(true) => ("Data: ON (!)", 0xEB6F92),
                Some(false) => ("Data: OFF", 0x9CCFD8),
                None => ("Data: --", 0x908CAA),
            };

            let r_line = format!("{wifi_txt}  |  {data_txt}");

            let (t_lbl, t_bg) = if busy {
                ("Working...", 0x403D52)
            } else if *tethering_on {
                ("Turn Off Internet", 0xB4637A)
            } else {
                ("Turn On Internet", 0x31748F)
            };

            (
                st_col, st_txt, d_line, b_txt, b_col, r_line, r_col, t_lbl, t_bg, !busy,
            )
        }
    };

    draw_text(
        xlib,
        display,
        window,
        gc,
        20,
        66,
        status_color,
        &status_line,
    );
    draw_text(xlib, display, window, gc, 20, 90, 0xE0DEF4, &dev_line);

    if !bat_line.is_empty() {
        let bat_x = (win_w as i32 - (bat_line.len() as i32 * 9) - 20).max(240);
        draw_text(xlib, display, window, gc, bat_x, 90, bat_color, &bat_line);
    }

    draw_text(xlib, display, window, gc, 20, 114, radio_color, &radio_line);

    if let Some(err) = last_error {
        let short_err: String = err.chars().take(46).collect();
        draw_text(xlib, display, window, gc, 20, 140, 0xEB6F92, &short_err);
    }

    // Row 1 Buttons
    draw_button(
        xlib,
        display,
        window,
        gc,
        toggle_btn,
        toggle_bg,
        dev_ready,
        toggle_label,
    );
    draw_button(
        xlib,
        display,
        window,
        gc,
        refresh_btn,
        0x2A273F,
        !busy,
        "Refresh",
    );

    let (auto_bg, auto_lbl) = if auto_bridge {
        (0x3E8FB0, "Auto: ON")
    } else {
        (0x26233A, "Auto: OFF")
    };
    draw_button(xlib, display, window, gc, auto_btn, auto_bg, true, auto_lbl);

    // Row 2 Utility Buttons
    draw_button(
        xlib,
        display,
        window,
        gc,
        sleep_btn,
        0x26233A,
        dev_ready,
        "Sleep Screen",
    );
    draw_button(
        xlib,
        display,
        window,
        gc,
        kill_data_btn,
        0x26233A,
        dev_ready,
        "Kill Data",
    );

    let has_multi = devices.len() > 1;
    draw_button(
        xlib,
        display,
        window,
        gc,
        next_dev_btn,
        0x26233A,
        has_multi,
        "Next Device",
    );

    (xlib.XFlush)(display);
}

unsafe fn draw_button(
    xlib: &Xlib,
    display: *mut xlib::Display,
    window: c_ulong,
    gc: xlib::GC,
    rect: Rect,
    bg: c_ulong,
    enabled: bool,
    label: &str,
) {
    (xlib.XSetForeground)(display, gc, bg);
    (xlib.XFillRectangle)(display, window, gc, rect.x, rect.y, rect.w, rect.h);

    (xlib.XSetForeground)(display, gc, 0x403D52);
    (xlib.XDrawRectangle)(display, window, gc, rect.x, rect.y, rect.w, rect.h);

    let fg = if enabled { 0xFFFFFF } else { 0x6E6A86 };
    let text_x = rect.x + ((rect.w as i32 - (label.len() as i32 * 9)) / 2).max(6);
    let text_y = rect.y + (rect.h as i32 / 2) + 5;
    draw_text(xlib, display, window, gc, text_x, text_y, fg, label);
}

unsafe fn draw_text(
    xlib: &Xlib,
    display: *mut xlib::Display,
    window: c_ulong,
    gc: xlib::GC,
    x: i32,
    y: i32,
    color: c_ulong,
    text: &str,
) {
    (xlib.XSetForeground)(display, gc, color);
    (xlib.XDrawString)(
        display,
        window,
        gc,
        x,
        y,
        text.as_ptr() as *const c_char,
        text.len() as c_int,
    );
}

fn format_rate(bytes_per_sec: u64) -> String {
    if bytes_per_sec >= 1_048_576 {
        format!("{:.1}M/s", bytes_per_sec as f64 / 1_048_576.0)
    } else if bytes_per_sec >= 1024 {
        format!("{}K/s", bytes_per_sec / 1024)
    } else {
        format!("{}B/s", bytes_per_sec)
    }
}

fn poll_net_stats(prev: Option<&(String, u64, u64, Instant)>) -> NetStats {
    let usb_iface = find_usb_net_iface();
    let mut rx_bps = 0;
    let mut tx_bps = 0;

    if let (Some(iface), Some((prev_if, prev_rx, prev_tx, prev_time))) = (&usb_iface, prev) {
        if iface == prev_if {
            if let Some((cur_rx, cur_tx)) = read_iface_bytes(iface) {
                let secs = prev_time.elapsed().as_secs_f64();
                if secs > 0.1 {
                    rx_bps = ((cur_rx.saturating_sub(*prev_rx)) as f64 / secs) as u64;
                    tx_bps = ((cur_tx.saturating_sub(*prev_tx)) as f64 / secs) as u64;
                }
            }
        }
    }

    let internet_online = if usb_iface.is_some() {
        let addr = SocketAddr::from(([1, 1, 1, 1], 53));
        TcpStream::connect_timeout(&addr, Duration::from_millis(600)).is_ok()
    } else {
        false
    };

    NetStats {
        usb_iface,
        internet_online,
        rx_bps,
        tx_bps,
    }
}

fn find_usb_net_iface() -> Option<String> {
    let entries = fs::read_dir("/sys/class/net").ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with("usb") || name.starts_with("enx") || name.starts_with("rndis") {
            let operstate = fs::read_to_string(entry.path().join("operstate")).unwrap_or_default();
            if operstate.trim() != "down" {
                return Some(name);
            }
        }
    }
    None
}

fn read_iface_bytes(iface: &str) -> Option<(u64, u64)> {
    let base = format!("/sys/class/net/{iface}/statistics");
    let rx: u64 = fs::read_to_string(format!("{base}/rx_bytes"))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    let tx: u64 = fs::read_to_string(format!("{base}/tx_bytes"))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Some((rx, tx))
}

fn poll_all_devices() -> Vec<PhoneDevice> {
    let Ok(out) = Command::new("adb").arg("devices").output() else {
        return Vec::new();
    };

    let mut list = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines().skip(1) {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 2 {
            let serial = parts[0].to_string();
            match parts[1] {
                "unauthorized" => list.push(PhoneDevice {
                    serial,
                    status: DeviceStatus::Unauthorized,
                }),
                "device" => {
                    let (bat_level, bat_temp_c) = query_battery(&serial);
                    list.push(PhoneDevice {
                        status: DeviceStatus::Ready {
                            tethering_on: query_rndis(&serial),
                            bat_level,
                            bat_temp_c,
                            mobile_data_on: query_mobile_data(&serial),
                            wifi_rssi: query_wifi_rssi(&serial),
                        },
                        serial,
                    });
                }
                _ => {}
            }
        }
    }
    list
}

fn query_rndis(serial: &str) -> bool {
    Command::new("adb")
        .args(["-s", serial, "shell", "getprop", "sys.usb.state"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains("rndis"))
        .unwrap_or(false)
}

fn query_battery(serial: &str) -> (Option<i32>, Option<f32>) {
    let Ok(out) = Command::new("adb")
        .args(["-s", serial, "shell", "dumpsys", "battery"])
        .output()
    else {
        return (None, None);
    };

    let text = String::from_utf8_lossy(&out.stdout);
    let mut level = None;
    let mut temp = None;

    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(val) = trimmed.strip_prefix("level:") {
            level = val.trim().parse::<i32>().ok();
        } else if let Some(val) = trimmed.strip_prefix("temperature:") {
            if let Ok(raw) = val.trim().parse::<f32>() {
                temp = Some(raw / 10.0);
            }
        }
    }
    (level, temp)
}

fn query_mobile_data(serial: &str) -> Option<bool> {
    let out = Command::new("adb")
        .args([
            "-s",
            serial,
            "shell",
            "settings",
            "get",
            "global",
            "mobile_data",
        ])
        .output()
        .ok()?;
    let val = String::from_utf8_lossy(&out.stdout).trim().to_string();
    match val.as_str() {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    }
}

fn query_wifi_rssi(serial: &str) -> Option<i32> {
    let out = Command::new("adb")
        .args(["-s", serial, "shell", "dumpsys", "wifi"])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        if let Some(idx) = line.find("RSSI:") {
            let after = &line[idx + 5..];
            let token = after
                .trim_start()
                .split(|c: char| !c.is_ascii_digit() && c != '-')
                .next()?;
            if let Ok(rssi) = token.parse::<i32>() {
                if (-120..=-1).contains(&rssi) {
                    return Some(rssi);
                }
            }
        }
    }
    None
}

fn run_adb(serial: &str, args: &[&str]) -> Result<(), String> {
    let mut full_args = vec!["-s", serial];
    full_args.extend_from_slice(args);

    let out = Command::new("adb")
        .args(&full_args)
        .output()
        .map_err(|e| format!("ADB failed: {e}"))?;

    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

fn set_usb_tethering(serial: &str, enable: bool) -> Result<(), String> {
    let mode = if enable { "rndis" } else { "mtp" };

    // Modern Android (Realme XT / Android 10+)
    let first = Command::new("adb")
        .args(["-s", serial, "shell", "svc", "usb", "setFunctions", mode])
        .output()
        .map_err(|e| format!("Failed to run adb: {e}"))?;

    let first_err = String::from_utf8_lossy(&first.stderr);
    if first.status.success() && !first_err.contains("Unknown command") {
        return Ok(());
    }

    // Legacy fallback (Oppo F1s / Android 5.x–6.x)
    let fallback = Command::new("adb")
        .args(["-s", serial, "shell", "svc", "usb", "setFunction", mode])
        .output()
        .map_err(|e| format!("Failed to run adb: {e}"))?;

    if fallback.status.success() {
        Ok(())
    } else {
        let err_msg = String::from_utf8_lossy(&fallback.stderr).trim().to_string();
        if err_msg.is_empty() {
            Err(first_err.trim().to_string())
        } else {
            Err(err_msg)
        }
    }
}
