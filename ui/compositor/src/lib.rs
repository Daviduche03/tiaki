//! Compositor-level input trust marking, device key provisioning, and
//! persistent approval challenges (ADR 0008).
//!
//! This crate closes the trust boundary between real hardware input (`evdev` /
//! `libinput`), synthetic/injected input (`wtype`, `ydotool`, `uinput`,
//! Wayland virtual keyboards/pointers), and provisioned trusted devices.

pub mod evdev;
pub mod keyring;
pub mod store;

pub use evdev::{
    bus_name, classify_device, evdev_key_to_decision, is_physical_bus, mark_input_event,
    parse_raw_evdev_event, probe_input_devices, probe_sysfs_dir, CompositorEventSource,
    InputDeviceInfo, RawEvdevEvent, BUS_BLUETOOTH, BUS_I2C, BUS_I8042, BUS_PCI, BUS_USB,
    BUS_VIRTUAL, EV_KEY, KEY_ENTER, KEY_ESC, KEY_N, KEY_Y,
};
pub use keyring::{DeviceKeyring, TrustedDevice};
pub use store::{
    ApprovalOutcome, ApprovalStore, ChallengeStatus, PendingAction, PendingChallenge,
    DEFAULT_TTL_SECS,
};
