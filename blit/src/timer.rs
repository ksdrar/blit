use crate::*;

/// a timer from [`Ui::timer`] or [`Ui::interval`]
pub struct Timer<'a> {
    timers: &'a CallTable<TimerState>,
    index: usize,
    now: Duration,
}

impl Timer<'_> {
    /// whole periods since the timer started, at most one for [`Ui::timer`]
    pub fn count(&self) -> u32 {
        self.timers.with(self.index, |state| state.count)
    }

    /// true if this frame completed a period
    pub fn fired(&self) -> bool {
        self.timers.with(self.index, |state| state.fired)
    }

    /// whether the timer is paused
    pub fn paused(&self) -> bool {
        self.timers.with(self.index, |state| state.paused)
    }

    /// pauses or resumes the timer without losing its elapsed time
    pub fn set_paused(&mut self, paused: bool) {
        let now = self.now;
        self.timers.with_mut(self.index, |state| {
            if state.paused == paused {
                return;
            }
            state.start = now.saturating_sub(state.start);
            state.paused = paused;
        });
    }

    /// counts from now without changing whether it is paused
    pub fn reset(&mut self) {
        let now = self.now;
        self.timers.with_mut(self.index, |state| {
            state.start = if state.paused { Duration::ZERO } else { now };
            state.count = 0;
            state.fired = false;
        });
    }
}

//
// internals
//

pub struct TimerState {
    // start timestamp while running, elapsed duration while paused
    start: Duration,
    period: Duration,
    repeat: bool,
    paused: bool,
    count: u32,
    fired: bool,
}

impl TimerState {
    pub fn update<'a>(
        timers: &'a CallTable<Self>,
        call: Call,
        period: Duration,
        repeat: bool,
        now: Duration,
    ) -> Timer<'a> {
        let index = timers.resolve(call, || Self::new(period, repeat, now));
        timers.with_mut(index, |timer| {
            // a changed period or kind starts over while keeping pause state
            if timer.period != period || timer.repeat != repeat {
                let paused = timer.paused;
                *timer = Self {
                    paused,
                    start: if paused { Duration::ZERO } else { now },
                    ..Self::new(period, repeat, now)
                };
            }
            if timer.paused {
                timer.fired = false;
            } else {
                let elapsed = now.saturating_sub(timer.start).as_nanos();
                let count = match period.as_nanos() {
                    0 => 1,
                    period => (elapsed / period).min(u32::MAX as u128) as u32,
                };
                let count = if repeat { count } else { count.min(1) };
                timer.fired = count > timer.count;
                timer.count = count;
            }
        });
        Timer { timers, index, now }
    }

    pub fn deadline(&self) -> Option<Duration> {
        if self.paused || (!self.repeat && self.count != 0) {
            return None;
        }
        let next = self.period.as_nanos().saturating_mul(u128::from(self.count) + 1);
        Some(
            self.start
                .saturating_add(Duration::from_nanos(next.min(u64::MAX as u128) as u64)),
        )
    }

    fn new(period: Duration, repeat: bool, now: Duration) -> Self {
        Self {
            start: now,
            period,
            repeat,
            paused: false,
            count: 0,
            fired: false,
        }
    }
}
