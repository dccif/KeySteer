#![forbid(unsafe_code)]

//! Normal mode: the working state.
//!
//! Normal is where the user actually drives the pointer: vim-style movement,
//! clicks, scrolling, and the key that enters `grid`, `recursive_grid` or
//! `ui_hint`.
//!
//! It captures the keyboard, so `hjkl` moves the cursor instead of typing. Keys
//! it has no binding for are swallowed rather than passed through, which is what
//! makes the mode predictable; bind them explicitly (`t = "home"`) to send
//! keystrokes to the focused application.
//!
//! The mode only implements the *held* gestures — movement, scrolling and the
//! speed modifiers — because those need acceleration state. Discrete verbs
//! (clicks, mode switches, `send`, `exec`) are handled by the engine before they
//! ever reach here, and identically for plugins.

use crate::api::binding::{Binding, Direction, ScrollAmount, Speed};
use crate::api::command::{Command, CommandBatch, HostContext, Mode, ModeEvent};
use crate::api::input::{Key, KeyState, ModeId};
use crate::api::overlay::Color;
use crate::api::theme::Palette;
use smallvec::SmallVec;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq)]
pub struct PointerSettings {
    pub initial_speed: f64,
    pub max_speed: f64,
    pub acceleration: f64,
    pub smooth_acceleration: bool,
    pub tap_distance: f64,
    pub slow_multiplier: f64,
    pub precision_multiplier: f64,
    pub fast_multiplier: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ScrollSettings {
    pixels: [f64; 3],
    speed: f64,
    continuous: bool,
}

impl ScrollSettings {
    /// Compile tap distances and held velocities once during mode assembly.
    pub fn new(step: i32, half: i32, full: i32, speed: f64) -> Self {
        let pixels = [step as f64, half as f64, full as f64];
        Self {
            pixels,
            speed,
            continuous: speed > 0.0,
        }
    }

    fn index(amount: ScrollAmount) -> usize {
        match amount {
            ScrollAmount::Step => 0,
            ScrollAmount::Half => 1,
            ScrollAmount::Full => 2,
        }
    }

    fn pixels(&self, amount: ScrollAmount) -> f64 {
        self.pixels[Self::index(amount)]
    }

    fn speed(&self, amount: ScrollAmount) -> f64 {
        if amount == ScrollAmount::Step {
            self.speed
        } else {
            0.0
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub pointer: PointerSettings,
    pub scroll: ScrollSettings,
    pub passthrough_unbound_keys: bool,
}

/// A tiny key-owned map optimized for the usual one-to-four held gestures.
/// Linear lookup is faster than a tree at this size and avoids node allocation.
struct SmallKeyMap<T> {
    entries: SmallVec<(Key, T), 4>,
}

impl<T> Default for SmallKeyMap<T> {
    fn default() -> Self {
        Self {
            entries: SmallVec::new(),
        }
    }
}

impl<T: Copy> SmallKeyMap<T> {
    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn values(&self) -> impl Iterator<Item = &T> {
        self.entries.iter().map(|(_, value)| value)
    }

    fn insert(&mut self, key: Key, value: T) -> Option<T> {
        if let Some((_, current)) = self
            .entries
            .iter_mut()
            .find(|(candidate, _)| candidate == &key)
        {
            return Some(std::mem::replace(current, value));
        }
        self.entries.push((key, value));
        None
    }

    fn remove(&mut self, key: &Key) -> Option<T> {
        let index = self
            .entries
            .iter()
            .position(|(candidate, _)| candidate == key)?;
        Some(self.entries.swap_remove(index).1)
    }

    fn clear(&mut self) {
        self.entries.clear();
    }
}

/// Allocation-free set of active movement directions.
#[derive(Debug, Clone, Copy, Default)]
struct DirectionMask(u8);

impl DirectionMask {
    const fn bit(direction: Direction) -> u8 {
        match direction {
            Direction::Left => 1 << 0,
            Direction::Down => 1 << 1,
            Direction::Up => 1 << 2,
            Direction::Right => 1 << 3,
        }
    }

    fn insert(&mut self, direction: Direction) {
        self.0 |= Self::bit(direction);
    }

    fn contains(self, direction: Direction) -> bool {
        self.0 & Self::bit(direction) != 0
    }

    fn is_empty(self) -> bool {
        self.0 == 0
    }

    fn delta(self) -> (f64, f64) {
        let active = |direction| u8::from(self.contains(direction)) as f64;
        (
            active(Direction::Right) - active(Direction::Left),
            active(Direction::Down) - active(Direction::Up),
        )
    }
}

impl FromIterator<Direction> for DirectionMask {
    fn from_iter<T: IntoIterator<Item = Direction>>(directions: T) -> Self {
        let mut mask = Self::default();
        for direction in directions {
            mask.insert(direction);
        }
        mask
    }
}

/// Configuration compiled once per mode. Replaces acceleration with ramp
/// duration, retaining the same size and no extra per-gesture allocation.
#[derive(Debug, Clone)]
struct MotionProfile {
    initial_speed: f64,
    max_speed: f64,
    ramp_duration: f64,
    smooth_acceleration: bool,
    tap_distance: f64,
    slow_multiplier: f64,
    precision_multiplier: f64,
    fast_multiplier: f64,
}
impl From<PointerSettings> for MotionProfile {
    fn from(settings: PointerSettings) -> Self {
        let initial_speed = settings.initial_speed.min(settings.max_speed);
        let range = settings.max_speed - initial_speed;
        let ramp_duration = if range > 0.0 && settings.acceleration > 0.0 {
            range / settings.acceleration
        } else {
            0.0
        };
        Self {
            initial_speed,
            max_speed: if ramp_duration > 0.0 {
                settings.max_speed
            } else {
                initial_speed
            },
            ramp_duration,
            smooth_acceleration: settings.smooth_acceleration,
            tap_distance: settings.tap_distance,
            slow_multiplier: settings.slow_multiplier,
            precision_multiplier: settings.precision_multiplier,
            fast_multiplier: settings.fast_multiplier,
        }
    }
}

/// Acceleration state for one continuous gesture.
///
/// Tracks sub-pixel remainders so slow speeds still move the cursor and
/// diagonals do not drift.
#[derive(Debug, Clone, Default)]
struct Motion {
    elapsed_seconds: f64,
    travelled_distance: f64,
    remainder_x: f64,
    remainder_y: f64,
}

impl Motion {
    fn reset(&mut self) {
        *self = Self::default();
    }

    /// Advance the held gesture by the real elapsed wall-clock time.
    ///
    /// Speed is pixels per second and acceleration is pixels per second², so
    /// display cadence never changes travel over an equal amount of time.
    fn step(
        &mut self,
        directions: DirectionMask,
        profile: &MotionProfile,
        multiplier: f64,
        elapsed: Duration,
    ) -> (f64, f64) {
        if directions.is_empty() {
            self.reset();
            return (0.0, 0.0);
        }

        let seconds = elapsed.as_secs_f64();
        if seconds <= 0.0 {
            return (0.0, 0.0);
        }
        self.elapsed_seconds += seconds;
        // The multiplier scales velocity and acceleration equally, so the
        // ramp duration stays stable when a speed modifier is pressed.
        let travelled_distance = Self::travel_at(profile, self.elapsed_seconds);
        let distance = (travelled_distance - self.travelled_distance) * multiplier;
        self.travelled_distance = travelled_distance;
        self.advance(directions, distance)
    }

    /// Exact distance travelled between two points in the gesture timeline.
    ///
    /// Integrating the velocity curve rather than sampling it once per frame
    /// keeps total travel independent of display cadence, including a frame
    /// that crosses from acceleration into cruising speed.
    #[cfg(test)]
    fn distance(profile: &PointerSettings, start: f64, end: f64) -> f64 {
        let profile = MotionProfile::from(profile.clone());
        Self::travel_at(&profile, end) - Self::travel_at(&profile, start)
    }

    /// Distance travelled from the beginning of the gesture through `time`.
    fn travel_at(profile: &MotionProfile, time: f64) -> f64 {
        let time = time.max(0.0);
        let initial_speed = profile.initial_speed;
        let speed_range = profile.max_speed - initial_speed;
        let ramp_duration = profile.ramp_duration;
        // Almost every held frame is past the short ramp. No division or
        // smootherstep polynomial is needed in the cruising path.
        if time >= ramp_duration {
            return profile.max_speed * time - 0.5 * speed_range * ramp_duration;
        }
        if profile.smooth_acceleration {
            let progress = time / ramp_duration;
            initial_speed * time
                + speed_range * ramp_duration * Self::smootherstep_integral(progress)
        } else {
            initial_speed * time + 0.5 * (speed_range / ramp_duration) * time * time
        }
    }

    /// Integral from zero to `u` of `6u⁵ - 15u⁴ + 10u³`.
    fn smootherstep_integral(u: f64) -> f64 {
        let u2 = u * u;
        let u4 = u2 * u2;
        u4 * (u2 - 3.0 * u + 2.5)
    }

    /// Move once immediately so a press-and-release faster than the next
    /// display update remains observable without synthesising a frame interval.
    fn tap(
        &mut self,
        directions: DirectionMask,
        profile: &MotionProfile,
        multiplier: f64,
    ) -> (f64, f64) {
        self.advance(directions, profile.tap_distance * multiplier)
    }

    fn advance(&mut self, directions: DirectionMask, distance: f64) -> (f64, f64) {
        let (dx, dy) = directions.delta();
        // Opposed keys cancel out; nothing to do.
        if dx == 0.0 && dy == 0.0 || distance <= 0.0 {
            return (0.0, 0.0);
        }
        // Direction components are always -1, 0, or 1. Avoid recomputing a
        // square root and two divisions on every display frame.
        let scale = if dx != 0.0 && dy != 0.0 {
            std::f64::consts::FRAC_1_SQRT_2
        } else {
            1.0
        };
        self.remainder_x += dx * scale * distance;
        self.remainder_y += dy * scale * distance;

        let out_x = self.remainder_x.trunc();
        let out_y = self.remainder_y.trunc();
        self.remainder_x -= out_x;
        self.remainder_y -= out_y;
        (out_x, out_y)
    }
}

pub struct NormalMode {
    profile: MotionProfile,
    scroll: ScrollSettings,
    passthrough_unbound_keys: bool,

    /// Each action retains its key and direction, including several movement
    /// directions bound to one physical key by a sequence.
    moving: SmallVec<(Key, Direction), 4>,
    /// Scroll gestures currently held. A sequence can bind several scroll
    /// directions/amounts to one key, so each action retains its own identity.
    scrolling: SmallVec<(Key, Direction, ScrollAmount), 4>,
    /// Speed modifiers currently held.
    speeds: SmallKeyMap<Speed>,
    /// The optional speed modifier selected by a point-and-toggle binding.
    toggled_speed: Option<Speed>,

    /// Derived held-input state. It changes only on physical key edges, so
    /// display frames need neither scan the small maps nor resolve precedence.
    directions: DirectionMask,
    speed_multiplier: f64,
    scroll_velocity: (f64, f64),
    continuous_scroll_held: bool,
    scroll_remainder: (f64, f64),
    scroll_session: crate::api::scroll::ScrollSession,
    scroll_frames_issued: bool,

    motion: Motion,
    /// Once the first native display update arrives, OS key repeats are
    /// ignored. Before that they remain a fallback without a display link.
    frame_driven: bool,
    /// Real timestamp for the keyboard-repeat fallback.
    fallback_tick: Option<Instant>,
}

impl NormalMode {
    pub fn new(settings: Settings) -> Self {
        Self {
            profile: settings.pointer.into(),
            scroll: settings.scroll,
            passthrough_unbound_keys: settings.passthrough_unbound_keys,
            moving: SmallVec::new(),
            scrolling: SmallVec::new(),
            speeds: SmallKeyMap::default(),
            toggled_speed: None,
            directions: DirectionMask::default(),
            speed_multiplier: 1.0,
            scroll_velocity: (0.0, 0.0),
            continuous_scroll_held: false,
            scroll_remainder: (0.0, 0.0),
            scroll_session: crate::api::scroll::ScrollSession::default(),
            scroll_frames_issued: false,
            motion: Motion::default(),
            frame_driven: false,
            fallback_tick: None,
        }
    }

    /// Current speed multiplier. Precision, fast, then slow win ties.
    fn multiplier(&self) -> f64 {
        self.speed_multiplier
    }

    fn cancel_scroll_frames(&mut self) {
        // Short taps and page scrolling have no asynchronous frames to cancel.
        if std::mem::take(&mut self.scroll_frames_issued) {
            self.scroll_session.cancel();
        }
    }

    fn refresh_multiplier(&mut self) {
        self.cancel_scroll_frames();
        self.speed_multiplier = if self.speeds.values().any(|s| *s == Speed::Precision) {
            self.profile.precision_multiplier
        } else if self.speeds.values().any(|s| *s == Speed::Fast) {
            self.profile.fast_multiplier
        } else if self.speeds.values().any(|s| *s == Speed::Slow) {
            self.profile.slow_multiplier
        } else if let Some(speed) = self.toggled_speed {
            match speed {
                Speed::Precision => self.profile.precision_multiplier,
                Speed::Slow => self.profile.slow_multiplier,
                Speed::Fast => self.profile.fast_multiplier,
            }
        } else {
            1.0
        };
    }

    fn refresh_directions(&mut self) {
        self.directions = self
            .moving
            .iter()
            .map(|(_, direction)| *direction)
            .collect();
    }

    fn refresh_scroll_velocity(&mut self) {
        self.cancel_scroll_frames();
        // Most edges start or end a single gesture. Avoid two scans and the
        // generic vector sum on those paths.
        match self.scrolling.as_slice() {
            [] => {
                self.continuous_scroll_held = false;
                self.scroll_velocity = (0.0, 0.0);
            }
            [(_, direction, amount)] => {
                self.continuous_scroll_held =
                    self.scroll.continuous && *amount == ScrollAmount::Step;
                let (dx, dy) = direction.delta();
                let speed = self.scroll.speed(*amount);
                self.scroll_velocity = (dx * speed, dy * speed);
            }
            scrolling => {
                self.continuous_scroll_held = self.scroll.continuous
                    && scrolling
                        .iter()
                        .any(|(_, _, amount)| *amount == ScrollAmount::Step);
                self.scroll_velocity =
                    scrolling
                        .iter()
                        .fold((0.0, 0.0), |(x, y), (_, direction, amount)| {
                            let (dx, dy) = direction.delta();
                            let speed = self.scroll.speed(*amount);
                            (x + dx * speed, y + dy * speed)
                        });
            }
        }
        // A changed gesture must not inherit a fraction in the old direction.
        self.scroll_remainder = (0.0, 0.0);
    }

    fn is_animating(&self) -> bool {
        !self.moving.is_empty() || self.continuous_scroll_held
    }

    fn binding(&mut self, binding: &Binding, state: KeyState, key: &Key) -> CommandBatch {
        let pressed = state == KeyState::Down;

        match binding {
            Binding::Move(direction) => {
                let index = self.moving.iter().position(|(held_key, held_direction)| {
                    held_key == key && held_direction == direction
                });
                if pressed {
                    let was_still = !self.is_animating();
                    let is_first_press = index.is_none();
                    if is_first_press {
                        self.moving.push((key.clone(), *direction));
                        self.refresh_directions();
                    }
                    if !is_first_press && self.frame_driven {
                        // Native display updates own held movement. Keyboard
                        // autorepeat is only a fallback when no update arrives.
                        return CommandBatch::new();
                    }

                    let now = Instant::now();
                    let (dx, dy) = if is_first_press {
                        self.motion.reset();
                        self.fallback_tick = Some(now);
                        self.motion
                            .tap(self.directions, &self.profile, self.multiplier())
                    } else {
                        let elapsed = now.saturating_duration_since(
                            self.fallback_tick.replace(now).unwrap_or(now),
                        );
                        self.motion
                            .step(self.directions, &self.profile, self.multiplier(), elapsed)
                    };
                    if was_still {
                        self.frame_driven = false;
                    }
                    return match (dx != 0.0 || dy != 0.0, was_still) {
                        (true, true) => CommandBatch::two(
                            Command::MovePointer { dx, dy },
                            Command::SetFrameClock(true),
                        ),
                        (true, false) => Command::MovePointer { dx, dy }.into(),
                        (false, true) => Command::SetFrameClock(true).into(),
                        (false, false) => CommandBatch::new(),
                    };
                } else if let Some(index) = index {
                    self.moving.swap_remove(index);
                    self.refresh_directions();
                    if self.moving.is_empty() {
                        self.motion.reset();
                        self.fallback_tick = None;
                        if !self.is_animating() {
                            self.frame_driven = false;
                            return Command::SetFrameClock(false).into();
                        }
                    }
                }
            }

            Binding::Scroll(direction, amount) => {
                return self.scroll_binding(direction, amount, pressed, key);
            }

            Binding::Speed(speed) => {
                if pressed {
                    self.speeds.insert(key.clone(), *speed);
                } else {
                    self.speeds.remove(key);
                }
                self.refresh_multiplier();
            }

            Binding::SpeedToggle(speed) if pressed => {
                self.toggled_speed = (self.toggled_speed != Some(*speed)).then_some(*speed);
                self.refresh_multiplier();
                return Command::SetSpeedToggle {
                    speed: *speed,
                    active: self.toggled_speed == Some(*speed),
                }
                .into();
            }

            // The engine handles every other verb before it reaches a mode.
            _ => {}
        }
        CommandBatch::new()
    }

    fn scroll_binding(
        &mut self,
        direction: &Direction,
        amount: &ScrollAmount,
        pressed: bool,
        key: &Key,
    ) -> CommandBatch {
        let index = self
            .scrolling
            .iter()
            .position(|(held_key, held_direction, held_amount)| {
                held_key == key && held_direction == direction && held_amount == amount
            });
        if pressed {
            let was_still = !self.is_animating();
            if index.is_none() {
                self.scrolling.push((key.clone(), *direction, *amount));
                if *amount == ScrollAmount::Step {
                    self.refresh_scroll_velocity();
                }
            } else if self.frame_driven || !self.scroll.continuous || *amount != ScrollAmount::Step
            {
                return CommandBatch::new();
            }
            // Taps take effect immediately. Native frames own the hold;
            // OS repeats remain a fallback if no display clock exists.
            let scroll = self.scroll_command(*direction, *amount);
            return if was_still && self.is_animating() {
                self.frame_driven = false;
                CommandBatch::two(scroll, Command::SetFrameClock(true))
            } else {
                scroll.into()
            };
        } else if let Some(index) = index {
            let was_animating = self.is_animating();
            self.scrolling.swap_remove(index);
            if *amount == ScrollAmount::Step {
                self.refresh_scroll_velocity();
            }
            if was_animating && !self.is_animating() {
                self.frame_driven = false;
                return Command::SetFrameClock(false).into();
            }
        }

        CommandBatch::new()
    }

    fn scroll_command(&self, direction: Direction, amount: ScrollAmount) -> Command {
        let (dx, dy) = direction.delta();
        let pixels = self.scroll.pixels(amount) * self.multiplier();
        Command::Scroll {
            dx: dx * pixels,
            dy: dy * pixels,
        }
    }

    fn release_all(&mut self) {
        self.cancel_scroll_frames();
        self.moving.clear();
        self.scrolling.clear();
        self.speeds.clear();
        self.toggled_speed = None;
        self.directions = DirectionMask::default();
        self.speed_multiplier = 1.0;
        self.scroll_velocity = (0.0, 0.0);
        self.continuous_scroll_held = false;
        self.scroll_remainder = (0.0, 0.0);
        self.motion.reset();
        self.frame_driven = false;
        self.fallback_tick = None;
    }

    fn frame(&mut self, elapsed: Duration) -> CommandBatch {
        if !self.is_animating() {
            return Command::SetFrameClock(false).into();
        }
        self.frame_driven = true;
        self.fallback_tick = None;
        let (dx, dy) = self
            .motion
            .step(self.directions, &self.profile, self.multiplier(), elapsed);
        if !self.continuous_scroll_held {
            return if dx == 0.0 && dy == 0.0 {
                CommandBatch::new()
            } else {
                Command::MovePointer { dx, dy }.into()
            };
        }
        self.frame_with_scroll(elapsed, dx, dy)
    }

    // Keep multi-command scrolling out of the pointer-only display-frame path.
    #[inline(never)]
    fn frame_with_scroll(&mut self, elapsed: Duration, dx: f64, dy: f64) -> CommandBatch {
        let mut out = CommandBatch::new();
        if dx != 0.0 || dy != 0.0 {
            out.push(Command::MovePointer { dx, dy });
        }
        {
            let time = elapsed.as_secs_f64() * self.multiplier();
            self.scroll_remainder.0 += self.scroll_velocity.0 * time;
            self.scroll_remainder.1 += self.scroll_velocity.1 * time;
            let dx = self.scroll_remainder.0.trunc();
            let dy = self.scroll_remainder.1.trunc();
            self.scroll_remainder.0 -= dx;
            self.scroll_remainder.1 -= dy;
            if dx != 0.0 || dy != 0.0 {
                self.scroll_frames_issued = true;
                out.push(Command::ScrollFrame(self.scroll_session.frame(dx, dy)));
            }
        }
        out
    }
}

impl Mode for NormalMode {
    fn id(&self) -> ModeId {
        ModeId::normal()
    }

    fn display_name(&self) -> String {
        "Normal".into()
    }

    /// Bound keys are consumed by the engine. This controls only what happens
    /// to keys that do not match a complete binding.
    fn captures_keyboard(&self) -> bool {
        !self.passthrough_unbound_keys
    }

    fn wants_pointer_events(&self) -> bool {
        false
    }

    fn indicator_color(&self, palette: &Palette) -> Option<Color> {
        Some(palette.accent)
    }

    fn handle(&mut self, event: &ModeEvent, ctx: &HostContext<'_>) -> CommandBatch {
        match event {
            ModeEvent::Activated { .. } => {
                let selected = self.toggled_speed;
                self.release_all();
                // Draw an empty scene so the engine can attach the indicator.
                let mut out = CommandBatch::new();
                if let Some(speed) = selected {
                    out.push(Command::SetSpeedToggle {
                        speed,
                        active: false,
                    });
                }
                out.push(ctx.present(crate::api::presentation::View::Empty));
                out
            }
            ModeEvent::Deactivated => {
                let selected = self.toggled_speed;
                self.release_all();
                if let Some(speed) = selected {
                    Command::SetSpeedToggle {
                        speed,
                        active: false,
                    }
                    .into()
                } else {
                    CommandBatch::new()
                }
            }
            ModeEvent::Binding {
                binding,
                state,
                key,
            } => self.binding(binding, *state, key),
            ModeEvent::Frame { elapsed } => self.frame(*elapsed),
            ModeEvent::ScreenRetargeted { screen, .. } => {
                Command::warp_to(screen.bounds.center()).into()
            }
            ModeEvent::Resumed => ctx.present(crate::api::presentation::View::Empty).into(),
            _ => CommandBatch::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::geometry::{Point, Rect, Screen};
    use crate::config::Config;
    use std::time::Duration;

    #[test]
    fn small_key_map_preserves_values_after_inline_capacity_spills() {
        let mut map = SmallKeyMap::default();
        for (index, name) in ["a", "s", "d", "f", "g"].into_iter().enumerate() {
            assert!(map.insert(Key::new(name).unwrap(), index).is_none());
        }
        assert_eq!(map.values().copied().sum::<usize>(), 10);
        assert_eq!(map.remove(&Key::new("d").unwrap()), Some(2));
        assert_eq!(map.values().copied().sum::<usize>(), 8);
    }

    struct Env {
        screens: Vec<Screen>,
        palette: Palette,
        config: Config,
    }

    impl Env {
        fn new() -> Self {
            Self::with(Config::default())
        }
        fn with(config: Config) -> Self {
            Self {
                screens: vec![Screen {
                    bounds: Rect::new(0.0, 0.0, 1000.0, 800.0),
                    work_area: Rect::new(0.0, 0.0, 1000.0, 800.0),
                    is_primary: true,
                    scale: 1.0,
                    name: None,
                }],
                palette: Palette::default(),
                config,
            }
        }
        fn ctx(&self) -> HostContext<'_> {
            HostContext {
                presenter: &crate::presentation::COMPOSER,
                screens: &self.screens,
                cursor: Point::new(500.0, 400.0),
                focused_app: None,
                palette: &self.palette,
            }
        }
    }

    fn pointer_settings() -> PointerSettings {
        crate::app::mode_catalog::normal_settings(&Config::default()).pointer
    }

    fn send(
        mode: &mut NormalMode,
        env: &Env,
        binding: Binding,
        state: KeyState,
        key: &str,
    ) -> Vec<Command> {
        mode.handle(
            &ModeEvent::Binding {
                binding: binding.into(),
                state,
                key: Key::new(key).unwrap(),
            },
            &env.ctx(),
        )
        .into_iter()
        .collect()
    }

    fn down(mode: &mut NormalMode, env: &Env, binding: Binding, key: &str) -> Vec<Command> {
        send(mode, env, binding, KeyState::Down, key)
    }

    fn up(mode: &mut NormalMode, env: &Env, binding: Binding, key: &str) -> Vec<Command> {
        send(mode, env, binding, KeyState::Up, key)
    }

    fn horizontal<'a>(commands: impl IntoIterator<Item = &'a Command>) -> Option<f64> {
        commands.into_iter().find_map(|command| match command {
            Command::MovePointer { dx, .. } => Some(*dx),
            _ => None,
        })
    }

    #[test]
    fn normal_capture_policy_follows_unbound_passthrough() {
        let mut config = Config::default();
        assert!(!crate::app::mode_catalog::normal(&config).captures_keyboard());
        config.normal.passthrough_unbound_keys = false;
        assert!(crate::app::mode_catalog::normal(&config).captures_keyboard());
    }

    #[test]
    fn first_press_moves_once_without_arming_a_timer() {
        let env = Env::new();
        let mut mode = crate::app::mode_catalog::normal(&env.config);
        let out = down(&mut mode, &env, Binding::Move(Direction::Right), "l");
        assert!(horizontal(&out).is_some_and(|dx| dx > 0.0), "{out:?}");
        assert!(!out.iter().any(|command| matches!(
            command,
            Command::SetTimer { .. } | Command::CancelTimer { .. }
        )));
    }

    #[test]
    fn release_stops_the_gesture_and_display_clock() {
        let env = Env::new();
        let mut mode = crate::app::mode_catalog::normal(&env.config);
        down(&mut mode, &env, Binding::Move(Direction::Right), "l");
        let out = up(&mut mode, &env, Binding::Move(Direction::Right), "l");
        assert_eq!(out, vec![Command::SetFrameClock(false)]);
        assert!(mode.moving.is_empty());
    }

    #[test]
    fn linear_acceleration_respects_max_speed() {
        let mut profile = pointer_settings();
        profile.initial_speed = 100.0;
        profile.max_speed = 200.0;
        profile.acceleration = 500.0;
        profile.smooth_acceleration = false;
        let directions = [Direction::Right].into_iter().collect();
        let mut motion = Motion::default();
        let elapsed = Duration::from_millis(100);

        let first = motion
            .step(directions, &profile.clone().into(), 1.0, elapsed)
            .0;
        let second = motion
            .step(directions, &profile.clone().into(), 1.0, elapsed)
            .0;
        let third = motion.step(directions, &profile.into(), 1.0, elapsed).0;
        assert_eq!((first, second, third), (12.0, 18.0, 20.0));
        assert!((motion.elapsed_seconds - 0.3).abs() < f64::EPSILON);
    }

    #[test]
    fn compiled_motion_matches_original_integral_without_growing_profile() {
        assert_eq!(
            std::mem::size_of::<MotionProfile>(),
            std::mem::size_of::<PointerSettings>()
        );
        for (initial, max, acceleration) in [
            (100.0, 600.0, 500.0),
            (500.0, 200.0, 100.0),
            (100.0, 200.0, 0.0),
            (0.0, 1.0, 0.001),
        ] {
            for smooth in [false, true] {
                let mut settings = pointer_settings();
                settings.initial_speed = initial;
                settings.max_speed = max;
                settings.acceleration = acceleration;
                settings.smooth_acceleration = smooth;
                let profile = MotionProfile::from(settings.clone());
                for tick in 0..10_001 {
                    let time = tick as f64 / 10.0;
                    let initial = initial.min(max);
                    let range = max - initial;
                    let expected = if range <= 0.0 || acceleration <= 0.0 {
                        initial * time
                    } else {
                        let duration = range / acceleration;
                        let ramp = time.min(duration);
                        let distance = if smooth {
                            initial * ramp
                                + range * duration * Motion::smootherstep_integral(ramp / duration)
                        } else {
                            initial * ramp + 0.5 * acceleration * ramp * ramp
                        };
                        distance + max * (time - ramp)
                    };
                    assert!((Motion::travel_at(&profile, time) - expected).abs() < 1e-8);
                }
            }
        }
    }

    #[test]
    fn smooth_acceleration_eases_the_ramp_without_changing_total_ramp_travel() {
        let mut smooth = pointer_settings();
        smooth.initial_speed = 100.0;
        smooth.max_speed = 200.0;
        smooth.acceleration = 100.0;
        smooth.smooth_acceleration = true;
        let mut linear = smooth.clone();
        linear.smooth_acceleration = false;

        let smooth_first_quarter = Motion::distance(&smooth, 0.0, 0.25);
        let linear_first_quarter = Motion::distance(&linear, 0.0, 0.25);
        assert!((smooth_first_quarter - 25.708_007_812_5).abs() < 1e-9);
        assert!(smooth_first_quarter < linear_first_quarter);
        assert!((Motion::distance(&smooth, 0.0, 1.0) - 150.0).abs() < 1e-9);
        assert!((Motion::distance(&smooth, 1.0, 1.25) - 50.0).abs() < 1e-9);
    }

    #[test]
    fn smooth_acceleration_integrates_across_the_cruise_boundary() {
        let mut profile = pointer_settings();
        profile.initial_speed = 100.0;
        profile.max_speed = 200.0;
        profile.acceleration = 100.0;

        let whole = Motion::distance(&profile, 0.0, 1.25);
        let split = Motion::distance(&profile, 0.0, 0.75) + Motion::distance(&profile, 0.75, 1.25);
        assert!((whole - split).abs() < 1e-9);
        assert!((whole - 200.0).abs() < 1e-9);
    }

    #[test]
    fn zero_acceleration_and_inverted_speed_range_use_constant_speed() {
        let mut profile = pointer_settings();
        profile.initial_speed = 100.0;
        profile.max_speed = 200.0;
        profile.acceleration = 0.0;
        assert!((Motion::distance(&profile, 0.0, 2.0) - 200.0).abs() < 1e-9);

        profile.initial_speed = 300.0;
        profile.acceleration = 100.0;
        assert!((Motion::distance(&profile, 0.0, 2.0) - 400.0).abs() < 1e-9);
    }

    #[test]
    fn equal_wall_clock_time_has_equal_travel_at_any_update_cadence() {
        let mut profile = pointer_settings();
        profile.initial_speed = 100.0;
        profile.max_speed = 600.0;
        profile.acceleration = 500.0;
        let directions = [Direction::Right].into_iter().collect();

        let distance = |updates: usize, elapsed: Duration| {
            let mut motion = Motion::default();
            (0..updates)
                .map(|_| {
                    motion
                        .step(directions, &profile.clone().into(), 1.0, elapsed)
                        .0
                })
                .sum::<f64>()
        };
        assert_eq!(
            distance(20, Duration::from_millis(50)),
            distance(5, Duration::from_millis(200))
        );
    }

    #[test]
    fn native_display_updates_take_over_from_keyboard_repeat() {
        let env = Env::new();
        let mut mode = crate::app::mode_catalog::normal(&env.config);
        down(&mut mode, &env, Binding::Move(Direction::Right), "l");
        let frame = mode.handle(
            &ModeEvent::Frame {
                elapsed: Duration::from_millis(20),
            },
            &env.ctx(),
        );
        assert!(horizontal(&frame).is_some(), "{frame:?}");

        let repeat = down(&mut mode, &env, Binding::Move(Direction::Right), "l");
        assert!(
            repeat.is_empty(),
            "native display updates should own motion: {repeat:?}"
        );
    }

    #[test]
    fn diagonal_travel_is_normalised() {
        let env = Env::new();
        let mut mode = crate::app::mode_catalog::normal(&env.config);
        down(&mut mode, &env, Binding::Move(Direction::Right), "l");
        down(&mut mode, &env, Binding::Move(Direction::Down), "j");

        let (mut x, mut y) = (0.0, 0.0);
        for _ in 0..10 {
            let out = mode.handle(
                &ModeEvent::Frame {
                    elapsed: Duration::from_millis(20),
                },
                &env.ctx(),
            );
            if out.len() == 1
                && let Command::MovePointer { dx, dy } = &out[0]
            {
                x += *dx;
                y += *dy;
            }
        }
        assert!(x > 0.0 && y > 0.0, "expected diagonal motion: {x},{y}");
        assert!(
            (x - y).abs() <= 2.0,
            "axes should advance together: {x},{y}"
        );
    }

    #[test]
    fn opposed_directions_cancel() {
        let env = Env::new();
        let mut mode = crate::app::mode_catalog::normal(&env.config);
        down(&mut mode, &env, Binding::Move(Direction::Left), "h");
        down(&mut mode, &env, Binding::Move(Direction::Right), "l");
        for _ in 0..5 {
            let out = down(&mut mode, &env, Binding::Move(Direction::Right), "l");
            assert!(
                !out.iter().any(|c| matches!(c, Command::MovePointer { .. })),
                "{out:?}"
            );
        }
    }

    #[test]
    fn releasing_one_key_keeps_the_other_direction() {
        // Keys are tracked individually, so releasing `l` must not stop `j`.
        let env = Env::new();
        let mut mode = crate::app::mode_catalog::normal(&env.config);
        down(&mut mode, &env, Binding::Move(Direction::Right), "l");
        down(&mut mode, &env, Binding::Move(Direction::Down), "j");
        up(&mut mode, &env, Binding::Move(Direction::Right), "l");

        let out = mode.handle(
            &ModeEvent::Frame {
                elapsed: Duration::from_millis(20),
            },
            &env.ctx(),
        );
        match (out.len(), out.iter().next()) {
            (1, Some(Command::MovePointer { dx, dy })) => {
                assert_eq!(*dx, 0.0, "horizontal motion should have stopped");
                assert!(*dy > 0.0, "vertical motion should continue");
            }
            _ => panic!("expected downward motion, got {out:?}"),
        }
    }

    #[test]
    fn direction_change_restarts_acceleration() {
        let env = Env::new();
        let mut mode = crate::app::mode_catalog::normal(&env.config);
        down(&mut mode, &env, Binding::Move(Direction::Right), "l");
        for _ in 0..10 {
            down(&mut mode, &env, Binding::Move(Direction::Right), "l");
        }
        up(&mut mode, &env, Binding::Move(Direction::Right), "l");
        let out = down(&mut mode, &env, Binding::Move(Direction::Left), "h");

        let first =
            horizontal(&out).map_or_else(|| panic!("expected movement, got {out:?}"), f64::abs);
        assert!(
            first <= env.config.pointer.tap_distance,
            "new direction should start at the configured tap distance, got {first}"
        );
    }

    #[test]
    fn scrolling_before_display_frames_uses_os_repeat_and_stops_on_release() {
        let env = Env::new();
        let mut mode = crate::app::mode_catalog::normal(&env.config);
        let binding = Binding::Scroll(Direction::Down, ScrollAmount::Step);
        let out = down(&mut mode, &env, binding.clone(), "e");
        assert!(
            out.iter()
                .any(|c| matches!(c, Command::Scroll { dy, .. } if *dy > 0.0)),
            "{out:?}"
        );
        assert!(
            down(&mut mode, &env, binding.clone(), "e")
                .iter()
                .any(|c| matches!(c, Command::Scroll { dy, .. } if *dy > 0.0))
        );
        let out = up(&mut mode, &env, binding, "e");
        assert_eq!(out, vec![Command::SetFrameClock(false)]);
        assert!(mode.scrolling.is_empty());
        assert_eq!(
            mode.frame(Duration::from_millis(20)),
            vec![Command::SetFrameClock(false)]
        );
    }

    #[test]
    fn held_scrolling_starts_on_the_first_frame_and_ignores_os_repeats() {
        let env = Env::new();
        for direction in [
            Direction::Up,
            Direction::Down,
            Direction::Left,
            Direction::Right,
        ] {
            let amount = ScrollAmount::Step;
            let mut mode = crate::app::mode_catalog::normal(&env.config);
            let binding = Binding::Scroll(direction, amount);
            let out = down(&mut mode, &env, binding.clone(), "e");
            let (x, y) = direction.delta();
            let pixels = env.config.scroll.pixels(amount);
            assert_eq!(
                out,
                vec![
                    Command::Scroll {
                        dx: x * pixels,
                        dy: y * pixels
                    },
                    Command::SetFrameClock(true)
                ]
            );

            // No autorepeat event occurs before this first display frame.
            let out = mode.frame(Duration::from_millis(16));
            assert_eq!(
                out,
                vec![Command::ScrollFrame(mode.scroll_session.frame(
                    (x * pixels * 0.16).trunc(),
                    (y * pixels * 0.16).trunc(),
                ))]
            );
            assert!(down(&mut mode, &env, binding, "e").is_empty());
        }
    }

    #[test]
    fn scroll_distance_is_independent_of_refresh_rate_and_keeps_subpixels() {
        let mut config = Config::default();
        config.scroll.scroll_step = 1;
        config.scroll.speed = 10.0;
        let env = Env::with(config);
        for updates in [60, 120, 144, 240] {
            let mut mode = crate::app::mode_catalog::normal(&env.config);
            down(
                &mut mode,
                &env,
                Binding::Speed(Speed::Precision),
                "caps_lock",
            );
            down(
                &mut mode,
                &env,
                Binding::Scroll(Direction::Up, ScrollAmount::Step),
                "e",
            );
            let mut distance = 0.0;
            for _ in 0..updates {
                for command in mode.frame(Duration::from_secs(1) / updates) {
                    if let Command::ScrollFrame(frame) = command {
                        assert_eq!(frame.dx, 0.0);
                        distance -= frame.dy;
                    }
                }
            }
            assert_eq!(distance, 1.0, "refresh rate: {updates}");
        }
    }

    #[test]
    fn movement_and_scroll_share_the_clock_until_the_last_release() {
        let env = Env::new();
        let movement = Binding::Move(Direction::Right);
        let scroll = Binding::Scroll(Direction::Down, ScrollAmount::Step);
        for scroll_first in [false, true] {
            for release_scroll_first in [false, true] {
                let mut mode = crate::app::mode_catalog::normal(&env.config);
                let (first, second) = if scroll_first {
                    (&scroll, &movement)
                } else {
                    (&movement, &scroll)
                };
                assert!(
                    down(&mut mode, &env, first.clone(), "a")
                        .contains(&Command::SetFrameClock(true))
                );
                mode.frame(Duration::from_millis(16));
                assert!(
                    !down(&mut mode, &env, second.clone(), "b")
                        .iter()
                        .any(|c| matches!(c, Command::SetFrameClock(_)))
                );
                let frame = mode.frame(Duration::from_millis(16));
                assert!(
                    frame
                        .iter()
                        .any(|c| matches!(c, Command::MovePointer { .. }))
                );
                assert!(frame.iter().any(|c| matches!(c, Command::ScrollFrame(_))));
                let (released, held) = if release_scroll_first {
                    (&scroll, &movement)
                } else {
                    (&movement, &scroll)
                };
                let released_key = if released == first { "a" } else { "b" };
                let held_key = if held == first { "a" } else { "b" };
                assert!(up(&mut mode, &env, released.clone(), released_key).is_empty());
                let frame = mode.frame(Duration::from_millis(16));
                assert_eq!(frame.len(), 1);
                assert_eq!(
                    matches!(frame[0], Command::ScrollFrame(_)),
                    !release_scroll_first
                );
                assert!(down(&mut mode, &env, held.clone(), held_key).is_empty());
                assert_eq!(
                    up(&mut mode, &env, held.clone(), held_key),
                    vec![Command::SetFrameClock(false)]
                );
            }
        }
    }

    #[test]
    fn opposed_scroll_keys_cancel_and_releasing_one_resumes_the_other() {
        let env = Env::new();
        let mut mode = crate::app::mode_catalog::normal(&env.config);
        let downwards = Binding::Scroll(Direction::Down, ScrollAmount::Step);
        let upwards = Binding::Scroll(Direction::Up, ScrollAmount::Step);
        down(&mut mode, &env, downwards.clone(), "m");
        down(&mut mode, &env, upwards, ",");
        assert!(mode.frame(Duration::from_millis(20)).is_empty());
        assert!(up(&mut mode, &env, downwards, "m").is_empty());
        assert_eq!(
            mode.frame(Duration::from_millis(20)),
            vec![Command::ScrollFrame(mode.scroll_session.frame(0.0, -10.0))]
        );
        down(&mut mode, &env, Binding::Speed(Speed::Fast), "v");
        assert_eq!(
            mode.frame(Duration::from_millis(20)),
            vec![Command::ScrollFrame(mode.scroll_session.frame(0.0, -20.0))]
        );
    }

    #[test]
    fn movement_does_not_cancel_scroll_but_scroll_changes_invalidate_old_frames() {
        let env = Env::new();
        let mut mode = crate::app::mode_catalog::normal(&env.config);
        let scrolling = Binding::Scroll(Direction::Down, ScrollAmount::Step);
        down(&mut mode, &env, scrolling.clone(), "m");
        let pending = mode.frame(Duration::from_millis(16));
        let Command::ScrollFrame(frame) = &pending[0] else {
            panic!("scroll frame")
        };
        down(&mut mode, &env, Binding::Move(Direction::Left), "h");
        up(&mut mode, &env, Binding::Move(Direction::Left), "h");
        assert!(
            frame.is_current(),
            "movement changes must leave scroll state alone"
        );
        down(
            &mut mode,
            &env,
            Binding::Scroll(Direction::Up, ScrollAmount::Step),
            ",",
        );
        assert!(
            !frame.is_current(),
            "changed scroll direction invalidates pending work"
        );
        up(&mut mode, &env, scrolling, "m");
        let pending = mode.frame(Duration::from_millis(16));
        let Command::ScrollFrame(frame) = &pending[0] else {
            panic!("scroll frame")
        };
        down(&mut mode, &env, Binding::Speed(Speed::Slow), "shift");
        assert!(
            !frame.is_current(),
            "speed changes invalidate the old speed"
        );
    }

    #[test]
    fn one_key_can_hold_multiple_scroll_actions() {
        let env = Env::new();
        let mut mode = crate::app::mode_catalog::normal(&env.config);
        let vertical = Binding::Scroll(Direction::Down, ScrollAmount::Step);
        let horizontal = Binding::Scroll(Direction::Right, ScrollAmount::Step);
        down(&mut mode, &env, vertical.clone(), "e");
        mode.frame(Duration::from_millis(20));
        // The second action remains a new press even if another action on the
        // same physical key has already received display frames.
        assert!(
            down(&mut mode, &env, horizontal.clone(), "e")
                .iter()
                .any(|c| matches!(c, Command::Scroll { dx, .. } if *dx == 50.0))
        );
        assert_eq!(
            mode.frame(Duration::from_millis(20)),
            vec![Command::ScrollFrame(mode.scroll_session.frame(10.0, 10.0))]
        );
        assert!(down(&mut mode, &env, vertical.clone(), "e").is_empty());
        assert!(down(&mut mode, &env, horizontal.clone(), "e").is_empty());
        assert!(up(&mut mode, &env, vertical, "e").is_empty());
        assert_eq!(
            mode.frame(Duration::from_millis(20)),
            vec![Command::ScrollFrame(mode.scroll_session.frame(10.0, 0.0))]
        );
        assert_eq!(
            up(&mut mode, &env, horizontal, "e"),
            vec![Command::SetFrameClock(false)]
        );
    }

    #[test]
    fn diagonal_movement_and_diagonal_scroll_keep_each_action_until_its_release() {
        let env = Env::new();
        for (shared_key, release_before_frame) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            let mut mode = crate::app::mode_catalog::normal(&env.config);
            let horizontal = Binding::Move(Direction::Left);
            let vertical = Binding::Move(Direction::Up);
            let vertical_key = if shared_key { "a" } else { "b" };
            let scroll_key = if shared_key { "a" } else { "c" };
            down(&mut mode, &env, horizontal.clone(), "a");
            if !release_before_frame {
                mode.frame(Duration::from_millis(20));
            }
            assert!(
                down(&mut mode, &env, vertical.clone(), vertical_key)
                    .iter()
                    .any(|c| matches!(c, Command::MovePointer { .. }))
            );
            let scroll_x = Binding::Scroll(Direction::Right, ScrollAmount::Step);
            let scroll_y = Binding::Scroll(Direction::Down, ScrollAmount::Step);
            down(&mut mode, &env, scroll_x.clone(), scroll_key);
            assert!(
                down(&mut mode, &env, scroll_y.clone(), scroll_key)
                    .iter()
                    .any(|c| matches!(c, Command::Scroll { dy, .. } if *dy > 0.0))
            );
            // Cover a release while the native clock is still preparing.
            let elapsed = if release_before_frame {
                assert!(up(&mut mode, &env, horizontal.clone(), "a").is_empty());
                200
            } else {
                20
            };
            let frame = mode.frame(Duration::from_millis(elapsed));
            assert!(
                frame
                    .iter()
                    .any(|c| matches!(c, Command::MovePointer { dx, dy }
                        if *dx <= 0.0 && (*dx == 0.0) == release_before_frame && *dy < 0.0))
            );
            let pending = frame
                .iter()
                .find_map(|c| match c {
                    Command::ScrollFrame(frame) => Some(frame),
                    _ => None,
                })
                .unwrap();
            let distance = elapsed as f64 * 0.5;
            assert_eq!((pending.dx, pending.dy), (distance, distance));
            if !release_before_frame {
                assert!(up(&mut mode, &env, horizontal, "a").is_empty());
            }
            assert!(
                pending.is_current(),
                "releasing movement cannot cancel scrolling"
            );
            let frame = mode.frame(Duration::from_millis(20));
            assert!(
                frame.iter().any(
                    |c| matches!(c, Command::MovePointer { dx, dy } if *dx == 0.0 && *dy < 0.0)
                )
            );
            assert!(frame.iter().any(
                |c| matches!(c, Command::ScrollFrame(frame) if frame.dx == 10.0 && frame.dy == 10.0)
            ));
            assert!(up(&mut mode, &env, scroll_x, scroll_key).is_empty());
            assert!(!pending.is_current());
            let frame = mode.frame(Duration::from_millis(20));
            assert!(
                frame.iter().any(
                    |c| matches!(c, Command::MovePointer { dx, dy } if *dx == 0.0 && *dy < 0.0)
                )
            );
            assert!(frame.iter().any(
                |c| matches!(c, Command::ScrollFrame(frame) if frame.dx == 0.0 && frame.dy == 10.0)
            ));
            let pending = frame
                .iter()
                .find_map(|command| match command {
                    Command::ScrollFrame(frame) => Some(frame),
                    _ => None,
                })
                .unwrap();
            assert!(up(&mut mode, &env, vertical, vertical_key).is_empty());
            assert!(pending.is_current());
            assert_eq!(
                mode.frame(Duration::from_millis(20)),
                vec![Command::ScrollFrame(mode.scroll_session.frame(0.0, 10.0))]
            );
            assert_eq!(
                up(&mut mode, &env, scroll_y, scroll_key),
                vec![Command::SetFrameClock(false)]
            );
        }
    }

    #[test]
    fn scroll_speed_is_compiled_and_independent_of_tap_distance() {
        for tap in [20, 50, 200] {
            let mut config = Config::default();
            config.scroll.scroll_step = tap;
            config.scroll.speed = 52.5;
            let env = Env::with(config);
            let settings = crate::app::mode_catalog::normal_settings(&env.config);
            assert_eq!(settings.scroll.speed, 52.5);
            let mut mode = NormalMode::new(settings);
            assert!(
                down(
                    &mut mode,
                    &env,
                    Binding::Scroll(Direction::Down, ScrollAmount::Step),
                    "e"
                )
                .contains(&Command::Scroll {
                    dx: 0.0,
                    dy: tap as f64
                })
            );
            assert_eq!(
                mode.frame(Duration::from_secs(2)),
                vec![Command::ScrollFrame(mode.scroll_session.frame(0.0, 105.0))]
            );
        }
    }

    #[test]
    fn page_taps_leave_continuous_scroll_frames_valid_until_the_held_scroll_changes() {
        let env = Env::new();
        let mut mode = crate::app::mode_catalog::normal(&env.config);
        let held = Binding::Scroll(Direction::Down, ScrollAmount::Step);
        down(&mut mode, &env, held.clone(), "m");
        let pending = mode.frame(Duration::from_millis(16));
        let Command::ScrollFrame(frame) = &pending[0] else {
            panic!("continuous scroll frame");
        };
        for amount in [ScrollAmount::Half, ScrollAmount::Full] {
            let page = Binding::Scroll(Direction::Down, amount);
            assert_eq!(
                down(&mut mode, &env, page.clone(), "e"),
                vec![Command::Scroll {
                    dx: 0.0,
                    dy: env.config.scroll.pixels(amount)
                }]
            );
            assert!(up(&mut mode, &env, page, "e").is_empty());
            assert!(
                frame.is_current(),
                "page taps must not discard an unrelated held frame"
            );
        }
        up(&mut mode, &env, held, "m");
        assert!(
            !frame.is_current(),
            "releasing the held scroll still cancels its frame"
        );
    }

    #[test]
    fn page_scrolls_are_once_per_press_and_do_not_keep_the_frame_clock_running() {
        let env = Env::new();
        for amount in [ScrollAmount::Half, ScrollAmount::Full] {
            let mut mode = crate::app::mode_catalog::normal(&env.config);
            let action = Binding::Scroll(Direction::Down, amount);
            assert_eq!(
                down(&mut mode, &env, action.clone(), "e"),
                vec![Command::Scroll {
                    dx: 0.0,
                    dy: env.config.scroll.pixels(amount)
                }]
            );
            assert!(!mode.is_animating());
            assert!(down(&mut mode, &env, action.clone(), "e").is_empty());
            down(&mut mode, &env, Binding::Move(Direction::Right), "l");
            let frame = mode.frame(Duration::from_millis(16));
            assert!(
                frame
                    .iter()
                    .any(|c| matches!(c, Command::MovePointer { .. }))
            );
            assert!(!frame.iter().any(|c| matches!(c, Command::ScrollFrame(_))));
            assert_eq!(
                up(&mut mode, &env, Binding::Move(Direction::Right), "l"),
                vec![Command::SetFrameClock(false)]
            );
            assert!(up(&mut mode, &env, action.clone(), "e").is_empty());
            assert_eq!(down(&mut mode, &env, action, "e").len(), 1);
        }
    }

    #[test]
    fn zero_scroll_speed_is_tap_only_without_display_frames_or_os_repeat() {
        let mut config = Config::default();
        config.scroll.speed = 0.0;
        let env = Env::with(config);
        let mut mode = crate::app::mode_catalog::normal(&env.config);
        let binding = Binding::Scroll(Direction::Down, ScrollAmount::Step);
        assert_eq!(
            down(&mut mode, &env, binding.clone(), "e"),
            vec![Command::Scroll { dx: 0.0, dy: 50.0 }]
        );
        assert!(!mode.is_animating());
        assert!(down(&mut mode, &env, binding, "e").is_empty());
        assert_eq!(
            mode.frame(Duration::from_millis(200)),
            vec![Command::SetFrameClock(false)]
        );
    }

    #[test]
    fn speed_modifiers_scale_vertical_and_horizontal_scrolling() {
        let env = Env::new();
        for (speed, multiplier) in [
            (Speed::Precision, env.config.pointer.precision_multiplier),
            (Speed::Slow, env.config.pointer.slow_multiplier),
            (Speed::Fast, env.config.pointer.fast_multiplier),
        ] {
            for (direction, axis) in [
                (Direction::Up, (0.0, -1.0)),
                (Direction::Down, (0.0, 1.0)),
                (Direction::Left, (-1.0, 0.0)),
                (Direction::Right, (1.0, 0.0)),
            ] {
                let mut mode = crate::app::mode_catalog::normal(&env.config);
                down(&mut mode, &env, Binding::Speed(speed), "shift");
                let out = down(
                    &mut mode,
                    &env,
                    Binding::Scroll(direction, ScrollAmount::Step),
                    "e",
                );
                let expected = env.config.scroll.scroll_step as f64 * multiplier;
                assert!(
                    out.iter().any(|command| matches!(
                        command,
                        Command::Scroll { dx, dy }
                            if *dx == axis.0 * expected && *dy == axis.1 * expected
                    )),
                    "{speed:?} {direction:?}: {out:?}"
                );
            }
        }
    }

    #[test]
    fn all_speed_bindings_update_held_scroll_while_moving() {
        let env = Env::new();
        for (speed, multiplier) in [
            (Speed::Precision, env.config.pointer.precision_multiplier),
            (Speed::Slow, env.config.pointer.slow_multiplier),
            (Speed::Fast, env.config.pointer.fast_multiplier),
        ] {
            for toggle in [false, true] {
                let mut mode = crate::app::mode_catalog::normal(&env.config);
                down(&mut mode, &env, Binding::Move(Direction::Right), "l");
                down(
                    &mut mode,
                    &env,
                    Binding::Scroll(Direction::Down, ScrollAmount::Step),
                    "e",
                );
                let binding = if toggle {
                    Binding::SpeedToggle(speed)
                } else {
                    Binding::Speed(speed)
                };
                down(&mut mode, &env, binding.clone(), "shift");
                if toggle {
                    up(&mut mode, &env, binding.clone(), "shift");
                }
                let out = mode.frame(Duration::from_secs(1));
                assert!(
                    out.iter()
                        .any(|c| matches!(c, Command::MovePointer { dx, .. } if *dx > 0.0))
                );
                let expected = (env.config.scroll.speed * multiplier).trunc();
                assert!(
                    out.iter()
                        .any(|c| matches!(c, Command::ScrollFrame(frame) if frame.dy == expected)),
                    "{speed:?}, toggle={toggle}: {out:?}"
                );
                if toggle {
                    down(&mut mode, &env, binding, "shift");
                } else {
                    up(&mut mode, &env, binding, "shift");
                }
                let out = mode.frame(Duration::from_secs(1));
                assert!(out.iter().any(|c| matches!(c, Command::ScrollFrame(frame) if frame.dy == env.config.scroll.speed)));
            }
        }
    }

    /// Total horizontal travel over equal wall-clock intervals, optionally
    /// holding a modifier.
    fn travel_right(env: &Env, speed: Option<Speed>, updates: usize) -> f64 {
        let mut mode = crate::app::mode_catalog::normal(&env.config);
        if let Some(speed) = speed {
            down(&mut mode, env, Binding::Speed(speed), "shift");
        }
        down(&mut mode, env, Binding::Move(Direction::Right), "l");

        let mut total = 0.0;
        for _ in 0..updates {
            let out = mode.handle(
                &ModeEvent::Frame {
                    elapsed: Duration::from_millis(20),
                },
                &env.ctx(),
            );
            if let Some(dx) = horizontal(&out) {
                total += dx;
            }
        }
        total
    }

    #[test]
    fn speed_modifiers_scale_travel_in_both_directions() {
        let env = Env::new();
        let normal = travel_right(&env, None, 8);
        let slow = travel_right(&env, Some(Speed::Slow), 8);
        let fast = travel_right(&env, Some(Speed::Fast), 8);

        // Sub-pixel speeds must accumulate rather than round away to nothing.
        assert!(slow > 0.0);
        assert!(
            slow < normal,
            "slow ({slow}) should trail normal ({normal})"
        );
        assert!(fast > normal, "fast ({fast}) should lead normal ({normal})");
    }

    #[test]
    fn speed_toggle_changes_speed_until_pressed_again() {
        let env = Env::new();
        let mut mode = crate::app::mode_catalog::normal(&env.config);
        let fast = Binding::SpeedToggle(Speed::Fast);
        let first = down(&mut mode, &env, fast.clone(), "v");
        assert!(first.iter().any(|command| matches!(
            command,
            Command::SetSpeedToggle {
                speed: Speed::Fast,
                active: true
            }
        )));
        assert_eq!(mode.toggled_speed, Some(Speed::Fast));
        let second = down(&mut mode, &env, fast, "v");
        assert!(second.iter().any(|command| matches!(
            command,
            Command::SetSpeedToggle {
                speed: Speed::Fast,
                active: false
            }
        )));
        assert_eq!(mode.toggled_speed, None);
    }

    #[test]
    fn default_activation_does_not_emit_speed_toggle_commands() {
        let env = Env::new();
        let mut mode = crate::app::mode_catalog::normal(&env.config);
        let out = mode.handle(&ModeEvent::Activated { previous: None }, &env.ctx());
        assert_eq!(out.iter().count(), 1);
        assert!(
            out.iter()
                .all(|command| matches!(command, Command::ShowOverlay(_)))
        );
    }

    #[test]
    fn deactivation_clears_selected_speed_only_once() {
        let env = Env::new();
        let mut mode = crate::app::mode_catalog::normal(&env.config);
        down(&mut mode, &env, Binding::SpeedToggle(Speed::Slow), "shift");
        let out = mode.handle(&ModeEvent::Deactivated, &env.ctx());
        assert!(out.iter().any(|command| matches!(
            command,
            Command::SetSpeedToggle {
                speed: Speed::Slow,
                active: false
            }
        )));
        assert_eq!(mode.multiplier(), 1.0);
        assert!(mode.handle(&ModeEvent::Deactivated, &env.ctx()).is_empty());
    }

    #[test]
    fn deactivation_clears_state_without_canceling_a_timer() {
        let env = Env::new();
        let mut mode = crate::app::mode_catalog::normal(&env.config);
        down(&mut mode, &env, Binding::Move(Direction::Right), "l");
        down(
            &mut mode,
            &env,
            Binding::Scroll(Direction::Down, ScrollAmount::Step),
            "m",
        );
        mode.frame(Duration::from_millis(1));
        let out = mode.handle(&ModeEvent::Deactivated, &env.ctx());
        assert!(out.is_empty());
        assert!(mode.moving.is_empty());
        assert!(mode.scrolling.is_empty());
        assert_eq!(mode.scroll_remainder, (0.0, 0.0));
        assert_eq!(
            mode.frame(Duration::from_millis(20)),
            vec![Command::SetFrameClock(false)]
        );
        assert!(mode.speeds.is_empty());
    }

    #[test]
    fn unrelated_bindings_are_left_to_the_engine() {
        // Clicks and mode switches never reach a mode, so handling them here
        // would be dead code.
        let env = Env::new();
        let mut mode = crate::app::mode_catalog::normal(&env.config);
        for binding in [
            Binding::Click(crate::api::binding::Button::Left),
            Binding::Mode(ModeId::grid()),
            Binding::Escape,
        ] {
            assert!(
                down(&mut mode, &env, binding.clone(), "x").is_empty(),
                "{binding:?} should be the engine's job"
            );
        }
    }

    #[test]
    fn timer_events_never_drive_normal_mode() {
        let env = Env::new();
        let mut mode = crate::app::mode_catalog::normal(&env.config);
        down(&mut mode, &env, Binding::Move(Direction::Right), "l");
        let out = mode.handle(
            &ModeEvent::Timer {
                id: "unrelated.plugin.timer".into(),
                elapsed: Duration::from_secs(1),
            },
            &env.ctx(),
        );
        assert!(
            out.is_empty(),
            "normal movement must only follow key events"
        );
    }
}
