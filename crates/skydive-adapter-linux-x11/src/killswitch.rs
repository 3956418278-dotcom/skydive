use evdev::{Device, EventType, Key};
use skydive_core::{KillSwitchPort, UserActivity};
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;

/// Pure deterministic double-Space state machine (unit-tested independently of /dev/input).
#[derive(Debug)]
pub struct DoubleSpaceDetector {
    window_ms: u64,
    held_modifiers: HashSet<u16>,
    first_space_at: Option<Instant>,
    first_space_released: bool,
}

impl DoubleSpaceDetector {
    pub fn new(window_ms: u64) -> Self {
        Self {
            window_ms,
            held_modifiers: HashSet::new(),
            first_space_at: None,
            first_space_released: false,
        }
    }

    pub fn reset(&mut self) {
        self.first_space_at = None;
        self.first_space_released = false;
    }

    /// Feed a raw Linux key event (code, value: 0=release, 1=press, 2=autorepeat).
    /// Returns true ONLY when armed and a clean double-Space tap occurs within `window_ms`.
    pub fn on_key_event(&mut self, armed: bool, code: u16, value: i32, now: Instant) -> bool {
        if is_modifier_code(code) {
            if value == 1 {
                self.held_modifiers.insert(code);
                self.reset();
            } else if value == 0 {
                self.held_modifiers.remove(&code);
            }
            return false;
        }

        if !armed {
            self.reset();
            return false;
        }

        if code == Key::KEY_SPACE.code() {
            if value == 2 {
                // Ignore key auto-repeat while holding Space down!
                self.reset();
                return false;
            }
            if value == 0 {
                if self.first_space_at.is_some() {
                    self.first_space_released = true;
                }
                return false;
            }
            if value == 1 {
                if !self.held_modifiers.is_empty() {
                    self.reset();
                    return false;
                }
                if let Some(t0) = self.first_space_at {
                    if self.first_space_released
                        && now.saturating_duration_since(t0) <= Duration::from_millis(self.window_ms)
                    {
                        self.reset();
                        return true;
                    }
                }
                self.first_space_at = Some(now);
                self.first_space_released = false;
                return false;
            }
            return false;
        }

        // Any other key press resets pending double-Space state immediately.
        if value == 1 {
            self.reset();
        }
        false
    }
}

fn is_modifier_code(code: u16) -> bool {
    code == Key::KEY_LEFTCTRL.code()
        || code == Key::KEY_RIGHTCTRL.code()
        || code == Key::KEY_LEFTALT.code()
        || code == Key::KEY_RIGHTALT.code()
        || code == Key::KEY_LEFTMETA.code()
        || code == Key::KEY_RIGHTMETA.code()
        || code == Key::KEY_LEFTSHIFT.code()
        || code == Key::KEY_RIGHTSHIFT.code()
}

/// Physical keyboard double-Space kill switch + passive physical user activity monitor.
/// Uses `evdev::Device::into_event_stream()` (Tokio epoll / AsyncFd) for 0% idle CPU.
pub struct EvdevKillSwitch {
    armed: Arc<AtomicBool>,
    active_leases: Arc<AtomicUsize>,
    armed_until_ms: Arc<AtomicU64>,
    triggered: Arc<AtomicBool>,
    stop_tx: broadcast::Sender<()>,
    last_key_ms: Arc<AtomicU64>,
    last_pointer_ms: Arc<AtomicU64>,
    detector: Arc<Mutex<DoubleSpaceDetector>>,
    device_count: usize,
}

impl EvdevKillSwitch {
    pub fn spawn(double_space_window_ms: u64) -> Arc<Self> {
        let (stop_tx, _) = broadcast::channel(16);
        let armed = Arc::new(AtomicBool::new(false));
        let active_leases = Arc::new(AtomicUsize::new(0));
        let armed_until_ms = Arc::new(AtomicU64::new(0));
        let triggered = Arc::new(AtomicBool::new(false));
        let last_key_ms = Arc::new(AtomicU64::new(0));
        let last_pointer_ms = Arc::new(AtomicU64::new(0));
        let detector = Arc::new(Mutex::new(DoubleSpaceDetector::new(double_space_window_ms)));

        let mut opened = 0usize;
        for path in enumerate_event_paths() {
            let Ok(dev) = Device::open(&path) else {
                continue;
            };
            let name = dev.name().unwrap_or("");
            let lower = name.to_ascii_lowercase();
            // Strictly ignore our own virtual devices and other virtual agent mice.
            if lower.starts_with("skydive") || lower.starts_with("local-agent-") {
                continue;
            }
            let is_keyboard = dev
                .supported_keys()
                .map(|k| k.contains(Key::KEY_SPACE) && k.contains(Key::KEY_A))
                .unwrap_or(false);
            let is_pointer = dev
                .supported_keys()
                .map(|k| k.contains(Key::BTN_LEFT))
                .unwrap_or(false)
                && dev.supported_relative_axes().is_some();

            if !is_keyboard && !is_pointer {
                continue;
            }
            let Ok(mut stream) = dev.into_event_stream() else {
                continue;
            };
            opened += 1;

            let armed_c = armed.clone();
            let leases_c = active_leases.clone();
            let until_c = armed_until_ms.clone();
            let trig_c = triggered.clone();
            let tx_c = stop_tx.clone();
            let key_ms_c = last_key_ms.clone();
            let ptr_ms_c = last_pointer_ms.clone();
            let det_c = detector.clone();

            tokio::spawn(async move {
                while let Ok(ev) = stream.next_event().await {
                    match ev.event_type() {
                        EventType::KEY if is_keyboard => {
                            let now_ms = now_epoch_ms();
                            if ev.value() == 1 {
                                key_ms_c.store(now_ms, Ordering::Relaxed);
                            }
                            let is_armed = armed_c.load(Ordering::Relaxed)
                                || leases_c.load(Ordering::Relaxed) > 0
                                || now_ms < until_c.load(Ordering::Relaxed);
                            let hit = {
                                let mut d = det_c.lock().unwrap();
                                d.on_key_event(is_armed, ev.code(), ev.value(), Instant::now())
                            };
                            if hit {
                                trig_c.store(true, Ordering::SeqCst);
                                let _ = tx_c.send(());
                            }
                        }
                        EventType::RELATIVE | EventType::KEY if is_pointer => {
                            ptr_ms_c.store(now_epoch_ms(), Ordering::Relaxed);
                        }
                        _ => {}
                    }
                }
            });
        }

        Arc::new(Self {
            armed,
            active_leases,
            armed_until_ms,
            triggered,
            stop_tx,
            last_key_ms,
            last_pointer_ms,
            detector,
            device_count: opened,
        })
    }

    pub fn monitored_device_count(&self) -> usize {
        self.device_count
    }
}

impl KillSwitchPort for EvdevKillSwitch {
    fn subscribe_emergency_stop(&self) -> broadcast::Receiver<()> {
        self.stop_tx.subscribe()
    }

    fn is_triggered(&self) -> bool {
        self.triggered.load(Ordering::SeqCst)
    }

    fn reset_trigger(&self) {
        self.triggered.store(false, Ordering::SeqCst);
        if let Ok(mut d) = self.detector.lock() {
            d.reset();
        }
    }

    fn set_armed(&self, armed: bool) {
        self.armed.store(armed, Ordering::SeqCst);
        if !armed {
            self.active_leases.store(0, Ordering::SeqCst);
            self.armed_until_ms.store(0, Ordering::SeqCst);
            if let Ok(mut d) = self.detector.lock() {
                d.reset();
            }
        }
    }

    fn acquire_arm(&self) {
        self.active_leases.fetch_add(1, Ordering::SeqCst);
    }

    fn release_arm(&self) {
        let prev = self.active_leases.try_update(
            Ordering::SeqCst,
            Ordering::SeqCst,
            |v| Some(v.saturating_sub(1)),
        );
        if prev.unwrap_or(0) <= 1 && !self.is_armed() {
            if let Ok(mut d) = self.detector.lock() {
                d.reset();
            }
        }
    }

    fn arm_for_ttl(&self, ttl_ms: u64) {
        if ttl_ms == 0 {
            self.armed_until_ms.store(0, Ordering::SeqCst);
        } else {
            self.armed_until_ms
                .store(now_epoch_ms().saturating_add(ttl_ms), Ordering::SeqCst);
        }
    }

    fn is_armed(&self) -> bool {
        self.armed.load(Ordering::SeqCst)
            || self.active_leases.load(Ordering::SeqCst) > 0
            || now_epoch_ms() < self.armed_until_ms.load(Ordering::SeqCst)
    }

    fn user_activity(&self) -> UserActivity {
        let now = now_epoch_ms();
        let lk = self.last_key_ms.load(Ordering::Relaxed);
        let lp = self.last_pointer_ms.load(Ordering::Relaxed);
        let key_ago = if lk > 0 { Some(now.saturating_sub(lk)) } else { None };
        let ptr_ago = if lp > 0 { Some(now.saturating_sub(lp)) } else { None };
        UserActivity {
            active: key_ago.map(|a| a <= 1500).unwrap_or(false),
            last_physical_key_ms_ago: key_ago,
            last_physical_pointer_ms_ago: ptr_ago,
        }
    }
}

pub fn probe_physical_keyboards() -> Vec<String> {
    let mut names = Vec::new();
    for path in enumerate_event_paths() {
        if let Ok(dev) = Device::open(&path) {
            let name = dev.name().unwrap_or("unknown");
            let lower = name.to_ascii_lowercase();
            if lower.starts_with("skydive") || lower.starts_with("local-agent-") {
                continue;
            }
            let is_kbd = dev
                .supported_keys()
                .map(|k| k.contains(Key::KEY_SPACE) && k.contains(Key::KEY_A))
                .unwrap_or(false);
            if is_kbd {
                names.push(format!("{} ({})", name, path.display()));
            }
        }
    }
    names
}

fn enumerate_event_paths() -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir("/dev/input") else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|x| x.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|s| s.starts_with("event"))
                .unwrap_or(false)
        })
        .collect();
    paths.sort();
    paths
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn double_space_state_machine_respects_arm_window_and_intervening_keys() {
        let mut det = DoubleSpaceDetector::new(280);
        let t0 = Instant::now();

        // Ignored when disarmed
        assert!(!det.on_key_event(false, Key::KEY_SPACE.code(), 1, t0));
        assert!(!det.on_key_event(false, Key::KEY_SPACE.code(), 0, t0 + Duration::from_millis(20)));
        assert!(!det.on_key_event(false, Key::KEY_SPACE.code(), 1, t0 + Duration::from_millis(80)));

        // Armed: clean double tap within 280ms triggers
        assert!(!det.on_key_event(true, Key::KEY_SPACE.code(), 1, t0));
        assert!(!det.on_key_event(true, Key::KEY_SPACE.code(), 0, t0 + Duration::from_millis(25)));
        assert!(det.on_key_event(true, Key::KEY_SPACE.code(), 1, t0 + Duration::from_millis(120)));

        // Intervening key cancels double space
        assert!(!det.on_key_event(true, Key::KEY_SPACE.code(), 1, t0));
        assert!(!det.on_key_event(true, Key::KEY_SPACE.code(), 0, t0 + Duration::from_millis(20)));
        assert!(!det.on_key_event(true, Key::KEY_A.code(), 1, t0 + Duration::from_millis(40)));
        assert!(!det.on_key_event(true, Key::KEY_SPACE.code(), 1, t0 + Duration::from_millis(80)));

        // Too slow (> 280ms) does not trigger
        assert!(!det.on_key_event(true, Key::KEY_SPACE.code(), 1, t0));
        assert!(!det.on_key_event(true, Key::KEY_SPACE.code(), 0, t0 + Duration::from_millis(20)));
        assert!(!det.on_key_event(true, Key::KEY_SPACE.code(), 1, t0 + Duration::from_millis(350)));

        // Autorepeat does not trigger
        assert!(!det.on_key_event(true, Key::KEY_SPACE.code(), 1, t0));
        assert!(!det.on_key_event(true, Key::KEY_SPACE.code(), 2, t0 + Duration::from_millis(100)));
    }
}
