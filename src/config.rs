//! Sample rates, block limits and the complete processor configuration.

use crate::effects::alien::{AlienConfig, AlienConfigPatch};
use crate::effects::punch::{PunchConfig, PunchConfigPatch};
use crate::effects::reverb::{ReverbConfig, ReverbConfigPatch, ReverbMode};
use crate::effects::warm::{WarmConfig, WarmConfigPatch};
use crate::error::{check_range, ConfigProblem};
use crate::harmony::{HarmonyScale, HarmonySource, MidiChannelMap};
use crate::resynthesis::{MultiVoiceMode, ResynthesisConfig};
use crate::scale::{CorrectionScale, NoteMask, PitchClass};
use crate::Error;
use crate::ResynthesisConfigPatch;
use std::num::NonZeroUsize;

/// The lowest supported sample rate in hertz.
pub(crate) const MIN_SAMPLE_RATE_HZ: u32 = 8_000;
/// The highest supported sample rate in hertz.
pub(crate) const MAX_SAMPLE_RATE_HZ: u32 = 192_000;

/// The sample rate of the input and the output, 8000..=192000 Hz.
///
/// The default is 44.1 kHz. To convert an integer device rate in
/// 8000..=192000 Hz, use [`SampleRate::try_from`]. The rate of a processor is
/// fixed at construction. To change the rate, you must make a new processor.
///
/// At 44.1 kHz and 48 kHz, the processor runs directly at that rate. At other
/// rates, a fixed-point polyphase resampler converts to and from an internal
/// core rate. Multiples and divisors of 44,100 Hz use the 44.1 kHz core. All
/// other rates use the 48 kHz core.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub enum SampleRate {
    /// 44.1 kHz.
    #[default]
    Hz44100,
    /// 48 kHz.
    Hz48000,
    /// Another integer rate in 8000..=192000 Hz, from [`Self::try_from`].
    #[non_exhaustive]
    Custom {
        /// The rate in hertz, 8000..=192000, except 44,100 and 48,000.
        hz: u32,
    },
}

impl SampleRate {
    /// Returns the rate in hertz, 8000..=192000.
    pub const fn as_u32(self) -> u32 {
        match self {
            Self::Hz44100 => 44_100,
            Self::Hz48000 => 48_000,
            Self::Custom { hz } => hz,
        }
    }

    /// Returns the rate in hertz, as `f32`.
    pub fn hz(self) -> f32 {
        self.as_u32() as f32
    }

    /// Selects the 44.1 kHz or 48 kHz internal core rate for this host rate.
    ///
    /// Multiples and divisors of 44,100 Hz use the 44.1 kHz core. All other
    /// rates use the 48 kHz core.
    pub(crate) const fn core_rate(self) -> Self {
        let hz = self.as_u32();
        if hz == 44_100 || hz == 48_000 {
            self
        } else if hz.is_multiple_of(44_100) || 44_100_u32.is_multiple_of(hz) {
            Self::Hz44100
        } else {
            Self::Hz48000
        }
    }
}

impl TryFrom<u32> for SampleRate {
    type Error = Error;

    /// Converts a device sample rate in hertz, 8000..=192000.
    ///
    /// Returns [`Self::Hz44100`] for 44,100 and [`Self::Hz48000`] for 48,000.
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnsupportedSampleRate`] with `hz` if `hz` is outside
    /// 8000..=192000.
    fn try_from(hz: u32) -> Result<Self, Self::Error> {
        match hz {
            44_100 => Ok(Self::Hz44100),
            48_000 => Ok(Self::Hz48000),
            MIN_SAMPLE_RATE_HZ..=MAX_SAMPLE_RATE_HZ => Ok(Self::Custom { hz }),
            _ => Err(Error::UnsupportedSampleRate { hz }),
        }
    }
}

/// The fixed limits of a processor: the sample rate and the maximum number
/// of frames for each call.
///
/// The default is 44.1 kHz, with a limit of 1,024 frames for each block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PrepareConfig {
    /// The input and output rate.
    ///
    /// The default is [`SampleRate::Hz44100`].
    pub sample_rate: SampleRate,
    /// The maximum number of frames in one process call or drain call.
    ///
    /// The default is 1,024. The limit must not be zero, but a block can be
    /// empty. The limit does not change the delay-line capacities of the
    /// algorithm. It also does not require full blocks.
    pub max_block_frames: NonZeroUsize,
}

impl Default for PrepareConfig {
    fn default() -> Self {
        Self {
            sample_rate: SampleRate::Hz44100,
            max_block_frames: NonZeroUsize::new(1024).expect("1024 is nonzero"),
        }
    }
}

impl PrepareConfig {
    /// Returns new processor limits and does not allocate audio storage.
    ///
    /// `max_block_frames` counts mono input samples or stereo output frames.
    /// It does not count the total samples in the two output channels. It is
    /// a limit for each call, and smaller blocks and empty blocks are also
    /// valid. The value does not have to be a power of two.
    /// [`crate::Processor::new`] allocates the processor.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidConfig`] with the field
    /// `prepare.max_block_frames` if the maximum is zero. The field type is
    /// [`NonZeroUsize`]. Thus, this invariant also holds if you edit the field
    /// after construction.
    pub fn new(sample_rate: SampleRate, max_block_frames: usize) -> Result<Self, Error> {
        let max_block_frames = NonZeroUsize::new(max_block_frames).ok_or_else(|| {
            Error::config(
                "prepare.max_block_frames",
                ConfigProblem::OutOfRange {
                    min: 1.0,
                    max: usize::MAX as f64,
                },
            )
        })?;
        Ok(Self {
            sample_rate,
            max_block_frames,
        })
    }
}

/// The settings for the complete signal chain, in the order of the stages.
///
/// The default enables chromatic pitch correction, one choir voice and unity
/// output gain. Punch, Warm, formants, Alien and reverb are disabled. This
/// configuration does active pitch processing. It is not a bypass with zero
/// latency.
///
/// Change a copy, then apply it with [`crate::Processor::set_config`] or
/// [`crate::ControlEvent::Configure`]. The validation examines all fields
/// before a change has an effect. This includes the fields of disabled stages.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
#[cfg_attr(
    all(feature = "wasm", target_arch = "wasm32"),
    derive(serde::Serialize, serde::Deserialize, tsify::Tsify),
    serde(rename_all = "camelCase"),
    tsify(large_number_types_as_bigints)
)]
pub struct ProcessorConfig {
    /// The input dynamics and saturation stage, which applies first.
    ///
    /// It is disabled by default.
    pub punch: PunchConfig,
    /// The asymmetric saturation stage after Punch.
    ///
    /// It is disabled by default.
    pub warm: WarmConfig,
    /// The stage for pitch tracking, correction, voice resynthesis and
    /// formant control.
    ///
    /// The default is [`ResynthesisConfig::default`].
    pub resynthesis: ResynthesisConfig,
    /// The reverse-loop effect after resynthesis.
    ///
    /// It is disabled by default.
    pub alien: AlienConfig,
    /// The echo or reverberation stage after Alien.
    ///
    /// It is disabled by default.
    pub reverb: ReverbConfig,
    /// The linear gain after all effects, 0..=64.
    ///
    /// The default is 1 (unity). Zero mutes the wet output, while the internal
    /// stages continue to advance. The gain is quantized in steps of 1/256
    /// before the fixed-point multiplication and the `-32767..=32767` wet clamp.
    /// Thus, a positive value below 1/256 also mutes the wet output.
    pub output_gain: f32,
    /// The global wet fraction after the output gain, 0..=1.
    ///
    /// The default is 1. The dry weight is `1 - mix` in Q14. The dry path
    /// reads the raw mono input before Punch, with the core delay of the active
    /// [`crate::LatencyMode`]. All internal stages continue to advance at all
    /// mix values. In JavaScript, this field is optional and an absent or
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
    /// Selects the delayed raw input instead of the mixed output.
    ///
    /// The default is `false`. If `bypass` changes after construction, the
    /// processor crossfades over 200 frames in Q14 while all internal stages
    /// continue to advance. In JavaScript, this field is optional and an
    /// absent or `undefined` value gives `false`.
    #[cfg_attr(
        all(feature = "wasm", target_arch = "wasm32"),
        serde(default, deserialize_with = "crate::wasm::deserialize_false"),
        tsify(optional, type = "boolean | undefined")
    )]
    pub bypass: bool,
}

impl Default for ProcessorConfig {
    /// Returns chromatic correction with zero retune time, one choir voice,
    /// disabled effects, disabled formants, unity gain, full wet mix and
    /// disabled bypass.
    fn default() -> Self {
        Self {
            punch: PunchConfig::default(),
            warm: WarmConfig::default(),
            resynthesis: ResynthesisConfig::default(),
            alien: AlienConfig::default(),
            reverb: ReverbConfig::default(),
            output_gain: 1.0,
            mix: 1.0,
            bypass: false,
        }
    }
}

/// A preset vocal chain for [`ProcessorConfig::from_preset`].
///
/// Each preset returns a complete [`ProcessorConfig`] that passes
/// [`ProcessorConfig::validate`]. You can edit any field before you give the
/// configuration to [`crate::Processor::new`] or
/// [`crate::Processor::set_config`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
#[cfg_attr(
    all(feature = "wasm", target_arch = "wasm32"),
    derive(serde::Serialize, serde::Deserialize, tsify::Tsify),
    serde(rename_all = "camelCase")
)]
pub enum Preset {
    /// Gentle chromatic correction (`retune_ms` = 35), subtle Warm drive and a
    /// `SmallRoom` reverb. This is the default preset.
    #[default]
    NaturalTune,
    /// Instant chromatic correction (`retune_ms` = 0), Punch transient emphasis,
    /// active formants with light aspiration and a `MediumHall` reverb.
    HardPopTune,
    /// Eight stereo choir voices with Warm saturation, a `LargeHall` reverb and
    /// an output gain of 0.35 to prevent overload.
    LushChoir,
    /// Stereo smart-interval harmony in C major (a third and a fifth above the
    /// lead), C major correction and a `MediumHall` reverb.
    DiatonicHarmony,
    /// Punch and Warm dynamics, disabled pitch correction and subtle formant
    /// depth with a 0.25 dry mix for speech.
    WarmBroadcast,
}

impl ProcessorConfig {
    /// Returns a validated configuration for `preset`.
    ///
    /// Edit the returned copy to set a key, a scale or stage levels before you
    /// apply it. [`Preset::LushChoir`] sets `output_gain` to 0.35 so that the
    /// sum of the eight choir voices does not overload the output.
    pub fn from_preset(preset: Preset) -> Self {
        let mut config = Self::default();
        match preset {
            Preset::NaturalTune => {
                config.warm.enabled = true;
                config.warm.drive_db = 1.5;
                config.resynthesis.correction.retune_ms = 35.0;
                config.reverb.enabled = true;
                config.reverb.mode = ReverbMode::SmallRoom;
                config.reverb.mix = 0.12;
                config.reverb.decay = 0.35;
                config.reverb.brightness_hz = 6000.0;
            }
            Preset::HardPopTune => {
                config.punch.enabled = true;
                config.punch.gain_db = 2.0;
                config.punch.impact = 0.6;
                config.punch.ceiling_db = -1.5;
                config.punch.attack_ms = 5.0;
                config.resynthesis.correction.retune_ms = 0.0;
                config.resynthesis.formant.enabled = true;
                config.resynthesis.formant.aspiration_mix = 0.05;
                config.resynthesis.formant.aspiration_cutoff_hz = 5000.0;
                config.reverb.enabled = true;
                config.reverb.mode = ReverbMode::MediumHall;
                config.reverb.mix = 0.15;
                config.reverb.diffusion = 0.6;
                config.reverb.decay = 0.45;
                config.reverb.brightness_hz = 7000.0;
            }
            Preset::LushChoir => {
                config.warm.enabled = true;
                config.warm.drive_db = 2.0;
                config.resynthesis.correction.retune_ms = 25.0;
                config.resynthesis.mode = MultiVoiceMode::Choir;
                config.resynthesis.choir_voices = 8;
                config.resynthesis.choir_detune = 55.0;
                config.resynthesis.choir_delay = 110.0;
                config.resynthesis.choir_spread_percent = 100.0;
                config.resynthesis.stereo_output = true;
                config.reverb.enabled = true;
                config.reverb.mode = ReverbMode::LargeHall;
                config.reverb.mix = 0.3;
                config.reverb.diffusion = 0.7;
                config.reverb.decay = 0.65;
                config.reverb.brightness_hz = 5000.0;
                config.output_gain = 0.35;
            }
            Preset::DiatonicHarmony => {
                config.resynthesis.correction.notes =
                    NoteMask::from_key_scale(PitchClass::C, CorrectionScale::Major);
                config.resynthesis.correction.retune_ms = 20.0;
                config.resynthesis.mode = MultiVoiceMode::Harmony;
                config.resynthesis.stereo_output = true;
                config.resynthesis.harmony_gain = 0.4;
                config.resynthesis.harmony.source = HarmonySource::SmartInterval;
                config.resynthesis.harmony.key = PitchClass::C;
                config.resynthesis.harmony.scale = HarmonyScale::Major;
                config.resynthesis.harmony.diatonic_intervals = [2, 4, -2, 0];
                config.resynthesis.harmony.portamento_ms = 25.0;
                config.resynthesis.harmony.voices = 2;
                config.reverb.enabled = true;
                config.reverb.mode = ReverbMode::MediumHall;
                config.reverb.mix = 0.18;
                config.reverb.decay = 0.5;
                config.reverb.brightness_hz = 5500.0;
                config.output_gain = 0.75;
            }
            Preset::WarmBroadcast => {
                config.punch.enabled = true;
                config.punch.gain_db = 3.0;
                config.punch.impact = 0.4;
                config.punch.ceiling_db = -1.5;
                config.punch.attack_ms = 12.0;
                config.warm.enabled = true;
                config.warm.drive_db = 3.5;
                config.resynthesis.correction.enabled = false;
                config.resynthesis.formant.enabled = true;
                config.resynthesis.formant.width = 1.05;
                config.resynthesis.formant.stretch = 1.04;
                config.resynthesis.dry_mix = 0.25;
                config.output_gain = 0.9;
            }
        }
        config
    }

    /// Checks all stages, the output gain and the global mix, and does not
    /// change state.
    ///
    /// The validation uses the signal order: Punch, Warm, resynthesis, Alien,
    /// reverb, output gain, then global mix. It includes disabled stages and
    /// the controls of voice modes that are not active.
    ///
    /// # Errors
    ///
    /// Returns the first [`Error::InvalidConfig`]. The error names the field
    /// and its range, finiteness or order problem. The function does not clamp
    /// or normalize values.
    pub fn validate(self) -> Result<(), Error> {
        self.punch.validate()?;
        self.warm.validate()?;
        self.resynthesis.validate()?;
        self.alien.validate()?;
        self.reverb.validate()?;
        validate_output_gain(self.output_gain)?;
        validate_mix(self.mix)
    }

    /// Returns which choir, harmony and reverb controls change the audio in
    /// the active modes.
    ///
    /// A `false` flag means that the related control makes no sample change in
    /// the active voice, stereo, harmony, channel map, formant or reverb
    /// settings. This method does not allocate memory and does not validate
    /// ranges.
    pub fn control_activity(self) -> ControlActivity {
        let choir = self.resynthesis.mode == MultiVoiceMode::Choir;
        let multi_choir = choir && self.resynthesis.choir_voices > 1;
        let harmony = self.resynthesis.mode == MultiVoiceMode::Harmony;
        let source = self.resynthesis.harmony.source;
        let midi_channels = harmony && source == HarmonySource::MidiChannels;
        let interval = matches!(
            source,
            HarmonySource::FixedInterval | HarmonySource::SmartInterval
        );
        let interval_voices = self.resynthesis.harmony.voices > 0;
        let harmony_voices = harmony && (!interval || interval_voices);
        let named_or_degree = matches!(
            source,
            HarmonySource::ChordByDegree | HarmonySource::ChordByName
        );
        let chord = named_or_degree || source == HarmonySource::ChordViaMidi;
        let formant = self.resynthesis.formant.enabled;
        let reverb = self.reverb.enabled;
        let reverb_mode = self.reverb.mode;
        ControlActivity {
            choir_voices: choir,
            choir_detune: multi_choir,
            choir_delay: multi_choir,
            choir_spread_percent: multi_choir && self.resynthesis.stereo_output,
            harmony_source: harmony,
            harmony_key: harmony
                && ((source == HarmonySource::SmartInterval && interval_voices) || named_or_degree),
            harmony_scale: harmony
                && ((source == HarmonySource::SmartInterval && interval_voices)
                    || source == HarmonySource::ChordByDegree),
            harmony_chromatic_intervals: harmony
                && source == HarmonySource::FixedInterval
                && interval_voices,
            harmony_diatonic_intervals: harmony
                && source == HarmonySource::SmartInterval
                && interval_voices,
            harmony_chord: harmony && source == HarmonySource::ChordByName,
            harmony_degree: harmony && source == HarmonySource::ChordByDegree,
            harmony_inversion: harmony && named_or_degree,
            harmony_register_percent: harmony && chord,
            harmony_voicing_spread_percent: harmony && chord,
            harmony_portamento_ms: harmony_voices,
            harmony_voices: harmony && interval,
            harmony_voice_gains: harmony_voices,
            harmony_voice_pans: harmony_voices && self.resynthesis.stereo_output,
            harmony_voice_mutes: harmony_voices,
            harmony_voice_formant_stretch: harmony_voices && formant,
            harmony_voice_formant_width: harmony_voices && formant,
            lead_gain: harmony,
            harmony_midi_channel_map: midi_channels,
            harmony_midi_base_channel: midi_channels
                && self.resynthesis.harmony.midi_channel_map == MidiChannelMap::BaseWindow,
            harmony_pitch_bend_semitones: harmony_voices,
            harmony_gain: harmony_voices,
            reverb_mode: reverb,
            reverb_mix: reverb,
            reverb_diffusion: reverb
                && !matches!(reverb_mode, ReverbMode::Schroeder | ReverbMode::SmallRoom),
            reverb_decay: reverb && reverb_mode != ReverbMode::Binaural,
            reverb_brightness_hz: reverb
                && !matches!(reverb_mode, ReverbMode::Echo | ReverbMode::Schroeder),
        }
    }
}

/// The flags that show which choir, harmony and reverb controls are active in
/// a [`ProcessorConfig`].
///
/// Get this snapshot from [`ProcessorConfig::control_activity`] or
/// [`crate::Processor::control_activity`]. A `false` flag means that the
/// related control makes no sample change in the active voice, stereo,
/// harmony, channel map, formant or reverb settings. `Default` sets all flags
/// to `false`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
#[cfg_attr(
    all(feature = "wasm", target_arch = "wasm32"),
    derive(serde::Serialize, serde::Deserialize, tsify::Tsify),
    serde(rename_all = "camelCase")
)]
pub struct ControlActivity {
    /// `true` if [`ResynthesisConfig::choir_voices`] is active.
    pub choir_voices: bool,
    /// `true` if [`ResynthesisConfig::choir_detune`] is active.
    pub choir_detune: bool,
    /// `true` if [`ResynthesisConfig::choir_delay`] is active.
    pub choir_delay: bool,
    /// `true` if [`ResynthesisConfig::choir_spread_percent`] is active.
    pub choir_spread_percent: bool,
    /// `true` if [`crate::HarmonyConfig::source`] is active.
    pub harmony_source: bool,
    /// `true` if [`crate::HarmonyConfig::key`] is active.
    pub harmony_key: bool,
    /// `true` if [`crate::HarmonyConfig::scale`] is active.
    pub harmony_scale: bool,
    /// `true` if [`crate::HarmonyConfig::chromatic_intervals`] is active.
    pub harmony_chromatic_intervals: bool,
    /// `true` if [`crate::HarmonyConfig::diatonic_intervals`] is active.
    pub harmony_diatonic_intervals: bool,
    /// `true` if [`crate::HarmonyConfig::chord`] is active.
    pub harmony_chord: bool,
    /// `true` if [`crate::HarmonyConfig::degree`] is active.
    pub harmony_degree: bool,
    /// `true` if [`crate::HarmonyConfig::inversion`] is active.
    pub harmony_inversion: bool,
    /// `true` if [`crate::HarmonyConfig::register_percent`] is active.
    pub harmony_register_percent: bool,
    /// `true` if [`crate::HarmonyConfig::voicing_spread_percent`] is active.
    pub harmony_voicing_spread_percent: bool,
    /// `true` if [`crate::HarmonyConfig::portamento_ms`] is active.
    pub harmony_portamento_ms: bool,
    /// `true` if [`crate::HarmonyConfig::voices`] is active.
    pub harmony_voices: bool,
    /// `true` if [`crate::HarmonyConfig::midi_channel_map`] is active.
    pub harmony_midi_channel_map: bool,
    /// `true` if [`crate::HarmonyConfig::midi_base_channel`] is active.
    pub harmony_midi_base_channel: bool,
    /// `true` if [`crate::HarmonyConfig::pitch_bend_semitones`] is active.
    pub harmony_pitch_bend_semitones: bool,
    /// `true` if [`crate::HarmonyConfig::voice_gains`] is active.
    pub harmony_voice_gains: bool,
    /// `true` if [`crate::HarmonyConfig::voice_pans`] is active.
    pub harmony_voice_pans: bool,
    /// `true` if [`crate::HarmonyConfig::voice_mutes`] is active.
    pub harmony_voice_mutes: bool,
    /// `true` if [`crate::HarmonyConfig::voice_formant_stretch`] is active.
    pub harmony_voice_formant_stretch: bool,
    /// `true` if [`crate::HarmonyConfig::voice_formant_width`] is active.
    pub harmony_voice_formant_width: bool,
    /// `true` if [`ResynthesisConfig::lead_gain`] is active.
    pub lead_gain: bool,
    /// `true` if [`ResynthesisConfig::harmony_gain`] is active.
    pub harmony_gain: bool,
    /// `true` if [`ReverbConfig::mode`] is active.
    pub reverb_mode: bool,
    /// `true` if [`ReverbConfig::mix`] is active.
    pub reverb_mix: bool,
    /// `true` if [`ReverbConfig::diffusion`] is active.
    pub reverb_diffusion: bool,
    /// `true` if [`ReverbConfig::decay`] is active.
    pub reverb_decay: bool,
    /// `true` if [`ReverbConfig::brightness_hz`] is active.
    pub reverb_brightness_hz: bool,
}

/// Optional changes to [`ProcessorConfig`], in the order of the stages.
///
/// Apply a patch with [`crate::Processor::patch_config`] or
/// [`crate::ControlEvent::Patch`]. Each `None` field keeps its active value on
/// the processor. Validation examines only the supplied stages and fields
/// before any state changes.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[non_exhaustive]
#[cfg_attr(
    all(feature = "wasm", target_arch = "wasm32"),
    derive(serde::Serialize, serde::Deserialize, tsify::Tsify),
    serde(default, rename_all = "camelCase"),
    tsify(large_number_types_as_bigints)
)]
pub struct ProcessorConfigPatch {
    /// Optional changes to [`PunchConfig`].
    #[cfg_attr(
        all(feature = "wasm", target_arch = "wasm32"),
        serde(skip_serializing_if = "Option::is_none"),
        tsify(optional, type = "PunchConfigPatch | undefined")
    )]
    pub punch: Option<PunchConfigPatch>,
    /// Optional changes to [`WarmConfig`].
    #[cfg_attr(
        all(feature = "wasm", target_arch = "wasm32"),
        serde(skip_serializing_if = "Option::is_none"),
        tsify(optional, type = "WarmConfigPatch | undefined")
    )]
    pub warm: Option<WarmConfigPatch>,
    /// Optional changes to [`ResynthesisConfig`].
    #[cfg_attr(
        all(feature = "wasm", target_arch = "wasm32"),
        serde(skip_serializing_if = "Option::is_none"),
        tsify(optional, type = "ResynthesisConfigPatch | undefined")
    )]
    pub resynthesis: Option<ResynthesisConfigPatch>,
    /// Optional changes to [`AlienConfig`].
    #[cfg_attr(
        all(feature = "wasm", target_arch = "wasm32"),
        serde(skip_serializing_if = "Option::is_none"),
        tsify(optional, type = "AlienConfigPatch | undefined")
    )]
    pub alien: Option<AlienConfigPatch>,
    /// Optional changes to [`ReverbConfig`].
    #[cfg_attr(
        all(feature = "wasm", target_arch = "wasm32"),
        serde(skip_serializing_if = "Option::is_none"),
        tsify(optional, type = "ReverbConfigPatch | undefined")
    )]
    pub reverb: Option<ReverbConfigPatch>,
    /// The linear gain after all effects, 0..=64.
    #[cfg_attr(
        all(feature = "wasm", target_arch = "wasm32"),
        serde(skip_serializing_if = "Option::is_none"),
        tsify(optional, type = "number | undefined")
    )]
    pub output_gain: Option<f32>,
    /// The global wet fraction after the output gain, 0..=1.
    #[cfg_attr(
        all(feature = "wasm", target_arch = "wasm32"),
        serde(skip_serializing_if = "Option::is_none"),
        tsify(optional, type = "number | undefined")
    )]
    pub mix: Option<f32>,
    /// Selects the delayed raw input (`true` or `false`).
    #[cfg_attr(
        all(feature = "wasm", target_arch = "wasm32"),
        serde(skip_serializing_if = "Option::is_none"),
        tsify(optional, type = "boolean | undefined")
    )]
    pub bypass: Option<bool>,
}

impl ProcessorConfigPatch {
    /// Checks all supplied stages and fields in signal order.
    pub(crate) fn validate(self) -> Result<(), Error> {
        if let Some(punch) = self.punch {
            punch.validate()?;
        }
        if let Some(warm) = self.warm {
            warm.validate()?;
        }
        if let Some(resynthesis) = self.resynthesis {
            resynthesis.validate()?;
        }
        if let Some(alien) = self.alien {
            alien.validate()?;
        }
        if let Some(reverb) = self.reverb {
            reverb.validate()?;
        }
        if let Some(output_gain) = self.output_gain {
            validate_output_gain(output_gain)?;
        }
        if let Some(mix) = self.mix {
            validate_mix(mix)?;
        }
        Ok(())
    }

    /// Validates all supplied stages and fields in signal order, then writes
    /// them into `config`.
    pub(crate) fn apply_to(self, config: &mut ProcessorConfig) -> Result<(), Error> {
        let mut next = *config;
        if let Some(punch) = self.punch {
            punch.apply_to(&mut next.punch)?;
        }
        if let Some(warm) = self.warm {
            warm.apply_to(&mut next.warm)?;
        }
        if let Some(resynthesis) = self.resynthesis {
            resynthesis.apply_to(&mut next.resynthesis)?;
        }
        if let Some(alien) = self.alien {
            alien.apply_to(&mut next.alien)?;
        }
        if let Some(reverb) = self.reverb {
            reverb.apply_to(&mut next.reverb)?;
        }
        if let Some(output_gain) = self.output_gain {
            validate_output_gain(output_gain)?;
            next.output_gain = output_gain;
        }
        if let Some(mix) = self.mix {
            validate_mix(mix)?;
            next.mix = mix;
        }
        if let Some(bypass) = self.bypass {
            next.bypass = bypass;
        }
        *config = next;
        Ok(())
    }
}

/// Converts a pitch shift in semitones, -24..=24, to a linear pitch ratio in
/// 0.25..=4.
///
/// Zero semitones give a ratio of 1. Twelve semitones give 2, and -12
/// semitones give 0.5. Give the result to [`ResynthesisConfig::pitch_ratio`].
///
/// # Errors
///
/// If `semitones` is not finite or is outside -24..=24, this function returns
/// [`Error::InvalidConfig`] with the field `semitones`.
pub fn semitones_to_ratio(semitones: f32) -> Result<f32, Error> {
    check_range("semitones", semitones, -24.0, 24.0)?;
    Ok((f64::from(semitones) / 12.0).exp2() as f32)
}

/// Converts a linear pitch ratio, 0.25..=4, to a pitch shift in semitones in
/// -24..=24.
///
/// A ratio of 1 gives 0 semitones. A ratio of 2 gives 12 semitones, and a
/// ratio of 0.5 gives -12 semitones.
///
/// # Errors
///
/// If `ratio` is not finite or is outside 0.25..=4, this function returns
/// [`Error::InvalidConfig`] with the field `ratio`.
pub fn ratio_to_semitones(ratio: f32) -> Result<f32, Error> {
    check_range("ratio", ratio, 0.25, 4.0)?;
    Ok((12.0 * f64::from(ratio).log2()) as f32)
}

/// Checks the output gain range.
///
/// `ProcessorConfig` and `ControlEvent::OutputGain` use the same range.
pub(crate) fn validate_output_gain(gain: f32) -> Result<(), Error> {
    check_range("output_gain", gain, 0.0, 64.0)
}

/// Checks the global wet mix range.
///
/// `ProcessorConfig` and `ControlEvent::Mix` use the same range.
pub(crate) fn validate_mix(mix: f32) -> Result<(), Error> {
    check_range("mix", mix, 0.0, 1.0)
}
