//! Reverse-loop playback with a captured input history and boundary fades.

use crate::error::{check_count, check_range};
use crate::numeric::clamp_i32;
use crate::numeric::fixed::{Fixed, Q14};
use crate::Error;

/// The number of history frames that the loop reads from.
const HISTORY_FRAMES: usize = 192_000;
/// The maximum number of frames for the boundary fade and the wet ramp.
const FADE_FRAMES: usize = 200;

/// Returns the boundary fade length for a validated loop length.
#[inline]
fn boundary_fade_frames(loop_frames: usize) -> usize {
    if loop_frames == 1 {
        0
    } else {
        FADE_FRAMES.min(loop_frames / 2)
    }
}

/// Reverse playback of recent stereo audio in repeated loops with fades.
///
/// Alien comes after resynthesis. When you enable Alien, it captures one loop
/// of fresh input while it holds the dry signal. Then it ramps the wet mix to
/// full level over 200 frames. When you disable Alien, it ramps the wet mix to
/// zero over 200 frames.
///
/// If the loop length changes during wet playback, Alien ramps the active loop
/// to zero over 200 frames. Then it resets the phase and captures any extra
/// frames that the new loop needs. The boundary fade length is zero at a loop
/// length of one frame, and `min(200, loop_frames / 2)` at longer loop lengths.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
#[cfg_attr(
    all(feature = "wasm", target_arch = "wasm32"),
    derive(serde::Serialize, serde::Deserialize, tsify::Tsify),
    serde(rename_all = "camelCase")
)]
pub struct AlienConfig {
    /// Enables reversed loop playback. The default is `false`.
    ///
    /// Each toggle ramps the wet mix over 200 frames.
    pub enabled: bool,
    /// The loop length in frames, 1..=96000. The default is 95,999.
    /// This value is a frame count at the two rates. Thus, its duration in
    /// seconds changes with the sample rate. The boundary fade is shorter for
    /// short loops and is zero when `loop_frames` is 1.
    pub loop_frames: u32,
    /// The wet fraction, 0..=1.
    ///
    /// The default is 1. The dry weight is `1 - mix` in Q14. While Alien is
    /// enabled, a zero mix still advances the history buffer and the loop
    /// phase. In JavaScript, this field is optional and an absent or
    /// `undefined` value gives 1.
    #[cfg_attr(
        all(feature = "wasm", target_arch = "wasm32"),
        serde(
            default = "crate::wasm::default_mix",
            deserialize_with = "crate::wasm::deserialize_mix"
        ),
        tsify(optional, type = "number | undefined")
    )]
    pub mix: f32,
}
impl Default for AlienConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            loop_frames: 95_999,
            mix: 1.0,
        }
    }
}
impl AlienConfig {
    /// Validates all fields, also when Alien is disabled.
    ///
    /// `loop_frames` must be in its documented inclusive range. `mix` must be
    /// finite and in its documented inclusive range. Validation does not clamp
    /// values. It does not change the processor state.
    ///
    /// # Errors
    ///
    /// Returns the first [`Error::InvalidConfig`] with its dotted field path
    /// and the problem.
    pub fn validate(self) -> Result<(), Error> {
        validate_loop_frames(self.loop_frames)?;
        validate_mix(self.mix)
    }
}

/// Checks the range of the loop length of Alien.
pub(crate) fn validate_loop_frames(loop_frames: u32) -> Result<(), Error> {
    check_count("alien.loop_frames", i64::from(loop_frames), 1, 96_000)
}

/// Checks the range of the wet mix of Alien.
fn validate_mix(mix: f32) -> Result<(), Error> {
    check_range("alien.mix", mix, 0.0, 1.0)
}

/// Optional changes to [`AlienConfig`].
///
/// Each `None` field keeps its active value on the processor.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[non_exhaustive]
#[cfg_attr(
    all(feature = "wasm", target_arch = "wasm32"),
    derive(serde::Serialize, serde::Deserialize, tsify::Tsify),
    serde(default, rename_all = "camelCase")
)]
pub struct AlienConfigPatch {
    /// Selects reversed playback instead of the direct input (`true` or
    /// `false`).
    #[cfg_attr(
        all(feature = "wasm", target_arch = "wasm32"),
        serde(skip_serializing_if = "Option::is_none"),
        tsify(optional, type = "boolean | undefined")
    )]
    pub enabled: Option<bool>,
    /// The loop length in frames, 1..=96000.
    #[cfg_attr(
        all(feature = "wasm", target_arch = "wasm32"),
        serde(skip_serializing_if = "Option::is_none"),
        tsify(optional, type = "number | undefined")
    )]
    pub loop_frames: Option<u32>,
    /// The wet fraction of Alien, 0..=1.
    #[cfg_attr(
        all(feature = "wasm", target_arch = "wasm32"),
        serde(skip_serializing_if = "Option::is_none"),
        tsify(optional, type = "number | undefined")
    )]
    pub mix: Option<f32>,
}

impl AlienConfigPatch {
    /// Checks all supplied fields and does not change the processor state.
    pub(crate) fn validate(self) -> Result<(), Error> {
        if let Some(loop_frames) = self.loop_frames {
            validate_loop_frames(loop_frames)?;
        }
        if let Some(mix) = self.mix {
            validate_mix(mix)?;
        }
        Ok(())
    }

    /// Validates all supplied fields and writes them into `config`.
    pub(crate) fn apply_to(self, config: &mut AlienConfig) -> Result<(), Error> {
        self.validate()?;
        if let Some(enabled) = self.enabled {
            config.enabled = enabled;
        }
        if let Some(loop_frames) = self.loop_frames {
            config.loop_frames = loop_frames;
        }
        if let Some(mix) = self.mix {
            config.mix = mix;
        }
        Ok(())
    }
}

/// A stereo ring recorder with a reverse reader and an independent loop
/// phase.
#[derive(Debug)]
pub(crate) struct Alien {
    /// The validated controls, which include the selection of the wet output.
    config: AlienConfig,
    /// The Q14 wet weight. The dry weight is `1 - mix`.
    mix: Q14,
    /// 192,000 stereo Q14 frames, which are allocated one time at
    /// construction.
    buffer: Vec<[Q14; 2]>,
    /// The current write position. The position of the reverse reader comes
    /// from this cursor.
    read: usize,
    /// The current frame in the loop. It is always less than
    /// `active_loop_len`.
    phase: usize,
    /// The active loop length. It stays constant until `wet_frames` is zero.
    active_loop_len: usize,
    /// The number of frames in `buffer` since construction or the last reset.
    written: usize,
    /// The number of frames that Alien captured since it became active.
    captured: usize,
    /// The current frame in the 200-frame wet mix ramp, in 0..=200.
    wet_frames: usize,
    /// If `true`, the wet mix ramps to zero before the next loop state starts.
    fading_out: bool,
    /// If `true`, `captured` resets to zero when `wet_frames` reaches zero.
    reset_capture: bool,
}
impl Alien {
    /// Allocates a silent stereo ring from validated loop settings.
    pub(crate) fn new(config: AlienConfig) -> Self {
        let (captured, wet_frames) = if config.enabled {
            (HISTORY_FRAMES, FADE_FRAMES)
        } else {
            (0, 0)
        };
        Self {
            config,
            mix: Q14::from_f64((config.mix * 100.0) as f64 / 100.0),
            buffer: vec![[Q14::default(); 2]; HISTORY_FRAMES],
            read: 0,
            phase: 0,
            active_loop_len: config.loop_frames as usize,
            written: 0,
            captured,
            wet_frames,
            fading_out: false,
            reset_capture: false,
        }
    }
    /// Applies a validated configuration and does not clear the buffer.
    ///
    /// While `wet_frames` is above zero, `active_loop_len` stays unchanged
    /// until the wet ramp reaches zero.
    pub(crate) fn set_config(&mut self, config: AlienConfig) {
        let old = self.config;
        self.config = config;
        if old.mix != config.mix {
            self.mix = Q14::from_f64((config.mix * 100.0) as f64 / 100.0);
        }
        if !config.enabled || !old.enabled {
            if self.wet_frames == 0 {
                self.active_loop_len = config.loop_frames as usize;
                self.phase = 0;
                self.captured = 0;
                self.fading_out = false;
                self.reset_capture = false;
            } else {
                self.fading_out = true;
                self.reset_capture = true;
            }
        } else if self.wet_frames == 0 {
            self.active_loop_len = config.loop_frames as usize;
            self.phase = 0;
            self.fading_out = false;
        } else {
            self.fading_out =
                self.reset_capture || config.loop_frames as usize != self.active_loop_len;
        }
    }
    /// Returns the active loop length and the current frame in the loop.
    ///
    /// The frame is always less than the length. The stage state does not
    /// change.
    pub(crate) fn loop_state(&self) -> (usize, usize) {
        (self.active_loop_len, self.phase)
    }
    /// Returns the finite tail budget for the active state or an active ramp.
    pub(crate) fn tail_frames(&self) -> usize {
        if self.config.enabled && self.config.mix == 0.0 {
            0
        } else if self.config.enabled {
            let base = 2 * self.config.loop_frames as usize + FADE_FRAMES;
            if self.fading_out {
                base.saturating_add(self.wet_frames)
            } else {
                base
            }
        } else {
            self.wet_frames
        }
    }
    /// Clears the recorded audio and resets the cursors and ramps, while it
    /// keeps the configured loop.
    pub(crate) fn reset(&mut self) {
        self.buffer[..self.written].fill([Q14::default(); 2]);
        self.written = 0;
        self.read = 0;
        self.phase = 0;
        self.active_loop_len = self.config.loop_frames as usize;
        if self.config.enabled {
            self.captured = HISTORY_FRAMES;
            self.wet_frames = FADE_FRAMES;
        } else {
            self.captured = 0;
            self.wet_frames = 0;
        }
        self.fading_out = false;
        self.reset_capture = false;
    }
    /// Reads the current reverse frame, applies the loop boundary fade and
    /// blends `input` with the configured mix.
    #[inline]
    fn reverse_sample(&self, input: [Q14; 2]) -> [Q14; 2] {
        let read = self.read + HISTORY_FRAMES - self.phase * 2;
        let read = if read >= HISTORY_FRAMES {
            read - HISTORY_FRAMES
        } else {
            read
        };
        let distance = self.phase.min(self.active_loop_len - self.phase);
        let fade_frames = boundary_fade_frames(self.active_loop_len);
        let mut result = self.buffer[read];
        if distance < fade_frames {
            let gain: Q14 = Fixed::<0>::from_bits(distance as i32)
                .div(Fixed::<0>::from_bits(fade_frames as i32));
            result = result.map(|sample| sample.mul::<14, 14>(gain));
        }
        let wet_w = i64::from(self.mix.to_bits());
        let dry_w = i64::from((Q14::ONE - self.mix).to_bits());
        for (channel, sample) in result.iter_mut().enumerate() {
            let dry = i64::from(input[channel].to_bits());
            let wet = i64::from(sample.to_bits());
            *sample = Q14::from_bits(clamp_i32((dry * dry_w + wet * wet_w) >> 14));
        }
        result
    }
    /// Blends the direct input and the reverse sample with the Q14 wet ramp.
    #[inline]
    fn mix_wet(&self, input: [Q14; 2], reverse: [Q14; 2]) -> [Q14; 2] {
        if self.wet_frames == 0 {
            input
        } else if self.wet_frames >= FADE_FRAMES {
            reverse
        } else {
            let wet: Q14 = Fixed::<0>::from_bits(self.wet_frames as i32)
                .div(Fixed::<0>::from_bits(FADE_FRAMES as i32));
            let dry = Q14::ONE - wet;
            [
                input[0].mul::<14, 14>(dry) + reverse[0].mul::<14, 14>(wet),
                input[1].mul::<14, 14>(dry) + reverse[1].mul::<14, 14>(wet),
            ]
        }
    }
    /// Advances the write cursor by one frame in the history ring.
    #[inline]
    fn advance_read(&mut self) {
        self.read += 1;
        if self.read == HISTORY_FRAMES {
            self.read = 0;
        }
    }
    /// Advances the loop phase by one frame and wraps at `active_loop_len`.
    #[inline]
    fn advance_phase(&mut self) {
        self.phase += 1;
        if self.phase == self.active_loop_len {
            self.phase = 0;
        }
    }
    /// Captures input, holds the dry signal until the loop fills, and ramps
    /// the Q14 wet mix over 200 frames on each transition.
    pub(crate) fn process_sample(&mut self, input: [Q14; 2]) -> [Q14; 2] {
        if !self.config.enabled && self.wet_frames == 0 {
            return input;
        }
        self.buffer[self.read] = input;
        if self.written < HISTORY_FRAMES {
            self.written += 1;
        }
        if self.config.enabled && !self.reset_capture {
            self.captured = (self.captured + 1).min(HISTORY_FRAMES);
        }
        if self.fading_out || !self.config.enabled {
            let reverse = self.reverse_sample(input);
            self.wet_frames -= 1;
            let result = self.mix_wet(input, reverse);
            self.advance_read();
            self.advance_phase();
            if self.wet_frames == 0 {
                self.active_loop_len = self.config.loop_frames as usize;
                self.phase = 0;
                self.fading_out = false;
                if self.reset_capture || !self.config.enabled {
                    self.captured = 0;
                    self.reset_capture = false;
                }
            }
            return result;
        }
        if self.captured < self.active_loop_len {
            self.advance_read();
            return input;
        }
        let reverse = self.reverse_sample(input);
        if self.wet_frames < FADE_FRAMES {
            self.wet_frames += 1;
        }
        let result = self.mix_wet(input, reverse);
        self.advance_read();
        self.advance_phase();
        result
    }
}
