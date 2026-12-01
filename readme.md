# Remote-USB-Thetering-Toggle

Cheap USB Wi-Fi dongles on Linux drop packets constantly, and unlocking an Android phone to dig through settings for USB tethering every time you boot your PC gets old fast.

This is a small X11 desktop window and CLI tool written in Rust that toggles Android USB tethering (`rndis`) over ADB. Instead of pulling in 150+ GUI and OpenGL crates just to draw a few buttons, it loads `libX11.so` directly through `x11-dl` and reads interface stats straight from `/sys/class/net/`. It compiles in ~2 seconds and barely uses any RAM.

## What it does

- **Toggles USB tethering over ADB:** Switches the phone's USB gadget function between `rndis` and `mtp` via `svc usb setFunctions` (with an automatic fallback to singular `setFunction` for older Android 5/6 devices).
- **Checks real connectivity and speed:** Verifies actual internet reachability (`1.1.1.1:53`) over the USB interface instead of just assuming RNDIS means you are online, and calculates live RX/TX throughput from `/sys/class/net/<iface>/statistics/`.
- **Monitors the phone:** Pulls battery percentage, battery temperature (highlights in red at 42.0 C or above so you know if an old phone is cooking on your desk), Wi-Fi signal strength in dBm, and mobile data status so you do not accidentally burn cellular data if home Wi-Fi drops.
- **Auto-bridge mode:** Automatically enables tethering when an authorized phone is plugged in, while respecting manual turn-offs so clicking "Turn Off Internet" does not fight you.
- **Quick device actions:** Buttons to turn off the phone screen (`KEYCODE_SLEEP` / keyevent 223), kill mobile data (`svc data disable`), and cycle between multiple connected phones.
- **Headless CLI flags:** Run it with `--on`, `--off`, or `--status` in a terminal or keybind without opening the X11 window.

## Requirements

- **OS:** Linux running an X11 session (`libX11.so.6` present; relies on `/sys/class/net/` for interface telemetry).
- **Tools:** `adb` (`android-tools-adb` / `adb`) in your `PATH`, plus a working Rust toolchain (`cargo`).
- **Phone:** Any Android device (Android 5.0+) with USB Debugging enabled and a data-capable USB cable. No root required.

## Phone setup

1. Enable **Developer Options** on your phone (tap **Build Number** 7 times in **About Phone**).
2. Turn on **USB Debugging**.
3. If you are on certain OEM skins, enable their extra ADB permission toggle or `svc usb` will get blocked:
   - **Oppo / Realme / OnePlus:** Scroll to the bottom of Developer Options and turn on **Disable Permission Monitoring**.
   - **Xiaomi / Redmi / POCO:** Turn on **USB debugging (Security settings)**.
4. Plug the phone into your PC, run `adb devices`, and accept the RSA prompt on the phone screen (`Always allow from this computer`).

If `adb devices` prints `no permissions`, install `android-sdk-platform-tools-common` or add a udev rule for your phone's USB vendor ID under `/etc/udev/rules.d/` and reload udev.

## Build and install

```bash
git clone [https://github.com/Harsh-Patidar-07/Remote-USB-Thetering-Toggle.git](https://github.com/Harsh-Patidar-07/Remote-USB-Thetering-Toggle.git)
cd Remote-USB-Thetering-Toggle
cargo build --release
sudo cp target/release/usb-net-toggle /usr/local/bin/
```

## Usage

Launch the window:

```bash
usb-net-toggle
```

Or use the CLI flags without opening the GUI:

```bash
usb-net-toggle --on       # Enable USB tethering on the first ready device
usb-net-toggle --off      # Disable USB tethering (switches back to MTP)
usb-net-toggle --status   # Print interface state, battery, Wi-Fi RSSI, and data status
```

## Screenshot of GUI
<img width="443" height="323" alt="image" src="https://github.com/user-attachments/assets/3f096c52-1466-4af0-8610-15f4263441a2" />


## License

MIT
