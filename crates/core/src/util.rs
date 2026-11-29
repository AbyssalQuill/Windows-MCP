use std::time::Instant;

/// Millisecond stopwatch used for the `elapsed` footer and benchmarks.
#[derive(Clone, Copy, Debug)]
pub struct Stopwatch(Instant);

impl Stopwatch {
    pub fn start() -> Self {
        Self(Instant::now())
    }
    pub fn ms(&self) -> f64 {
        self.0.elapsed().as_secs_f64() * 1000.0
    }
}

impl Default for Stopwatch {
    fn default() -> Self {
        Self::start()
    }
}

pub fn env_str(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

pub fn env_bool(name: &str, default: bool) -> bool {
    match env_str(name).map(|s| s.to_ascii_lowercase()) {
        Some(s) if ["1", "true", "yes", "on", "enabled"].contains(&s.as_str()) => true,
        Some(s) if ["0", "false", "no", "off", "disabled"].contains(&s.as_str()) => false,
        _ => default,
    }
}

pub fn env_f64(name: &str, default: f64) -> f64 {
    env_str(name).and_then(|s| s.parse().ok()).filter(|v: &f64| v.is_finite()).unwrap_or(default)
}

pub fn env_u64(name: &str, default: u64) -> u64 {
    env_str(name).and_then(|s| s.parse().ok()).unwrap_or(default)
}

/// Format milliseconds compactly: 0.42 ms, 3.1 ms, 27 ms, 1.24 s.
pub fn fmt_ms(ms: f64) -> String {
    if ms < 1.0 {
        format!("{ms:.2} ms")
    } else if ms < 10.0 {
        format!("{ms:.1} ms")
    } else if ms < 1000.0 {
        format!("{ms:.0} ms")
    } else {
        format!("{:.2} s", ms / 1000.0)
    }
}
