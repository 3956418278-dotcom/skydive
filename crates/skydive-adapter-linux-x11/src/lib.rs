//! Linux X11 dual-mode adapter:
//! - MainDesktop: XI2 MPX independent master pointer/keyboard + /dev/uinput + event-driven AT-SPI2 + MIT-SHM ARGB XFixes overlay
//! - Sandbox: Xephyr isolated X11 server + native Rust MiniWM + private D-Bus + XTest
//! - KillSwitch: Native evdev physical keyboard double-Space monitor (0% idle CPU)
//! - AppIndex: Freedesktop `.desktop` application resolver

pub mod a11y;
pub mod app_index;
pub mod capture;
pub mod clipboard;
pub mod killswitch;
pub mod mini_wm;
pub mod overlay;
pub mod uinput_driver;
pub mod x11_conn;
pub mod xephyr;

pub use app_index::LinuxAppIndex;
pub use killswitch::EvdevKillSwitch;
pub use uinput_driver::cleanup_skydive_mpx;
pub use xephyr::{
    create_main_desktop_backend, probe_host_environment, startup_orphan_cleanup,
    XephyrSandboxFactory,
};
