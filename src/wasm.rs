//! The optional JavaScript bindings for `wasm32-unknown-unknown`.
//!
//! To make the JavaScript glue, the Wasm binary and the TypeScript
//! declarations, do these steps:
//!
//! 1. Build the crate for `wasm32-unknown-unknown` with the `wasm` feature.
//! 2. Run wasm-bindgen on the result.
//!
//! wasm-pack can do the two steps in one command. The npm entry point uses
//! `loadTunelet()` to initialize these bindings in browsers and in Node.js.
//!
//! The exported `Tunelet` class owns a native [`Processor`], three reusable
//! `i16` PCM buffers and three fixed-capacity `f32` buffers. JavaScript can
//! pass `Int16Array` or `Float32Array` buffers, which the class copies in and
//! out on each call. JavaScript can also read `inputF32Ptr`, `leftF32Ptr` and
//! `rightF32Ptr` to process `Float32Array` views over Wasm linear memory in
//! place.
//!
//! Configuration objects obey these rules:
//!
//! - Field names use camelCase.
//! - Enum values are strings.
//! - Each object for `setConfig` must contain all required fields.
//! - If an optional field is absent or `undefined`, it gets its default.
//! - The optional `mix`, `punch.mix`, `warm.mix` and `alien.mix` fields
//!   default to 1, and `bypass` defaults to `false`.
//! - The optional `latencyMode` field of resynthesis defaults to `"standard"`.
//! - The optional `resynthesis.pitch.vocalRange` field defaults to `"custom"`.
//! - The optional correction `humanize`, `flexTune` and `vibratoPreserve`
//!   fields default to 0, and `midiMode` defaults to `"momentary"`.
//! - The optional harmony `voices` field defaults to 4, `midiChannelMap`
//!   defaults to `"baseWindow"` and `midiBaseChannel` defaults to 0.
//! - The optional `resynthesis.leadGain` field defaults to 1.
//! - The optional harmony `voiceGains`, `voiceFormantStretch` and
//!   `voiceFormantWidth` fields default to `[1, 1, 1, 1]`.
//! - The optional harmony `voicePans` field defaults to `[-1/3, 1/3, -1, 1]`.
//! - The optional harmony `voiceMutes` field defaults to
//!   `[false, false, false, false]`.
//! - The optional correction and harmony `pitchBendSemitones` fields are in
//!   0..=24 and default to 2.
//! - Patch objects in `ProcessorConfigPatch` can omit fields that do not
//!   change.
//!
//! [`default_config`] and [`preset_config`] give configurations to start from.
//! Control events use `{ type, value }`, and the reset control has no
//! `value`. Scalar parameter events nest `{ type, value }` inside
//! `{ type: "parameter", value }`. MIDI messages use a `type` tag (`"noteOn"`,
//! `"noteOff"`, `"pitchBend"`, `"sustainPedal"` or `"allNotesOff"`) and the
//! fields for that variant. The variant fields are `channel` (0..=15), `note`
//! (0..=127), `velocity` (0..=127), `value` (-8192..=8191) and `held`. The
//! TypeScript declarations come from the same Rust types that validation uses.
//!
//! The class allocates the PCM storage at construction and uses it again for
//! each block. It also keeps event and `u32` MIDI buffers and uses their
//! capacity again across calls. For blocks with only three-byte MIDI messages,
//! `processWithMidi` and `processMonoWithMidi` copy `(offset, packedMessage)`
//! word pairs from a `Uint32Array` in one `copy_to` call.
//!
//! These operations can allocate:
//!
//! - Event decode when a call gives more events than before, or when an event
//!   converts a configuration or a patch.
//! - Packed MIDI copy when a call gives more `u32` words than before.
//! - The conversion of configurations.
//! - Feedback, control-activity and telemetry objects.
//! - The buffers of the formant envelopes.
//! - Errors.
//!
//! When the JavaScript glue copies `Int16Array` or `Float32Array` arguments,
//! it makes temporary views. By contrast, in-place `Float32` calls without
//! events do not allocate or call JavaScript imports. If Wasm memory grows,
//! previous `ArrayBuffer` views detach, so recheck `memory.buffer` before you
//! read or write views. If you do not need a processor any more, call `free()`
//! and do not touch its views again.

use crate::events::{ValidatedEvents, ValidatedPackedMidi};
use crate::processor::EnvelopeKey;
use crate::{
    ConfigProblem, ControlActivity, ControlEvent, CorrectionScale, Error, EventProblem, Feedback,
    MidiEvent, NoteMask, ParameterControl, PitchClass, PrepareConfig, Preset, Processor,
    ProcessorConfig, ProcessorConfigPatch, SampleRate, Telemetry, TimedEvent,
};
use js_sys::{Array, Float32Array, Int16Array, Object, Reflect, Uint32Array};
use serde::{Deserialize, Serialize};
use tsify::{serde_wasm_bindgen, Ts, Tsify};
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;

/// The events for one call that processes audio (`TimedEvent[]` in TypeScript).
///
/// Each offset is a zero-based frame index in the current block. Each offset
/// must be in the block and must not be less than the offset before it. Events
/// with equal offsets execute in array order. An empty block accepts no
/// events. If there are no events, omit the optional argument. Then the
/// binding does not decode an array.
#[derive(Default, Serialize, Deserialize, Tsify)]
#[serde(transparent)]
pub struct BlockEvents(Vec<TimedEvent>);

/// Returns a complete, independent default configuration for JavaScript.
///
/// The returned object includes all optional fields (`mix`, `bypass`,
/// `punch.mix`, `warm.mix`, `alien.mix`, `resynthesis.correction.humanize`,
/// `resynthesis.correction.flexTune` and `resynthesis.harmony.voices`) with
/// their default values. Change its fields and give it to `Tunelet` or to
/// `setConfig`. The `randomSeed` field is a JavaScript `bigint`, so it keeps
/// all 64 bits. After the binding decodes them, floating-point controls have
/// the precision of the Rust `f32` type.
///
/// # Errors
///
/// If the conversion to a JavaScript object fails, this function throws a
/// JavaScript `Error`.
#[wasm_bindgen(js_name = defaultConfig)]
pub fn default_config() -> Result<Ts<ProcessorConfig>, JsError> {
    ProcessorConfig::default().into_ts().map_err(ts_error)
}

/// Returns a complete, independent preset configuration for JavaScript.
///
/// Change its fields and give it to `Tunelet` or to `setConfig`.
/// [`Preset::LushChoir`] sets `outputGain` to 0.35 so that the eight choir
/// voices do not overload the output.
///
/// # Errors
///
/// If `preset` is not a valid preset name or the conversion fails, this
/// function throws a JavaScript `Error`.
#[wasm_bindgen(js_name = presetConfig)]
pub fn preset_config(preset: Ts<Preset>) -> Result<Ts<ProcessorConfig>, JsError> {
    let preset = preset.to_rust().map_err(ts_error)?;
    ProcessorConfig::from_preset(preset)
        .into_ts()
        .map_err(ts_error)
}

/// Returns the twelve-note correction mask of `scale` with `key` as the tonic.
///
/// Give the result to `config.resynthesis.correction.notes`.
///
/// # Errors
///
/// If `key` or `scale` is not valid or the conversion fails, this function
/// throws a JavaScript `Error`.
#[wasm_bindgen(js_name = noteMaskFromKeyScale)]
pub fn note_mask_from_key_scale(
    key: Ts<PitchClass>,
    scale: Ts<CorrectionScale>,
) -> Result<Ts<NoteMask>, JsError> {
    let key = key.to_rust().map_err(ts_error)?;
    let scale = scale.to_rust().map_err(ts_error)?;
    NoteMask::from_key_scale(key, scale)
        .into_ts()
        .map_err(ts_error)
}

/// Converts a pitch shift in semitones, -24..=24, to a linear pitch ratio in
/// 0.25..=4.
///
/// Give the result to `config.resynthesis.pitchRatio`.
///
/// # Errors
///
/// If `semitones` is not finite or is outside -24..=24, this function throws a
/// JavaScript `Error`.
#[wasm_bindgen(js_name = semitonesToRatio)]
pub fn semitones_to_ratio(semitones: f32) -> Result<f32, JsError> {
    crate::semitones_to_ratio(semitones).map_err(wasm_error)
}

/// Converts a linear pitch ratio, 0.25..=4, to a pitch shift in semitones in
/// -24..=24.
///
/// # Errors
///
/// If `ratio` is not finite or is outside 0.25..=4, this function throws a
/// JavaScript `Error`.
#[wasm_bindgen(js_name = ratioToSemitones)]
pub fn ratio_to_semitones(ratio: f32) -> Result<f32, JsError> {
    crate::ratio_to_semitones(ratio).map_err(wasm_error)
}

/// Returns the default wet mix of 1.0 for optional JavaScript fields.
pub(crate) fn default_mix() -> f32 {
    1.0
}

/// Decodes an optional wet mix and maps an absent value to 1.0.
pub(crate) fn deserialize_mix<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<f32, D::Error> {
    Ok(Option::<f32>::deserialize(deserializer)?.unwrap_or_else(default_mix))
}

/// Decodes an optional boolean flag and maps an absent value to `false`.
pub(crate) fn deserialize_false<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<bool, D::Error> {
    Ok(Option::<bool>::deserialize(deserializer)?.unwrap_or(false))
}

/// A stateful vocal processor that JavaScript uses as the `Tunelet` class.
///
/// The input is mono `Int16Array` PCM or mono `Float32Array` audio. The output
/// is planar stereo or an in-place mono downmix. The quantization, the output
/// scale, the latency and the configuration behavior match [`Processor`].
/// Buffer lengths and frame arguments count frames, not bytes.
///
/// These rules apply to `Int16Array` and `Float32Array` buffer arguments:
///
/// - Separate stereo output arrays must not overlap.
/// - The input can overlap an output, because the class copies the input
///   first.
/// - All buffers must stay attached until each call is complete.
///
/// These rules apply to in-place `Float32` calls:
///
/// - `inputF32Ptr`, `leftF32Ptr` and `rightF32Ptr` are fixed byte offsets for
///   `maxBlockFrames` `f32` samples until `free()`.
/// - `Float32Array` buffer calls and in-place `Float32` calls share those
///   three `f32` buffers.
/// - Check `memory.buffer` before input writes and after calls that pass
///   `events` or `midi`, because Wasm memory growth detaches old views.
/// - Do not read or write the views of an instance after `free()`.
///
/// If a call that processes audio fails, it throws a JavaScript `Error` before
/// the audio state or the output changes. The class rejects malformed
/// configuration objects and malformed event objects. It also rejects values
/// that are out of range. The class decodes objects inside the methods that
/// can fail. Thus, if a conversion fails, Rust releases the temporary values
/// as usual.
#[wasm_bindgen(js_name = Tunelet)]
pub struct WasmProcessor {
    /// The DSP state, with its preparation limits, which do not change.
    processor: Processor,
    /// The reusable PCM buffer for input or in-place mono audio, with a length
    /// equal to the prepared block limit.
    input: Vec<i16>,
    /// The reusable PCM buffer for the left channel, which the class copies to
    /// the caller only after a successful call.
    left: Vec<i16>,
    /// The reusable PCM buffer for the right channel, which the class copies to
    /// the caller only after a successful call.
    right: Vec<i16>,
    /// The fixed-capacity `f32` buffer for mono input and in-place mono output.
    input_f32: Vec<f32>,
    /// The fixed-capacity `f32` buffer for the left stereo output channel.
    left_f32: Vec<f32>,
    /// The fixed-capacity `f32` buffer for the right stereo output channel.
    right_f32: Vec<f32>,
    /// The reusable buffers for the two formant envelopes. They become longer
    /// when a call needs more points, and they do not become shorter.
    envelope_input: Vec<f32>,
    envelope_output: Vec<f32>,
    /// The key and the result of the last formant envelope that the buffers
    /// hold.
    envelope_cache: Option<(EnvelopeKey, bool)>,
    /// The reusable buffer for block events. It becomes longer when a call
    /// gives more events, and it does not become shorter.
    events: Vec<TimedEvent>,
    /// The reusable buffer for `(offset, packedMessage)` MIDI words. It becomes
    /// longer when a call gives more words, and it does not become shorter.
    midi_words: Vec<u32>,
}

#[wasm_bindgen(js_class = Tunelet)]
impl WasmProcessor {
    /// Prepares a processor and its reusable PCM buffers.
    ///
    /// `sampleRate` must be an integer in `8000..=192000`. `maxBlockFrames`
    /// must be an integer in `1..=4294967295`. It is a limit for each call, and
    /// smaller blocks and empty blocks are also valid. If you omit `config`,
    /// the processor uses the default configuration. The constructor validates
    /// the settings before it allocates the processor or the PCM buffers. In
    /// TypeScript, use `new Tunelet(sampleRate, maxBlockFrames, config)`.
    ///
    /// # Errors
    ///
    /// The constructor throws if one of these conditions occurs:
    ///
    /// - The rate is not an integer or is outside 8000..=192000.
    /// - The block limit is not an integer or is out of range.
    /// - The configuration object is malformed or a field is missing.
    /// - The configuration is not valid.
    /// - The reservation of a PCM buffer fails.
    ///
    /// The available Wasm memory must also have sufficient space for the DSP
    /// histories.
    #[wasm_bindgen(constructor)]
    pub fn new(
        #[wasm_bindgen(js_name = sampleRate)] sample_rate: f64,
        #[wasm_bindgen(js_name = maxBlockFrames)] max_block_frames: f64,
        config: Option<Ts<ProcessorConfig>>,
    ) -> Result<WasmProcessor, JsError> {
        // Accept JavaScript numbers without the u32 coercion of wasm-bindgen.
        // That coercion silently truncates fractions and wraps large values.
        let min_rate = f64::from(crate::config::MIN_SAMPLE_RATE_HZ);
        let max_rate = f64::from(crate::config::MAX_SAMPLE_RATE_HZ);
        if !(min_rate..=max_rate).contains(&sample_rate) || sample_rate.fract() != 0.0 {
            return Err(JsError::new(
                "sampleRate must be an integer in 8000..=192000",
            ));
        }
        let rate = SampleRate::try_from(sample_rate as u32).map_err(wasm_error)?;
        if !(1.0..=f64::from(u32::MAX)).contains(&max_block_frames)
            || max_block_frames.fract() != 0.0
        {
            return Err(JsError::new(
                "maxBlockFrames must be an integer in 1..=4294967295",
            ));
        }
        let max_block_frames = max_block_frames as usize;
        let preparation = PrepareConfig::new(rate, max_block_frames).map_err(wasm_error)?;
        let config = match config {
            Some(value) => value.to_rust().map_err(ts_error)?,
            None => ProcessorConfig::default(),
        };
        let processor = Processor::new(preparation, config).map_err(wasm_error)?;
        Ok(Self {
            processor,
            input: pcm_buffer(max_block_frames)?,
            left: pcm_buffer(max_block_frames)?,
            right: pcm_buffer(max_block_frames)?,
            input_f32: f32_buffer(max_block_frames)?,
            left_f32: f32_buffer(max_block_frames)?,
            right_f32: f32_buffer(max_block_frames)?,
            envelope_input: Vec::new(),
            envelope_output: Vec::new(),
            envelope_cache: None,
            events: Vec::new(),
            midi_words: Vec::new(),
        })
    }

    /// The byte offset in Wasm memory of the `maxBlockFrames` `f32` input
    /// buffer.
    ///
    /// Mono in-place calls also write their output to this buffer. This offset
    /// stays constant until `free()`.
    #[wasm_bindgen(getter, js_name = inputF32Ptr)]
    pub fn input_f32_ptr(&self) -> usize {
        self.input_f32.as_ptr() as usize
    }

    /// The byte offset in Wasm memory of the `maxBlockFrames` left `f32`
    /// output buffer.
    ///
    /// This offset stays constant until `free()`.
    #[wasm_bindgen(getter, js_name = leftF32Ptr)]
    pub fn left_f32_ptr(&self) -> usize {
        self.left_f32.as_ptr() as usize
    }

    /// The byte offset in Wasm memory of the `maxBlockFrames` right `f32`
    /// output buffer.
    ///
    /// This offset stays constant until `free()`.
    #[wasm_bindgen(getter, js_name = rightF32Ptr)]
    pub fn right_f32_ptr(&self) -> usize {
        self.right_f32.as_ptr() as usize
    }

    /// The sample rate of the input and the output in hertz.
    ///
    /// The constructor sets this value, and the value does not change.
    #[wasm_bindgen(getter, js_name = sampleRate)]
    pub fn sample_rate(&self) -> u32 {
        self.processor.prepare_config().sample_rate.as_u32()
    }

    /// The maximum frame count for each call that processes or drains audio.
    ///
    /// The constructor sets this value, and the value does not change.
    #[wasm_bindgen(getter, js_name = maxBlockFrames)]
    pub fn max_block_frames(&self) -> usize {
        self.input.len()
    }

    /// The nominal latency in host frames.
    ///
    /// At 44.1 kHz and 48 kHz, the value is 1,593 frames in `"standard"` mode
    /// or 50 frames in `"lowLatency"` mode. The dry paths of
    /// `resynthesis.dryMix`, `mix` and `bypass` have the same delay. At other
    /// rates, the value scales the core delay to host frames and adds the
    /// polyphase filter delay. Resampled voices, choir delays and effects have
    /// their own timing. Thus, this value does not align all paths.
    #[wasm_bindgen(getter, js_name = latencyFrames)]
    pub fn latency_frames(&self) -> usize {
        self.processor.latency_frames()
    }

    /// Returns a copy of the active configuration as a new JavaScript object.
    ///
    /// A change to the object has no effect until `setConfig`, `patchConfig`
    /// or a timed event applies it.
    ///
    /// # Errors
    ///
    /// If the conversion to a JavaScript object fails, this method throws.
    pub fn config(&self) -> Result<Ts<ProcessorConfig>, JsError> {
        self.processor.config().into_ts().map_err(ts_error)
    }

    /// Decodes and validates a configuration, then replaces the complete
    /// configuration with it.
    ///
    /// State retention and drain cancellation follow the native processor.
    /// The conversion ignores additional properties of the JavaScript object.
    ///
    /// # Errors
    ///
    /// The method throws if an object is not valid or a field is missing.
    /// After an error, all processor state and any active drain stay the same.
    #[wasm_bindgen(js_name = setConfig)]
    pub fn set_config(&mut self, config: Ts<ProcessorConfig>) -> Result<(), JsError> {
        let config = config.to_rust().map_err(ts_error)?;
        self.processor.set_config(config).map_err(wasm_error)?;
        Ok(())
    }

    /// Decodes and validates a partial configuration, then merges its supplied
    /// fields into the active configuration.
    ///
    /// Omitted fields keep their active values. State retention and drain
    /// cancellation are the same as for `setConfig`. An empty object also
    /// cancels an active drain. The conversion ignores additional properties of
    /// the JavaScript object.
    ///
    /// # Errors
    ///
    /// The method throws if an object, a supplied value or the pitch bound
    /// order is not valid. After an error, all processor state and any active
    /// drain stay the same.
    #[wasm_bindgen(js_name = patchConfig)]
    pub fn patch_config(&mut self, patch: Ts<ProcessorConfigPatch>) -> Result<(), JsError> {
        let patch = patch.to_rust().map_err(ts_error)?;
        self.processor.patch_config(patch).map_err(wasm_error)?;
        Ok(())
    }

    /// Processes mono input into left and right `Int16Array` buffers of equal
    /// length.
    ///
    /// If the call is successful, it writes every output sample. Optional
    /// events apply before their frame, and their offsets obey the rules of
    /// `TimedEvent[]`. An empty block must have no events. A successful call
    /// cancels a drain, also for an empty block. The call uses the existing
    /// JavaScript and Rust PCM buffers again.
    ///
    /// # Errors
    ///
    /// The method throws if the channel lengths are not equal. It also throws
    /// if the block is larger than `maxBlockFrames` or an event is not valid.
    /// The call checks the lengths and the block size before it decodes and
    /// validates the events. If an error occurs, the output buffers and the DSP
    /// state do not change.
    pub fn process(
        &mut self,
        input: &Int16Array,
        left: &Int16Array,
        right: &Int16Array,
        events: Option<Ts<BlockEvents>>,
    ) -> Result<(), JsError> {
        let frames = input.length() as usize;
        Error::check_length(frames, left.length() as usize).map_err(wasm_error)?;
        Error::check_length(frames, right.length() as usize).map_err(wasm_error)?;
        self.processor.check_block(frames).map_err(wasm_error)?;
        let events = match events {
            Some(events) => {
                decode_events(&mut self.events, events, frames, self.processor.config())?
            }
            None => &[],
        };
        input.copy_to(&mut self.input[..frames]);
        self.processor
            .process_planar(
                &self.input[..frames],
                &mut self.left[..frames],
                &mut self.right[..frames],
                events,
            )
            .map_err(wasm_error)?;
        left.copy_from(&self.left[..frames]);
        right.copy_from(&self.right[..frames]);
        Ok(())
    }

    /// Replaces the audio in a mono `Int16Array` with the stereo downmix.
    ///
    /// The timing, the events and the drain cancellation are the same as for
    /// `process`. Peak feedback and telemetry measure the mono signal after the
    /// downmix, as in the native processor.
    ///
    /// # Errors
    ///
    /// The method throws if the block is too large or an event is not valid.
    /// It throws before the audio of the caller or the DSP state changes.
    #[wasm_bindgen(js_name = processMono)]
    pub fn process_mono(
        &mut self,
        audio: &Int16Array,
        events: Option<Ts<BlockEvents>>,
    ) -> Result<(), JsError> {
        let frames = audio.length() as usize;
        self.processor.check_block(frames).map_err(wasm_error)?;
        let events = match events {
            Some(events) => {
                decode_events(&mut self.events, events, frames, self.processor.config())?
            }
            None => &[],
        };
        audio.copy_to(&mut self.input[..frames]);
        self.processor
            .process_mono_in_place(&mut self.input[..frames], events)
            .map_err(wasm_error)?;
        audio.copy_from(&self.input[..frames]);
        Ok(())
    }

    /// Processes mono input into left and right `Int16Array` buffers with
    /// packed binary MIDI controls from a `Uint32Array`.
    ///
    /// `midi` contains `(offset, packedMessage)` word pairs, so its length must
    /// be even. Each `offset` is a zero-based frame index below the block
    /// length, and offsets must not decrease. In each `packedMessage`, bits
    /// `24..=31` select the bus (`0` for harmony MIDI, `1` for correction
    /// MIDI). Bits `16..=23` hold the status byte (`0x80..=0xff`). Bits
    /// `8..=15` and bits `0..=7` hold the two data bytes (`0..=127`).
    ///
    /// The supported messages are Note On, Note On with zero velocity, Note
    /// Off, Pitch Bend, controller 64 (Sustain Pedal) and controller 123 (All
    /// Notes Off). The processor ignores other three-byte messages with valid
    /// byte ranges after the offset checks succeed.
    ///
    /// The method copies `midi` in one pass into a reusable Rust buffer. Only
    /// the first call and a call with more words than before reserve memory.
    /// Empty blocks and drain cancellation obey the same rules as `process`.
    ///
    /// # Errors
    ///
    /// The method throws if the channel lengths are not equal, the block is
    /// larger than `maxBlockFrames` or `midi.length` is odd. It also throws if
    /// the buffer reservation fails or a MIDI entry has an invalid offset, an
    /// unknown bus or invalid MIDI bytes. If an error occurs, the output
    /// buffers and the DSP state do not change.
    #[wasm_bindgen(js_name = processWithMidi)]
    pub fn process_with_midi(
        &mut self,
        input: &Int16Array,
        left: &Int16Array,
        right: &Int16Array,
        midi: &Uint32Array,
    ) -> Result<(), JsError> {
        let frames = input.length() as usize;
        Error::check_length(frames, left.length() as usize).map_err(wasm_error)?;
        Error::check_length(frames, right.length() as usize).map_err(wasm_error)?;
        self.processor.check_block(frames).map_err(wasm_error)?;
        let midi = decode_midi_words(&mut self.midi_words, midi, frames)?;
        input.copy_to(&mut self.input[..frames]);
        self.processor.process_planar_midi_words(
            &self.input[..frames],
            &mut self.left[..frames],
            &mut self.right[..frames],
            midi,
        );
        left.copy_from(&self.left[..frames]);
        right.copy_from(&self.right[..frames]);
        Ok(())
    }

    /// Replaces the audio in a mono `Int16Array` with the stereo downmix and
    /// applies packed binary MIDI controls from a `Uint32Array`.
    ///
    /// The `(offset, packedMessage)` word layout, the validation rules, the
    /// reusable word buffer and the drain cancellation are the same as for
    /// `processWithMidi`. Peak feedback and telemetry measure the mono signal
    /// after the downmix, as in `processMono`.
    ///
    /// # Errors
    ///
    /// The method throws if the block is larger than `maxBlockFrames` or
    /// `midi.length` is odd. It also throws if the buffer reservation fails or
    /// a MIDI entry has an invalid offset, an unknown bus or invalid MIDI
    /// bytes. It throws before the audio of the caller or the DSP state
    /// changes.
    #[wasm_bindgen(js_name = processMonoWithMidi)]
    pub fn process_mono_with_midi(
        &mut self,
        audio: &Int16Array,
        midi: &Uint32Array,
    ) -> Result<(), JsError> {
        let frames = audio.length() as usize;
        self.processor.check_block(frames).map_err(wasm_error)?;
        let midi = decode_midi_words(&mut self.midi_words, midi, frames)?;
        audio.copy_to(&mut self.input[..frames]);
        self.processor
            .process_mono_midi_words(&mut self.input[..frames], midi);
        audio.copy_from(&self.input[..frames]);
        Ok(())
    }

    /// Processes mono `Float32Array` input into left and right `Float32Array`
    /// buffers of equal length.
    ///
    /// For each input sample, `NaN` becomes `0`, and other values clamp to
    /// `-1..=1`, multiply by `32767` and round to `-32767..=32767`. Each
    /// clipped stereo sample divides by `32768`, so each output value is in
    /// `-32767 / 32768..=32767 / 32768`. Events, empty blocks, drain
    /// cancellation and buffer reuse obey the same rules as in `process`.
    ///
    /// # Errors
    ///
    /// The method throws if the channel lengths are not equal. It also throws
    /// if the block is larger than `maxBlockFrames` or an event is not valid.
    /// The call checks the lengths and the block size before it decodes and
    /// validates the events. If an error occurs, the output buffers and the DSP
    /// state do not change.
    #[wasm_bindgen(js_name = processF32)]
    pub fn process_f32(
        &mut self,
        input: &Float32Array,
        left: &Float32Array,
        right: &Float32Array,
        events: Option<Ts<BlockEvents>>,
    ) -> Result<(), JsError> {
        let frames = input.length() as usize;
        Error::check_length(frames, left.length() as usize).map_err(wasm_error)?;
        Error::check_length(frames, right.length() as usize).map_err(wasm_error)?;
        self.processor.check_block(frames).map_err(wasm_error)?;
        let events = match events {
            Some(events) => {
                decode_events(&mut self.events, events, frames, self.processor.config())?
            }
            None => &[],
        };
        input.copy_to(&mut self.input_f32[..frames]);
        self.processor
            .process_planar_f32(
                &self.input_f32[..frames],
                &mut self.left_f32[..frames],
                &mut self.right_f32[..frames],
                events,
            )
            .map_err(wasm_error)?;
        left.copy_from(&self.left_f32[..frames]);
        right.copy_from(&self.right_f32[..frames]);
        Ok(())
    }

    /// Replaces the audio in a mono `Float32Array` with the stereo downmix.
    ///
    /// Input quantization, `1 / 32768` output division, events and drain
    /// cancellation are the same as for `processF32`. Peak feedback and
    /// telemetry measure the mono signal after the downmix, as in the native
    /// processor.
    ///
    /// # Errors
    ///
    /// The method throws if the block is too large or an event is not valid.
    /// It throws before the audio of the caller or the DSP state changes.
    #[wasm_bindgen(js_name = processMonoF32)]
    pub fn process_mono_f32(
        &mut self,
        audio: &Float32Array,
        events: Option<Ts<BlockEvents>>,
    ) -> Result<(), JsError> {
        let frames = audio.length() as usize;
        self.processor.check_block(frames).map_err(wasm_error)?;
        let events = match events {
            Some(events) => {
                decode_events(&mut self.events, events, frames, self.processor.config())?
            }
            None => &[],
        };
        audio.copy_to(&mut self.input_f32[..frames]);
        self.processor
            .process_mono_in_place_f32(&mut self.input_f32[..frames], events)
            .map_err(wasm_error)?;
        audio.copy_from(&self.input_f32[..frames]);
        Ok(())
    }

    /// Processes `frames` samples from `inputF32Ptr` into `leftF32Ptr` and
    /// `rightF32Ptr`.
    ///
    /// `frames` must be an integer in `0..=maxBlockFrames`. Input quantization,
    /// the output scale, timed events and drain cancellation match
    /// [`Processor::process_planar_f32`]. If you pass `events`, recheck
    /// `memory.buffer` before you read the output views.
    ///
    /// # Errors
    ///
    /// If `frames` is not an integer in `0..=maxBlockFrames`, or if an event is
    /// not valid, this method throws. All checks finish before the buffers or
    /// the DSP state change.
    #[wasm_bindgen(js_name = processF32InPlace)]
    pub fn process_f32_in_place(
        &mut self,
        frames: f64,
        events: Option<Ts<BlockEvents>>,
    ) -> Result<(), JsError> {
        let frames = self.check_frames(frames)?;
        let events = match events {
            Some(events) => {
                decode_events(&mut self.events, events, frames, self.processor.config())?
            }
            None => &[],
        };
        self.processor
            .process_planar_f32(
                &self.input_f32[..frames],
                &mut self.left_f32[..frames],
                &mut self.right_f32[..frames],
                events,
            )
            .map_err(wasm_error)?;
        Ok(())
    }

    /// Replaces `frames` samples at `inputF32Ptr` with the mono `f32` downmix.
    ///
    /// `frames` must be an integer in `0..=maxBlockFrames`. Input quantization,
    /// the output scale, peak measurements, events and drain cancellation match
    /// [`Processor::process_mono_in_place_f32`]. If you pass `events`, recheck
    /// `memory.buffer` before you read the output view.
    ///
    /// # Errors
    ///
    /// If `frames` is not an integer in `0..=maxBlockFrames`, or if an event is
    /// not valid, this method throws. All checks finish before the buffer or
    /// the DSP state changes.
    #[wasm_bindgen(js_name = processMonoF32InPlace)]
    pub fn process_mono_f32_in_place(
        &mut self,
        frames: f64,
        events: Option<Ts<BlockEvents>>,
    ) -> Result<(), JsError> {
        let frames = self.check_frames(frames)?;
        let events = match events {
            Some(events) => {
                decode_events(&mut self.events, events, frames, self.processor.config())?
            }
            None => &[],
        };
        self.processor
            .process_mono_in_place_f32(&mut self.input_f32[..frames], events)
            .map_err(wasm_error)?;
        Ok(())
    }

    /// Starts a finite tail budget and returns its frame count as a number.
    ///
    /// Call this method one time after the final input block. Then call a drain
    /// method until the call returns zero. Every call that returns positive
    /// frames keeps the feedback and the telemetry of that block. Completion
    /// resets the processor on the next non-empty call that returns zero.
    /// Another call starts the full budget again, and it does not clear the
    /// histories.
    #[wasm_bindgen(js_name = beginDrain)]
    pub fn begin_drain(&mut self) -> usize {
        self.processor.begin_drain()
    }

    /// Returns the finite tail budget for the current configuration and active
    /// stage transitions.
    ///
    /// This value includes active Alien ramps, reverb mode fades and reverb
    /// bypass tails. It is not the number of drain frames that are left.
    #[wasm_bindgen(js_name = tailFrames)]
    pub fn tail_frames(&self) -> usize {
        self.processor.tail_frames()
    }

    /// Renders stereo tail frames into `Int16Array` buffers of equal length.
    ///
    /// The method returns the number of rendered frames and fills the unused
    /// output with zeros. Every call that returns positive frames keeps the
    /// feedback and the telemetry of that block. After the last tail frames,
    /// the next non-empty call returns zero and resets the processor. Before a
    /// drain starts or after that reset, the method returns zero. Empty arrays
    /// do not use the budget and do not finish the drain.
    ///
    /// # Errors
    ///
    /// The method throws if the channel lengths are not equal or if a block is
    /// larger than `maxBlockFrames`. After an error, both output arrays and the
    /// drain state do not change.
    pub fn drain(&mut self, left: &Int16Array, right: &Int16Array) -> Result<usize, JsError> {
        let frames = left.length() as usize;
        Error::check_length(frames, right.length() as usize).map_err(wasm_error)?;
        self.processor.check_block(frames).map_err(wasm_error)?;
        let count = self
            .processor
            .drain_planar(&mut self.left[..frames], &mut self.right[..frames])
            .map_err(wasm_error)?;
        left.copy_from(&self.left[..frames]);
        right.copy_from(&self.right[..frames]);
        Ok(count)
    }

    /// Renders a mono tail block in `audio` and returns its frame count.
    ///
    /// The method mixes each stereo tail frame to mono and fills the unused
    /// output with zeros. Peak feedback and telemetry measure the mono signal
    /// after the mono downmix. Every call that returns positive frames keeps
    /// the feedback and the telemetry of that block. Empty arrays do not use
    /// the budget and do not finish the drain. Completion resets the processor
    /// on the next non-empty call that returns zero. Before a drain starts or
    /// after that reset, the method returns zero.
    ///
    /// # Errors
    ///
    /// If the block is larger than `maxBlockFrames`, this method throws before
    /// the output or the state changes.
    #[wasm_bindgen(js_name = drainMono)]
    pub fn drain_mono(&mut self, audio: &Int16Array) -> Result<usize, JsError> {
        let frames = audio.length() as usize;
        self.processor.check_block(frames).map_err(wasm_error)?;
        let count = self
            .processor
            .drain_mono(&mut self.input[..frames])
            .map_err(wasm_error)?;
        audio.copy_from(&self.input[..frames]);
        Ok(count)
    }

    /// Renders stereo tail frames into `Float32Array` buffers of equal length.
    ///
    /// Each rendered sample is in `-32767 / 32768..=32767 / 32768`, and unused
    /// output frames get `0`. The return values, empty arrays and completion
    /// are the same as for `drain`.
    ///
    /// # Errors
    ///
    /// The method throws if the channel lengths are not equal or if a block is
    /// larger than `maxBlockFrames`. After an error, both output arrays and the
    /// drain state do not change.
    #[wasm_bindgen(js_name = drainF32)]
    pub fn drain_f32(
        &mut self,
        left: &Float32Array,
        right: &Float32Array,
    ) -> Result<usize, JsError> {
        let frames = left.length() as usize;
        Error::check_length(frames, right.length() as usize).map_err(wasm_error)?;
        self.processor.check_block(frames).map_err(wasm_error)?;
        let count = self
            .processor
            .drain_planar_f32(&mut self.left_f32[..frames], &mut self.right_f32[..frames])
            .map_err(wasm_error)?;
        left.copy_from(&self.left_f32[..frames]);
        right.copy_from(&self.right_f32[..frames]);
        Ok(count)
    }

    /// Renders a mono `Float32Array` tail block and returns its frame count.
    ///
    /// The method fills the unused output with `0`. The downmix, the `1 / 32768`
    /// output division and the peak measurements are the same as for
    /// `processMonoF32`. The return values, empty arrays and completion are the
    /// same as for `drain`.
    ///
    /// # Errors
    ///
    /// If the block is larger than `maxBlockFrames`, this method throws before
    /// the output or the state changes.
    #[wasm_bindgen(js_name = drainMonoF32)]
    pub fn drain_mono_f32(&mut self, audio: &Float32Array) -> Result<usize, JsError> {
        let frames = audio.length() as usize;
        self.processor.check_block(frames).map_err(wasm_error)?;
        let count = self
            .processor
            .drain_mono_f32(&mut self.input_f32[..frames])
            .map_err(wasm_error)?;
        audio.copy_from(&self.input_f32[..frames]);
        Ok(count)
    }

    /// Renders up to `frames` stereo tail frames into `leftF32Ptr` and
    /// `rightF32Ptr`.
    ///
    /// `frames` must be an integer in `0..=maxBlockFrames`. The method returns
    /// the rendered frame count and fills unused frames up to `frames` with
    /// `0.0`. Empty blocks and drain completion match `drain`.
    ///
    /// # Errors
    ///
    /// If `frames` is not an integer in `0..=maxBlockFrames`, this method
    /// throws. On error, the output buffers and the drain state do not change.
    #[wasm_bindgen(js_name = drainF32InPlace)]
    pub fn drain_f32_in_place(&mut self, frames: f64) -> Result<usize, JsError> {
        let frames = self.check_frames(frames)?;
        self.processor
            .drain_planar_f32(&mut self.left_f32[..frames], &mut self.right_f32[..frames])
            .map_err(wasm_error)
    }

    /// Renders up to `frames` mono tail frames into `inputF32Ptr` and returns
    /// their count.
    ///
    /// `frames` must be an integer in `0..=maxBlockFrames`. The method fills
    /// unused samples up to `frames` with `0.0`. The downmix, the output scale,
    /// empty blocks and drain completion match `drainMono`.
    ///
    /// # Errors
    ///
    /// If `frames` is not an integer in `0..=maxBlockFrames`, this method
    /// throws. On error, the output buffer and the drain state do not change.
    #[wasm_bindgen(js_name = drainMonoF32InPlace)]
    pub fn drain_mono_f32_in_place(&mut self, frames: f64) -> Result<usize, JsError> {
        let frames = self.check_frames(frames)?;
        self.processor
            .drain_mono_f32(&mut self.input_f32[..frames])
            .map_err(wasm_error)
    }

    /// Returns a new feedback object and does not clear the peak window.
    ///
    /// `processedFrames` is a `bigint`, so its 64-bit count stays exact.
    /// `latencyFrames` is a number. See `Feedback` for each measurement.
    ///
    /// `targetMidiNote` is `undefined` in these cases, which are also the
    /// cases where `voiced` is `false`:
    ///
    /// - The kept pitch estimate is unvoiced. This includes the time before
    ///   the first detection and after a reset or a drain completion.
    /// - The estimated period is outside the active `vocalRange` preset or the
    ///   custom `minFrequencyHz` and `maxFrequencyHz` bounds.
    ///
    /// # Errors
    ///
    /// If the conversion to a JavaScript object fails, this method throws.
    pub fn feedback(&self) -> Result<Ts<Feedback>, JsError> {
        self.processor.feedback().into_ts().map_err(ts_error)
    }

    /// Returns the feedback and clears only the peak window.
    ///
    /// The other feedback fields and all audio histories do not change.
    ///
    /// # Errors
    ///
    /// If the conversion to a JavaScript object fails, this method throws. The
    /// method clears the peak only after it successfully makes a feedback
    /// object.
    #[wasm_bindgen(js_name = takeFeedback)]
    pub fn take_feedback(&mut self) -> Result<Ts<Feedback>, JsError> {
        let feedback = self.processor.feedback().into_ts().map_err(ts_error)?;
        self.processor.take_feedback();
        Ok(feedback)
    }

    /// Returns which choir, harmony and reverb controls change the audio in
    /// the active configuration.
    ///
    /// A `false` flag means that the related control makes no sample change in
    /// the active voice, stereo, harmony, channel map, formant or reverb
    /// settings. The audio state does not change.
    ///
    /// # Errors
    ///
    /// If the conversion to a JavaScript object fails, this method throws.
    #[wasm_bindgen(js_name = controlActivity)]
    pub fn control_activity(&self) -> Result<Ts<ControlActivity>, JsError> {
        self.processor
            .control_activity()
            .into_ts()
            .map_err(ts_error)
    }

    /// Returns a new telemetry object and does not clear its peak windows.
    ///
    /// The telemetry is for meters and displays. It gives the pitch, the
    /// active voice ratios and gains, the peaks, the clarity and the effect
    /// state. `voiceRatios` and `voiceGains` are `Float32Array` values of
    /// length `voiceCount`. If `voiced` is `false`, `targetMidiNote` is
    /// `undefined`. `processedFrames` is a `bigint`. See `Telemetry` for each
    /// measurement.
    ///
    /// # Errors
    ///
    /// If the conversion to a JavaScript object fails, this method throws.
    pub fn telemetry(&self) -> Result<Ts<Telemetry>, JsError> {
        Ok(serialize_telemetry(&self.processor.telemetry()))
    }

    /// Returns the telemetry and clears only its three peak windows.
    ///
    /// The peak window of the feedback and all audio histories do not change.
    ///
    /// # Errors
    ///
    /// If the conversion to a JavaScript object fails, this method throws. The
    /// method clears the peaks only after it successfully makes a telemetry
    /// object.
    #[wasm_bindgen(js_name = takeTelemetry)]
    pub fn take_telemetry(&mut self) -> Result<Ts<Telemetry>, JsError> {
        let telemetry = serialize_telemetry(&self.processor.telemetry());
        self.processor.take_telemetry();
        Ok(telemetry)
    }

    /// Writes the formant envelopes of the current lead vocal-tract model into
    /// two `Float32Array` buffers of equal length.
    ///
    /// `input` gets the vocal-tract envelope that the LPC analysis found.
    /// `output` gets the lead (slot 0) synthesis envelope after
    /// [`crate::FormantConfig::width`] and [`crate::FormantConfig::stretch`].
    /// It does not include [`crate::HarmonyConfig::voice_formant_width`] or
    /// [`crate::HarmonyConfig::voice_formant_stretch`].
    ///
    /// Point `k` of `n` is at the frequency `maxFrequencyHz * k / (n - 1)`.
    /// The values are linear magnitudes with no absolute level. Scale them for
    /// a display.
    ///
    /// `maxFrequencyHz` must be finite, more than zero and not more than half
    /// of the sample rate. If the sample rate is above the internal core rate,
    /// the method writes zero for frequencies above half of the core rate.
    ///
    /// The method returns `true` if the envelopes are valid. It returns
    /// `false` and fills the two arrays with zeros if the formant stage is
    /// disabled or if the current model has no synthesis filter. The audio
    /// does not change.
    ///
    /// The class keeps a buffer for the points. Only the first call and a
    /// call with more points than before reserve memory.
    ///
    /// # Errors
    ///
    /// The method throws if the array lengths are not equal, if the frequency
    /// is not valid or if the reservation of the buffer fails. The arrays
    /// then do not change.
    #[wasm_bindgen(js_name = formantEnvelope)]
    pub fn formant_envelope(
        &mut self,
        #[wasm_bindgen(js_name = maxFrequencyHz)] max_frequency_hz: f32,
        input: &Float32Array,
        output: &Float32Array,
    ) -> Result<bool, JsError> {
        let points = input.length() as usize;
        // Check before the buffers become longer for a call that cannot succeed.
        let key = self
            .processor
            .envelope_key(max_frequency_hz, points, output.length() as usize)
            .map_err(wasm_error)?;
        if let Some((cached, valid)) = self.envelope_cache {
            if cached == key {
                input.copy_from(&self.envelope_input[..points]);
                output.copy_from(&self.envelope_output[..points]);
                return Ok(valid);
            }
        }
        let analysis = envelope_buffer(&mut self.envelope_input, points)?;
        let synthesis = envelope_buffer(&mut self.envelope_output, points)?;
        self.envelope_cache = None;
        let valid = self
            .processor
            .formant_envelope(max_frequency_hz, analysis, synthesis)
            .map_err(wasm_error)?;
        self.envelope_cache = Some((key, valid));
        input.copy_from(&self.envelope_input[..points]);
        output.copy_from(&self.envelope_output[..points]);
        Ok(valid)
    }

    /// Resets all audio histories, filter memories, MIDI state, peak windows
    /// and the frame count, as the native processor does.
    ///
    /// The method clears all correction keys, loads the configured correction
    /// notes again and starts the random stream again from `randomSeed`. It
    /// cancels any active drain. The preparation, the active configuration and
    /// `formantGeneration` in the telemetry do not change. After this call,
    /// the instance gives the same PCM output as a new `Tunelet` with the same
    /// configuration.
    pub fn reset(&mut self) {
        self.processor.reset();
    }

    /// Validates a JavaScript frame count before buffer slices or DSP state
    /// change.
    fn check_frames(&self, frames: f64) -> Result<usize, JsError> {
        if !(0.0..=f64::from(u32::MAX)).contains(&frames) || frames.fract() != 0.0 {
            return Err(JsError::new("frames must be an integer in 0..=4294967295"));
        }
        let frames = frames as usize;
        self.processor.check_block(frames).map_err(wasm_error)?;
        Ok(frames)
    }
}

/// Copies and validates `(offset, packedMessage)` word pairs from `midi`
/// before the audio or the state changes.
///
/// The function rejects an odd word count before it reserves memory or copies
/// data.
fn decode_midi_words<'a>(
    buffer: &'a mut Vec<u32>,
    midi: &Uint32Array,
    frames: usize,
) -> Result<ValidatedPackedMidi<'a, [u32; 2]>, JsError> {
    let words = midi.length() as usize;
    if !words.is_multiple_of(2) {
        return Err(JsError::new("midi length must be even"));
    }
    if buffer.len() < words {
        buffer.try_reserve_exact(words - buffer.len())?;
        buffer.resize(words, 0);
    }
    let slice = &mut buffer[..words];
    if words != 0 {
        midi.copy_to(slice);
    }
    let pairs = slice.as_chunks::<2>().0;
    ValidatedPackedMidi::new(pairs, frames).map_err(wasm_error)
}

/// One cached `ParameterControl` discriminant and its constructor.
struct ParameterKey<T> {
    name: JsValue,
    field: &'static str,
    make: fn(T) -> ParameterControl,
}

impl<T> ParameterKey<T> {
    /// Allocates one cached discriminant key and stores its constructor.
    fn new(name: &'static str, field: &'static str, make: fn(T) -> ParameterControl) -> Self {
        Self {
            name: JsValue::from_str(name),
            field,
            make,
        }
    }
}

/// The cached property keys and variant names for JavaScript events.
struct EventKeys {
    offset: JsValue,
    event: JsValue,
    kind: JsValue,
    value: JsValue,
    channel: JsValue,
    note: JsValue,
    velocity: JsValue,
    held: JsValue,
    midi: JsValue,
    correction_midi: JsValue,
    output_gain: JsValue,
    mix: JsValue,
    bypass: JsValue,
    parameter: JsValue,
    reset: JsValue,
    configure: JsValue,
    patch: JsValue,
    resynthesis: JsValue,
    punch: JsValue,
    warm: JsValue,
    alien: JsValue,
    reverb: JsValue,
    note_on: JsValue,
    note_off: JsValue,
    pitch_bend: JsValue,
    sustain_pedal: JsValue,
    all_notes_off: JsValue,
    f32_parameters: [ParameterKey<f32>; 27],
    u8_parameters: [ParameterKey<u8>; 2],
}

impl EventKeys {
    /// Allocates the property keys and variant names one time for this thread.
    fn new() -> Self {
        Self {
            offset: JsValue::from_str("offset"),
            event: JsValue::from_str("event"),
            kind: JsValue::from_str("type"),
            value: JsValue::from_str("value"),
            channel: JsValue::from_str("channel"),
            note: JsValue::from_str("note"),
            velocity: JsValue::from_str("velocity"),
            held: JsValue::from_str("held"),
            midi: JsValue::from_str("midi"),
            correction_midi: JsValue::from_str("correctionMidi"),
            output_gain: JsValue::from_str("outputGain"),
            mix: JsValue::from_str("mix"),
            bypass: JsValue::from_str("bypass"),
            parameter: JsValue::from_str("parameter"),
            reset: JsValue::from_str("reset"),
            configure: JsValue::from_str("configure"),
            patch: JsValue::from_str("patch"),
            resynthesis: JsValue::from_str("resynthesis"),
            punch: JsValue::from_str("punch"),
            warm: JsValue::from_str("warm"),
            alien: JsValue::from_str("alien"),
            reverb: JsValue::from_str("reverb"),
            note_on: JsValue::from_str("noteOn"),
            note_off: JsValue::from_str("noteOff"),
            pitch_bend: JsValue::from_str("pitchBend"),
            sustain_pedal: JsValue::from_str("sustainPedal"),
            all_notes_off: JsValue::from_str("allNotesOff"),
            f32_parameters: [
                ParameterKey::new(
                    "punchGainDb",
                    "punchGainDb value",
                    ParameterControl::PunchGainDb,
                ),
                ParameterKey::new(
                    "punchImpact",
                    "punchImpact value",
                    ParameterControl::PunchImpact,
                ),
                ParameterKey::new(
                    "punchCeilingDb",
                    "punchCeilingDb value",
                    ParameterControl::PunchCeilingDb,
                ),
                ParameterKey::new(
                    "punchAttackMs",
                    "punchAttackMs value",
                    ParameterControl::PunchAttackMs,
                ),
                ParameterKey::new(
                    "warmDriveDb",
                    "warmDriveDb value",
                    ParameterControl::WarmDriveDb,
                ),
                ParameterKey::new(
                    "pitchThreshold",
                    "pitchThreshold value",
                    ParameterControl::PitchThreshold,
                ),
                ParameterKey::new("retuneMs", "retuneMs value", ParameterControl::RetuneMs),
                ParameterKey::new("humanize", "humanize value", ParameterControl::Humanize),
                ParameterKey::new("flexTune", "flexTune value", ParameterControl::FlexTune),
                ParameterKey::new(
                    "pitchRatio",
                    "pitchRatio value",
                    ParameterControl::PitchRatio,
                ),
                ParameterKey::new(
                    "formantWidth",
                    "formantWidth value",
                    ParameterControl::FormantWidth,
                ),
                ParameterKey::new(
                    "formantStretch",
                    "formantStretch value",
                    ParameterControl::FormantStretch,
                ),
                ParameterKey::new(
                    "formantAspirationMix",
                    "formantAspirationMix value",
                    ParameterControl::FormantAspirationMix,
                ),
                ParameterKey::new(
                    "formantAspirationCutoffHz",
                    "formantAspirationCutoffHz value",
                    ParameterControl::FormantAspirationCutoffHz,
                ),
                ParameterKey::new(
                    "choirDetune",
                    "choirDetune value",
                    ParameterControl::ChoirDetune,
                ),
                ParameterKey::new(
                    "choirDelay",
                    "choirDelay value",
                    ParameterControl::ChoirDelay,
                ),
                ParameterKey::new(
                    "choirSpreadPercent",
                    "choirSpreadPercent value",
                    ParameterControl::ChoirSpreadPercent,
                ),
                ParameterKey::new(
                    "harmonyRegisterPercent",
                    "harmonyRegisterPercent value",
                    ParameterControl::HarmonyRegisterPercent,
                ),
                ParameterKey::new(
                    "harmonyVoicingSpreadPercent",
                    "harmonyVoicingSpreadPercent value",
                    ParameterControl::HarmonyVoicingSpreadPercent,
                ),
                ParameterKey::new(
                    "harmonyPortamentoMs",
                    "harmonyPortamentoMs value",
                    ParameterControl::HarmonyPortamentoMs,
                ),
                ParameterKey::new(
                    "harmonyGain",
                    "harmonyGain value",
                    ParameterControl::HarmonyGain,
                ),
                ParameterKey::new(
                    "harmonicModulation",
                    "harmonicModulation value",
                    ParameterControl::HarmonicModulation,
                ),
                ParameterKey::new("dryMix", "dryMix value", ParameterControl::DryMix),
                ParameterKey::new("reverbMix", "reverbMix value", ParameterControl::ReverbMix),
                ParameterKey::new(
                    "reverbDiffusion",
                    "reverbDiffusion value",
                    ParameterControl::ReverbDiffusion,
                ),
                ParameterKey::new(
                    "reverbDecay",
                    "reverbDecay value",
                    ParameterControl::ReverbDecay,
                ),
                ParameterKey::new(
                    "reverbBrightnessHz",
                    "reverbBrightnessHz value",
                    ParameterControl::ReverbBrightnessHz,
                ),
            ],
            u8_parameters: [
                ParameterKey::new(
                    "choirVoices",
                    "choirVoices value",
                    ParameterControl::ChoirVoices,
                ),
                ParameterKey::new(
                    "harmonyVoices",
                    "harmonyVoices value",
                    ParameterControl::HarmonyVoices,
                ),
            ],
        }
    }
}

thread_local! {
    static EVENT_KEYS: EventKeys = EventKeys::new();
}

/// Decodes and validates the block controls before the audio or the state
/// changes.
///
/// The function clears `buffer` and uses its capacity again. Only a call with
/// more events than the current capacity reserves more space.
fn decode_events(
    buffer: &mut Vec<TimedEvent>,
    events: Ts<BlockEvents>,
    frames: usize,
    config: ProcessorConfig,
) -> Result<&[TimedEvent], JsError> {
    let value = JsValue::from(events);
    let Some(array) = value.dyn_ref::<Array>() else {
        return Err(JsError::new("events must be an Array"));
    };
    buffer.clear();
    let count = array.length();
    if count > 0 {
        buffer.try_reserve(count as usize)?;
        EVENT_KEYS.with(|keys| -> Result<(), JsError> {
            for index in 0..count {
                buffer.push(decode_timed_event(&array.get(index), keys)?);
            }
            Ok(())
        })?;
    }
    ValidatedEvents::new(buffer, frames, config).map_err(wasm_error)?;
    Ok(buffer)
}

/// Decodes one JavaScript object into a `TimedEvent`.
fn decode_timed_event(item: &JsValue, keys: &EventKeys) -> Result<TimedEvent, JsError> {
    let offset = decode_offset(&get_property(item, &keys.offset)?)?;
    let event = decode_control_event(&get_property(item, &keys.event)?, keys)?;
    Ok(TimedEvent { offset, event })
}

/// Decodes one `ControlEvent` from its cached discriminant.
fn decode_control_event(event: &JsValue, keys: &EventKeys) -> Result<ControlEvent, JsError> {
    let kind = get_property(event, &keys.kind)?;
    if kind == keys.midi {
        let value = get_property(event, &keys.value)?;
        Ok(ControlEvent::Midi(decode_midi_event(&value, keys)?))
    } else if kind == keys.correction_midi {
        let value = get_property(event, &keys.value)?;
        Ok(ControlEvent::CorrectionMidi(decode_midi_event(
            &value, keys,
        )?))
    } else if kind == keys.output_gain {
        let value = get_property(event, &keys.value)?;
        Ok(ControlEvent::OutputGain(decode_f32(
            &value,
            "outputGain value",
        )?))
    } else if kind == keys.mix {
        let value = get_property(event, &keys.value)?;
        Ok(ControlEvent::Mix(decode_f32(&value, "mix value")?))
    } else if kind == keys.bypass {
        let value = get_property(event, &keys.value)?;
        let Some(bypass) = value.as_bool() else {
            return Err(JsError::new("bypass value must be a boolean"));
        };
        Ok(ControlEvent::Bypass(bypass))
    } else if kind == keys.parameter {
        let value = get_property(event, &keys.value)?;
        Ok(ControlEvent::Parameter(decode_parameter_control(
            &value, keys,
        )?))
    } else if kind == keys.reset {
        let value = get_property(event, &keys.value)?;
        if !value.is_undefined() && !value.is_null() {
            return Err(JsError::new("reset event must not have a value"));
        }
        Ok(ControlEvent::Reset)
    } else if kind == keys.configure {
        let value = get_property(event, &keys.value)?;
        Ok(ControlEvent::Configure(decode_stage(value)?))
    } else if kind == keys.patch {
        let value = get_property(event, &keys.value)?;
        Ok(ControlEvent::Patch(decode_stage(value)?))
    } else if kind == keys.resynthesis {
        let value = get_property(event, &keys.value)?;
        Ok(ControlEvent::Resynthesis(decode_stage(value)?))
    } else if kind == keys.punch {
        let value = get_property(event, &keys.value)?;
        Ok(ControlEvent::Punch(decode_stage(value)?))
    } else if kind == keys.warm {
        let value = get_property(event, &keys.value)?;
        Ok(ControlEvent::Warm(decode_stage(value)?))
    } else if kind == keys.alien {
        let value = get_property(event, &keys.value)?;
        Ok(ControlEvent::Alien(decode_stage(value)?))
    } else if kind == keys.reverb {
        let value = get_property(event, &keys.value)?;
        Ok(ControlEvent::Reverb(decode_stage(value)?))
    } else {
        Err(JsError::new("event type is absent or unknown"))
    }
}

/// Decodes one stage configuration object for a timed event.
fn decode_stage<T: serde::de::DeserializeOwned>(value: JsValue) -> Result<T, JsError> {
    serde_wasm_bindgen::from_value(value).map_err(|error| {
        let message = clean_type_names(&error.to_string());
        let message = message.strip_prefix("Error: ").unwrap_or(&message);
        JsError::new(message)
    })
}

/// Converts a dotted `snake_case` field path into a `camelCase` JavaScript
/// property path.
fn format_js_field(field: &str) -> String {
    let mut result = String::with_capacity(field.len());
    let mut upper_next = false;
    for ch in field.chars() {
        if ch == '_' {
            upper_next = true;
        } else if upper_next {
            result.push(ch.to_ascii_uppercase());
            upper_next = false;
        } else {
            result.push(ch);
        }
    }
    result
}

/// Formats a `ConfigProblem` with `camelCase` JavaScript property paths.
fn format_js_config_problem(problem: ConfigProblem) -> String {
    match problem {
        ConfigProblem::Unordered { other } => {
            let other = format_js_field(other);
            format!("must be below {other}")
        }
        other => other.to_string(),
    }
}

/// Converts a native `Error` into a `JsError` with `camelCase` JavaScript
/// property paths.
fn wasm_error(error: Error) -> JsError {
    let message = match error {
        Error::InvalidConfig { field, problem } => {
            let path = format_js_field(field);
            let detail = format_js_config_problem(problem);
            format!("invalid config: {path} {detail}")
        }
        Error::InvalidEvent {
            index,
            problem: EventProblem::Config { field, problem },
        } => {
            let path = format_js_field(field);
            let detail = format_js_config_problem(problem);
            format!("event {index}: {path} {detail}")
        }
        other => other.to_string(),
    };
    JsError::new(&message)
}

/// Replaces internal Rust type paths with public TypeScript names.
fn clean_type_names(text: &str) -> String {
    let text = text.replace("tunelet::wasm::BlockEvents", "TimedEvent[]");
    let mut output = String::with_capacity(text.len());
    let mut rest = text.as_str();
    while let Some(start) = rest.find("tunelet::") {
        output.push_str(&rest[..start]);
        let after_crate = &rest[start + "tunelet::".len()..];
        let end = after_crate
            .find(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_' && ch != ':')
            .unwrap_or(after_crate.len());
        let path = &after_crate[..end];
        let type_name = path.rsplit("::").next().unwrap_or(path);
        output.push_str(type_name);
        rest = &after_crate[end..];
    }
    output.push_str(rest);
    output
}

/// Converts a `tsify` error into a `JsError` with public TypeScript names.
fn ts_error(error: tsify::Error) -> JsError {
    let message = clean_type_names(&error.to_string()).replace(": Error: ", ": ");
    JsError::new(&message)
}

/// Decodes one `MidiEvent` object from its cached discriminant.
fn decode_midi_event(value: &JsValue, keys: &EventKeys) -> Result<MidiEvent, JsError> {
    let kind = get_property(value, &keys.kind)?;
    if kind == keys.note_on {
        let channel = decode_u8(&get_property(value, &keys.channel)?, "MIDI channel")?;
        let note = decode_u8(&get_property(value, &keys.note)?, "MIDI note")?;
        let velocity = decode_u8(&get_property(value, &keys.velocity)?, "MIDI velocity")?;
        Ok(MidiEvent::NoteOn {
            channel,
            note,
            velocity,
        })
    } else if kind == keys.note_off {
        let channel = decode_u8(&get_property(value, &keys.channel)?, "MIDI channel")?;
        let note = decode_u8(&get_property(value, &keys.note)?, "MIDI note")?;
        Ok(MidiEvent::NoteOff { channel, note })
    } else if kind == keys.pitch_bend {
        let channel = decode_u8(&get_property(value, &keys.channel)?, "MIDI channel")?;
        let bend = decode_i16(&get_property(value, &keys.value)?, "MIDI pitch bend")?;
        Ok(MidiEvent::PitchBend {
            channel,
            value: bend,
        })
    } else if kind == keys.sustain_pedal {
        let channel = decode_u8(&get_property(value, &keys.channel)?, "MIDI channel")?;
        let held = decode_bool(&get_property(value, &keys.held)?, "MIDI sustain held")?;
        Ok(MidiEvent::SustainPedal { channel, held })
    } else if kind == keys.all_notes_off {
        Ok(MidiEvent::AllNotesOff)
    } else {
        Err(JsError::new("MIDI event type is absent or unknown"))
    }
}

/// Decodes one `ParameterControl` object from its cached discriminant.
fn decode_parameter_control(
    value: &JsValue,
    keys: &EventKeys,
) -> Result<ParameterControl, JsError> {
    let kind = get_property(value, &keys.kind)?;
    for entry in &keys.f32_parameters {
        if kind == entry.name {
            let raw = get_property(value, &keys.value)?;
            return Ok((entry.make)(decode_f32(&raw, entry.field)?));
        }
    }
    for entry in &keys.u8_parameters {
        if kind == entry.name {
            let raw = get_property(value, &keys.value)?;
            return Ok((entry.make)(decode_u8(&raw, entry.field)?));
        }
    }
    Err(JsError::new("parameter event type is absent or unknown"))
}

/// Reads a property from a JavaScript object and converts any exception.
fn get_property(target: &JsValue, key: &JsValue) -> Result<JsValue, JsError> {
    Reflect::get(target, key).map_err(|err| match err.dyn_ref::<js_sys::Error>() {
        Some(error) => JsError::new(&String::from(error.message())),
        None => JsError::new("event must be an object"),
    })
}

/// Converts a JavaScript number into a valid wasm32 frame offset.
fn decode_offset(value: &JsValue) -> Result<usize, JsError> {
    let Some(number) = value.as_f64() else {
        return Err(JsError::new(
            "event offset must be an integer in 0..=4294967295",
        ));
    };
    if !(0.0..=f64::from(u32::MAX)).contains(&number) || number.fract() != 0.0 {
        return Err(JsError::new(
            "event offset must be an integer in 0..=4294967295",
        ));
    }
    Ok(number as usize)
}

/// Converts a JavaScript number into an `f32` scalar.
fn decode_f32(value: &JsValue, field: &str) -> Result<f32, JsError> {
    let Some(number) = value.as_f64() else {
        return Err(JsError::new(&format!("{field} must be a number")));
    };
    Ok(number as f32)
}

/// Converts a JavaScript number into a `u8` integer.
fn decode_u8(value: &JsValue, field: &str) -> Result<u8, JsError> {
    let Some(number) = value.as_f64() else {
        return Err(JsError::new(&format!(
            "{field} must be an integer in 0..=255"
        )));
    };
    if !(0.0..=255.0).contains(&number) || number.fract() != 0.0 {
        return Err(JsError::new(&format!(
            "{field} must be an integer in 0..=255"
        )));
    }
    Ok(number as u8)
}

/// Converts a JavaScript number into an `i16` integer.
fn decode_i16(value: &JsValue, field: &str) -> Result<i16, JsError> {
    let Some(number) = value.as_f64() else {
        return Err(JsError::new(&format!(
            "{field} must be an integer in -32768..=32767"
        )));
    };
    if !(-32768.0..=32767.0).contains(&number) || number.fract() != 0.0 {
        return Err(JsError::new(&format!(
            "{field} must be an integer in -32768..=32767"
        )));
    }
    Ok(number as i16)
}

/// Converts a JavaScript value into a `bool`.
fn decode_bool(value: &JsValue, field: &str) -> Result<bool, JsError> {
    value
        .as_bool()
        .ok_or_else(|| JsError::new(&format!("{field} must be a boolean")))
}

/// Returns the first `points` entries of a reusable envelope buffer. If the
/// buffer is shorter, it becomes `points` long first.
///
/// If the allocation fails, this function returns a JavaScript error. It does
/// not panic.
fn envelope_buffer(buffer: &mut Vec<f32>, points: usize) -> Result<&mut [f32], JsError> {
    if buffer.len() < points {
        buffer.try_reserve_exact(points - buffer.len())?;
        buffer.resize(points, 0.0);
    }
    Ok(&mut buffer[..points])
}

/// Allocates PCM storage that contains zeros.
///
/// If the capacity overflows or the allocation fails, this function returns a
/// JavaScript error. It does not panic.
fn pcm_buffer(frames: usize) -> Result<Vec<i16>, JsError> {
    let mut buffer = Vec::new();
    buffer.try_reserve_exact(frames)?;
    buffer.resize(frames, 0);
    Ok(buffer)
}

/// Allocates `f32` audio storage that contains zeros.
///
/// If the capacity overflows or the allocation fails, this function returns a
/// JavaScript error. It does not panic.
fn f32_buffer(frames: usize) -> Result<Vec<f32>, JsError> {
    let mut buffer = Vec::new();
    buffer.try_reserve_exact(frames)?;
    buffer.resize(frames, 0.0);
    Ok(buffer)
}

/// Serializes the bounded Wasm frame count as a JavaScript number.
///
/// The serializer of the feedback structure keeps its other counter, a `u64`,
/// as a `bigint`. This module compiles only for wasm32, where every `usize`
/// fits in a `u32`.
pub(crate) fn serialize_frame_count<S: serde::Serializer>(
    frames: &usize,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_u32(*frames as u32)
}

#[wasm_bindgen]
extern "C" {
    type JsTelemetry;

    #[wasm_bindgen(method, setter = processedFrames)]
    fn set_processed_frames(this: &JsTelemetry, value: u64);
    #[wasm_bindgen(method, setter = inputPeak)]
    fn set_input_peak(this: &JsTelemetry, value: f32);
    #[wasm_bindgen(method, setter = outputPeak)]
    fn set_output_peak(this: &JsTelemetry, value: &Array);
    #[wasm_bindgen(method, setter = reverbWetPeak)]
    fn set_reverb_wet_peak(this: &JsTelemetry, value: f32);
    #[wasm_bindgen(method, setter = resampleRatio)]
    fn set_resample_ratio(this: &JsTelemetry, value: f32);
    #[wasm_bindgen(method, setter = periodSamples)]
    fn set_period_samples(this: &JsTelemetry, value: f32);
    #[wasm_bindgen(method, setter = frequencyHz)]
    fn set_frequency_hz(this: &JsTelemetry, value: f32);
    #[wasm_bindgen(method, setter = targetMidiNote)]
    fn set_target_midi_note(this: &JsTelemetry, value: Option<f64>);
    #[wasm_bindgen(method, setter = voiced)]
    fn set_voiced(this: &JsTelemetry, value: bool);
    #[wasm_bindgen(method, setter = clarity)]
    fn set_clarity(this: &JsTelemetry, value: f32);
    #[wasm_bindgen(method, setter = tracking)]
    fn set_tracking(this: &JsTelemetry, value: bool);
    #[wasm_bindgen(method, setter = voiceCount)]
    fn set_voice_count(this: &JsTelemetry, value: u8);
    #[wasm_bindgen(method, setter = voiceRatios)]
    fn set_voice_ratios(this: &JsTelemetry, value: &Float32Array);
    #[wasm_bindgen(method, setter = voiceGains)]
    fn set_voice_gains(this: &JsTelemetry, value: &Float32Array);
    #[wasm_bindgen(method, setter = punchGain)]
    fn set_punch_gain(this: &JsTelemetry, value: f32);
    #[wasm_bindgen(method, setter = warmGain)]
    fn set_warm_gain(this: &JsTelemetry, value: f32);
    #[wasm_bindgen(method, setter = alienLoopFrames)]
    fn set_alien_loop_frames(this: &JsTelemetry, value: u32);
    #[wasm_bindgen(method, setter = alienPhaseFrames)]
    fn set_alien_phase_frames(this: &JsTelemetry, value: u32);
    #[wasm_bindgen(method, setter = formantGeneration)]
    fn set_formant_generation(this: &JsTelemetry, value: u32);
}

/// Copies a slice of `f32` values into a new `Float32Array` of equal length.
fn float32_array(values: &[f32]) -> Float32Array {
    let array = Float32Array::new_with_length(values.len() as u32);
    array.copy_from(values);
    array
}

/// Builds a JavaScript telemetry object with `Float32Array` slices for the
/// active voices.
fn telemetry_object(telemetry: &Telemetry) -> JsTelemetry {
    let object: JsTelemetry = Object::new().unchecked_into();
    let output_peak = Array::new();
    output_peak.set(0, JsValue::from_f64(f64::from(telemetry.output_peak[0])));
    output_peak.set(1, JsValue::from_f64(f64::from(telemetry.output_peak[1])));
    let ratios = float32_array(telemetry.active_voice_ratios());
    let gains = float32_array(telemetry.active_voice_gains());
    object.set_processed_frames(telemetry.processed_frames);
    object.set_input_peak(telemetry.input_peak);
    object.set_output_peak(&output_peak);
    object.set_reverb_wet_peak(telemetry.reverb_wet_peak);
    object.set_resample_ratio(telemetry.resample_ratio);
    object.set_period_samples(telemetry.period_samples);
    object.set_frequency_hz(telemetry.frequency_hz);
    object.set_target_midi_note(telemetry.target_midi_note.map(f64::from));
    object.set_voiced(telemetry.voiced);
    object.set_clarity(telemetry.clarity);
    object.set_tracking(telemetry.tracking);
    object.set_voice_count(telemetry.voice_count);
    object.set_voice_ratios(&ratios);
    object.set_voice_gains(&gains);
    object.set_punch_gain(telemetry.punch_gain);
    object.set_warm_gain(telemetry.warm_gain);
    object.set_alien_loop_frames(telemetry.alien_loop_frames);
    object.set_alien_phase_frames(telemetry.alien_phase_frames);
    object.set_formant_generation(telemetry.formant_generation);
    object
}

/// Wraps a `Telemetry` snapshot in its typed JavaScript handle.
fn serialize_telemetry(telemetry: &Telemetry) -> Ts<Telemetry> {
    Ts::new_unchecked(telemetry_object(telemetry).into())
}

impl Serialize for Telemetry {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let object = telemetry_object(self);
        tsify::serde_wasm_bindgen::preserve::serialize(&object, serializer)
    }
}

/// Copies a JavaScript `Float32Array` of at most 16 entries into a stack
/// array.
pub(crate) fn deserialize_voice_array<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<[f32; 16], D::Error> {
    let array: Float32Array = tsify::serde_wasm_bindgen::preserve::deserialize(deserializer)?;
    let length = array.length() as usize;
    if length > 16 {
        return Err(serde::de::Error::invalid_length(
            length,
            &"a Float32Array with at most 16 entries",
        ));
    }
    let mut values = [0.0; 16];
    array.copy_to(&mut values[..length]);
    Ok(values)
}
