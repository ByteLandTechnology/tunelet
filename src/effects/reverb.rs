//! Echo and room networks that share one circular delay buffer.

use crate::error::check_range;
use crate::filter::{Biquad, Design};
use crate::numeric::fixed::{Fixed, Q14};
use crate::processor::OutputLayout;
use crate::{Error, SampleRate};

/// The step for a 256-frame Q14 gain ramp (`16384 / 256`).
const RAMP_STEP: Q14 = Q14::from_bits(64);

/// Returns the frames that remain for a 256-frame Q14 ramp to reach zero.
#[inline]
fn ramp_frames(fade: Q14) -> usize {
    (fade.to_bits().max(0) as usize).div_ceil(64)
}

/// The echo or reverberation network. The default is [`Self::Echo`].
///
/// All modes share one delay buffer. If the mode changes while the reverb is
/// active, the stage ramps the wet gain to zero over 256 frames. Then it
/// clears the delay buffer and the damping filters, and ramps the new mode
/// over 256 frames. All modes keep the stereo dry input. Schroeder adds the
/// same wet signal to the two channels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(
    all(feature = "wasm", target_arch = "wasm32"),
    derive(serde::Serialize, serde::Deserialize, tsify::Tsify),
    serde(rename_all = "camelCase")
)]
pub enum ReverbMode {
    /// A single feedback echo.
    #[default]
    Echo,
    /// Four parallel comb filters that feed two allpass filters (mono).
    Schroeder,
    /// A stereo small room.
    SmallRoom,
    /// A short binaural room.
    Binaural,
    /// A medium hall.
    MediumHall,
    /// A large hall.
    LargeHall,
}
/// The reverb after Alien, with controls for the network, the wet mix and the
/// decay.
///
/// The reverb is disabled by default. If you disable an active reverb, the
/// stage ramps the network input to zero over 256 frames. Then the decay tail
/// finishes before the stage clears the delay buffer and the damping filters.
/// If the stage is enabled and the mix is zero, the network still operates.
///
/// A reset clears the delay buffer, the write cursor and the memories of the
/// damping filters. The mix, diffusion and decay controls are quantized to Q14. The
/// function of each control changes with the network.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
#[cfg_attr(
    all(feature = "wasm", target_arch = "wasm32"),
    derive(serde::Serialize, serde::Deserialize, tsify::Tsify),
    serde(rename_all = "camelCase")
)]
pub struct ReverbConfig {
    /// Enables the selected network. The default is `false`. If you set this
    /// field to `false`, the network input ramps to zero over 256 frames and
    /// any active tail decays before a clear.
    pub enabled: bool,
    /// The topology of the delay network. The default is
    /// [`ReverbMode::Echo`].
    pub mode: ReverbMode,
    /// The wet fraction, 0..=1.
    ///
    /// The default is 0.5. The dry weight is `1 - mix`. All modes keep the
    /// stereo dry input. If the network is enabled, a zero mix still advances
    /// it.
    pub mix: f32,
    /// The diffusion control without a unit, 0..=1.
    ///
    /// The default is 0.5. MediumHall and LargeHall scale their allpass
    /// coefficients with it. Binaural uses it as the gain of its early taps.
    /// In Echo, it sets the distance of the feedback tap. Schroeder and
    /// SmallRoom do not use it.
    pub diffusion: f32,
    /// The feedback control without a unit, 0..=1.
    ///
    /// The default is 0.6. The prepared coefficient is approximately
    /// `decay / 1.05`. It is less than unity also at the maximum. This value
    /// is not a decay time in seconds. Some paths also use fixed feedback
    /// coefficients. Binaural does not use this control.
    pub decay: f32,
    /// The low-pass cutoff in hertz for networks with damped paths, 80..=20000.
    ///
    /// The default is 4000 Hz. The preparation also limits it to 0.49 ×
    /// sample rate. A change of the cutoff keeps the sample histories of the
    /// filters.
    pub brightness_hz: f32,
}
impl Default for ReverbConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: ReverbMode::Echo,
            mix: 0.5,
            diffusion: 0.5,
            decay: 0.6,
            brightness_hz: 4000.0,
        }
    }
}
impl ReverbConfig {
    /// Validates all fields, also when the stage is disabled or the selected
    /// mode does not use a field.
    ///
    /// The floating-point controls must be finite and in their documented
    /// inclusive ranges. Validation does not clamp values. It does not change
    /// the processor state.
    ///
    /// # Errors
    ///
    /// Returns the first [`Error::InvalidConfig`] with its dotted field path
    /// and the problem.
    pub fn validate(self) -> Result<(), Error> {
        validate_mix(self.mix)?;
        validate_diffusion(self.diffusion)?;
        validate_decay(self.decay)?;
        validate_brightness_hz(self.brightness_hz)
    }
}

/// Checks the range of the wet mix of the reverb.
pub(crate) fn validate_mix(mix: f32) -> Result<(), Error> {
    check_range("reverb.mix", mix, 0.0, 1.0)
}

/// Checks the range of the diffusion control of the reverb.
pub(crate) fn validate_diffusion(diffusion: f32) -> Result<(), Error> {
    check_range("reverb.diffusion", diffusion, 0.0, 1.0)
}

/// Checks the range of the decay control of the reverb.
pub(crate) fn validate_decay(decay: f32) -> Result<(), Error> {
    check_range("reverb.decay", decay, 0.0, 1.0)
}

/// Checks the range of the low-pass cutoff of the reverb.
pub(crate) fn validate_brightness_hz(brightness_hz: f32) -> Result<(), Error> {
    check_range("reverb.brightness_hz", brightness_hz, 80.0, 20000.0)
}

/// Optional changes to [`ReverbConfig`].
///
/// Each `None` field keeps its active value on the processor.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[non_exhaustive]
#[cfg_attr(
    all(feature = "wasm", target_arch = "wasm32"),
    derive(serde::Serialize, serde::Deserialize, tsify::Tsify),
    serde(default, rename_all = "camelCase")
)]
pub struct ReverbConfigPatch {
    /// Enables the selected network (`true` or `false`).
    #[cfg_attr(
        all(feature = "wasm", target_arch = "wasm32"),
        serde(skip_serializing_if = "Option::is_none"),
        tsify(optional, type = "boolean | undefined")
    )]
    pub enabled: Option<bool>,
    /// The topology of the delay network (`ReverbMode`).
    #[cfg_attr(
        all(feature = "wasm", target_arch = "wasm32"),
        serde(skip_serializing_if = "Option::is_none"),
        tsify(optional, type = "ReverbMode | undefined")
    )]
    pub mode: Option<ReverbMode>,
    /// The wet fraction, 0..=1.
    #[cfg_attr(
        all(feature = "wasm", target_arch = "wasm32"),
        serde(skip_serializing_if = "Option::is_none"),
        tsify(optional, type = "number | undefined")
    )]
    pub mix: Option<f32>,
    /// The diffusion control without a unit, 0..=1.
    #[cfg_attr(
        all(feature = "wasm", target_arch = "wasm32"),
        serde(skip_serializing_if = "Option::is_none"),
        tsify(optional, type = "number | undefined")
    )]
    pub diffusion: Option<f32>,
    /// The feedback control without a unit, 0..=1.
    #[cfg_attr(
        all(feature = "wasm", target_arch = "wasm32"),
        serde(skip_serializing_if = "Option::is_none"),
        tsify(optional, type = "number | undefined")
    )]
    pub decay: Option<f32>,
    /// The low-pass cutoff in hertz for networks with damped paths, 80..=20000.
    #[cfg_attr(
        all(feature = "wasm", target_arch = "wasm32"),
        serde(skip_serializing_if = "Option::is_none"),
        tsify(optional, type = "number | undefined")
    )]
    pub brightness_hz: Option<f32>,
}

impl ReverbConfigPatch {
    /// Checks all supplied fields and does not change the processor state.
    pub(crate) fn validate(self) -> Result<(), Error> {
        if let Some(mix) = self.mix {
            validate_mix(mix)?;
        }
        if let Some(diffusion) = self.diffusion {
            validate_diffusion(diffusion)?;
        }
        if let Some(decay) = self.decay {
            validate_decay(decay)?;
        }
        if let Some(brightness_hz) = self.brightness_hz {
            validate_brightness_hz(brightness_hz)?;
        }
        Ok(())
    }

    /// Validates all supplied fields and writes them into `config`.
    pub(crate) fn apply_to(self, config: &mut ReverbConfig) -> Result<(), Error> {
        self.validate()?;
        if let Some(enabled) = self.enabled {
            config.enabled = enabled;
        }
        if let Some(mode) = self.mode {
            config.mode = mode;
        }
        if let Some(mix) = self.mix {
            config.mix = mix;
        }
        if let Some(diffusion) = self.diffusion {
            config.diffusion = diffusion;
        }
        if let Some(decay) = self.decay {
            config.decay = decay;
        }
        if let Some(brightness_hz) = self.brightness_hz {
            config.brightness_hz = brightness_hz;
        }
        Ok(())
    }
}

/// The shared Q14 delay network with two low-pass damping filters that keep
/// state.
#[derive(Debug)]
pub(crate) struct Reverb {
    /// The prepared sample rate for the cutoff and tap calculations.
    rate: SampleRate,
    /// The validated controls that the host requested.
    config: ReverbConfig,
    /// The controls that currently drive the delay topology.
    active_config: ReverbConfig,
    /// The shared circular storage for all network topologies.
    delay: DelayLine,
    /// The first damping filter. A reset, a mode switch or a completed bypass
    /// tail clears its memories.
    lpf1: Biquad,
    /// The second damping filter. It clears its memories in the same way as
    /// the first filter.
    lpf2: Biquad,
    /// 67 prepared frame offsets into the shared ring.
    taps: [usize; 67],
    /// The Q14 wet contribution of `active_config`.
    mix: Q14,
    /// The Q14 wet contribution of `config`, for dry transitions across modes.
    target_mix: Q14,
    /// The Q14 control for the diffusion or the echo distance.
    diffuse: Q14,
    /// The Q14 feedback coefficient, scaled by 100/105.
    decay: Q14,
    /// The Q14 allpass coefficients of MediumHall and LargeHall, scaled by
    /// `diffuse`.
    hall_diffuse: [Q14; 6],
    /// The Q14 ramp for the network input and the dry blend, in 0..=1.
    enable_fade: Q14,
    /// The Q14 wet gain scale for mode switches, in 0..=1.
    mode_fade: Q14,
    /// If `true`, `mode_fade` moves to zero before the network clears.
    fading_out_mode: bool,
    /// The frames of silent-input decay that are left in bypass.
    bypass_remaining: usize,
    /// Consecutive bypass frames within the two-unit fixed-point limit-cycle
    /// floor.
    bypass_quiet_frames: usize,
    /// The Binaural delay of approximately 0.8 ms between the tap that gets
    /// the early sum and the filtered tap. Both channels use it.
    binaural_offset: usize,
    /// The largest absolute Q14 wet contribution in the telemetry window. No
    /// audio calculation reads it.
    wet_peak: i32,
    /// If `true`, the stage changed state since construction or the last reset.
    dirty: bool,
}

/// The divisor for a division by two that truncates toward zero, also for
/// negative values.
const TWO: Fixed<0> = Fixed::from_bits(2);

/// Quantizes a fixed network coefficient to Q14.
#[inline]
fn q14(coefficient: f64) -> Q14 {
    Q14::from_f64(coefficient)
}

/// Quantizes a public mix control to Q14 after single-precision multiplication.
#[inline]
fn quantize_mix(mix: f32) -> Q14 {
    Q14::from_f64((mix * 100.0) as f64 / 100.0)
}

/// Multiplies two Q14 values in `i64` and clamps the shifted result to `i32`.
#[inline]
fn mul(left: Q14, right: Q14) -> Q14 {
    left.mul(right)
}

/// Averages a stereo frame into a mono Q14 sample with integer division
/// toward zero.
#[inline(always)]
fn mono(left: Q14, right: Q14) -> Q14 {
    Q14::from_bits(((i64::from(left.to_bits()) + i64::from(right.to_bits())) / 2) as i32)
}

impl Reverb {
    /// Allocates the shared delay layout and prepares the filters from
    /// validated controls.
    pub(crate) fn new(rate: SampleRate, config: ReverbConfig) -> Self {
        let layout = reverb_layout(rate.hz());
        let enable_fade = if config.enabled { Q14::ONE } else { Q14::ZERO };
        let mut result = Self {
            rate,
            config,
            active_config: config,
            delay: DelayLine::new(),
            lpf1: Biquad::new(),
            lpf2: Biquad::new(),
            taps: layout.taps,
            mix: Q14::default(),
            target_mix: quantize_mix(config.mix),
            diffuse: Q14::default(),
            decay: Q14::default(),
            hall_diffuse: [Q14::default(); 6],
            enable_fade,
            mode_fade: Q14::ONE,
            fading_out_mode: false,
            bypass_remaining: 0,
            bypass_quiet_frames: 0,
            binaural_offset: layout.binaural_offset,
            wet_peak: 0,
            dirty: false,
        };
        result.configure_all();
        result
    }
    /// Quantizes the wet contribution of `active_config` unconditionally.
    fn configure_mix(&mut self) {
        self.mix = quantize_mix(self.active_config.mix);
    }
    /// Quantizes the diffusion control and the hall allpass coefficients
    /// unconditionally.
    fn configure_diffusion(&mut self) {
        self.diffuse = Q14::from_f64((self.active_config.diffusion * 100.0) as f64 / 100.0);
        self.hall_diffuse = [0.4, 0.5, 0.6, 0.8, 0.9, 0.95].map(|g| mul(self.diffuse, q14(g)));
    }
    /// Quantizes the feedback control unconditionally.
    fn configure_decay(&mut self) {
        self.decay = Q14::from_f64((self.active_config.decay * 100.0) as f64 / 105.0);
    }
    /// Updates the two low-pass filters unconditionally.
    fn configure_brightness_hz(&mut self) {
        let brightness = self
            .active_config
            .brightness_hz
            .min((self.rate.hz() as f64 * 0.49) as f32);
        let design = Design::low_pass_one_pole(self.rate.hz(), brightness);
        self.lpf1.set_design(design);
        self.lpf2.set_design(design);
    }
    /// Initializes all coefficients and filter designs unconditionally.
    fn configure_all(&mut self) {
        self.configure_mix();
        self.configure_diffusion();
        self.configure_decay();
        self.configure_brightness_hz();
    }
    /// Updates `active_config` and quantizes only the controls that changed.
    ///
    /// The f32 multiplication by 100 occurs before the f64 division and the
    /// quantization. If you combine these expressions, the quantized
    /// coefficients can change.
    fn apply_active_config(&mut self, config: ReverbConfig) {
        let old = self.active_config;
        self.active_config = config;
        if old.mix != config.mix {
            self.configure_mix();
        }
        if old.diffusion != config.diffusion {
            self.configure_diffusion();
        }
        if old.decay != config.decay {
            self.configure_decay();
        }
        if old.brightness_hz != config.brightness_hz {
            self.configure_brightness_hz();
        }
    }
    /// Returns `true` while the reverb network or a transition fade is active.
    fn is_running(&self) -> bool {
        self.config.enabled
            || self.bypass_remaining > 0
            || self.fading_out_mode
            || self.enable_fade > Q14::ZERO
    }
    /// Returns `true` if scalar updates apply immediately to `active_config`.
    fn can_update_active(&self) -> bool {
        !self.fading_out_mode && (self.config.enabled || !self.is_running())
    }
    /// Clears the delay buffer and both damping filters after a transition.
    fn clear_all(&mut self) {
        self.delay.reset();
        self.dirty = false;
        self.lpf1.reset();
        self.lpf2.reset();
        self.bypass_quiet_frames = 0;
    }
    /// Applies validated controls and starts mode fades or bypass tails when
    /// necessary.
    pub(crate) fn set_config(&mut self, config: ReverbConfig) {
        let was_running = self.is_running();
        let prev_enabled = self.config.enabled;
        let old_mix = self.config.mix;
        self.config = config;
        if old_mix != config.mix {
            self.target_mix = quantize_mix(config.mix);
        }
        if !was_running {
            self.apply_active_config(config);
            self.fading_out_mode = false;
            self.mode_fade = Q14::ONE;
            return;
        }
        if config.mode != self.active_config.mode {
            if prev_enabled && !config.enabled {
                let mut active = self.active_config;
                active.enabled = true;
                let tail = tail_frames(self.rate, active);
                self.bypass_quiet_frames = 0;
                if tail == 0 {
                    self.bypass_remaining = 0;
                    self.enable_fade = Q14::ZERO;
                    self.mode_fade = Q14::ONE;
                    self.fading_out_mode = false;
                    self.clear_all();
                    self.apply_active_config(config);
                    return;
                }
                self.bypass_remaining = tail.saturating_add(ramp_frames(self.enable_fade));
            }
            self.fading_out_mode = true;
            return;
        }
        self.fading_out_mode = false;
        if config.enabled {
            self.apply_active_config(config);
            self.bypass_remaining = 0;
            self.bypass_quiet_frames = 0;
        } else if prev_enabled {
            let mut active = self.active_config;
            active.enabled = true;
            let tail = tail_frames(self.rate, active);
            self.bypass_quiet_frames = 0;
            if tail == 0 {
                self.bypass_remaining = 0;
                self.enable_fade = Q14::ZERO;
                self.mode_fade = Q14::ONE;
                self.clear_all();
                self.apply_active_config(config);
            } else {
                self.bypass_remaining = tail.saturating_add(ramp_frames(self.enable_fade));
            }
        }
    }
    /// Stores the wet contribution. If the value changed, quantizes it again.
    pub(crate) fn set_mix(&mut self, mix: f32) {
        let changed = self.config.mix != mix;
        self.config.mix = mix;
        if changed {
            self.target_mix = quantize_mix(mix);
        }
        if self.can_update_active() && self.active_config.mix != mix {
            self.active_config.mix = mix;
            self.configure_mix();
        }
    }
    /// Stores the diffusion control. If the value changed, quantizes it again.
    pub(crate) fn set_diffusion(&mut self, diffusion: f32) {
        self.config.diffusion = diffusion;
        if self.can_update_active() && self.active_config.diffusion != diffusion {
            self.active_config.diffusion = diffusion;
            self.configure_diffusion();
        }
    }
    /// Stores the feedback control. If the value changed, quantizes it again.
    pub(crate) fn set_decay(&mut self, decay: f32) {
        self.config.decay = decay;
        if self.can_update_active() && self.active_config.decay != decay {
            self.active_config.decay = decay;
            self.configure_decay();
        }
    }
    /// Stores the low-pass cutoff. If the value changed, updates the filter
    /// designs.
    pub(crate) fn set_brightness_hz(&mut self, brightness_hz: f32) {
        self.config.brightness_hz = brightness_hz;
        if self.can_update_active() && self.active_config.brightness_hz != brightness_hz {
            self.active_config.brightness_hz = brightness_hz;
            self.configure_brightness_hz();
        }
    }
    /// Clears the delay buffer, the write cursor, both damping filters and the
    /// transition state.
    pub(crate) fn reset(&mut self) {
        if self.dirty {
            self.delay.reset();
            self.lpf1.reset();
            self.lpf2.reset();
            self.dirty = false;
        }
        self.apply_active_config(self.config);
        self.enable_fade = if self.config.enabled {
            Q14::ONE
        } else {
            Q14::ZERO
        };
        self.mode_fade = Q14::ONE;
        self.fading_out_mode = false;
        self.bypass_remaining = 0;
        self.bypass_quiet_frames = 0;
    }
    /// Returns the finite tail budget, with active bypass tails included.
    pub(crate) fn tail_frames(&self) -> usize {
        if self.config.enabled {
            let base = tail_frames(self.rate, self.config);
            if self.fading_out_mode {
                base.saturating_add(ramp_frames(self.mode_fade))
            } else {
                base
            }
        } else if self.fading_out_mode {
            ramp_frames(self.mode_fade).max(ramp_frames(self.enable_fade))
        } else {
            self.bypass_remaining.max(ramp_frames(self.enable_fade))
        }
    }
    /// Returns the largest absolute Q14 wet contribution since the last
    /// clear, as f32.
    pub(crate) fn wet_peak(&self) -> f32 {
        (self.wet_peak as f64 / 16384.0) as f32
    }
    /// Starts a new window for the wet peak. The audio state does not change.
    pub(crate) fn clear_wet_peak(&mut self) {
        self.wet_peak = 0;
    }
    /// Evaluates the active delay topology one time, advances the delay ring
    /// and returns the scaled wet stereo pair.
    fn step_network(&mut self, left: Q14, right: Q14, wet_gain: Q14) -> [Q14; 2] {
        let d = &mut self.delay;
        let wet_terms = match self.active_config.mode {
            ReverbMode::Echo => {
                let t = &self.taps;
                d.put(mono(left, right), t[0]);
                let echo: Fixed<0> = Fixed::<0>::from_bits(t[39] as i32).mul(self.diffuse);
                d.comb(t[0], echo.to_bits() as usize, self.decay);
                [
                    mul(wet_gain, d.get(t[25]) - d.get(t[32])),
                    mul(wet_gain, d.get(t[26]) - d.get(t[31])),
                ]
            }
            ReverbMode::Schroeder => {
                let t = &self.taps;
                let input = mono(left, right).div::<0, 14>(TWO);
                for i in [0, 13, 23, 29] {
                    d.put(input, t[i]);
                }
                for (a, b, g) in [(0, 12, 0.9), (13, 22, 0.89), (23, 28, 0.87), (29, 34, 0.86)] {
                    d.comb(t[a], t[b], q14(g));
                }
                d.fir(
                    t[40],
                    &[
                        (t[12], q14(0.25)),
                        (t[22], q14(0.25)),
                        (t[28], q14(0.25)),
                        (t[34], q14(0.25)),
                    ],
                );
                d.allpass(t[40], t[43], self.decay);
                d.allpass(t[44], t[45], self.decay);
                let wet = mul(wet_gain, d.get(t[45]));
                [wet, wet]
            }
            ReverbMode::SmallRoom => {
                let t = &self.taps;
                d.put(left, t[0]);
                d.put(right, t[40]);
                for (a, b, g) in [(1, 15, 0.3), (2, 7, 0.7), (8, 14, 0.5), (18, 24, 0.5)] {
                    d.allpass(t[a], t[b], q14(g));
                }
                d.comb_lpf(t[40], t[35], self.decay, &mut self.lpf1);
                for (a, b, g) in [(41, 50, 0.3), (42, 46, 0.6), (53, 57, 0.5)] {
                    d.allpass(t[a], t[b], q14(g));
                }
                d.comb_lpf(t[0], t[66], self.decay, &mut self.lpf2);
                let left_wet =
                    d.fir_sum(&[(t[16], q14(0.2)), (t[32], q14(0.2)), (t[51], q14(0.2))]);
                let right_wet =
                    d.fir_sum(&[(t[49], q14(0.2)), (t[65], q14(0.2)), (t[17], q14(0.2))]);
                [mul(wet_gain, left_wet), mul(wet_gain, right_wet)]
            }
            ReverbMode::Binaural => {
                let t = &self.taps;
                let early = self.diffuse >> 1;
                let seed = t[10];
                let tap = t[25];
                let filter = tap + self.binaural_offset;
                d.put(left, t[0]);
                d.put(right, t[40]);
                let a = mul(
                    early,
                    d.get(t[0] + seed) + d.get(t[11] + seed) + d.get(t[21] + seed),
                );
                d.put(a, tap);
                d.lpf(filter, &mut self.lpf1);
                let wet_left = mul(wet_gain, d.get(t[40] + filter) + a);
                let b = mul(
                    early,
                    d.get(t[47] + seed) + d.get(t[48] + seed) + d.get(t[54] + seed),
                );
                d.put(b, t[40] + tap);
                d.lpf(t[40] + filter, &mut self.lpf2);
                let wet_right = mul(wet_gain, d.get(filter) + b);
                [wet_left, wet_right]
            }
            ReverbMode::MediumHall => {
                let t = &self.taps;
                let [g04, g05, g06, g08, g09, _] = self.hall_diffuse;
                d.put(mono(left, right).div::<0, 14>(TWO), t[0]);
                d.lpf(t[2], &mut self.lpf1);
                for (a, b, g) in [(3, 15, g04), (4, 7, g09), (8, 14, g06), (18, 24, g06)] {
                    d.allpass(t[a], t[b], g);
                }
                d.put(d.get(t[35]), t[40]);
                for (a, b, g) in [(41, 50, g05), (42, 46, g08)] {
                    d.allpass(t[a], t[b], g);
                }
                d.comb_lpf(t[0], t[66], self.decay, &mut self.lpf2);
                let left_wet = d.fir_sum(&[
                    (t[16], q14(0.25)),
                    (t[33], q14(0.25)),
                    (t[51], q14(0.25)),
                    (t[55], q14(0.25)),
                ]);
                let right_wet = d.fir_sum(&[
                    (t[17], q14(0.25)),
                    (t[32], q14(0.25)),
                    (t[52], q14(0.25)),
                    (t[56], q14(0.2)),
                ]);
                [mul(wet_gain, left_wet), mul(wet_gain, right_wet)]
            }
            ReverbMode::LargeHall => {
                let t = &self.taps;
                let [_, g05, g06, _, _, g095] = self.hall_diffuse;
                d.put(mono(left, right), t[0]);
                d.lpf(t[2], &mut self.lpf1);
                for (a, b, g) in [(3, 5, g06), (6, 9, g06), (19, 30, g095), (20, 27, g05)] {
                    d.allpass(t[a], t[b], g);
                }
                d.put(d.get(t[38]), t[40]);
                for (a, b, g) in [(41, 63, g095), (42, 58, g05), (59, 62, g05)] {
                    d.allpass(t[a], t[b], g);
                }
                d.comb_lpf(t[1], t[64], self.decay, &mut self.lpf2);
                let left_wet =
                    d.fir_sum(&[(t[10], q14(0.6)), (t[36], q14(0.3)), (t[61], q14(0.3))]);
                let right_wet =
                    d.fir_sum(&[(t[10], q14(0.6)), (t[37], q14(0.3)), (t[60], q14(0.3))]);
                [mul(wet_gain, left_wet), mul(wet_gain, right_wet)]
            }
        };
        d.step();
        wet_terms
    }
    /// Calculates the selected network one time and advances the ring by one
    /// frame.
    ///
    /// When the stage is idle in bypass, no delay or filter history advances.
    /// The internal mono averages use integer division toward zero. `layout`
    /// selects the stereo or mono wet peak measurement. The mono measurement
    /// uses a shift.
    pub(crate) fn process_sample(&mut self, frame: [Q14; 2], layout: OutputLayout) -> [Q14; 2] {
        if !self.config.enabled
            && self.bypass_remaining == 0
            && !self.fading_out_mode
            && self.enable_fade == Q14::ZERO
        {
            return frame;
        }
        self.dirty = true;
        if self.config.enabled && self.enable_fade < Q14::ONE {
            self.enable_fade = (self.enable_fade + RAMP_STEP).min(Q14::ONE);
        } else if !self.config.enabled && self.enable_fade > Q14::ZERO {
            self.enable_fade = (self.enable_fade - RAMP_STEP).max(Q14::ZERO);
        }
        if self.fading_out_mode {
            self.mode_fade = (self.mode_fade - RAMP_STEP).max(Q14::ZERO);
        } else if self.mode_fade < Q14::ONE {
            self.mode_fade = (self.mode_fade + RAMP_STEP).min(Q14::ONE);
        }

        let [left, right] = frame;
        let dry = Q14::ONE - self.mix;
        let steady = self.config.enabled
            && !self.fading_out_mode
            && self.enable_fade == Q14::ONE
            && self.mode_fade == Q14::ONE;
        let (dry_terms, wet_terms) = if steady {
            let wet_terms = self.step_network(left, right, self.mix);
            ([mul(left, dry), mul(right, dry)], wet_terms)
        } else {
            let net_left = mul(left, self.enable_fade);
            let net_right = mul(right, self.enable_fade);
            let enabled_dry = if self.fading_out_mode && self.config.enabled {
                mul(dry, self.mode_fade)
                    + mul(Q14::ONE - self.target_mix, Q14::ONE - self.mode_fade)
            } else {
                dry
            };
            let bypass_weight = Q14::ONE - self.enable_fade;
            let dry_terms = [
                mul(left, bypass_weight) + mul(mul(left, enabled_dry), self.enable_fade),
                mul(right, bypass_weight) + mul(mul(right, enabled_dry), self.enable_fade),
            ];
            let wet_gain = mul(self.mix, self.mode_fade);
            let wet_terms = self.step_network(net_left, net_right, wet_gain);
            (dry_terms, wet_terms)
        };
        let result = [dry_terms[0] + wet_terms[0], dry_terms[1] + wet_terms[1]];
        // Telemetry only. The wet contribution is the output minus the dry
        // term. Mono calls measure the wet signal after the downmix.
        let left_wet = result[0] - dry_terms[0];
        let right_wet = result[1] - dry_terms[1];
        match layout {
            OutputLayout::Stereo => {
                for wet in [left_wet, right_wet] {
                    self.wet_peak = self.wet_peak.max(wet.abs().to_bits());
                }
            }
            OutputLayout::Mono => {
                let wet = Q14::from_bits(
                    ((i64::from(left_wet.to_bits()) + i64::from(right_wet.to_bits())) >> 1) as i32,
                )
                .abs()
                .to_bits();
                self.wet_peak = self.wet_peak.max(wet);
            }
        }
        if self.fading_out_mode && self.mode_fade == Q14::ZERO {
            if self.config.enabled {
                self.clear_all();
                self.fading_out_mode = false;
                self.apply_active_config(self.config);
                self.bypass_remaining = 0;
            } else if self.enable_fade == Q14::ZERO {
                self.clear_all();
                self.fading_out_mode = false;
                self.apply_active_config(self.config);
                self.bypass_remaining = 0;
                self.mode_fade = Q14::ONE;
            }
        } else if !self.config.enabled && self.bypass_remaining > 0 {
            let quiet = self.enable_fade == Q14::ZERO
                && wet_terms[0].abs().to_bits() <= 2
                && wet_terms[1].abs().to_bits() <= 2;
            if quiet {
                self.bypass_quiet_frames += 1;
            } else {
                self.bypass_quiet_frames = 0;
            }
            self.bypass_remaining -= 1;
            if self.bypass_remaining == 0 || self.bypass_quiet_frames >= CAPACITY {
                self.bypass_remaining = 0;
                self.enable_fade = Q14::ZERO;
                self.mode_fade = Q14::ONE;
                self.clear_all();
                self.apply_active_config(self.config);
            }
        } else if !self.config.enabled
            && !self.fading_out_mode
            && self.bypass_remaining == 0
            && self.enable_fade == Q14::ZERO
        {
            self.mode_fade = Q14::ONE;
            self.clear_all();
            self.apply_active_config(self.config);
        }
        result
    }
}

/// The longest reverb tail budget in seconds.
///
/// LargeHall can decay for almost one hour at the maximum controls. This limit
/// keeps the budget finite for the host.
const MAX_TAIL_SECONDS: usize = 240;

/// The amplitude at which the tail budget ends, which is -60 dBFS.
const TAIL_THRESHOLD: f64 = 1e-3;

/// Returns the largest gain of one allpass section for a signal that decays
/// by `exp(-decay)` in each frame.
///
/// `frames` is the delay of the section without the delays of the sections
/// inside it. `inner` is the product of the gains of those sections. If the
/// section itself decays more slowly than the signal, the gain is infinite.
fn allpass_gain(frames: usize, coefficient: f64, inner: f64, decay: f64) -> f64 {
    let path = (frames as f64 * decay).exp() * inner;
    if coefficient * path < 1.0 {
        (path - coefficient) / (1.0 - coefficient * path)
    } else {
        f64::INFINITY
    }
}

/// Returns the frames that a feedback loop needs to decay to
/// [`TAIL_THRESHOLD`].
///
/// `frames` is the loop delay without the delays of its allpass sections, and
/// `feedback` is the gain of one turn. `sections` returns the product of the
/// allpass gains for a decay in each frame. The function finds the slowest
/// decay that the loop can have. The start amplitude includes the resonance
/// gain of the loop and a factor of two for the allpass sections.
fn loop_frames(frames: usize, feedback: f64, sections: impl Fn(f64) -> f64) -> usize {
    let mut slow = 0.0;
    let mut fast = 1.0;
    for _ in 0..48 {
        let decay = (slow + fast) / 2.0;
        // An infinite section gain gives a product that is not less than one.
        if feedback * (frames as f64 * decay).exp() * sections(decay) < 1.0 {
            slow = decay;
        } else {
            fast = decay;
        }
    }
    let start = 2.0 / (1.0 - feedback);
    ((start / TAIL_THRESHOLD).ln() / slow).ceil() as usize
}

/// Estimates a finite tail budget from the tap layout and a -60 dBFS decay
/// threshold.
///
/// For each [`ReverbMode`], the function finds the slowest decay of the
/// feedback loop with its nested allpass sections. The budget is not more
/// than [`MAX_TAIL_SECONDS`]. Fixed-point limit cycles can continue after
/// this budget. If the stage is disabled or the mix is zero, the function
/// returns zero.
pub(crate) fn tail_frames(rate: SampleRate, config: ReverbConfig) -> usize {
    if !config.enabled || config.mix == 0.0 {
        return 0;
    }
    let layout = reverb_layout(rate.hz());
    let t = layout.taps;
    let diffuse_q14 = Q14::from_f64((config.diffusion * 100.0) as f64 / 100.0);
    let decay_q14 = Q14::from_f64((config.decay * 100.0) as f64 / 105.0);
    let diffuse = diffuse_q14.to_bits() as f64 / 16384.0;
    let feedback = decay_q14.to_bits() as f64 / 16384.0;
    let span = |first: usize, second: usize| t[second] - t[first];
    // The delay that one damping filter adds at low frequencies.
    let damping =
        (rate.hz() as f64 / (std::f64::consts::TAU * config.brightness_hz as f64)).ceil() as usize;
    let filter_margin = (rate.hz() as f64 * 0.05).ceil() as usize;
    let tail = match config.mode {
        ReverbMode::Binaural => span(40, 54) + t[10] + layout.binaural_offset,
        ReverbMode::Echo => {
            let echo: Fixed<0> = Fixed::<0>::from_bits(t[39] as i32).mul(diffuse_q14);
            let echo = echo.to_bits() as usize;
            let turns = if echo == 0 || feedback == 0.0 {
                0
            } else {
                loop_frames(echo, feedback, |_| 1.0)
            };
            turns + t[32]
        }
        ReverbMode::Schroeder => {
            let combs = [(0, 12, 0.9), (13, 22, 0.89), (23, 28, 0.87), (29, 34, 0.86)]
                .map(|(first, second, gain)| loop_frames(span(first, second), gain, |_| 1.0))
                .into_iter()
                .max()
                .unwrap_or(0);
            let allpasses = [(40, 43), (44, 45)]
                .map(|(first, second)| loop_frames(span(first, second), feedback, |_| 1.0))
                .into_iter()
                .sum::<usize>();
            combs + allpasses
        }
        ReverbMode::SmallRoom => {
            let outer = t[35] + span(40, 66);
            let frames = outer - span(1, 15) - span(18, 24) - span(41, 50) - span(53, 57);
            let turns = loop_frames(frames + 2 * damping, feedback * feedback, |decay| {
                let gain = |first, second, coefficient| {
                    allpass_gain(span(first, second), coefficient, 1.0, decay)
                };
                let left = span(1, 15) - span(2, 7) - span(8, 14);
                let right = span(41, 50) - span(42, 46);
                allpass_gain(left, 0.3, gain(2, 7, 0.7) * gain(8, 14, 0.5), decay)
                    * gain(18, 24, 0.5)
                    * allpass_gain(right, 0.3, gain(42, 46, 0.6), decay)
                    * gain(53, 57, 0.5)
            });
            turns + outer
        }
        ReverbMode::MediumHall => {
            let outer = t[35] + span(40, 66);
            let frames = outer - span(3, 15) - span(18, 24) - span(41, 50);
            let turns = loop_frames(frames + damping, feedback, |decay| {
                let gain = |first, second, coefficient| {
                    allpass_gain(span(first, second), coefficient * diffuse, 1.0, decay)
                };
                let left = span(3, 15) - span(4, 7) - span(8, 14);
                let right = span(41, 50) - span(42, 46);
                allpass_gain(
                    left,
                    0.4 * diffuse,
                    gain(4, 7, 0.9) * gain(8, 14, 0.6),
                    decay,
                ) * gain(18, 24, 0.6)
                    * allpass_gain(right, 0.5 * diffuse, gain(42, 46, 0.8), decay)
            });
            turns + outer
        }
        ReverbMode::LargeHall => {
            let outer = span(1, 38) + span(40, 64);
            let frames = outer - span(3, 5) - span(6, 9) - span(19, 30) - span(41, 63);
            let turns = loop_frames(frames + damping, feedback, |decay| {
                let gain = |first, second, coefficient| {
                    allpass_gain(span(first, second), coefficient * diffuse, 1.0, decay)
                };
                let left = span(19, 30) - span(20, 27);
                let right = span(41, 63) - span(42, 58) - span(59, 62);
                gain(3, 5, 0.6)
                    * gain(6, 9, 0.6)
                    * allpass_gain(left, 0.95 * diffuse, gain(20, 27, 0.5), decay)
                    * allpass_gain(
                        right,
                        0.95 * diffuse,
                        gain(42, 58, 0.5) * gain(59, 62, 0.5),
                        decay,
                    )
            });
            turns + outer
        }
    };
    (tail + filter_margin).min(rate.as_u32() as usize * MAX_TAIL_SECONDS)
}

/// The length in frames of the shared delay ring at both sample rates.
const CAPACITY: usize = 17_000;

/// Circular Q14 storage. Its fixed capacity limits the tap offsets.
#[derive(Debug)]
struct DelayLine {
    /// Fixed-length storage on the heap. The values use the Q14 audio scale.
    buffer: Box<[Q14; CAPACITY]>,
    /// The current frame position, always less than `CAPACITY`. A reset sets
    /// it to zero.
    write: usize,
}
impl DelayLine {
    /// Allocates a silent ring on the heap.
    fn new() -> Self {
        let buffer = vec![Q14::default(); CAPACITY]
            .into_boxed_slice()
            .try_into()
            .unwrap_or_else(|_| unreachable!("prepared reverb delay length"));
        Self { buffer, write: 0 }
    }
    /// Clears the samples and sets the current write position to zero.
    fn reset(&mut self) {
        self.buffer.fill(Q14::default());
        self.write = 0;
    }
    /// Maps a delay to a storage index with a maximum of one wrap.
    ///
    /// Each offset from the caller must not be more than `CAPACITY`. The
    /// prepared network taps obey this limit.
    #[inline(always)]
    fn index(&self, delay: usize) -> usize {
        if self.write >= delay {
            self.write - delay
        } else {
            CAPACITY - (delay - self.write)
        }
    }
    /// Reads a prepared delay offset and does not advance the ring.
    #[inline(always)]
    fn get(&self, delay: usize) -> Q14 {
        self.buffer[self.index(delay)]
    }
    /// Writes a value at a prepared delay offset and returns the value.
    #[inline(always)]
    fn put(&mut self, value: Q14, delay: usize) -> Q14 {
        let index = self.index(delay);
        self.buffer[index] = value;
        value
    }
    /// Advances by one frame and clears the slot at the new current position.
    #[inline(always)]
    fn step(&mut self) {
        self.write += 1;
        if self.write == CAPACITY {
            self.write = 0;
        }
        self.buffer[self.write] = Q14::default();
    }
    /// Calculates one allpass section in place.
    ///
    /// The order of reads and writes is important when taps share storage.
    #[inline(always)]
    fn allpass(&mut self, first: usize, second: usize, coefficient: Q14) -> Q14 {
        let first = self.index(first);
        let second = self.index(second);
        let output = self.buffer[second] - mul(coefficient, self.buffer[first]);
        self.buffer[second] = output;
        let input = mul(coefficient, output) + self.buffer[first];
        self.buffer[first] = input;
        output
    }
    /// Adds delayed feedback into the first tap and returns the updated
    /// value.
    #[inline(always)]
    fn comb(&mut self, first: usize, second: usize, coefficient: Q14) -> Q14 {
        let first = self.index(first);
        let second = self.index(second);
        let value = mul(coefficient, self.buffer[second]) + self.buffer[first];
        self.buffer[first] = value;
        value
    }
    /// Filters a tap through the persistent damping filter, then replaces
    /// the tap.
    #[inline(always)]
    fn lpf(&mut self, delay: usize, filter: &mut Biquad) -> Q14 {
        let index = self.index(delay);
        let value = filter.process_one_pole(self.buffer[index]);
        self.buffer[index] = value;
        value
    }
    /// Damps the feedback tap before it is added to the comb input.
    #[inline(always)]
    fn comb_lpf(
        &mut self,
        first: usize,
        second: usize,
        coefficient: Q14,
        filter: &mut Biquad,
    ) -> Q14 {
        let filtered = self.lpf(second, filter);
        let first = self.index(first);
        let value = mul(coefficient, filtered) + self.buffer[first];
        self.buffer[first] = value;
        value
    }
    /// Adds the weighted taps in the listed order.
    #[inline(always)]
    fn fir_sum(&self, taps: &[(usize, Q14)]) -> Q14 {
        let mut accumulator = Q14::default();
        for &(delay, coefficient) in taps {
            accumulator = accumulator + mul(coefficient, self.get(delay));
        }
        accumulator
    }
    /// Adds the weighted taps in the listed order, then writes the sum to the
    /// target.
    #[inline(always)]
    fn fir(&mut self, target: usize, taps: &[(usize, Q14)]) -> Q14 {
        self.put(self.fir_sum(taps), target)
    }
}

/// The prepared delay offsets for the selected sample rate.
struct ReverbLayout {
    /// Indexed network positions as frame delays from the write cursor.
    taps: [usize; 67],
    /// The additional Binaural delay after the early-sum tap, truncated from
    /// 0.8 ms at the prepared rate. Both channels use it.
    binaural_offset: usize,
}
/// Prepares the taps for 44.1 or 48 kHz from the 44.1 kHz reference
/// distances.
///
/// The distances are truncated after the scaling. Adjacent taps stay one
/// frame apart. The base of the second network stays at frame 9,000, and the
/// total capacity stays at 17,000. These limits are correct only for the two
/// supported sample rates.
fn reverb_layout(rate: f32) -> ReverbLayout {
    let scale = |samples: f64| (rate as f64 / 44100.0 * samples) as usize;
    let mut taps = [0; 67];
    taps[..5].copy_from_slice(&[0, 1, 2, 3, 4]);
    for (index, samples) in [
        (5, 334.0),
        (7, 369.0),
        (9, 846.0),
        (10, 1000.0),
        (11, 1191.0),
        (12, 1327.0),
        (14, 1345.0),
        (15, 1541.0),
        (16, 1600.0),
        (17, 1700.0),
        (18, 1742.0),
        (19, 1768.0),
        (21, 1940.0),
        (22, 2851.0),
        (24, 3066.0),
        (25, 4000.0),
        (26, 4030.0),
        (27, 4501.0),
        (28, 4629.0),
        (30, 5623.0),
        (31, 5970.0),
        (32, 6000.0),
        (33, 6007.0),
        (34, 6543.0),
        (35, 6645.0),
        (36, 7000.0),
        (37, 7035.0),
        (38, 7120.0),
        (39, 8000.0),
    ] {
        taps[index] = scale(samples);
    }
    for (index, prior) in [(6, 5), (8, 7), (13, 12), (20, 19), (23, 22), (29, 28)] {
        taps[index] = taps[prior] + 1;
    }
    let base = 9000;
    taps[40] = base;
    taps[41] = base + 1;
    taps[42] = base + 2;
    for (index, samples) in [
        (43, 223.0),
        (45, 303.0),
        (46, 432.0),
        (47, 617.0),
        (48, 1544.0),
        (49, 1600.0),
        (50, 1710.0),
        (51, 1800.0),
        (52, 1807.0),
        (53, 1911.0),
        (54, 2205.0),
        (55, 2672.0),
        (56, 2699.0),
        (57, 3014.0),
        (58, 3335.0),
        (60, 4415.0),
        (61, 4420.0),
        (62, 4659.0),
        (63, 5293.0),
        (64, 5300.0),
        (65, 6100.0),
        (66, 6460.0),
    ] {
        taps[index] = base + scale(samples);
    }
    taps[44] = taps[43] + 1;
    taps[59] = taps[58] + 1;
    ReverbLayout {
        taps,
        binaural_offset: (rate as f64 * 0.8 * 0.001) as usize,
    }
}
