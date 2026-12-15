use crate::*;

/// target motion using a tween or a spring
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Animation {
    Tween(Tween),
    Spring(Spring),
}

impl Default for Animation {
    fn default() -> Self {
        Self::Tween(Tween::default())
    }
}

impl From<Tween> for Animation {
    fn from(tween: Tween) -> Self {
        Self::Tween(tween)
    }
}

impl From<Spring> for Animation {
    fn from(spring: Spring) -> Self {
        Self::Spring(spring)
    }
}

builder! {
    /// controls how scalar motion starts and retargets
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct AnimationOptions {
        new(),
        /// starting value when first registered with `Ui::animate`
        #[into]
        initial: Option<f32> = None,
        /// discards carried velocity when retargeting
        restart: bool = false,
        /// initial spring speed or fading tween momentum in coordinate units per second
        /// `None` carries the current velocity unless restarting
        /// `Some(v)` overrides it even when `v` is zero or `restart` is true
        /// zero removes carried momentum but a tween still follows its easing
        #[into]
        velocity: Option<f32> = None,
        /// seconds to hold the current value before moving toward a new target
        /// starts from rest unless `velocity` is set
        /// ignored by zero duration animations
        delay: f32 = 0.0,
    }
}

builder! {
    /// an easing curve with a duration specifying the time to reach the target
    #[derive(Clone, Copy, Debug, Default, PartialEq)]
    pub struct Tween {
        new(
            /// seconds to reach the target
            duration: f32,
            easing: Easing,
        ),
    }
}

builder! {
    /// a linear spring tuned by duration and bounce
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct Spring {
        new(
            /// undamped period in seconds controlling the response speed
            duration: f32,
            /// positive overshoots, zero is critically damped and negative is overdamped
            bounce: f32,
        ),
        /// absolute distance tolerance below which the spring can settle
        rest_distance: f32 = 0.001,
        /// absolute speed tolerance below which the spring can settle
        rest_speed: f32 = 0.001,
    }
}

builder! {
    /// applies an animation to selected layout properties
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct Motion {
        new(#[into] animation: Animation),
        properties: MotionProps = MotionProps::NONE,
        /// discards carried velocity when retargeting
        restart: bool = false,
        /// animate during window resize instead of snapping to the new layout
        resize: bool = false,
        /// seconds to hold the current layout before moving toward a new one from rest
        /// ignored by zero duration animations
        delay: f32 = 0.0,
        /// while moving to a new parent or anchor, paints above everything under this target,
        /// which is ignored unless it was built before the node
        #[into]
        lift: Option<Id> = None,
    }
}

impl Motion {
    pub fn x(mut self) -> Self {
        self.properties |= MotionProps::X;
        self
    }

    pub fn y(mut self) -> Self {
        self.properties |= MotionProps::Y;
        self
    }

    pub fn width(mut self) -> Self {
        self.properties |= MotionProps::WIDTH;
        self
    }

    pub fn height(mut self) -> Self {
        self.properties |= MotionProps::HEIGHT;
        self
    }

    pub fn position(mut self) -> Self {
        self.properties |= MotionProps::POSITION;
        self
    }

    pub fn size(mut self) -> Self {
        self.properties |= MotionProps::SIZE;
        self
    }

    pub fn layout(mut self) -> Self {
        self.properties |= MotionProps::LAYOUT;
        self
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MotionProps(u8);

impl MotionProps {
    pub const NONE: Self = Self(0);
    pub const X: Self = Self(1 << 0);
    pub const Y: Self = Self(1 << 1);
    pub const WIDTH: Self = Self(1 << 2);
    pub const HEIGHT: Self = Self(1 << 3);
    pub const POSITION: Self = Self(Self::X.0 | Self::Y.0);
    pub const SIZE: Self = Self(Self::WIDTH.0 | Self::HEIGHT.0);
    pub const LAYOUT: Self = Self(Self::POSITION.0 | Self::SIZE.0);

    pub const fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

impl BitOr for MotionProps {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl BitOrAssign for MotionProps {
    fn bitor_assign(&mut self, other: Self) {
        self.0 |= other.0;
    }
}

/// easing as a cubic bezier or a function
#[derive(Clone, Copy, Debug)]
pub enum Easing {
    /// control points `[x1, y1, x2, y2]`
    /// x coordinates are between zero and one and y may overshoot
    Bezier([f32; 4]),
    /// receives progress in `0..=1` and returns `(value, slope)`
    /// value must start at zero and end at one
    /// slope is the derivative with respect to progress
    Function(fn(f32) -> (f32, f32)),
}

impl Easing {
    pub const LINEAR: Self = Self::Bezier([0.0, 0.0, 1.0, 1.0]);
    pub const EASE_IN_QUAD: Self = Self::Bezier([1.0 / 3.0, 0.0, 2.0 / 3.0, 1.0 / 3.0]);
    pub const EASE_OUT_QUAD: Self = Self::Bezier([1.0 / 3.0, 2.0 / 3.0, 2.0 / 3.0, 1.0]);
    pub const EASE: Self = Self::Bezier([0.25, 0.1, 0.25, 1.0]);
    pub const EASE_IN: Self = Self::Bezier([0.42, 0.0, 1.0, 1.0]);
    pub const EASE_OUT: Self = Self::Bezier([0.0, 0.0, 0.58, 1.0]);
    pub const EASE_IN_OUT: Self = Self::Bezier([0.42, 0.0, 0.58, 1.0]);
    pub const EASE_IN_CUBIC: Self = Self::Bezier([0.32, 0.0, 0.67, 0.0]);
    pub const EASE_OUT_CUBIC: Self = Self::Bezier([0.33, 1.0, 0.68, 1.0]);
    pub const EASE_IN_OUT_CUBIC: Self = Self::Bezier([0.65, 0.0, 0.35, 1.0]);
    pub const EASE_OUT_EXPO: Self = Self::Bezier([0.16, 1.0, 0.3, 1.0]);

    /// returns the eased value and its derivative
    /// bezier slopes are capped at 1000 in either direction
    #[inline]
    pub fn sample(self, value: f32) -> (f32, f32) {
        const MAX_SLOPE: f64 = 1000.0;

        let [x1, y1, x2, y2] = match self {
            Self::Bezier(points) => points,
            Self::Function(sample) => return sample(value),
        };
        if x1 == y1 && x2 == y2 {
            return (value, 1.0);
        }
        let [y1, y2] = [y1, y2].map(f64::from);
        let value = value as f64;
        let cy = 3.0 * y1;
        let by = 3.0 * (y2 - y1) - cy;
        let ay = 1.0 - cy - by;
        if x1 == 1.0 / 3.0 && x2 == 2.0 / 3.0 {
            // a linear time axis needs no inversion
            let amount = if value <= 0.0 {
                0.0
            } else if value >= 1.0 {
                1.0
            } else {
                ((ay * value + by) * value + cy) * value
            };
            let slope = ((3.0 * ay * value + 2.0 * by) * value + cy).clamp(-MAX_SLOPE, MAX_SLOPE);
            return (amount as f32, slope as f32);
        }
        let [x1, x2] = [x1, x2].map(f64::from);
        let cx = 3.0 * x1;
        let bx = 3.0 * (x2 - x1) - cx;
        let ax = 1.0 - cx - bx;
        let mut low = 0.0;
        let mut high = 1.0;
        let mut t = value.clamp(0.0, 1.0);
        for _ in 0..32 {
            let error = ((ax * t + bx) * t + cx) * t - value;
            let derivative = (3.0 * ax * t + 2.0 * bx) * t + cx;
            if error.abs() <= derivative.abs() * 1e-10 {
                break;
            }
            if error < 0.0 {
                low = t;
            } else {
                high = t;
            }
            let next = t - error / derivative;
            t = if next > low && next < high {
                next
            } else {
                (low + high) * 0.5
            };
        }
        let dx = (3.0 * ax * t + 2.0 * bx) * t + cx;
        let dy = (3.0 * ay * t + 2.0 * by) * t + cy;
        let slope = if dx > 0.0 {
            dy / dx
        } else if t == 0.0 && y1 == 0.0 && x2 > 0.0 {
            y2 / x2
        } else if t == 1.0 && y2 == 1.0 && x1 < 1.0 {
            (1.0 - y1) / (1.0 - x1)
        } else if dy == 0.0 {
            0.0
        } else {
            dy.signum() * MAX_SLOPE
        }
        .clamp(-MAX_SLOPE, MAX_SLOPE);
        let amount = if value <= 0.0 {
            0.0
        } else if value >= 1.0 {
            1.0
        } else {
            ((ay * t + by) * t + cy) * t
        };
        (amount as f32, slope as f32)
    }
}

impl PartialEq for Easing {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Bezier(a), Self::Bezier(b)) => a == b,
            (Self::Function(a), Self::Function(b)) => core::ptr::fn_addr_eq(*a, *b),
            _ => false,
        }
    }
}

impl Default for Easing {
    fn default() -> Self {
        Self::LINEAR
    }
}

/// a looping animation from [`Ui::animate_loop`]
pub struct Loop<'a> {
    animations: &'a CallTable<Playback>,
    index: usize,
    now: f64,
}

impl Loop<'_> {
    /// current eased value
    pub fn value(&self) -> f32 {
        self.with(|state| state.value)
    }

    /// completed cycles since the loop started or last reset
    pub fn cycles(&self) -> u32 {
        self.with(|state| state.cycles)
    }

    /// whether the loop is paused
    pub fn paused(&self) -> bool {
        self.with(|state| state.paused)
    }

    /// pauses or resumes the loop without losing its position
    pub fn set_paused(&mut self, paused: bool) {
        let now = self.now;
        self.with_mut(|state| {
            if state.paused == paused {
                return;
            }
            state.time = if paused { (now - state.time).max(0.0) } else { now - state.time };
            state.paused = paused;
        });
    }

    /// restarts the loop from zero without changing whether it is paused
    pub fn reset(&mut self) {
        let tween = self.with(|state| state.tween);
        let value = if tween.duration == 0.0 {
            0.0
        } else {
            tween.easing.sample(0.0).0
        };
        let now = self.now;
        self.with_mut(|state| {
            state.time = if state.paused { 0.0 } else { now };
            state.cycles = 0;
            state.value = value;
        });
    }

    fn with<R>(&self, f: impl FnOnce(&LoopState) -> R) -> R {
        self.animations.with(self.index, |playback| {
            let Playback::Loop(state) = playback else {
                unreachable!()
            };
            f(state)
        })
    }

    fn with_mut<R>(&mut self, f: impl FnOnce(&mut LoopState) -> R) -> R {
        self.animations.with_mut(self.index, |playback| {
            let Playback::Loop(state) = playback else {
                unreachable!()
            };
            f(state)
        })
    }
}

//
// internals
//

pub enum Playback {
    Target(Animator<f32, 1>),
    Loop(LoopState),
}

impl Playback {
    pub fn update_loop<'a>(
        animations: &'a CallTable<Self>,
        call: Call,
        mut tween: Tween,
        now: f64,
    ) -> Loop<'a> {
        if !tween.duration.is_finite() || tween.duration < 0.0 {
            tween.duration = 0.0;
        }
        let index = animations.resolve(call, || Self::Target(Animator::new([0.0], Animation::default())));
        let (time, paused) = animations.with(index, |playback| match *playback {
            Self::Loop(LoopState {
                tween: previous,
                time,
                paused,
                ..
            }) if previous == tween => (time, paused),
            Self::Loop(LoopState { paused, .. }) => (if paused { 0.0 } else { now }, paused),
            _ => (now, false),
        });
        let (value, cycles) = if tween.duration == 0.0 {
            (0.0, 0)
        } else {
            let elapsed = if paused { time } else { (now - time).max(0.0) };
            let progress = elapsed / f64::from(tween.duration);
            (tween.easing.sample((progress % 1.0) as f32).0, progress as u32)
        };
        animations.with_mut(index, |playback| {
            *playback = Self::Loop(LoopState {
                tween,
                time,
                paused,
                value,
                cycles,
            });
        });
        Loop { animations, index, now }
    }

    pub fn is_active(&self) -> bool {
        match self {
            Self::Target(animator) => animator.is_active(),
            Self::Loop(state) => !state.paused && state.tween.duration > 0.0,
        }
    }
}

pub struct LoopState {
    pub tween: Tween,
    pub time: f64,
    pub paused: bool,
    pub value: f32,
    pub cycles: u32,
}

pub struct MotionState<T: Scalar> {
    pub id: Id,
    pub animator: Animator<T, 4>,
    pub properties: MotionProps,
    pub node: NodeId,
    pub initialized: bool,
    pub seen: bool,
    // moved to another reference and still settling
    pub flying: bool,
}

impl<T: Scalar> MotionState<T> {
    pub fn new(id: Id, node: NodeId) -> Self {
        Self {
            id,
            animator: Animator::new([T::ZERO; 4], Animation::default()),
            properties: MotionProps::NONE,
            node,
            initialized: false,
            seen: true,
            flying: false,
        }
    }

    pub fn is_active(&self) -> bool {
        self.animator.is_active()
    }

    pub fn advance(
        &mut self,
        target: Rect<T>,
        config: Motion,
        now: Duration,
        resized: bool,
        commit: bool,
    ) -> ([T; 4], MotionProps) {
        let targets = [target.x, target.y, target.width, target.height];
        let options = AnimationOptions {
            initial: None,
            restart: config.restart,
            velocity: None,
            delay: config.delay,
        };
        if !self.initialized || (resized && !config.resize) {
            if commit {
                self.animator = Animator::new(targets, config.animation);
                self.initialized = true;
            }
            return (targets, MotionProps::NONE);
        }
        let properties = [MotionProps::X, MotionProps::Y, MotionProps::WIDTH, MotionProps::HEIGHT];
        let (mut values, active) = self.animator.advance(
            targets,
            properties.map(|p| config.properties.intersects(p)),
            config.animation,
            options,
            now,
            commit,
        );
        for (i, value) in values.iter_mut().enumerate().skip(2) {
            if *value < T::ZERO {
                *value = T::ZERO;
                if commit {
                    self.animator.clamp(i, T::ZERO, T::UNBOUNDED, now);
                }
            }
        }
        let mut animated = MotionProps::NONE;
        for (i, property) in properties.into_iter().enumerate() {
            if active[i] {
                animated |= property;
            }
        }
        (values, animated)
    }
}
