//! When to ask the compositor for the next frame of a screencast.
//!
//! A frame the compositor renders for a screencast costs it a full-size copy
//! whether or not the app uses it, so an app that takes 60 fps from a 120 Hz
//! output should cause 60 copies, not 120 of which half are dropped here. The
//! [`FramePacer`] spaces the requests out instead.

use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::time::Duration;

use pipewire::spa::utils::Fraction;
use rustix::time::{
    ClockId, Itimerspec, TimerfdClockId, TimerfdFlags, TimerfdTimerFlags, Timespec,
};

/// `COMPOSITOR.portal.screencast`'s `maxFps`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MaxFps {
    /// The rate the app asks for, or every refresh if it names none.
    #[default]
    Auto,
    /// Every refresh. Frames above the `maxFramerate` an app negotiated are
    /// still dropped, but only after they were captured.
    Max,
}

/// Requests go out this far (in refreshes) past a vblank: after the renders
/// that start right at the vblank, before those that wait for the deadline of
/// the next one. Right on either boundary, jitter would decide which refresh
/// serves a request.
const REQUEST_PHASE: f64 = 0.25;

/// A rate this close to a whole number of refreshes (59.94 for 60) counts as
/// that many, so the frames keep an even spacing.
const WHOLE_REFRESH_TOLERANCE: f64 = 0.02;

/// Below this many refreshes per frame, spacing the requests out saves little
/// and drops single frames out of an otherwise regular stream.
const MIN_REFRESHES_PER_FRAME: f64 = 1.25;

/// Spaces capture requests out to a rate below the output's.
#[derive(Debug, Clone, PartialEq)]
pub struct FramePacer {
    interval: Duration,
    refresh: Duration,
    /// `interval` is a whole number of refreshes.
    whole: bool,
    /// When the next request is due, before it is moved onto the vblank grid.
    /// `None` until the first request.
    next: Option<Duration>,
    /// A vblank, from the frames the compositor delivered.
    vblank: Option<Duration>,
    /// How early a request may go out while no vblank is known.
    slack: Duration,
}

impl FramePacer {
    /// `None` if `interval` is too close to the refresh to be worth pacing.
    pub fn new(interval: Duration, refresh: Duration) -> Option<Self> {
        if refresh.is_zero() {
            return None;
        }
        let refreshes = interval.as_secs_f64() / refresh.as_secs_f64();
        if !refreshes.is_finite() || refreshes < MIN_REFRESHES_PER_FRAME {
            return None;
        }
        let rounded = refreshes.round();
        let whole = (refreshes - rounded).abs() <= WHOLE_REFRESH_TOLERANCE * rounded;
        Some(Self {
            interval: if whole {
                refresh.mul_f64(rounded)
            } else {
                interval
            },
            refresh,
            whole,
            next: None,
            vblank: None,
            slack: Duration::ZERO,
        })
    }

    /// For frames without a vblank to go by: keeps the average rate, and lets a
    /// request go out a quarter early, so that a source as fast as `interval`
    /// does not lose frames to jitter.
    pub fn without_vblank(interval: Duration) -> Self {
        Self {
            interval,
            refresh: interval,
            whole: false,
            next: None,
            vblank: None,
            slack: interval / 4,
        }
    }

    pub fn interval(&self) -> Duration {
        self.interval
    }

    /// A frame was delivered for the vblank at `at`.
    pub fn saw_vblank(&mut self, at: Duration) {
        self.vblank = Some(at);
    }

    /// When the next request may go out; anything in the past means now.
    pub fn due(&self) -> Duration {
        self.next.map_or(Duration::ZERO, |next| self.align(next))
    }

    /// A request went out at `now`.
    pub fn requested(&mut self, now: Duration) {
        let base = match self.next {
            // Later than a whole frame: the stream stalled or was paused, and
            // the missed frames are not made up for.
            Some(next) if now <= next + self.interval => {
                if self.whole {
                    self.align(next)
                } else {
                    next
                }
            }
            _ => now,
        };
        self.next = Some(base + self.interval);
    }

    /// The request at `now` came to nothing: try again a refresh later.
    pub fn retry(&mut self, now: Duration) {
        self.next = Some(now + self.refresh);
    }

    /// The request time nearest to `at` on the vblank grid.
    fn align(&self, at: Duration) -> Duration {
        let Some(vblank) = self.vblank else {
            return at.saturating_sub(self.slack);
        };
        let refresh = self.refresh.as_secs_f64();
        let origin = vblank.as_secs_f64() + REQUEST_PHASE * refresh;
        let steps = ((at.as_secs_f64() - origin) / refresh).round();
        Duration::from_secs_f64((origin + steps * refresh).max(0.0))
    }
}

/// The frame interval to pace requests to, from what the app negotiated.
///
/// Apps name their rate in either field: OBS prefers its FPS setting in
/// `framerate` and leaves `maxFramerate` alone, WebRTC sets both. The portal
/// offers `framerate` as a range up to the refresh rate, and PipeWire keeps the
/// app's preferred value within it; `0/1` means "variable" and says nothing.
pub fn wanted_interval(framerate: Option<Fraction>, max: Option<Fraction>) -> Option<Duration> {
    [framerate, max]
        .into_iter()
        .flatten()
        .filter(|rate| rate.num > 0 && rate.denom > 0)
        .map(|rate| Duration::from_secs_f64(f64::from(rate.denom) / f64::from(rate.num)))
        .max()
}

/// `CLOCK_MONOTONIC`, the clock of the compositor's frame timestamps.
pub fn monotonic_now() -> Duration {
    let now = rustix::time::clock_gettime(ClockId::Monotonic);
    Duration::new(now.tv_sec.max(0) as u64, now.tv_nsec.max(0) as u32)
}

/// A one-shot timer the PipeWire loop can poll.
#[derive(Clone)]
pub struct WakeTimer(std::rc::Rc<OwnedFd>);

impl WakeTimer {
    pub fn new() -> rustix::io::Result<Self> {
        rustix::time::timerfd_create(
            TimerfdClockId::Monotonic,
            TimerfdFlags::NONBLOCK | TimerfdFlags::CLOEXEC,
        )
        .map(|fd| Self(std::rc::Rc::new(fd)))
    }

    /// Fire at `at`, replacing any earlier time.
    pub fn arm(&self, at: Duration) {
        // An all-zero time would disarm the timer.
        let at = at.max(Duration::from_nanos(1));
        let spec = Itimerspec {
            it_interval: Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
            it_value: Timespec {
                tv_sec: at.as_secs() as _,
                tv_nsec: at.subsec_nanos() as _,
            },
        };
        if let Err(error) =
            rustix::time::timerfd_settime(&*self.0, TimerfdTimerFlags::ABSTIME, &spec)
        {
            tracing::warn!("screencast: cannot arm the capture timer: {error}");
        }
    }

    /// Clear a fired timer, so the loop stops waking for it.
    pub fn acknowledge(&self) {
        let _ = rustix::io::read(&*self.0, &mut [0u8; 8]);
    }
}

impl AsRawFd for WakeTimer {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: f64 = 1000.0;

    fn hz(rate: f64) -> Duration {
        Duration::from_secs_f64(1.0 / rate)
    }

    fn rate(num: u32, denom: u32) -> Option<Fraction> {
        Some(Fraction { num, denom })
    }

    /// The vblanks (counted from the start) whose frames a compositor at
    /// `refresh` would capture within `seconds`. It serves each request with
    /// the first render after it; a render starts `render_phase` refreshes
    /// after a vblank, off by up to `jitter` refreshes either way, and is
    /// delivered two vblanks later.
    fn served(
        pacer: &mut FramePacer,
        refresh: Duration,
        render_phase: f64,
        jitter: f64,
        seconds: f64,
    ) -> Vec<i64> {
        let period = refresh.as_secs_f64();
        let mut served = Vec::new();
        let mut deliveries: Vec<i64> = Vec::new();
        let mut queued = 0usize;
        let mut request_at = START + 0.4 * period;
        let mut seed = 7u32;
        for vblank in 0..(seconds / period) as i64 {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let noise = f64::from((seed >> 16) % 1000) / 500.0 - 1.0;
            let render = START + (vblank as f64 + render_phase + noise * jitter) * period;
            let vblank_time = START + vblank as f64 * period;
            if let Some(index) = deliveries.iter().position(|due| *due == vblank) {
                deliveries.remove(index);
                pacer.saw_vblank(Duration::from_secs_f64(vblank_time));
                request_at = request_at.max(0.0);
            }
            // Requests that go out before this render.
            loop {
                let due = pacer.due().as_secs_f64().max(request_at);
                if due >= render || queued >= 5 {
                    break;
                }
                pacer.requested(Duration::from_secs_f64(due));
                request_at = due;
                queued += 1;
            }
            if queued > 0 {
                queued -= 1;
                served.push(vblank);
                deliveries.push(vblank + 2);
            }
        }
        served
    }

    fn gaps(served: &[i64]) -> Vec<i64> {
        served.windows(2).map(|pair| pair[1] - pair[0]).collect()
    }

    #[test]
    fn sixty_of_a_hundred_and_twenty_takes_every_second_refresh() {
        // Rendering right after the vblank, and at a deadline before the next.
        for phase in [0.02, 0.6] {
            for refresh in [120.0, 119.88] {
                let mut pacer = FramePacer::new(hz(60.0), hz(refresh)).unwrap();
                let served = served(&mut pacer, hz(refresh), phase, 0.15, 20.0);
                let gaps = gaps(&served);
                // The first frames settle onto the grid.
                assert!(
                    gaps[5..].iter().all(|gap| *gap == 2),
                    "uneven at phase {phase}, {refresh} Hz: {gaps:?}"
                );
            }
        }
    }

    #[test]
    fn a_rate_between_refreshes_keeps_its_average() {
        let mut pacer = FramePacer::new(hz(60.0), hz(144.0)).unwrap();
        let served = served(&mut pacer, hz(144.0), 0.6, 0.1, 10.0);
        assert!((595..=605).contains(&served.len()), "{}", served.len());
        assert!(gaps(&served)[3..].iter().all(|gap| [2, 3].contains(gap)));
    }

    #[test]
    fn rates_near_the_refresh_are_not_paced() {
        assert_eq!(FramePacer::new(hz(120.0), hz(120.0)), None);
        assert_eq!(FramePacer::new(hz(60.0), hz(59.94)), None);
        assert_eq!(FramePacer::new(hz(60.0), hz(66.0)), None);
        assert_eq!(FramePacer::new(hz(240.0), hz(120.0)), None);
        assert_eq!(FramePacer::new(hz(60.0), Duration::ZERO), None);
        assert!(FramePacer::new(hz(30.0), hz(60.0)).is_some());
    }

    /// One frame in flight, served by the render at the next refresh; the next
    /// request goes out once it arrived and is due.
    fn served_without_vblank(wanted: f64, refresh: f64, seconds: f64) -> usize {
        let mut pacer = FramePacer::without_vblank(hz(wanted));
        let period = 1.0 / refresh;
        let (mut now, mut frames, mut seed) = (START, 0, 7u32);
        while now < START + seconds {
            pacer.requested(Duration::from_secs_f64(now));
            frames += 1;
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let jitter = f64::from((seed >> 16) % 1000) / 1000.0 * 0.1 * period;
            let arrival = ((now / period).floor() + 1.0) * period + jitter;
            now = arrival.max(pacer.due().as_secs_f64());
        }
        frames
    }

    #[test]
    fn a_window_s_rate_holds_without_a_vblank() {
        for (wanted, refresh, expected) in [
            (60.0, 120.0, 600),
            (30.0, 120.0, 300),
            (60.0, 144.0, 600),
            (60.0, 60.0, 600),
            (60.0, 59.94, 600),
        ] {
            let frames = served_without_vblank(wanted, refresh, 10.0);
            assert!(
                frames.abs_diff(expected) <= 6,
                "{wanted} of {refresh} Hz: {frames} frames in 10 s"
            );
        }
    }

    #[test]
    fn a_stall_is_not_made_up_for() {
        let mut pacer = FramePacer::new(hz(60.0), hz(120.0)).unwrap();
        pacer.requested(Duration::from_secs(10));
        pacer.requested(Duration::from_secs(20));
        assert!(pacer.due() > Duration::from_secs(20));
    }

    #[test]
    fn a_failed_request_is_retried_a_refresh_later() {
        let mut pacer = FramePacer::new(hz(30.0), hz(120.0)).unwrap();
        let now = Duration::from_secs(10);
        pacer.requested(now);
        pacer.retry(now);
        assert_eq!(pacer.due(), now + hz(120.0));
    }

    #[test]
    fn the_app_s_rate_comes_from_either_field() {
        // OBS at 60 fps: `maxFramerate` stays at the output's.
        assert_eq!(wanted_interval(rate(60, 1), rate(120, 1)), Some(hz(60.0)));
        // WebRTC.
        assert_eq!(wanted_interval(rate(30, 1), rate(30, 1)), Some(hz(30.0)));
        // Variable framerate, bounded and not.
        assert_eq!(wanted_interval(rate(0, 1), rate(30, 1)), Some(hz(30.0)));
        assert_eq!(wanted_interval(rate(0, 1), None), None);
        assert_eq!(wanted_interval(None, None), None);
        assert_eq!(
            wanted_interval(rate(60000, 1001), None),
            Some(Duration::from_secs_f64(1001.0 / 60000.0))
        );
    }

    #[test]
    fn the_timer_fires_once_and_is_cleared() {
        use rustix::event::{PollFd, PollFlags, poll};
        let timer = WakeTimer::new().unwrap();
        let ready = |wait_ms: i64| {
            let timeout = Timespec {
                tv_sec: 0,
                tv_nsec: wait_ms * 1_000_000,
            };
            let mut fds = [PollFd::new(&*timer.0, PollFlags::IN)];
            poll(&mut fds, Some(&timeout)).unwrap() > 0
        };
        assert!(!ready(5));
        timer.arm(monotonic_now() + Duration::from_millis(5));
        assert!(ready(500));
        timer.acknowledge();
        assert!(!ready(5));
        // A time in the past fires at once.
        timer.arm(Duration::ZERO);
        assert!(ready(500));
    }
}
