//! Process-wide outbound request pacing and 429/403 stand-down for Pawchive.

use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const PAWCHIVE_MIN_REQUEST_INTERVAL: Duration = Duration::from_millis(1000);
const DEFAULT_RATE_LIMIT_WAIT_SECS: i64 = 60;
const ACCESS_DENIED_STAND_DOWN_SECS: i64 = 900;
const ACCESS_DENIED_MAX_CONSECUTIVE: u32 = 3;

struct ThrottleState {
    last_request: Option<Instant>,
    rate_limited_until: Option<Instant>,
    consecutive_denied: u32,
}

pub struct PawchiveThrottle {
    interval: Duration,
    state: Mutex<ThrottleState>,
    honour_rate_limit: bool,
}

impl PawchiveThrottle {
    pub const fn new(interval: Duration) -> Self {
        Self::build(interval, true)
    }

    const fn build(interval: Duration, honour_rate_limit: bool) -> Self {
        Self {
            interval,
            state: Mutex::new(ThrottleState {
                last_request: None,
                rate_limited_until: None,
                consecutive_denied: 0,
            }),
            honour_rate_limit,
        }
    }

    pub fn interval(&self) -> Duration {
        self.interval
    }

    pub async fn wait(&self) {
        if self.interval.is_zero() {
            return;
        }
        loop {
            let sleep_for = {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let now = Instant::now();
                match state.last_request {
                    Some(last) if now < last + self.interval => last + self.interval - now,
                    _ => {
                        state.last_request = Some(now);
                        return;
                    }
                }
            };
            tokio::time::sleep(sleep_for).await;
        }
    }

    pub fn note_rate_limit(&self, retry_after_secs: Option<i64>) -> i64 {
        if !self.honour_rate_limit {
            return 0;
        }
        let seconds = retry_after_secs
            .filter(|v| *v > 0)
            .unwrap_or(DEFAULT_RATE_LIMIT_WAIT_SECS)
            .clamp(1, 24 * 60 * 60);
        let until = Instant::now() + Duration::from_secs(seconds as u64);
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.rate_limited_until.is_none_or(|cur| until > cur) {
            state.rate_limited_until = Some(until);
        }
        seconds
    }

    pub fn note_success(&self) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .consecutive_denied = 0;
    }

    pub fn note_access_denied(&self) -> bool {
        if !self.honour_rate_limit {
            return false;
        }
        let tripped = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.consecutive_denied += 1;
            if state.consecutive_denied >= ACCESS_DENIED_MAX_CONSECUTIVE {
                state.consecutive_denied = 0;
                true
            } else {
                false
            }
        };
        if tripped {
            self.note_rate_limit(Some(ACCESS_DENIED_STAND_DOWN_SECS));
        }
        tripped
    }

    pub fn rate_limited(&self) -> bool {
        self.honour_rate_limit && self.seconds_until_allowed().is_some()
    }

    pub fn seconds_until_allowed(&self) -> Option<i64> {
        let until = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .rate_limited_until?;
        let now = Instant::now();
        (until > now).then(|| (until - now).as_secs().max(1) as i64)
    }
}

pub fn pawchive_throttle() -> &'static PawchiveThrottle {
    static THROTTLE: std::sync::OnceLock<PawchiveThrottle> = std::sync::OnceLock::new();
    THROTTLE.get_or_init(|| {
        {
            PawchiveThrottle::new(PAWCHIVE_MIN_REQUEST_INTERVAL)
        }
    })
}
