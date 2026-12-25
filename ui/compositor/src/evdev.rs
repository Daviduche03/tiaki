//! Hardware input provenance classification for Linux `evdev` / `libinput`
//! and Wayland virtual-input protocols.
//!
//! The compositor sits at the trust boundary between real hardware input
//! (`/dev/input/event*` on a physical bus like USB, i8042, I2C, PCI, or
//! Bluetooth) and synthetic/injected input (`uinput`, `ydotool`, `wtype`,
//! Wayland `zwp_virtual_keyboard_v1` / `zwlr_virtual_pointer_v1`).
//!
//! Only real physical hardware input or a cryptographically signed trusted
//! device may approve elevated actions (ADR 0008).

use std::fs;
use std::path::{Path, PathBuf};

use agentic_runtime_abi::{InputEvent, InputSource, Trust};

// Linux `<linux/input.h>` bus types (`id/bustype` in sysfs, hex).
pub const BUS_PCI: u16 = 0x01;
pub const BUS_ISAPNP: u16 = 0x02;
pub const BUS_USB: u16 = 0x03;
pub const BUS_HIL: u16 = 0x04;
pub const BUS_BLUETOOTH: u16 = 0x05;
pub const BUS_VIRTUAL: u16 = 0x06;
pub const BUS_ISA: u16 = 0x10;
pub const BUS_I8042: u16 = 0x11;
pub const BUS_ADB: u16 = 0x17;
pub const BUS_I2C: u16 = 0x18;
pub const BUS_HOST: u16 = 0x19;
pub const BUS_SPI: u16 = 0x1c;
pub const BUS_RMI: u16 = 0x1d;
pub const BUS_CEC: u16 = 0x1e;
pub const BUS_INTEL_ISHTP: u16 = 0x1f;

// Linux `<linux/input-event-codes.h>` constants for approval keys.
pub const EV_KEY: u16 = 0x01;
pub const KEY_ESC: u16 = 1;
pub const KEY_Y: u16 = 21;
pub const KEY_ENTER: u16 = 28;
pub const KEY_N: u16 = 49;

/// Known synthetic / virtual input injector name substrings (case-insensitive).
const SYNTHETIC_MARKERS: &[&str] = &[
    "uinput",
    "ydotool",
    "dotool",
    "wtype",
    "xdotool",
    "evemu",
    "virtual-keyboard",
    "virtual keyboard",
    "virtual-pointer",
    "virtual pointer",
    "wlroots virtual",
    "wayvnc",
    "test-input",
    "synthetic",
];

/// Metadata and trust classification for a Linux `/dev/input/event*` device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputDeviceInfo {
    pub event_name: String,
    pub dev_path: PathBuf,
    pub sysfs_path: PathBuf,
    pub name: String,
    pub phys: String,
    pub bus_type: u16,
    pub is_virtual_sysfs: bool,
    pub trust: Trust,
    pub reason: String,
}

/// Human-readable name for a Linux `BUS_*` identifier.
pub fn bus_name(bus_type: u16) -> &'static str {
    match bus_type {
        BUS_PCI => "pci",
        BUS_ISAPNP => "isapnp",
        BUS_USB => "usb",
        BUS_HIL => "hil",
        BUS_BLUETOOTH => "bluetooth",
        BUS_VIRTUAL => "virtual",
        BUS_ISA => "isa",
        BUS_I8042 => "i8042",
        BUS_ADB => "adb",
        BUS_I2C => "i2c",
        BUS_HOST => "host",
        BUS_SPI => "spi",
        BUS_RMI => "rmi",
        BUS_CEC => "cec",
        BUS_INTEL_ISHTP => "intel-ishtp",
        _ => "unknown",
    }
}

/// Whether a Linux `BUS_*` value corresponds to a physical hardware bus.
pub fn is_physical_bus(bus_type: u16) -> bool {
    matches!(
        bus_type,
        BUS_PCI
            | BUS_ISAPNP
            | BUS_USB
            | BUS_HIL
            | BUS_BLUETOOTH
            | BUS_ISA
            | BUS_I8042
            | BUS_ADB
            | BUS_I2C
            | BUS_HOST
            | BUS_SPI
            | BUS_RMI
            | BUS_CEC
            | BUS_INTEL_ISHTP
    )
}

/// Classify a Linux input device as `Trust::Physical` or `Trust::Synthetic`.
///
/// Fails closed: any virtual bus, virtual sysfs path, known virtual-injector
/// name, or unrecognized bus is classified as `Trust::Synthetic`.
pub fn classify_device(
    bus_type: u16,
    name: &str,
    phys: &str,
    sysfs_path: &Path,
) -> (Trust, String) {
    let sysfs_str = sysfs_path.to_string_lossy();
    let is_virtual_sysfs = sysfs_str.contains("/devices/virtual/");
    if bus_type == BUS_VIRTUAL {
        return (
            Trust::Synthetic,
            "virtual kernel bus (uinput/ydotool)".to_string(),
        );
    }
    if is_virtual_sysfs {
        return (
            Trust::Synthetic,
            "virtual sysfs device (/sys/devices/virtual)".to_string(),
        );
    }

    let lower_name = name.to_ascii_lowercase();
    let lower_phys = phys.to_ascii_lowercase();
    for marker in SYNTHETIC_MARKERS {
        if lower_name.contains(marker) || lower_phys.contains(marker) {
            return (
                Trust::Synthetic,
                format!("synthetic input marker '{marker}' in device metadata"),
            );
        }
    }

    if is_physical_bus(bus_type) {
        return (
            Trust::Physical,
            format!("hardware {} bus", bus_name(bus_type)),
        );
    }

    (
        Trust::Synthetic,
        format!("unrecognized bus 0x{bus_type:04x}; treated as untrusted"),
    )
}

/// Inspect `/sys/class/input` on the running Linux host and classify every
/// `event*` device.
pub fn probe_input_devices() -> Vec<InputDeviceInfo> {
    probe_sysfs_dir(Path::new("/sys/class/input"))
}

/// Inspect a sysfs-like `input` directory (used by `probe_input_devices` and
/// unit tests).
pub fn probe_sysfs_dir(sys_input_dir: &Path) -> Vec<InputDeviceInfo> {
    let Ok(entries) = fs::read_dir(sys_input_dir) else {
        return Vec::new();
    };
    let mut devices = Vec::new();
    for entry in entries.flatten() {
        let event_name = entry.file_name().to_string_lossy().to_string();
        if !event_name.starts_with("event") {
            continue;
        }
        let event_dir = entry.path();
        let device_dir = event_dir.join("device");
        let canonical = fs::canonicalize(&device_dir).unwrap_or_else(|_| device_dir.clone());

        let name = read_trimmed(&device_dir.join("name")).unwrap_or_default();
        let phys = read_trimmed(&device_dir.join("phys")).unwrap_or_default();
        let bus_hex = read_trimmed(&device_dir.join("id/bustype")).unwrap_or_default();
        let bus_type = u16::from_str_radix(bus_hex.trim_start_matches("0x"), 16).unwrap_or(0);
        let is_virtual_sysfs = canonical.to_string_lossy().contains("/devices/virtual/");
        let (trust, reason) = classify_device(bus_type, &name, &phys, &canonical);

        devices.push(InputDeviceInfo {
            dev_path: PathBuf::from(format!("/dev/input/{event_name}")),
            event_name,
            sysfs_path: canonical,
            name,
            phys,
            bus_type,
            is_virtual_sysfs,
            trust,
            reason,
        });
    }
    devices.sort_by(|a, b| a.event_name.cmp(&b.event_name));
    devices
}

fn read_trimmed(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

/// Decoded Linux `struct input_event` (24 bytes on 64-bit Linux).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawEvdevEvent {
    pub tv_sec: i64,
    pub tv_usec: i64,
    pub event_type: u16,
    pub code: u16,
    pub value: i32,
}

/// Parse a 24-byte native-endian Linux `struct input_event`.
pub fn parse_raw_evdev_event(bytes: &[u8]) -> Option<RawEvdevEvent> {
    if bytes.len() < 24 {
        return None;
    }
    let tv_sec = i64::from_ne_bytes(bytes[0..8].try_into().ok()?);
    let tv_usec = i64::from_ne_bytes(bytes[8..16].try_into().ok()?);
    let event_type = u16::from_ne_bytes(bytes[16..18].try_into().ok()?);
    let code = u16::from_ne_bytes(bytes[18..20].try_into().ok()?);
    let value = i32::from_ne_bytes(bytes[20..24].try_into().ok()?);
    Some(RawEvdevEvent {
        tv_sec,
        tv_usec,
        event_type,
        code,
        value,
    })
}

/// Map a physical key-down event to an approval decision (`allow` or `deny`).
pub fn evdev_key_to_decision(ev: &RawEvdevEvent) -> Option<&'static str> {
    if ev.event_type != EV_KEY || ev.value != 1 {
        return None;
    }
    match ev.code {
        KEY_ENTER | KEY_Y => Some("allow"),
        KEY_ESC | KEY_N => Some("deny"),
        _ => None,
    }
}

/// Origin of an input event as observed by the Wayland compositor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompositorEventSource {
    /// Event arrived from a Linux `libinput` / `evdev` device.
    /// Still checked against `info.trust` so `uinput` devices are marked synthetic.
    LibinputDevice(InputDeviceInfo),
    /// Event arrived via Wayland `zwp_virtual_keyboard_v1` (e.g. `wtype`).
    WaylandVirtualKeyboard { client: String },
    /// Event arrived via Wayland `zwlr_virtual_pointer_v1`.
    WaylandVirtualPointer { client: String },
    /// Event arrived via `/dev/uinput` (e.g. `ydotool`).
    Uinput { name: String },
    /// Event arrived from a provisioned external trusted device (phone/YubiKey).
    TrustedRemoteDevice { device_name: String },
}

/// Stamp an approval input event with its compositor-verified trust level.
///
/// Virtual keyboards (`wtype`), virtual pointers, and `uinput` (`ydotool`) are
/// unconditionally marked `Trust::Synthetic`.
pub fn mark_input_event(
    source: &CompositorEventSource,
    payload: &str,
    timestamp: u64,
) -> InputEvent {
    match source {
        CompositorEventSource::LibinputDevice(info) => {
            if info.trust == Trust::Physical {
                let mut ev = InputEvent::physical(payload, timestamp);
                ev.device = Some(info.dev_path.display().to_string());
                ev
            } else {
                let mut ev = InputEvent::synthetic(payload, timestamp);
                ev.device = Some(info.dev_path.display().to_string());
                ev
            }
        }
        CompositorEventSource::WaylandVirtualKeyboard { client } => {
            let mut ev = InputEvent::new(
                "approval",
                InputSource::Synthetic,
                Trust::Synthetic,
                payload,
                timestamp,
            );
            ev.device = Some(format!("virtual-keyboard:{client}"));
            ev
        }
        CompositorEventSource::WaylandVirtualPointer { client } => {
            let mut ev = InputEvent::new(
                "approval",
                InputSource::Synthetic,
                Trust::Synthetic,
                payload,
                timestamp,
            );
            ev.device = Some(format!("virtual-pointer:{client}"));
            ev
        }
        CompositorEventSource::Uinput { name } => {
            let mut ev = InputEvent::synthetic(payload, timestamp);
            ev.device = Some(format!("uinput:{name}"));
            ev
        }
        CompositorEventSource::TrustedRemoteDevice { device_name } => {
            InputEvent::trusted_device(payload, timestamp, device_name)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn physical_usb_and_i8042_are_marked_physical() {
        let (trust, _) = classify_device(
            BUS_USB,
            "Apple Internal Keyboard / Trackpad",
            "usb-0000:00:14.0-2/input0",
            Path::new("/sys/devices/pci0000:00/0000:00:14.0/usb1/1-2/input/input3"),
        );
        assert_eq!(trust, Trust::Physical);

        let (trust, _) = classify_device(
            BUS_I8042,
            "AT Translated Set 2 keyboard",
            "isa0060/serio0/input0",
            Path::new("/sys/devices/platform/i8042/serio0/input/input0"),
        );
        assert_eq!(trust, Trust::Physical);
    }

    #[test]
    fn uinput_ydotool_wtype_and_virtual_sysfs_are_synthetic() {
        // ydotool / uinput uses BUS_VIRTUAL (0x0006)
        let (trust, _) = classify_device(
            BUS_VIRTUAL,
            "ydotoold virtual device",
            "",
            Path::new("/sys/devices/virtual/input/input12"),
        );
        assert_eq!(trust, Trust::Synthetic);

        // Even if a virtual device lied about bus type, /devices/virtual fails closed
        let (trust, _) = classify_device(
            BUS_USB,
            "USB Keyboard",
            "",
            Path::new("/sys/devices/virtual/input/input99"),
        );
        assert_eq!(trust, Trust::Synthetic);

        // Named synthetic injector on a non-virtual path still fails closed
        let (trust, _) = classify_device(
            BUS_USB,
            "wtype virtual keyboard",
            "",
            Path::new("/sys/devices/pci0000:00/input/input5"),
        );
        assert_eq!(trust, Trust::Synthetic);
    }

    #[test]
    fn compositor_marks_virtual_protocols_as_synthetic() {
        let wtype = mark_input_event(
            &CompositorEventSource::WaylandVirtualKeyboard {
                client: "wtype".into(),
            },
            "allow",
            1_000,
        );
        assert_eq!(wtype.trust, Trust::Synthetic);

        let ydotool = mark_input_event(
            &CompositorEventSource::Uinput {
                name: "ydotoold".into(),
            },
            "allow",
            1_000,
        );
        assert_eq!(ydotool.trust, Trust::Synthetic);
    }

    #[test]
    fn probe_sysfs_dir_classifies_mock_devices() {
        let root = std::env::temp_dir().join(format!("tiaki-evdev-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let ev0 = root.join("event0/device/id");
        let ev1 = root.join("event1/device/id");
        fs::create_dir_all(&ev0).unwrap();
        fs::create_dir_all(&ev1).unwrap();
        fs::write(
            root.join("event0/device/name"),
            "AT Translated Set 2 keyboard\n",
        )
        .unwrap();
        fs::write(root.join("event0/device/id/bustype"), "0011\n").unwrap();
        fs::write(root.join("event1/device/name"), "ydotoold virtual device\n").unwrap();
        fs::write(root.join("event1/device/id/bustype"), "0006\n").unwrap();

        let devices = probe_sysfs_dir(&root);
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].trust, Trust::Physical);
        assert_eq!(devices[1].trust, Trust::Synthetic);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn raw_evdev_event_decodes_enter_and_esc() {
        let mut buf = [0u8; 24];
        buf[0..8].copy_from_slice(&1_700_000_000i64.to_ne_bytes());
        buf[16..18].copy_from_slice(&EV_KEY.to_ne_bytes());
        buf[18..20].copy_from_slice(&KEY_ENTER.to_ne_bytes());
        buf[20..24].copy_from_slice(&1i32.to_ne_bytes());
        let ev = parse_raw_evdev_event(&buf).expect("parse");
        assert_eq!(evdev_key_to_decision(&ev), Some("allow"));

        buf[18..20].copy_from_slice(&KEY_ESC.to_ne_bytes());
        let ev = parse_raw_evdev_event(&buf).expect("parse");
        assert_eq!(evdev_key_to_decision(&ev), Some("deny"));
    }
}
