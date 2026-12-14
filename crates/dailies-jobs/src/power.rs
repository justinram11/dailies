//! Power state and the "stay awake while jobs run" wake lock (P1-T4).
//!
//! Platform code sits behind [`Power`]; Windows uses `SetThreadExecutionState`,
//! `GetSystemPowerStatus` and `GetLastInputInfo`. macOS holds a `caffeinate -i -w <pid>`
//! child as its power assertion and has no idle/AC detection yet (untested here, P10-T2).

use std::time::Duration;

pub trait Power: Send + Sync + 'static {
    /// `Some(true)` on AC, `Some(false)` on battery, `None` if unknown (treated as AC).
    fn on_ac_power(&self) -> Option<bool>;
    /// Time since the last user input, if the OS tells us.
    fn idle_for(&self) -> Option<Duration>;
    /// Hold a "don't sleep" assertion until the returned guard is dropped.
    fn wake_lock(&self) -> Box<dyn WakeGuard>;
}

pub trait WakeGuard: Send {}

/// Does nothing; for tests and unsupported platforms.
#[derive(Default)]
pub struct NoPower;
struct NoGuard;
impl WakeGuard for NoGuard {}
impl Power for NoPower {
    fn on_ac_power(&self) -> Option<bool> {
        None
    }
    fn idle_for(&self) -> Option<Duration> {
        None
    }
    fn wake_lock(&self) -> Box<dyn WakeGuard> {
        Box::new(NoGuard)
    }
}

/// The real implementation for this OS.
pub fn system() -> Box<dyn Power> {
    #[cfg(windows)]
    {
        Box::new(windows::WindowsPower)
    }
    #[cfg(target_os = "macos")]
    {
        Box::new(macos::MacPower)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        Box::new(NoPower)
    }
}

/// Should the scheduler start new jobs right now, given the user's options?
pub fn gate_open(power: &dyn Power, only_on_ac: bool, only_when_idle: Option<Duration>) -> bool {
    if only_on_ac && power.on_ac_power() == Some(false) {
        return false;
    }
    if let Some(min_idle) = only_when_idle
        && let Some(idle) = power.idle_for()
    {
        return idle >= min_idle;
    }
    true
}

#[cfg(windows)]
mod windows {
    use super::*;
    use windows_sys::Win32::System::Power::{
        ES_CONTINUOUS, ES_SYSTEM_REQUIRED, GetSystemPowerStatus, SYSTEM_POWER_STATUS,
        SetThreadExecutionState,
    };
    use windows_sys::Win32::System::SystemInformation::GetTickCount;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};

    pub struct WindowsPower;

    /// `SetThreadExecutionState` is per thread, so a dedicated thread holds it and clears
    /// it when the guard drops (tokio worker threads come and go).
    struct WinGuard {
        stop: Option<std::sync::mpsc::Sender<()>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }
    impl WakeGuard for WinGuard {}
    impl Drop for WinGuard {
        fn drop(&mut self) {
            drop(self.stop.take());
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    impl Power for WindowsPower {
        fn on_ac_power(&self) -> Option<bool> {
            let mut s: SYSTEM_POWER_STATUS = unsafe { std::mem::zeroed() };
            // SAFETY: valid out-pointer to a properly sized struct.
            if unsafe { GetSystemPowerStatus(&mut s) } == 0 {
                return None;
            }
            match s.ACLineStatus {
                0 => Some(false),
                1 => Some(true),
                _ => None,
            }
        }

        fn idle_for(&self) -> Option<Duration> {
            let mut info = LASTINPUTINFO {
                cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
                dwTime: 0,
            };
            // SAFETY: cbSize is set as the API requires.
            if unsafe { GetLastInputInfo(&mut info) } == 0 {
                return None;
            }
            // SAFETY: no arguments.
            let now = unsafe { GetTickCount() };
            Some(Duration::from_millis(now.wrapping_sub(info.dwTime) as u64))
        }

        fn wake_lock(&self) -> Box<dyn WakeGuard> {
            let (tx, rx) = std::sync::mpsc::channel::<()>();
            let thread = std::thread::Builder::new()
                .name("dailies-wakelock".into())
                .spawn(move || {
                    // SAFETY: plain flag call; keeps the system (not the display) awake.
                    unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED) };
                    let _ = rx.recv(); // returns when the guard drops the sender
                    // SAFETY: clears this thread's requirement.
                    unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
                })
                .ok();
            Box::new(WinGuard {
                stop: Some(tx),
                thread,
            })
        }
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;

    pub struct MacPower;

    struct MacGuard(Option<std::process::Child>);
    impl WakeGuard for MacGuard {}
    impl Drop for MacGuard {
        fn drop(&mut self) {
            if let Some(mut c) = self.0.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }

    impl Power for MacPower {
        // P10-T2: through the stock command-line tools, so no IOKit bindings are needed.
        // Unverified on a Mac (docs/macos-build.md).
        fn on_ac_power(&self) -> Option<bool> {
            // `pmset -g batt` prints "Now drawing from 'AC Power'" or "'Battery Power'".
            let out = std::process::Command::new("pmset")
                .args(["-g", "batt"])
                .output()
                .ok()?;
            let text = String::from_utf8_lossy(&out.stdout);
            if text.contains("'AC Power'") {
                Some(true)
            } else if text.contains("'Battery Power'") {
                Some(false)
            } else {
                None
            }
        }
        fn idle_for(&self) -> Option<Duration> {
            // `ioreg -c IOHIDSystem` has `"HIDIdleTime" = <nanoseconds>`.
            let out = std::process::Command::new("ioreg")
                .args(["-c", "IOHIDSystem", "-d", "4"])
                .output()
                .ok()?;
            let text = String::from_utf8_lossy(&out.stdout);
            let line = text.lines().find(|l| l.contains("\"HIDIdleTime\""))?;
            let ns: u64 = line.rsplit('=').next()?.trim().parse().ok()?;
            Some(Duration::from_nanos(ns))
        }
        fn wake_lock(&self) -> Box<dyn WakeGuard> {
            // `caffeinate -i` holds a PreventUserIdleSystemSleep assertion; `-w` ends it if we die.
            let child = std::process::Command::new("caffeinate")
                .args(["-i", "-w", &std::process::id().to_string()])
                .spawn()
                .ok();
            Box::new(MacGuard(child))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake {
        ac: Option<bool>,
        idle: Option<Duration>,
    }
    impl Power for Fake {
        fn on_ac_power(&self) -> Option<bool> {
            self.ac
        }
        fn idle_for(&self) -> Option<Duration> {
            self.idle
        }
        fn wake_lock(&self) -> Box<dyn WakeGuard> {
            NoPower.wake_lock()
        }
    }

    #[test]
    fn gate_respects_options() {
        let battery = Fake {
            ac: Some(false),
            idle: Some(Duration::from_secs(1)),
        };
        assert!(gate_open(&battery, false, None));
        assert!(!gate_open(&battery, true, None));
        let busy = Fake {
            ac: Some(true),
            idle: Some(Duration::from_secs(10)),
        };
        assert!(!gate_open(&busy, true, Some(Duration::from_secs(300))));
        assert!(gate_open(&busy, true, Some(Duration::from_secs(5))));
        let unknown = Fake {
            ac: None,
            idle: None,
        };
        assert!(gate_open(&unknown, true, Some(Duration::from_secs(300))));
    }

    #[test]
    fn system_power_works() {
        let p = system();
        let _ = p.on_ac_power();
        let _ = p.idle_for();
        let g = p.wake_lock();
        drop(g);
    }
}
