use codator_core::cancel::Cancel;
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::{SigId, flag, low_level};

pub struct Signals {
    pub cancel: Cancel,
    registrations: Vec<SigId>,
}

impl Signals {
    pub fn listen(watch: bool) -> Result<Self, String> {
        let mut scope = Self {
            cancel: Cancel::new(),
            registrations: Vec::new(),
        };
        let ignored = inherited_ignored_signals();
        for signal in [SIGINT, SIGTERM, SIGHUP] {
            if ignored & (1 << (signal - 1)) != 0 && !(watch && matches!(signal, SIGINT | SIGTERM))
            {
                continue;
            }
            let id = flag::register(signal, scope.cancel.flag())
                .map_err(|err| format!("cannot listen for signals: {err}"))?;
            scope.registrations.push(id);
        }
        Ok(scope)
    }
}

#[cfg(target_os = "linux")]
fn inherited_ignored_signals() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            let mask = status
                .lines()
                .find_map(|line| line.strip_prefix("SigIgn:"))?;
            u64::from_str_radix(mask.trim(), 16).ok()
        })
        .unwrap_or_default()
}

#[cfg(not(target_os = "linux"))]
fn inherited_ignored_signals() -> u64 {
    0
}

impl Drop for Signals {
    fn drop(&mut self) {
        for id in self.registrations.drain(..) {
            low_level::unregister(id);
        }
    }
}

pub fn check_cancel(cancel: &Cancel) -> Result<(), String> {
    if cancel.is_cancelled() {
        Err("operation cancelled".into())
    } else {
        Ok(())
    }
}
