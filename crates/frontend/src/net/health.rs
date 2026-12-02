//! Connection phase, QUIC RTT status, and on-demand UI wake timer.
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const MIN_CONNECT_INTERVAL: Duration = Duration::from_secs(1);
const GREEN: u32 = 0x4ade80;
const YELLOW: u32 = 0xfbbf24;
const ORANGE: u32 = 0xfb923c;
const RED: u32 = 0xff5a5f;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    #[default]
    Offline,
    Connecting,
    Connected,
    Disconnected,
    Blocked,
}

#[derive(Default)]
pub struct Health {
    pub phase: Phase,
    attempt: u64,
    attempt_at: Option<Instant>,
    retry_at: Option<Instant>,
    rtt_ms: Option<u64>,
}

impl Health {
    pub fn connecting() -> Self {
        Self { phase: Phase::Connecting, ..Self::default() }
    }

    pub fn attempt(&mut self, number: u64, at: Instant) {
        self.phase = Phase::Connecting;
        self.attempt = number;
        self.attempt_at = Some(at);
        self.retry_at = None;
    }

    pub fn retry_scheduled(&mut self, at: Instant) {
        self.phase = Phase::Disconnected;
        self.retry_at = Some(at);
    }

    pub fn connected(&mut self) {
        self.phase = Phase::Connected;
        self.retry_at = None;
        self.rtt_ms = None;
    }

    pub fn disconnected(&mut self, fatal: bool) {
        self.phase = if fatal { Phase::Blocked } else { Phase::Disconnected };
        self.retry_at = None;
        self.rtt_ms = None;
    }

    pub fn rtt(&mut self, rtt_ms: u64) {
        if self.phase == Phase::Connected {
            self.rtt_ms = Some(rtt_ms);
        }
    }

    pub fn color(&self) -> u32 {
        match self.phase {
            Phase::Offline | Phase::Disconnected | Phase::Blocked => RED,
            Phase::Connecting => ORANGE,
            Phase::Connected => match self.rtt_ms {
                Some(ms) if ms > 3000 => RED,
                Some(ms) if ms > 1000 => ORANGE,
                Some(ms) if ms > 800 => YELLOW,
                _ => GREEN,
            },
        }
    }

    pub fn details(&self, reason: &str, stats: &tau_net::quic::Stats, now: Instant) -> String {
        self.tooltip(reason, stats, now).text
    }

    pub fn tooltip(&self, reason: &str, stats: &tau_net::quic::Stats, now: Instant) -> crate::tooltip::Content {
        use crate::tooltip::{Content, INK, MUTED, WARNING, status_tint};
        let mut content = Content::default();
        let (title, state) = match self.phase {
            Phase::Offline => ("No QUIC", "not configured"),
            Phase::Connecting => ("No QUIC", "acquiring"),
            Phase::Connected => ("QUIC", "connected"),
            Phase::Disconnected => ("No QUIC", "disconnected"),
            Phase::Blocked => ("No QUIC", "needs attention"),
        };
        let tint = status_tint(self.color());
        content.strong(title, INK).dim(" · ").strong(state, tint);
        if self.phase == Phase::Connected {
            if let Some(ms) = self.rtt_ms {
                content.line().dim("RTT: ").strong(format!("{ms} ms"), tint);
                if stats.lost_packets > 0 {
                    content.dim(" · lost ").strong(stats.lost_packets.to_string(), MUTED);
                }
            }
        } else {
            if matches!(self.phase, Phase::Connecting | Phase::Disconnected) {
                if let Some(at) = self.attempt_at {
                    content.line().dim(format!("Attempt #{} · ", self.attempt))
                        .strong(format!("{} ms", now.saturating_duration_since(at).as_millis()), INK).dim(" ago");
                }
                if let Some(at) = self.retry_at {
                    content.line().dim("Next attempt in: ")
                        .strong(format!("{} ms", at.saturating_duration_since(now).as_millis()), INK);
                }
            }
            if !reason.is_empty() && !matches!(reason, "Connecting…" | "Not connected" | "Connected") {
                content.line().push(format!("Last failure: {}", reason.trim_end_matches('.')), false, WARNING);
            }
        }
        content
    }
}

/// On-demand UI wake timer for active spinners, notices, and timed tooltips.
pub struct CounterTicker {
    tx: mpsc::Sender<Option<Duration>>,
    scheduled: Option<Duration>,
    fired: Arc<AtomicBool>,
}

impl CounterTicker {
    pub fn new(wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        let (tx, rx) = mpsc::channel();
        let fired = Arc::new(AtomicBool::new(false));
        let worker_fired = fired.clone();
        std::thread::Builder::new()
            .name("tau-ui-timer".into())
            .spawn(move || {
                let mut delay = None;
                loop {
                    let message = if let Some(duration) = delay {
                        rx.recv_timeout(duration)
                    } else {
                        rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
                    };
                    match message {
                        Ok(next) => delay = next,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            delay = None;
                            worker_fired.store(true, Ordering::Release);
                            wake();
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            })
            .expect("start ui timer");
        Self { tx, scheduled: None, fired }
    }

    pub fn sync(&mut self, next: Option<Duration>) {
        let fired = self.fired.swap(false, Ordering::AcqRel);
        if self.scheduled != next || (fired && next.is_some()) {
            self.scheduled = next;
            let _ = self.tx.send(next);
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/net/health.rs"]
mod tests;
