//! A crate for vocal pitch correction, choir, harmony, formant control and effects.
//!
//! [`Processor`] changes mono signed 16-bit PCM into the same number of stereo
//! or mono frames. The sample rate is an integer in 8000..=192000 Hz. At rates
//! other than 44.1 kHz and 48 kHz, a fixed-point polyphase resampler converts
//! to and from the 44.1 kHz or 48 kHz core. The signal chain is
//! Punch → Warm → pitch tracking and resynthesis → Alien → reverb → output
//! gain → global mix → global bypass. The default configuration enables
//! chromatic pitch correction, one choir voice and a full wet mix. The
//! optional effects, the formant stage and the global bypass are disabled.
//!
//! # Preparing and configuring
//!
//! [`PrepareConfig`] sets the sample rate. It also sets the maximum number of
//! frames for one process call or one drain call. To make a
//! [`ProcessorConfig`], start from its default value or
//! [`ProcessorConfig::from_preset`] and change its public stage fields. Then
//! give it to [`Processor::new`]. All configuration ranges
//! are inclusive, unless the documentation tells you differently.
//! Floating-point controls must be finite.
//!
//! Validation also examines disabled stages and the controls of voice modes
//! that are not active.
//!
//! A configuration value is a copy. If you change it, the processor does not
//! change until [`Processor::set_config`], [`Processor::patch_config`] or a
//! configuration event applies it.
//! You can change settings between blocks, or at a frame offset with a
//! [`TimedEvent`]. To change the sample rate or the block limit, you
//! must make a new processor.
//!
//! # Audio and timed controls
//!
//! Each buffer layout has an `i16` method and an `f32` method:
//!
//! - [`Processor::process`] and [`Processor::process_f32`] write `[left, right]`
//!   frames.
//! - [`Processor::process_planar`] and [`Processor::process_planar_f32`] write
//!   separate channels.
//! - [`Processor::process_mono_in_place`] and
//!   [`Processor::process_mono_in_place_f32`] replace the input with the stereo
//!   downmix.
//!
//! [`Processor::drain`], [`Processor::drain_planar`] and
//! [`Processor::drain_mono`] have the equivalents [`Processor::drain_f32`],
//! [`Processor::drain_planar_f32`] and [`Processor::drain_mono_f32`].
//! These layouts do not depend on [`ResynthesisConfig::stereo_output`], which
//! controls voice panning. The `i16` output is clipped to `-32767..=32767`.
//! For `f32` calls, `NaN` input becomes `0`, and other values clamp to
//! `-1.0..=1.0`, multiply by `32767.0` and round to `-32767..=32767`. Each
//! `f32` output sample divides the clipped `i16` sample or downmix by
//! `32768.0`, and unused drain frames get `0.0`.
//!
//! An event applies before its selected frame. Offsets must be in the current
//! block and must not decrease. Events with equal offsets execute in slice
//! order. The processor validates the full block before it changes the output
//! or its state. Thus, an invalid last event also rejects the full call. An
//! empty block accepts no events.
//!
//! [`ControlEvent::Midi`] controls harmony. [`ControlEvent::CorrectionMidi`]
//! selects the correction pitch classes independently. For blocks that carry
//! only three-byte MIDI messages, [`PackedMidiEvent`] and
//! [`Processor::process_with_midi`], [`Processor::process_planar_with_midi`]
//! and [`Processor::process_mono_in_place_with_midi`] decode messages directly
//! through [`MidiEvent::from_bytes`]. The processor does not keep MIDI
//! controls in a queue after the current call.
//!
//! # Feedback, latency and lifecycle
//!
//! [`Processor::feedback`] gives the pitch, the correction ratio, the
//! accumulated output peak and the frame count.
//! [`Processor::take_feedback`] also clears the peak window. The pitch
//! reporting bounds change only the reports. They do not change the detection
//! or the audio signal. [`Processor::latency_frames`] gives the nominal
//! delay in host frames, which the dry path also uses. At 44.1 kHz and 48 kHz,
//! the delay is 1,593 frames in [`LatencyMode::Standard`] or 50 frames in
//! [`LatencyMode::LowLatency`]. Voice delays, pitch changes and effects have
//! their own timing.
//!
//! [`Processor::control_activity`] and [`ProcessorConfig::control_activity`]
//! give [`ControlActivity`], which shows the active choir, harmony and reverb
//! controls. [`Processor::telemetry`] gives data for meters and displays: the
//! pitch, the voice ratios and gains, the peaks, the clarity and the effect
//! state. In mono calls, the feedback and telemetry peaks measure the audio
//! after the downmix. [`Processor::take_telemetry`] also clears the peak
//! windows of the telemetry. [`Processor::formant_envelope`] writes the LPC
//! envelopes before and after the formant controls. These calls do not change
//! the audio.
//!
//! After the last input block, call [`Processor::begin_drain`] one time. Then
//! render drain blocks until a call returns zero. Each call fills the unused
//! output with zeros. The drain uses the finite budget from
//! [`Processor::tail_frames`] and mutes aspiration. It is not a silence
//! detector.
//!
//! Every drain call that returns frames keeps [`Feedback`] and [`Telemetry`]
//! for that block. After the last tail frames, the next non-empty drain call
//! returns zero and does the same reset as [`Processor::reset`]. Empty buffers
//! do not advance or finish the drain. A successful process call, a successful
//! configuration call or a reset cancels the drain.
//!
//! [`Processor::reset`] clears all audio histories, filter memories, MIDI
//! state, peak windows and the frame count, and starts the random stream again
//! from `random_seed`. The preparation, the configuration and
//! [`Telemetry::formant_generation`] do not change. Without memory allocation,
//! the processor then produces the same PCM output as [`Processor::new`].
//!
//! # Execution model
//!
//! Construction allocates the audio storage. After construction, the calls for
//! audio, controls, feedback, reset and drain do not allocate memory. They do
//! not acquire locks and do no I/O. Each processor owns its histories and its
//! random stream. Fixed-point arithmetic uses `i64` products, saturated
//! `i32` bounds and explicit quantization. If you change the order of the
//! arithmetic, the samples can change.
//!
//! The default build uses only safe Rust and has no dependencies.
//!
//! # WebAssembly
//!
//! To export JavaScript bindings and generated TypeScript definitions, enable
//! the optional `wasm` feature for `wasm32-unknown-unknown`. The binding owns
//! reusable `i16`, `f32`, event and packed MIDI buffers, and exposes fixed
//! `f32` pointers for in-place audio. Configuration conversion, event
//! conversion, initial buffer growth, feedback objects and errors cause more
//! allocation at the JavaScript boundary. Packed MIDI calls copy a
//! `Uint32Array` in one call and do not allocate after the buffer reserves
//! enough capacity.
//! Refer to the README for how to build the shared package for browsers and
//! Node.js.

#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![deny(rustdoc::broken_intra_doc_links)]
#![warn(unreachable_pub)]

mod config;
mod effects;
mod error;
mod events;
mod filter;
mod formant;
mod harmony;
mod lpc;
mod midi;
mod numeric;
mod pitch;
mod processor;
mod resample;
mod resynthesis;
mod scale;

#[cfg(all(feature = "wasm", target_arch = "wasm32"))]
pub mod wasm;

pub use config::{
    ratio_to_semitones, semitones_to_ratio, ControlActivity, PrepareConfig, Preset,
    ProcessorConfig, ProcessorConfigPatch, SampleRate,
};
pub use effects::alien::{AlienConfig, AlienConfigPatch};
pub use effects::punch::{PunchConfig, PunchConfigPatch};
pub use effects::reverb::{ReverbConfig, ReverbConfigPatch, ReverbMode};
pub use effects::warm::{WarmConfig, WarmConfigPatch};
pub use error::{ConfigProblem, Error, EventProblem};
pub use events::{ControlEvent, PackedMidiEvent, ParameterControl, TimedEvent};
pub use formant::{FormantConfig, FormantConfigPatch};
pub use harmony::{
    ChordDegree, ChordName, HarmonyConfig, HarmonyConfigPatch, HarmonyScale, HarmonySource,
    Inversion, MidiChannelMap, HARMONY_VOICES,
};
pub use midi::MidiEvent;
pub use pitch::{PitchConfig, PitchConfigPatch};
pub use processor::{Feedback, Processor, Telemetry};
pub use resynthesis::{
    CorrectionConfig, CorrectionConfigPatch, LatencyMode, MultiVoiceMode, ResynthesisConfig,
    ResynthesisConfigPatch,
};
pub use scale::{CorrectionMidiMode, CorrectionScale, NoteMask, PitchClass};
