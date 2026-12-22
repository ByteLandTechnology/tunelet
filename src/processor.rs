//! The processor: audio blocks, timed controls, host feedback and the tail.

use crate::effects::alien::Alien;
use crate::effects::punch::Punch;
use crate::effects::reverb::Reverb;
use crate::effects::warm::Warm;
use crate::events::{
    EventCursor, PackedMidiRecord, ValidatedEvent, ValidatedEvents, ValidatedPackedMidi,
};
use crate::numeric::fixed::{Fixed, Q14};
use crate::numeric::rng::RandomStream;
use crate::numeric::NumericContext;
use crate::resample::Resampler;
use crate::resynthesis::{self, Resynthesis};
use crate::{
    ControlActivity, ControlEvent, Error, PackedMidiEvent, ParameterControl, PrepareConfig,
    ProcessorConfig, ProcessorConfigPatch, SampleRate, TimedEvent,
};

/// The length in frames of the global bypass crossfade.
const BYPASS_FADE_FRAMES: u8 = 200;

/// Allocates the raw PCM delay buffer for the longest latency mode on the heap
/// one time.
fn prepare_dry() -> Box<[i16; resynthesis::LATENCY_FRAMES]> {
    vec![0_i16; resynthesis::LATENCY_FRAMES]
        .into_boxed_slice()
        .try_into()
        .unwrap_or_else(|_| unreachable!("prepared dry buffer length"))
}

/// Selects the output channel layout for the downmix and the peak meters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OutputLayout {
    /// Keeps the left and right channels and measures stereo peaks.
    Stereo,
    /// Downmixes the two channels and measures mono peaks.
    Mono,
}

/// The formant state and query parameters for [`Processor::formant_envelope`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(all(feature = "wasm", target_arch = "wasm32")),
    expect(dead_code, reason = "only WasmProcessor reads this cache key")
)]
pub(crate) struct EnvelopeKey {
    /// The active flag, the bank epoch, the stamp fields and the Q14 width.
    stamp: (bool, u64, u8, u8, u16, i32),
    /// The IEEE 754 bits of the validated upper frequency in hertz.
    max_frequency_bits: u32,
    /// The validated number of frequency bins in each slice.
    points: usize,
}

/// A prepared vocal processor with state, mono input and stereo synthesis.
///
/// Construction fixes the sample rate and the block limit, and
/// allocates all histories. Use the process method that matches the buffer
/// layout of the host. Each input frame produces one output frame.
/// [`crate::ResynthesisConfig::stereo_output`] selects the voice panning
/// separately.
///
/// The audio, configuration, reset and drain calls need exclusive access to
/// this instance. Each processor owns its histories and numeric state, and
/// there is no global audio state. These prepared operations do not allocate,
/// do not lock and do no I/O. Public operations that can fail validate before
/// they change state or output. Refer to the [crate documentation](crate) for
/// the signal chain and the lifecycle.
pub struct Processor {
    /// The fixed rate and the block limit for each call.
    preparation: PrepareConfig,
    /// The internal 44.1 kHz or 48 kHz rate for the DSP stages.
    core_rate: SampleRate,
    /// The optional polyphase rate converter for host rates other than 44.1
    /// kHz and 48 kHz.
    resampler: Option<Resampler>,
    /// The settings that the host sees.
    ///
    /// The temporary aspiration mute of a drain is not stored here.
    config: ProcessorConfig,
    /// The raw PCM ring before Punch at the core rate, for global `mix` and
    /// `bypass`. The latency mode selects the read delay.
    dry: Box<[i16; resynthesis::LATENCY_FRAMES]>,
    /// The current frame slot in `dry`, always less than 1,593.
    dry_index: usize,
    /// The quantized Q14 global wet weight.
    mix: Q14,
    /// The bypass crossfade position in `0..=200`. Zero is active and 200 is
    /// bypassed.
    bypass_fade: u8,
    /// The input dynamics stage, which advances only while it is enabled.
    punch: Punch,
    /// The input saturation stage, which advances only while it is enabled.
    warm: Warm,
    /// The pitch tracking and voice histories, in a box to keep the handle
    /// small.
    resynthesis: Box<Resynthesis>,
    /// The reverse-loop history, with a captured loop and wet mix ramps.
    alien: Alien,
    /// The delay network and the damping filters.
    ///
    /// When you disable reverb, the network input ramps to zero over 256
    /// frames and an active tail decays before a clear.
    reverb: Reverb,
    /// The random sequence of this instance and the cached arctangent position.
    numeric: NumericContext,
    /// The largest absolute clipped output PCM sample in the feedback window.
    peak: i32,
    /// The largest absolute PCM input sample in the telemetry window, before
    /// Punch.
    input_peak: i32,
    /// The largest absolute clipped PCM sample of each output channel in the
    /// telemetry window.
    output_peaks: [i32; 2],
    /// The last ratio from correction only.
    ///
    /// It is zero before the first `process` call or after a reset.
    last_resample_ratio: f32,
    /// The count of rendered frames since reset, with drain frames included.
    ///
    /// The count saturates at the maximum value.
    frames: u64,
    /// The number of frames of silent input that are left for the drain.
    ///
    /// `None` means that the drain is not active. `Some(0)` means that the
    /// next non-empty drain call resets the processor and finishes the drain.
    drain_remaining: Option<usize>,
}

impl std::fmt::Debug for Processor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Processor")
            .field("prepare", &self.preparation)
            .field("config", &self.config)
            .field("processed_frames", &self.frames)
            .finish_non_exhaustive()
    }
}

impl Processor {
    /// Validates the settings, allocates histories and makes a new processor.
    ///
    /// Each processor is independent. `preparation` fixes the rate and the
    /// block limit for each call. After construction, the audio, control,
    /// feedback, reset and drain calls do not allocate, do not lock and do no
    /// I/O. Audio histories, pitch reports and meters start clear. The random
    /// stream starts from the low 32 bits of `random_seed`.
    ///
    /// Punch sets its initial drive from `config.punch.gain_db`. The initial
    /// note table of correction has the rate behavior that
    /// [`crate::CorrectionConfig`] describes.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidConfig`] if a stage field, the output gain or the
    /// global mix is not valid. This check occurs before the allocation of the
    /// histories. At resampled rates, if the scaled core buffers for
    /// `prepare.max_block_frames` exceed the size limit or fail to allocate,
    /// the method also returns [`Error::InvalidConfig`]. The types of
    /// `preparation` already make sure that the block limit is not zero and
    /// that the sample rate is supported.
    pub fn new(preparation: PrepareConfig, config: ProcessorConfig) -> Result<Self, Error> {
        config.validate()?;
        let host_rate = preparation.sample_rate;
        let core_rate = host_rate.core_rate();
        let resampler = Resampler::new(host_rate, core_rate, preparation.max_block_frames.get())?;
        Ok(Self {
            preparation,
            core_rate,
            resampler,
            config,
            dry: prepare_dry(),
            dry_index: 0,
            mix: Q14::from_f64((config.mix * 100.0) as f64 / 100.0),
            bypass_fade: if config.bypass { BYPASS_FADE_FRAMES } else { 0 },
            punch: Punch::new(core_rate, config.punch),
            warm: Warm::new(core_rate, config.warm),
            resynthesis: Box::new(Resynthesis::new(core_rate, config.resynthesis)),
            alien: Alien::new(config.alien),
            reverb: Reverb::new(core_rate, config.reverb),
            numeric: NumericContext::new(config.resynthesis.random_seed as u32),
            peak: 0,
            input_peak: 0,
            output_peaks: [0; 2],
            last_resample_ratio: 0.0,
            frames: 0,
            drain_remaining: None,
        })
    }

    /// Processes mono PCM into `[left, right]` stereo frames.
    ///
    /// The output must have the same number of frames as the input. Both must
    /// fit in [`PrepareConfig::max_block_frames`]. If the call succeeds, it
    /// writes all output frames. The layout is stereo also when voice panning
    /// is off. For interleaved PCM, `as_chunks_mut::<2>()` can show a buffer
    /// of even length as pairs.
    ///
    /// Each event applies before its frame. Offsets must be in the block and
    /// must not decrease. Events with equal offsets execute in slice order. An
    /// empty block accepts no events. A successful call cancels a drain, also
    /// if the call is empty.
    ///
    /// # Errors
    ///
    /// The call checks [`Error::BufferLength`] first and
    /// [`Error::BlockTooLarge`] second. Then it checks [`Error::InvalidEvent`]
    /// for the first invalid event. The validation of the full event slice
    /// finishes before the state or the output changes.
    pub fn process(
        &mut self,
        input: &[i16],
        output: &mut [[i16; 2]],
        events: &[TimedEvent],
    ) -> Result<(), Error> {
        Error::check_length(input.len(), output.len())?;
        self.process_into(input.len(), events, (input, output))
    }

    /// Processes mono PCM into separate left and right output slices.
    ///
    /// The three slices must have equal frame counts. The audio, the event
    /// order, the behavior for empty blocks and the drain cancellation are the
    /// same as for [`process`](Self::process). If the call succeeds, it writes
    /// all output samples.
    ///
    /// # Errors
    ///
    /// The call checks [`Error::BufferLength`] for the left channel, then for
    /// the right channel. Next, it checks [`Error::BlockTooLarge`], then
    /// [`Error::InvalidEvent`]. If an error occurs, the two output buffers and
    /// all processor state do not change.
    pub fn process_planar(
        &mut self,
        input: &[i16],
        left: &mut [i16],
        right: &mut [i16],
        events: &[TimedEvent],
    ) -> Result<(), Error> {
        Error::check_length(input.len(), left.len())?;
        Error::check_length(input.len(), right.len())?;
        self.process_into(input.len(), events, (input, left, right))
    }

    /// Replaces mono PCM with the stereo result after the downmix.
    ///
    /// The method reads each input sample before it writes over that location.
    /// The downmix uses `(i32::from(left) + i32::from(right)) >> 1`, which
    /// rounds toward negative infinity. Panning and stereo effects run before
    /// this downmix. Peak feedback and output telemetry measure the mono
    /// samples after this downmix. Events and drain cancellation are the same
    /// as for [`process`](Self::process).
    ///
    /// # Errors
    ///
    /// Returns [`Error::BlockTooLarge`] for a slice that is too large. Returns
    /// [`Error::InvalidEvent`] for the first invalid event. All checks finish
    /// before the audio slice or the processor state changes.
    pub fn process_mono_in_place(
        &mut self,
        audio: &mut [i16],
        events: &[TimedEvent],
    ) -> Result<(), Error> {
        self.process_into(audio.len(), events, audio)
    }

    /// Processes mono `f32` audio into `[left, right]` stereo frames.
    ///
    /// For each input sample, `NaN` becomes `0`, and other values clamp to
    /// `-1.0..=1.0`, multiply by `32767.0` and round to `-32767..=32767`. Each
    /// clipped stereo `i16` sample then divides by `32768.0`, so each output
    /// value is in `-32767.0 / 32768.0..=32767.0 / 32768.0`.
    ///
    /// The frame counts, the block limit, the events and the drain cancellation
    /// obey the same rules as in [`process`](Self::process). If the call
    /// succeeds, it writes all output frames.
    ///
    /// # Errors
    ///
    /// The call checks [`Error::BufferLength`] first and
    /// [`Error::BlockTooLarge`] second. Then it checks [`Error::InvalidEvent`]
    /// for the first invalid event. The validation of the full event slice
    /// finishes before the state or the output changes.
    pub fn process_f32(
        &mut self,
        input: &[f32],
        output: &mut [[f32; 2]],
        events: &[TimedEvent],
    ) -> Result<(), Error> {
        Error::check_length(input.len(), output.len())?;
        self.process_into(input.len(), events, (input, output))
    }

    /// Processes mono `f32` audio into separate left and right `f32` slices.
    ///
    /// The three slices must have equal frame counts and fit in
    /// [`PrepareConfig::max_block_frames`]. Input quantization, the output
    /// range `-32767.0 / 32768.0..=32767.0 / 32768.0`, events and drain
    /// cancellation are the same as in [`process_f32`](Self::process_f32). If
    /// the call succeeds, it writes all output samples.
    ///
    /// # Errors
    ///
    /// The call checks [`Error::BufferLength`] for the left channel, then for
    /// the right channel. Next, it checks [`Error::BlockTooLarge`], then
    /// [`Error::InvalidEvent`]. If an error occurs, the two output buffers and
    /// all processor state do not change.
    pub fn process_planar_f32(
        &mut self,
        input: &[f32],
        left: &mut [f32],
        right: &mut [f32],
        events: &[TimedEvent],
    ) -> Result<(), Error> {
        Error::check_length(input.len(), left.len())?;
        Error::check_length(input.len(), right.len())?;
        self.process_into(input.len(), events, (input, left, right))
    }

    /// Replaces mono `f32` audio with the stereo result after the downmix.
    ///
    /// The method quantizes each input sample before it writes over that
    /// location, as in [`process_f32`](Self::process_f32). It divides the `i16`
    /// downmix of [`process_mono_in_place`](Self::process_mono_in_place) by
    /// `32768.0`, so each output sample is in
    /// `-32767.0 / 32768.0..=32767.0 / 32768.0`. Peak feedback and output
    /// telemetry measure the mono samples after this downmix. Events and drain
    /// cancellation are the same as for [`process`](Self::process).
    ///
    /// # Errors
    ///
    /// Returns [`Error::BlockTooLarge`] for a slice that is too large. Returns
    /// [`Error::InvalidEvent`] for the first invalid event. All checks finish
    /// before the audio slice or the processor state changes.
    pub fn process_mono_in_place_f32(
        &mut self,
        audio: &mut [f32],
        events: &[TimedEvent],
    ) -> Result<(), Error> {
        self.process_into(audio.len(), events, audio)
    }

    /// Processes mono PCM into `[left, right]` stereo frames with packed
    /// three-byte MIDI controls.
    ///
    /// Each entry in `midi` pairs a zero-based frame `offset` with `bus` and
    /// three MIDI bytes. `bus` is `0` for [`ControlEvent::Midi`] or `1` for
    /// [`ControlEvent::CorrectionMidi`]. [`crate::MidiEvent::from_bytes`]
    /// decodes `bytes`. If `MidiEvent::from_bytes` returns `Ok(None)`, the
    /// processor ignores that message after the offset checks succeed.
    ///
    /// The buffer lengths, the block limit, the offset order, empty blocks and
    /// drain cancellation obey the same rules as [`process`](Self::process).
    /// This method does not allocate memory.
    ///
    /// # Errors
    ///
    /// The call checks [`Error::BufferLength`] first and
    /// [`Error::BlockTooLarge`] second. Then it checks [`Error::InvalidEvent`]
    /// for the first event with an invalid offset, an unknown bus or invalid
    /// MIDI bytes. All checks finish before the state or the output changes.
    pub fn process_with_midi(
        &mut self,
        input: &[i16],
        output: &mut [[i16; 2]],
        midi: &[PackedMidiEvent],
    ) -> Result<(), Error> {
        Error::check_length(input.len(), output.len())?;
        self.process_midi_into(input.len(), midi, (input, output))
    }

    /// Processes mono PCM into separate left and right slices with packed
    /// three-byte MIDI controls.
    ///
    /// The three slices must have equal frame counts. The decode of MIDI, the
    /// offset order, empty blocks and drain cancellation are the same as for
    /// [`process_with_midi`](Self::process_with_midi). If the call succeeds, it
    /// writes all output samples. This method does not allocate memory.
    ///
    /// # Errors
    ///
    /// The call checks [`Error::BufferLength`] for the left channel, then for
    /// the right channel. Next, it checks [`Error::BlockTooLarge`], then
    /// [`Error::InvalidEvent`]. If an error occurs, the two output buffers and
    /// all processor state do not change.
    pub fn process_planar_with_midi(
        &mut self,
        input: &[i16],
        left: &mut [i16],
        right: &mut [i16],
        midi: &[PackedMidiEvent],
    ) -> Result<(), Error> {
        Error::check_length(input.len(), left.len())?;
        Error::check_length(input.len(), right.len())?;
        self.process_midi_into(input.len(), midi, (input, left, right))
    }

    /// Replaces mono PCM with the stereo downmix and applies packed three-byte
    /// MIDI controls.
    ///
    /// The in-place read order, the downmix and the peak measurements are the
    /// same as for [`process_mono_in_place`](Self::process_mono_in_place). The
    /// decode of MIDI, the offset rules and drain cancellation are the same as
    /// for [`process_with_midi`](Self::process_with_midi). This method does not
    /// allocate memory.
    ///
    /// # Errors
    ///
    /// Returns [`Error::BlockTooLarge`] for a slice that is too large. Returns
    /// [`Error::InvalidEvent`] for the first event with an invalid offset, an
    /// unknown bus or invalid MIDI bytes. All checks finish before the audio
    /// slice or the processor state changes.
    pub fn process_mono_in_place_with_midi(
        &mut self,
        audio: &mut [i16],
        midi: &[PackedMidiEvent],
    ) -> Result<(), Error> {
        self.process_midi_into(audio.len(), midi, audio)
    }

    /// Processes planar stereo audio for Wasm `(offset, packedMessage)` word
    /// pairs.
    #[cfg(all(feature = "wasm", target_arch = "wasm32"))]
    pub(crate) fn process_planar_midi_words(
        &mut self,
        input: &[i16],
        left: &mut [i16],
        right: &mut [i16],
        midi: ValidatedPackedMidi<'_, [u32; 2]>,
    ) {
        self.process_validated(input.len(), midi, (input, left, right));
    }

    /// Processes in-place mono audio for Wasm `(offset, packedMessage)` word
    /// pairs.
    #[cfg(all(feature = "wasm", target_arch = "wasm32"))]
    pub(crate) fn process_mono_midi_words(
        &mut self,
        audio: &mut [i16],
        midi: ValidatedPackedMidi<'_, [u32; 2]>,
    ) {
        self.process_validated(audio.len(), midi, audio);
    }

    /// Starts a tail with the current [`tail_frames`](Self::tail_frames)
    /// budget and returns that budget.
    ///
    /// Call this method one time after the last input block. Another call
    /// starts the full budget again, and does not clear histories. A
    /// successful process call, a successful configuration call or a reset
    /// cancels the drain.
    ///
    /// The drain uses silent input and mutes aspiration temporarily. Each
    /// drain call returns a frame count and fills the unused output with
    /// zeros. Every call that returns frames keeps [`Feedback`] and
    /// [`Telemetry`] for that block. After the last tail frames, the next
    /// non-empty drain call returns zero and calls [`reset`](Self::reset).
    /// An empty buffer uses no budget and does not finish the drain.
    pub fn begin_drain(&mut self) -> usize {
        let count = self.tail_frames();
        self.drain_remaining = Some(count);
        count
    }

    /// Renders the next stereo tail frames and returns their count.
    ///
    /// Call [`begin_drain`](Self::begin_drain) first. Every call that returns
    /// positive frames keeps the peaks and the frame count of that block.
    /// After the budget is zero, the next non-empty call returns zero and
    /// calls [`reset`](Self::reset). Before a drain starts or after that
    /// reset, this method returns zero and clears the output. The method
    /// always fills unused frames with zeros, and an empty buffer does not
    /// advance or finish the drain.
    ///
    /// # Errors
    ///
    /// If the output is larger than the prepared block limit, the method
    /// returns [`Error::BlockTooLarge`] and does not change state or output.
    pub fn drain(&mut self, output: &mut [[i16; 2]]) -> Result<usize, Error> {
        self.drain_slice(output, OutputLayout::Stereo, std::convert::identity)
    }

    /// Renders the tail into separate output channels of equal size.
    ///
    /// The return values, the zeros in unused samples, empty buffers and
    /// completion are the same as for [`drain`](Self::drain). After the last
    /// positive block, the next non-empty call returns zero and resets the
    /// processor.
    ///
    /// # Errors
    ///
    /// The method checks [`Error::BufferLength`] before
    /// [`Error::BlockTooLarge`]. If either error occurs, the two channels and
    /// the drain state do not change.
    pub fn drain_planar(&mut self, left: &mut [i16], right: &mut [i16]) -> Result<usize, Error> {
        self.drain_planar_slices(left, right, std::convert::identity)
    }

    /// Renders the tail as mono PCM and returns the number of rendered frames.
    ///
    /// The downmix and the peak measurements are the same as in
    /// [`process_mono_in_place`](Self::process_mono_in_place). The method
    /// fills unused samples with zeros. Before a drain starts or after it
    /// finishes, the method returns zero. An empty output uses no budget and
    /// does not finish the drain. After the last positive block, the next
    /// non-empty call returns zero and does a reset, as
    /// [`begin_drain`](Self::begin_drain) describes.
    ///
    /// # Errors
    ///
    /// If the output is larger than the prepared block limit, the method
    /// returns [`Error::BlockTooLarge`] before it changes output or state.
    pub fn drain_mono(&mut self, output: &mut [i16]) -> Result<usize, Error> {
        self.drain_slice(output, OutputLayout::Mono, |frame| frame[0])
    }

    /// Renders the next stereo tail frames as `f32` pairs and returns their
    /// count.
    ///
    /// Call [`begin_drain`](Self::begin_drain) first. Each rendered sample is
    /// in `-32767.0 / 32768.0..=32767.0 / 32768.0`, and unused frames get
    /// `0.0`. Return values, empty buffers and completion are the same as in
    /// [`drain`](Self::drain).
    ///
    /// # Errors
    ///
    /// If the output is larger than the prepared block limit, the method
    /// returns [`Error::BlockTooLarge`] and does not change state or output.
    pub fn drain_f32(&mut self, output: &mut [[f32; 2]]) -> Result<usize, Error> {
        self.drain_slice(output, OutputLayout::Stereo, |frame| frame.map(pcm_to_f32))
    }

    /// Renders the tail into separate `f32` output channels of equal size.
    ///
    /// Each rendered sample is in `-32767.0 / 32768.0..=32767.0 / 32768.0`,
    /// and unused samples get `0.0`. The return values, empty buffers and
    /// completion are the same as in [`drain_planar`](Self::drain_planar).
    ///
    /// # Errors
    ///
    /// The method checks [`Error::BufferLength`] before
    /// [`Error::BlockTooLarge`]. If either error occurs, the two channels and
    /// the drain state do not change.
    pub fn drain_planar_f32(
        &mut self,
        left: &mut [f32],
        right: &mut [f32],
    ) -> Result<usize, Error> {
        self.drain_planar_slices(left, right, pcm_to_f32)
    }

    /// Renders the tail as mono `f32` audio and returns the number of rendered
    /// frames.
    ///
    /// The downmix, the peak measurements and the `1 / 32768` output scale are
    /// the same as in
    /// [`process_mono_in_place_f32`](Self::process_mono_in_place_f32). Unused
    /// samples get `0.0`. The return values, empty buffers and completion are
    /// the same as in [`drain_mono`](Self::drain_mono).
    ///
    /// # Errors
    ///
    /// If the output is larger than the prepared block limit, the method
    /// returns [`Error::BlockTooLarge`] before it changes output or state.
    pub fn drain_mono_f32(&mut self, output: &mut [f32]) -> Result<usize, Error> {
        self.drain_slice(output, OutputLayout::Mono, |frame| pcm_to_f32(frame[0]))
    }

    /// Returns the finite tail budget in host frames for the current
    /// configuration and active stage transitions.
    ///
    /// The budget includes active Alien ramps, reverb mode fades and reverb
    /// bypass tails. It is not the number of drain frames that are left. It is
    /// not a measured decay time. It can include silence. It can also stop
    /// filter output that continues for a long time.
    pub fn tail_frames(&self) -> usize {
        let core_tail = self
            .resynthesis
            .tail_frames()
            .saturating_add(self.alien.tail_frames())
            .saturating_add(self.reverb.tail_frames());
        match &self.resampler {
            Some(resampler) => resampler.tail_frames(core_tail),
            None => core_tail,
        }
    }

    /// Returns the fixed sample rate and block limit.
    pub fn prepare_config(&self) -> PrepareConfig {
        self.preparation
    }

    /// Returns a copy of the current settings and does not change state.
    ///
    /// If you edit the copy, nothing changes until
    /// [`set_config`](Self::set_config) or a configuration event applies it.
    /// The temporary aspiration mute of a drain does not change the settings
    /// that this method returns.
    pub fn config(&self) -> ProcessorConfig {
        self.config
    }

    /// Returns which choir, harmony and reverb controls change the audio in
    /// the current configuration.
    ///
    /// A `false` flag means that the related control makes no sample change in
    /// the active voice, stereo, harmony, channel map, formant or reverb
    /// settings. This method does not allocate memory and does not change
    /// state.
    pub fn control_activity(&self) -> ControlActivity {
        self.config.control_activity()
    }

    /// Returns the nominal latency in host frames.
    ///
    /// At 44.1 kHz and 48 kHz, the value is 1,593 frames in
    /// [`crate::LatencyMode::Standard`] or 50 frames in
    /// [`crate::LatencyMode::LowLatency`], and the dry paths of
    /// `resynthesis.dry_mix`, `mix` and `bypass` have the same delay. At other
    /// rates, the value scales the core delay to host frames and adds the
    /// polyphase filter delay. Resampled voices, choir delays and effects have
    /// their own timing. Thus, this value does not align all paths.
    pub fn latency_frames(&self) -> usize {
        let core_latency = resynthesis::latency_frames(self.config.resynthesis.latency_mode);
        match &self.resampler {
            Some(resampler) => resampler.latency_frames(core_latency),
            None => core_latency,
        }
    }

    /// Scales a core pitch period to host samples at resampled rates.
    fn scale_period_samples(&self, period_samples: f32) -> f32 {
        if self.resampler.is_some() {
            (f64::from(period_samples) * f64::from(self.preparation.sample_rate.as_u32())
                / f64::from(self.core_rate.as_u32())) as f32
        } else {
            period_samples
        }
    }

    /// Returns the pitch, output peak and frame count, and does not clear them.
    ///
    /// To start a new peak window, use [`take_feedback`](Self::take_feedback).
    pub fn feedback(&self) -> Feedback {
        let estimate = self.resynthesis.estimate();
        Feedback {
            resample_ratio: self.last_resample_ratio,
            period_samples: self.scale_period_samples(estimate.period_samples),
            frequency_hz: estimate.frequency_hz,
            target_midi_note: self.resynthesis.target_note(estimate),
            voiced: estimate.voiced,
            peak_level: self.peak as f32 / 32_768.0,
            processed_frames: self.frames,
            latency_frames: self.latency_frames(),
        }
    }

    /// Returns the current feedback and clears only the peak window.
    pub fn take_feedback(&mut self) -> Feedback {
        let result = self.feedback();
        self.peak = 0;
        result
    }

    /// Returns the pitch, the state of the voices, the levels and the effects,
    /// and does not clear the peak windows.
    ///
    /// The telemetry is for meters and displays. It does not change the
    /// audio. To start new peak windows, use
    /// [`take_telemetry`](Self::take_telemetry). The peak windows of the
    /// telemetry are independent of the peak window of [`Feedback`].
    pub fn telemetry(&self) -> Telemetry {
        let feedback = self.feedback();
        let mut voice_ratios = [0.0; 16];
        let mut voice_gains = [0.0; 16];
        let voice_count = self.resynthesis.voices(&mut voice_ratios, &mut voice_gains);
        let (alien_loop, alien_phase) = self.alien.loop_state();
        Telemetry {
            processed_frames: feedback.processed_frames,
            input_peak: self.input_peak as f32 / 32_768.0,
            output_peak: self.output_peaks.map(|peak| peak as f32 / 32_768.0),
            reverb_wet_peak: self.reverb.wet_peak(),
            resample_ratio: feedback.resample_ratio,
            period_samples: feedback.period_samples,
            frequency_hz: feedback.frequency_hz,
            target_midi_note: feedback.target_midi_note,
            voiced: feedback.voiced,
            clarity: self.resynthesis.clarity(),
            tracking: self.resynthesis.is_tracking(),
            voice_count,
            voice_ratios,
            voice_gains,
            punch_gain: if self.config.punch.enabled {
                self.punch.effective_gain()
            } else {
                1.0
            },
            warm_gain: if self.config.warm.enabled {
                self.warm.normalization_gain()
            } else {
                1.0
            },
            alien_loop_frames: alien_loop as u32,
            alien_phase_frames: alien_phase as u32,
            formant_generation: self.resynthesis.formant_generation(),
        }
    }

    /// Returns the current telemetry and clears only its three peak windows.
    ///
    /// The peak window of [`Feedback`] and all audio histories do not change.
    pub fn take_telemetry(&mut self) -> Telemetry {
        let result = self.telemetry();
        self.clear_telemetry_peaks();
        result
    }

    /// Starts new windows for the input peak, the output peaks and the wet
    /// peak of the reverb.
    fn clear_telemetry_peaks(&mut self) {
        self.input_peak = 0;
        self.output_peaks = [0; 2];
        self.reverb.clear_wet_peak();
    }

    /// Writes the formant envelopes of the lead vocal-tract model from the
    /// last frame.
    ///
    /// `input` gets the vocal-tract envelope that the LPC analysis found.
    /// `output` gets the lead (slot 0) synthesis envelope after
    /// [`crate::FormantConfig::width`] and [`crate::FormantConfig::stretch`].
    /// It does not include [`crate::HarmonyConfig::voice_formant_width`] or
    /// [`crate::HarmonyConfig::voice_formant_stretch`].
    ///
    /// Point `k` of `n` is at the frequency `max_frequency_hz * k / (n - 1)`.
    /// The values are linear magnitudes. They have no absolute level, because
    /// the analysis normalizes the signal energy. Scale them for a display.
    ///
    /// `max_frequency_hz` must be finite, more than zero and not more than
    /// half of the sample rate. If the sample rate is above the internal core
    /// rate, the method writes zero for frequencies above half of the core
    /// rate. The two slices must have the same length.
    ///
    /// Returns `Ok(true)` if the envelopes are valid. Returns `Ok(false)` and
    /// fills the two slices with zeros in these cases:
    ///
    /// - [`crate::FormantConfig::enabled`] is `false`.
    /// - The current model has no synthesis filter. This occurs before the
    ///   first analysis and after an analysis that fails.
    ///
    /// The method does not allocate memory and does not change the audio.
    ///
    /// # Errors
    ///
    /// The method checks [`Error::BufferLength`] first, then
    /// [`Error::InvalidFrequency`]. On error, the two slices do not change.
    pub fn formant_envelope(
        &self,
        max_frequency_hz: f32,
        input: &mut [f32],
        output: &mut [f32],
    ) -> Result<bool, Error> {
        self.check_envelope(max_frequency_hz, input.len(), output.len())?;
        Ok(self
            .resynthesis
            .formant_envelope(max_frequency_hz, input, output))
    }

    /// Checks the slice lengths and the upper frequency for the formant
    /// envelopes.
    fn check_envelope(
        &self,
        max_frequency_hz: f32,
        input_len: usize,
        output_len: usize,
    ) -> Result<(), Error> {
        Error::check_length(input_len, output_len)?;
        let nyquist = self.preparation.sample_rate.hz() / 2.0;
        if !max_frequency_hz.is_finite() || max_frequency_hz <= 0.0 || max_frequency_hz > nyquist {
            return Err(Error::InvalidFrequency {
                hz: max_frequency_hz,
                max_hz: nyquist,
            });
        }
        Ok(())
    }

    /// Validates the arguments and returns the cache key for the current
    /// formant envelope.
    #[cfg_attr(
        not(all(feature = "wasm", target_arch = "wasm32")),
        expect(dead_code, reason = "only WasmProcessor calls this helper")
    )]
    pub(crate) fn envelope_key(
        &self,
        max_frequency_hz: f32,
        points: usize,
        output_len: usize,
    ) -> Result<EnvelopeKey, Error> {
        self.check_envelope(max_frequency_hz, points, output_len)?;
        Ok(EnvelopeKey {
            stamp: self.resynthesis.envelope_stamp(),
            max_frequency_bits: max_frequency_hz.to_bits(),
            points,
        })
    }

    /// Validates all configuration fields and applies them.
    ///
    /// The validation also examines the fields of disabled stages. A stage
    /// that does not change keeps its state. A change of `stereo_output`
    /// ramps the voice pan weights over 256 frames and keeps the audio
    /// histories, the feedback and the held MIDI notes.
    ///
    /// A change of `latency_mode` resets the resynthesis audio state, the
    /// harmony voices, Alien, the reverb, the peak windows and the reported
    /// ratio. It keeps Punch, Warm, the correction keys, the active correction
    /// table, the random stream and the frame count. A change of `random_seed`
    /// starts the random stream again.
    ///
    /// Each successful call cancels a drain, also for an identical
    /// configuration. If the reverb mode changes, the stage ramps the wet gain
    /// to zero over 256 frames. Then it clears the delay buffer and the
    /// damping filters, and ramps the new mode over 256 frames.
    ///
    /// If you disable Punch or Warm, the history of that stage stops. If you
    /// disable reverb, its input ramps to zero over 256 frames and its active
    /// tail decays before a clear. When you enable Alien, it captures a fresh
    /// loop and ramps the wet mix over 200 frames. A change in either half of
    /// the `u64` seed starts the stream again, but the new sequence uses only
    /// the low 32 bits.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidConfig`] if a field is not valid. The method
    /// returns this error before it changes any state, also an active drain.
    pub fn set_config(&mut self, config: ProcessorConfig) -> Result<(), Error> {
        config.validate()?;
        self.apply_config(config);
        Ok(())
    }

    /// Merges supplied fields onto the active configuration, validates touched
    /// stages and applies the result.
    ///
    /// State retention, resets on a change of `latency_mode`, restarts on a
    /// change of `random_seed` and drain cancellation are the same as for
    /// [`set_config`](Self::set_config). An empty patch also cancels an active
    /// drain.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidConfig`] if a supplied field or the merged
    /// pitch frequency order is not valid. The method returns this error
    /// before it changes any state or any active drain.
    pub fn patch_config(&mut self, patch: ProcessorConfigPatch) -> Result<(), Error> {
        let mut config = self.config;
        patch.apply_to(&mut config)?;
        self.apply_config(config);
        Ok(())
    }

    /// Applies a configuration that the public setter or the preflight checked.
    fn apply_config(&mut self, config: ProcessorConfig) {
        if self.config.punch != config.punch {
            self.punch.set_config(config.punch);
        }
        if self.config.warm != config.warm {
            self.warm.set_config(config.warm);
        }
        if self.config.resynthesis != config.resynthesis {
            self.resynthesis.apply_config(config.resynthesis);
        }
        if self.config.resynthesis.latency_mode != config.resynthesis.latency_mode {
            // Resynthesis resets its histories if its latency mode changes.
            self.reset_post_resynthesis();
        }
        if self.config.resynthesis.random_seed != config.resynthesis.random_seed {
            self.numeric.random = RandomStream::new(config.resynthesis.random_seed as u32);
        }
        if self.config.alien != config.alien {
            self.alien.set_config(config.alien);
        }
        if self.config.reverb != config.reverb {
            self.reverb.set_config(config.reverb);
        }
        if self.config.mix != config.mix {
            self.mix = Q14::from_f64((config.mix * 100.0) as f64 / 100.0);
        }
        self.config = config;
        self.drain_remaining = None;
    }

    /// Clears all audio histories, filter memories, envelopes, MIDI state,
    /// pitch reports, peak windows and the frame count.
    ///
    /// This method cancels an active drain, settles the bypass crossfade and
    /// does not allocate memory. It releases correction keys 0..=127, clears
    /// any latched correction chord and loads the configured correction notes
    /// again. It also starts the random stream and the arctangent lookup
    /// cursor again from `random_seed`.
    ///
    /// The preparation, the active configuration and
    /// [`Telemetry::formant_generation`] do not change. After this call, the
    /// processor produces the same PCM output as [`Self::new`] for equal
    /// inputs, events and configuration.
    pub fn reset(&mut self) {
        if let Some(resampler) = &mut self.resampler {
            resampler.reset();
        }
        self.dry.fill(0);
        self.dry_index = 0;
        self.bypass_fade = if self.config.bypass {
            BYPASS_FADE_FRAMES
        } else {
            0
        };
        self.punch.reset();
        self.warm.reset();
        self.resynthesis.reset();
        self.reset_post_resynthesis();
        self.numeric = NumericContext::new(self.config.resynthesis.random_seed as u32);
        self.frames = 0;
        self.drain_remaining = None;
    }

    /// Clears the stages, the peak windows and the ratio after resynthesis.
    ///
    /// A full reset or a latency-mode change clears this state. The frame
    /// count does not change here.
    fn reset_post_resynthesis(&mut self) {
        self.alien.reset();
        self.reverb.reset();
        self.peak = 0;
        self.clear_telemetry_peaks();
        self.last_resample_ratio = 0.0;
    }

    /// Checks the block size, then checks all events without a change.
    ///
    /// The returned cursor is the only source of validated control tokens.
    fn validate<'a>(
        &self,
        frames: usize,
        events: &'a [TimedEvent],
    ) -> Result<ValidatedEvents<'a>, Error> {
        self.check_block(frames)?;
        ValidatedEvents::new(events, frames, self.config)
    }

    /// Enforces the prepared block limit for each call.
    ///
    /// Zero frames are valid.
    pub(crate) fn check_block(&self, frames: usize) -> Result<(), Error> {
        let max = self.preparation.max_block_frames.get();
        if frames > max {
            return Err(Error::BlockTooLarge { frames, max });
        }
        Ok(())
    }

    /// Applies a validated control immediately before its frame is rendered.
    ///
    /// A stage or patch event updates the active configuration. A scalar
    /// parameter, gain, mix or bypass event updates one field and its quantized
    /// state. MIDI and reset events act directly. A reset does not discard
    /// later events in the block.
    fn apply(&mut self, event: ValidatedEvent) {
        match event.into_inner() {
            ControlEvent::Configure(value) => self.apply_config(value),
            ControlEvent::Patch(patch) => {
                let mut config = self.config;
                let _ = patch.apply_to(&mut config);
                self.apply_config(config);
            }
            ControlEvent::Resynthesis(value) => {
                self.apply_stage(|config| config.resynthesis = value);
            }
            ControlEvent::Punch(value) => self.apply_stage(|config| config.punch = value),
            ControlEvent::Warm(value) => self.apply_stage(|config| config.warm = value),
            ControlEvent::Alien(value) => self.apply_stage(|config| config.alien = value),
            ControlEvent::Reverb(value) => self.apply_stage(|config| config.reverb = value),
            ControlEvent::OutputGain(value) => {
                self.config.output_gain = value;
                self.drain_remaining = None;
            }
            ControlEvent::Mix(value) => {
                if self.config.mix != value {
                    self.mix = Q14::from_f64((value * 100.0) as f64 / 100.0);
                }
                self.config.mix = value;
                self.drain_remaining = None;
            }
            ControlEvent::Bypass(value) => {
                self.config.bypass = value;
                self.drain_remaining = None;
            }
            ControlEvent::Parameter(parameter) => self.apply_parameter(parameter),
            ControlEvent::Midi(event) => self.resynthesis.apply_midi(event),
            ControlEvent::CorrectionMidi(event) => self.resynthesis.apply_correction_midi(event),
            ControlEvent::Reset => self.reset(),
        }
    }

    /// Copies the active configuration, updates one stage and applies the
    /// result.
    fn apply_stage(&mut self, update: impl FnOnce(&mut ProcessorConfig)) {
        let mut config = self.config;
        update(&mut config);
        self.apply_config(config);
    }

    /// Updates one validated scalar parameter, cancels an active drain and
    /// calls only the setter for that field.
    fn apply_parameter(&mut self, parameter: ParameterControl) {
        match parameter {
            ParameterControl::PunchGainDb(value) => {
                self.config.punch.gain_db = value;
                self.punch.set_gain_db(value);
            }
            ParameterControl::PunchImpact(value) => {
                self.config.punch.impact = value;
                self.punch.set_impact(value);
            }
            ParameterControl::PunchCeilingDb(value) => {
                self.config.punch.ceiling_db = value;
                self.punch.set_ceiling_db(value);
            }
            ParameterControl::PunchAttackMs(value) => {
                self.config.punch.attack_ms = value;
                self.punch.set_attack_ms(value);
            }
            ParameterControl::WarmDriveDb(value) => {
                self.config.warm.drive_db = value;
                self.warm.set_drive_db(value);
            }
            ParameterControl::PitchThreshold(value) => {
                self.config.resynthesis.pitch.threshold = value;
                self.resynthesis.set_pitch_threshold(value);
            }
            ParameterControl::RetuneMs(value) => {
                self.config.resynthesis.correction.retune_ms = value;
                self.resynthesis.set_retune_ms(value);
            }
            ParameterControl::Humanize(value) => {
                self.config.resynthesis.correction.humanize = value;
                self.resynthesis.set_humanize(value);
            }
            ParameterControl::FlexTune(value) => {
                self.config.resynthesis.correction.flex_tune = value;
                self.resynthesis.set_flex_tune(value);
            }
            ParameterControl::PitchRatio(value) => {
                self.config.resynthesis.pitch_ratio = value;
                self.resynthesis.set_pitch_ratio(value);
            }
            ParameterControl::FormantWidth(value) => {
                self.config.resynthesis.formant.width = value;
                self.resynthesis.set_formant_width(value);
            }
            ParameterControl::FormantStretch(value) => {
                self.config.resynthesis.formant.stretch = value;
                self.resynthesis.set_formant_stretch(value);
            }
            ParameterControl::FormantAspirationMix(value) => {
                self.config.resynthesis.formant.aspiration_mix = value;
                self.resynthesis.set_formant_aspiration_mix(value);
            }
            ParameterControl::FormantAspirationCutoffHz(value) => {
                self.config.resynthesis.formant.aspiration_cutoff_hz = value;
                self.resynthesis.set_formant_aspiration_cutoff_hz(value);
            }
            ParameterControl::ChoirVoices(value) => {
                self.config.resynthesis.choir_voices = value;
                self.resynthesis.set_choir_voices(value);
            }
            ParameterControl::ChoirDetune(value) => {
                self.config.resynthesis.choir_detune = value;
                self.resynthesis.set_choir_detune(value);
            }
            ParameterControl::ChoirDelay(value) => {
                self.config.resynthesis.choir_delay = value;
                self.resynthesis.set_choir_delay(value);
            }
            ParameterControl::ChoirSpreadPercent(value) => {
                self.config.resynthesis.choir_spread_percent = value;
                self.resynthesis.set_choir_spread_percent(value);
            }
            ParameterControl::HarmonyRegisterPercent(value) => {
                self.config.resynthesis.harmony.register_percent = value;
                self.resynthesis.set_harmony_register_percent(value);
            }
            ParameterControl::HarmonyVoicingSpreadPercent(value) => {
                self.config.resynthesis.harmony.voicing_spread_percent = value;
                self.resynthesis.set_harmony_voicing_spread_percent(value);
            }
            ParameterControl::HarmonyPortamentoMs(value) => {
                self.config.resynthesis.harmony.portamento_ms = value;
                self.resynthesis.set_harmony_portamento_ms(value);
            }
            ParameterControl::HarmonyVoices(value) => {
                self.config.resynthesis.harmony.voices = value;
                self.resynthesis.set_harmony_voices(value);
            }
            ParameterControl::HarmonyGain(value) => {
                self.config.resynthesis.harmony_gain = value;
                self.resynthesis.set_harmony_gain(value);
            }
            ParameterControl::HarmonicModulation(value) => {
                self.config.resynthesis.harmonic_modulation = value;
                self.resynthesis.set_harmonic_modulation(value);
            }
            ParameterControl::DryMix(value) => {
                self.config.resynthesis.dry_mix = value;
                self.resynthesis.set_dry_mix(value);
            }
            ParameterControl::ReverbMix(value) => {
                self.config.reverb.mix = value;
                self.reverb.set_mix(value);
            }
            ParameterControl::ReverbDiffusion(value) => {
                self.config.reverb.diffusion = value;
                self.reverb.set_diffusion(value);
            }
            ParameterControl::ReverbDecay(value) => {
                self.config.reverb.decay = value;
                self.reverb.set_decay(value);
            }
            ParameterControl::ReverbBrightnessHz(value) => {
                self.config.reverb.brightness_hz = value;
                self.reverb.set_brightness_hz(value);
            }
        }
        self.drain_remaining = None;
    }

    /// Renders one core frame through the stages without host meter updates.
    fn next_core(&mut self, mut input: i16, layout: OutputLayout) -> [i16; 2] {
        let delay = resynthesis::latency_frames(self.config.resynthesis.latency_mode);
        let read =
            (self.dry_index + resynthesis::LATENCY_FRAMES - delay) % resynthesis::LATENCY_FRAMES;
        let dry_sample = self.dry[read];
        self.dry[self.dry_index] = input;
        self.dry_index += 1;
        if self.dry_index == resynthesis::LATENCY_FRAMES {
            self.dry_index = 0;
        }
        if self.config.punch.enabled {
            input = self.punch.process_sample(input, &mut self.numeric);
        }
        if self.config.warm.enabled {
            input = self.warm.process_sample(input);
        }
        let voice = self.resynthesis.process_sample(input, &mut self.numeric);
        self.last_resample_ratio = self.resynthesis.resample_ratio();
        let alien = self.alien.process_sample(voice);
        let reverb = self.reverb.process_sample(alien, layout);
        let gain = (self.config.output_gain as f64 * 256.0) as i64;
        let wet = reverb
            .map(|sample| (((i64::from(sample.to_bits()) * gain) >> 8) << 1).clamp(-32767, 32767));
        let mix_wet = i64::from(self.mix.to_bits());
        let mix_dry = i64::from((Q14::ONE - self.mix).to_bits());
        let dry = i64::from(dry_sample);
        let mixed = wet.map(|channel| (dry * mix_dry + channel * mix_wet) >> 14);
        if self.config.bypass {
            if self.bypass_fade < BYPASS_FADE_FRAMES {
                self.bypass_fade += 1;
            }
        } else if self.bypass_fade > 0 {
            self.bypass_fade -= 1;
        }
        if self.bypass_fade == 0 {
            mixed.map(|channel| channel.clamp(-32767, 32767) as i16)
        } else {
            let bypass_wet: Q14 = Fixed::<0>::from_bits(i32::from(self.bypass_fade))
                .div(Fixed::<0>::from_bits(i32::from(BYPASS_FADE_FRAMES)));
            let dry_w = i64::from(bypass_wet.to_bits());
            let active_w = i64::from((Q14::ONE - bypass_wet).to_bits());
            mixed.map(|channel| {
                (((channel * active_w + dry * dry_w) >> 14).clamp(-32767, 32767)) as i16
            })
        }
    }

    /// Applies an optional mono downmix and updates the output peaks and frame
    /// count.
    #[inline]
    fn record_output(&mut self, mut result: [i16; 2], layout: OutputLayout) -> [i16; 2] {
        if matches!(layout, OutputLayout::Mono) {
            let mono = downmix(result);
            result = [mono, mono];
        }
        self.peak = self
            .peak
            .max((result[0] as i32).abs())
            .max((result[1] as i32).abs());
        for (peak, sample) in self.output_peaks.iter_mut().zip(result) {
            *peak = (*peak).max((sample as i32).abs());
        }
        self.frames = self.frames.saturating_add(1);
        result
    }

    /// Renders one frame through the full chain and updates the peak meters.
    ///
    /// Resynthesis produces Q14 audio. Output gain is Q8. The gain product
    /// uses `i64` arithmetic before the symmetric `-32767..=32767` PCM clamp.
    /// In the mono layout, the downmix occurs before the peak measurement.
    fn next(&mut self, input: i16, layout: OutputLayout) -> [i16; 2] {
        self.input_peak = self.input_peak.max((input as i32).abs());
        let result = self.next_core(input, layout);
        self.record_output(result, layout)
    }

    /// Runs the core stages across `core_count` resampled input frames.
    fn render_core_frames(&mut self, core_count: usize, layout: OutputLayout) {
        for index in 0..core_count {
            let sample = self
                .resampler
                .as_ref()
                .expect("resampler active")
                .core_input[index];
            let frame = self.next_core(sample, layout);
            self.resampler
                .as_mut()
                .expect("resampler active")
                .core_output[index] = frame;
        }
    }

    /// Resamples `start..end` from `block` and runs the core stages on those
    /// frames.
    fn run_resampled_core<B: BlockBuffer>(&mut self, block: &B, start: usize, end: usize) -> usize {
        let mut input_peak = self.input_peak;
        let core_count = self
            .resampler
            .as_mut()
            .expect("resampler active")
            .resample_input(end - start, |offset| {
                let sample = block.sample(start + offset);
                input_peak = input_peak.max(i32::from(sample).abs());
                sample
            });
        self.input_peak = input_peak;
        self.render_core_frames(core_count, B::LAYOUT);
        core_count
    }

    /// Resamples the current `core_output` prefix to `host_frames` frames and
    /// updates the output peaks and the frame count.
    fn finish_resampled_output(
        &mut self,
        core_count: usize,
        host_frames: usize,
        layout: OutputLayout,
        mut write: impl FnMut(usize, [i16; 2]),
    ) {
        let mut peak = self.peak;
        let mut output_peaks = self.output_peaks;
        let mut frames = self.frames;
        self.resampler
            .as_mut()
            .expect("resampler active")
            .resample_output(core_count, host_frames, |index, mut frame| {
                if matches!(layout, OutputLayout::Mono) {
                    let mono = downmix(frame);
                    frame = [mono, mono];
                }
                peak = peak
                    .max(i32::from(frame[0]).abs())
                    .max(i32::from(frame[1]).abs());
                for (channel_peak, sample) in output_peaks.iter_mut().zip(frame) {
                    *channel_peak = (*channel_peak).max(i32::from(sample).abs());
                }
                frames = frames.saturating_add(1);
                write(index, frame);
            });
        self.peak = peak;
        self.output_peaks = output_peaks;
        self.frames = frames;
    }

    /// Checks the block, applies all controls at each offset and renders each
    /// frame.
    ///
    /// `block` reads the mono input and writes the output for its buffer
    /// layout.
    fn process_into<B: BlockBuffer>(
        &mut self,
        frames: usize,
        events: &[TimedEvent],
        block: B,
    ) -> Result<(), Error> {
        let events = self.validate(frames, events)?;
        self.process_validated(frames, events, block);
        Ok(())
    }

    /// Applies validated events at each offset and renders each frame at the
    /// host rate or through the resampler.
    fn process_validated<E: EventCursor, B: BlockBuffer>(
        &mut self,
        frames: usize,
        mut events: E,
        mut block: B,
    ) {
        self.drain_remaining = None;
        if self.resampler.is_none() {
            for index in 0..frames {
                while let Some(event) = events.next_at(index) {
                    self.apply(event);
                }
                let frame = self.next(block.sample(index), B::LAYOUT);
                block.write(index, frame);
            }
            return;
        }
        let mut cursor = 0;
        while cursor < frames {
            while let Some(event) = events.next_at(cursor) {
                self.apply(event);
            }
            let end = events.peek_offset().unwrap_or(frames);
            let core_count = self.run_resampled_core(&block, cursor, end);
            self.finish_resampled_output(core_count, end - cursor, B::LAYOUT, |index, frame| {
                block.write(cursor + index, frame);
            });
            cursor = end;
        }
    }

    /// Checks the block and packed MIDI controls, applies MIDI events at each
    /// offset and renders each frame.
    fn process_midi_into<T: PackedMidiRecord, B: BlockBuffer>(
        &mut self,
        frames: usize,
        midi: &[T],
        block: B,
    ) -> Result<(), Error> {
        self.check_block(frames)?;
        let midi = ValidatedPackedMidi::new(midi, frames)?;
        self.process_validated(frames, midi, block);
        Ok(())
    }

    /// Renders tail frames into one slice and writes zeros in the unused
    /// frames.
    fn drain_slice<T: Copy + Default>(
        &mut self,
        output: &mut [T],
        layout: OutputLayout,
        from_frame: impl Fn([i16; 2]) -> T,
    ) -> Result<usize, Error> {
        let count = self.drain_into(output.len(), layout, |index, frame| {
            output[index] = from_frame(frame);
        })?;
        output[count..].fill(T::default());
        Ok(count)
    }

    /// Checks the channel lengths, renders stereo tail frames and writes zeros
    /// in the unused samples.
    fn drain_planar_slices<T: Copy + Default>(
        &mut self,
        left: &mut [T],
        right: &mut [T],
        from_pcm: impl Fn(i16) -> T,
    ) -> Result<usize, Error> {
        Error::check_length(left.len(), right.len())?;
        let count = self.drain_into(left.len(), OutputLayout::Stereo, |index, frame| {
            left[index] = from_pcm(frame[0]);
            right[index] = from_pcm(frame[1]);
        })?;
        left[count..].fill(T::default());
        right[count..].fill(T::default());
        Ok(count)
    }

    /// Renders only the budget that is left. The caller writes zeros in the
    /// unused frames.
    ///
    /// An empty request does not change the drain state. The method mutes
    /// aspiration temporarily, and does not change the settings that the host
    /// sees. The last positive block sets `drain_remaining` to `Some(0)`
    /// without a reset. The next non-empty call sees `Some(0)`, resets the
    /// processor and returns zero.
    fn drain_into(
        &mut self,
        frames: usize,
        layout: OutputLayout,
        mut write: impl FnMut(usize, [i16; 2]),
    ) -> Result<usize, Error> {
        self.check_block(frames)?;
        if frames == 0 {
            return Ok(0);
        }
        let Some(remaining) = self.drain_remaining else {
            return Ok(0);
        };
        if remaining == 0 {
            self.reset();
            return Ok(0);
        }
        let count = remaining.min(frames);
        self.resynthesis.set_aspiration_muted(true);
        if self.resampler.is_none() {
            for index in 0..count {
                write(index, self.next(0, layout));
            }
        } else if count > 0 {
            let core_count = self
                .resampler
                .as_mut()
                .expect("resampler active")
                .resample_silence(count);
            self.render_core_frames(core_count, layout);
            self.finish_resampled_output(core_count, count, layout, write);
        }
        self.resynthesis.set_aspiration_muted(false);
        self.drain_remaining = Some(remaining - count);
        Ok(count)
    }
}

/// Mixes a stereo frame to mono and rounds toward negative infinity.
fn downmix(frame: [i16; 2]) -> i16 {
    ((i32::from(frame[0]) + i32::from(frame[1])) >> 1) as i16
}

/// Quantizes one `f32` sample to symmetric `-32767..=32767` PCM.
fn pcm_from_f32(sample: f32) -> i16 {
    if sample.is_nan() {
        return 0;
    }
    (f64::from(sample.clamp(-1.0, 1.0)) * 32_767.0).round() as i16
}

/// Divides one 16-bit PCM sample by `32768.0`.
fn pcm_to_f32(sample: i16) -> f32 {
    f32::from(sample) / 32_768.0
}

/// Reads the mono input and writes the output frames for one buffer layout.
trait BlockBuffer {
    /// The stereo or mono output layout for the downmix and the peak meters.
    const LAYOUT: OutputLayout;

    /// Returns the quantized mono input sample at `index`.
    fn sample(&self, index: usize) -> i16;

    /// Writes one output frame at `index`.
    fn write(&mut self, index: usize, frame: [i16; 2]);
}

impl BlockBuffer for (&[i16], &mut [[i16; 2]]) {
    const LAYOUT: OutputLayout = OutputLayout::Stereo;

    #[inline]
    fn sample(&self, index: usize) -> i16 {
        self.0[index]
    }

    #[inline]
    fn write(&mut self, index: usize, frame: [i16; 2]) {
        self.1[index] = frame;
    }
}

impl BlockBuffer for (&[i16], &mut [i16], &mut [i16]) {
    const LAYOUT: OutputLayout = OutputLayout::Stereo;

    #[inline]
    fn sample(&self, index: usize) -> i16 {
        self.0[index]
    }

    #[inline]
    fn write(&mut self, index: usize, frame: [i16; 2]) {
        self.1[index] = frame[0];
        self.2[index] = frame[1];
    }
}

impl BlockBuffer for &mut [i16] {
    const LAYOUT: OutputLayout = OutputLayout::Mono;

    #[inline]
    fn sample(&self, index: usize) -> i16 {
        self[index]
    }

    #[inline]
    fn write(&mut self, index: usize, frame: [i16; 2]) {
        self[index] = frame[0];
    }
}

impl BlockBuffer for (&[f32], &mut [[f32; 2]]) {
    const LAYOUT: OutputLayout = OutputLayout::Stereo;

    #[inline]
    fn sample(&self, index: usize) -> i16 {
        pcm_from_f32(self.0[index])
    }

    #[inline]
    fn write(&mut self, index: usize, frame: [i16; 2]) {
        self.1[index] = frame.map(pcm_to_f32);
    }
}

impl BlockBuffer for (&[f32], &mut [f32], &mut [f32]) {
    const LAYOUT: OutputLayout = OutputLayout::Stereo;

    #[inline]
    fn sample(&self, index: usize) -> i16 {
        pcm_from_f32(self.0[index])
    }

    #[inline]
    fn write(&mut self, index: usize, frame: [i16; 2]) {
        self.1[index] = pcm_to_f32(frame[0]);
        self.2[index] = pcm_to_f32(frame[1]);
    }
}

impl BlockBuffer for &mut [f32] {
    const LAYOUT: OutputLayout = OutputLayout::Mono;

    #[inline]
    fn sample(&self, index: usize) -> i16 {
        pcm_from_f32(self[index])
    }

    #[inline]
    fn write(&mut self, index: usize, frame: [i16; 2]) {
        self[index] = pcm_to_f32(frame[0]);
    }
}

/// A snapshot of the pitch analysis and the output level that you can copy.
///
/// Get it with [`Processor::feedback`] or [`Processor::take_feedback`]. The
/// pitch fields describe the tracked input and the correction target. The
/// peak measures the final clipped output of each call. `Default` gives a
/// snapshot with all zeros and no target. It does not read the nominal
/// latency of a prepared processor.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[cfg_attr(
    all(feature = "wasm", target_arch = "wasm32"),
    derive(serde::Serialize, serde::Deserialize, tsify::Tsify),
    serde(rename_all = "camelCase"),
    tsify(large_number_types_as_bigints)
)]
pub struct Feedback {
    /// The pitch-correction ratio from the last processed frame, where 1 is
    /// unity.
    ///
    /// It does not include the configured pitch shift or the ratios of
    /// individual voices. It is zero before processing, after a reset or after
    /// a change of latency mode.
    pub resample_ratio: f32,
    /// The reported input pitch period in samples, with fractional samples.
    ///
    /// It is zero if the input is unvoiced or outside the active vocal range
    /// of [`crate::PitchConfig`].
    pub period_samples: f32,
    /// The reported input pitch frequency in hertz.
    ///
    /// The value comes from the sample rate and the current tracked period.
    /// Because the active vocal range uses a small period tolerance, a
    /// boundary value can be slightly outside the nominal hertz bounds. It is
    /// zero if the estimate is not reported.
    pub frequency_hz: f32,
    /// The correction target or the input pitch, as a MIDI note number.
    ///
    /// The value is the selected correction pitch class if all of these
    /// conditions are true:
    ///
    /// - Correction is enabled.
    /// - The active note table is not empty.
    /// - A tracking update selected a target after the last table change,
    ///   reset or tracking restart.
    ///
    /// The pitch class is in the octave nearest to the reported input. In
    /// other cases, the value is the input pitch as a fractional MIDI note. It
    /// is not the final pitch of shifted output or harmony output.
    ///
    /// The value is `None` if [`voiced`](Self::voiced) is `false`, and only
    /// then. This occurs if the input is unvoiced or if its period is outside
    /// the active vocal range. A target table that has no selected target does
    /// not give `None`.
    pub target_midi_note: Option<f32>,
    /// This field is `true` if the current pitch estimate is positive and
    /// inside the active vocal range.
    ///
    /// This is not an amplitude gate or a confidence score. A tracking result
    /// can stay between detector updates.
    pub voiced: bool,
    /// The largest absolute clipped output sample, divided by 32768.
    ///
    /// The peak window starts at construction, at a reset, at a change of
    /// latency mode or at a call to [`Processor::take_feedback`]. The value is
    /// in 0..=32767/32768. Mono calls measure the sample after the downmix.
    /// [`Processor::feedback`] does not clear the value.
    pub peak_level: f32,
    /// The number of frames processed since construction or the last reset,
    /// with drain frames included.
    ///
    /// The count saturates at `u64::MAX`. After the tail frames, the next
    /// non-empty drain call returns zero and resets this count.
    pub processed_frames: u64,
    /// The nominal latency in host frames, as [`Processor::latency_frames`]
    /// gives.
    #[cfg_attr(
        all(feature = "wasm", target_arch = "wasm32"),
        serde(serialize_with = "crate::wasm::serialize_frame_count"),
        tsify(type = "number")
    )]
    pub latency_frames: usize,
}

/// A snapshot of the pitch, the voices, the levels and the effect state that
/// you can copy.
///
/// Get it with [`Processor::telemetry`] or [`Processor::take_telemetry`]. The
/// telemetry is for meters and displays. No audio calculation reads it.
/// `Default` gives a snapshot with all zeros and no target.
///
/// The three peak fields measure a window. The window starts at
/// construction, at a reset, at a change of latency mode or at a call to
/// [`Processor::take_telemetry`]. This window is independent of the peak
/// window of [`Feedback`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[non_exhaustive]
#[cfg_attr(
    all(feature = "wasm", target_arch = "wasm32"),
    derive(serde::Deserialize, tsify::Tsify),
    serde(rename_all = "camelCase"),
    tsify(large_number_types_as_bigints)
)]
pub struct Telemetry {
    /// The number of frames processed since construction or the last reset,
    /// as [`Feedback::processed_frames`] gives.
    pub processed_frames: u64,
    /// The largest absolute input sample in the window, divided by 32768.
    ///
    /// The measurement is before Punch and Warm. The value is in 0..=1.
    pub input_peak: f32,
    /// The largest absolute clipped sample of the left and the right output
    /// in the window, divided by 32768.
    ///
    /// The measurement is after the output gain, the global mix and the bypass.
    /// In mono calls, both entries measure the mono sample after the downmix.
    /// Each value is in 0..=32767/32768.
    pub output_peak: [f32; 2],
    /// The largest absolute wet contribution of the reverb in the window,
    /// where 1 is full scale.
    ///
    /// The contribution is the wet signal times the mix, before the output
    /// gain. Stereo calls measure the larger of the two channels. Mono calls
    /// measure the wet signal after the downmix. Active bypass tails also
    /// update this peak. While the reverb is idle in bypass, the window gets no
    /// new values.
    pub reverb_wet_peak: f32,
    /// The pitch-correction ratio from the last processed frame, where 1 is
    /// unity, as [`Feedback::resample_ratio`] gives.
    ///
    /// It does not include the configured pitch shift or the ratios of
    /// individual voices. It is zero before the first frame, after a reset or
    /// after a change of latency mode.
    pub resample_ratio: f32,
    /// The reported input pitch period in samples, with fractional samples, as
    /// [`Feedback::period_samples`] gives.
    ///
    /// If [`voiced`](Self::voiced) is `false`, this value is zero. The active
    /// vocal range of [`crate::PitchConfig`] applies to this report.
    pub period_samples: f32,
    /// The reported input pitch frequency in hertz, as
    /// [`Feedback::frequency_hz`] gives.
    ///
    /// The value comes from the sample rate and
    /// [`period_samples`](Self::period_samples). If [`voiced`](Self::voiced)
    /// is `false`, this value is zero.
    pub frequency_hz: f32,
    /// The correction target or the input pitch, as a MIDI note number, as
    /// [`Feedback::target_midi_note`] gives.
    ///
    /// If correction selects a note from a non-empty table, the value is that
    /// pitch class in the nearest octave. In other cases, the value is the
    /// fractional MIDI note of the input. If [`voiced`](Self::voiced) is
    /// `false`, and only then, this value is `None`.
    pub target_midi_note: Option<f32>,
    /// This field is `true` if the current pitch estimate is positive and
    /// inside the active vocal range of [`crate::PitchConfig`].
    ///
    /// This is not an amplitude gate or a confidence score. A result can stay
    /// between detector updates.
    pub voiced: bool,
    /// How periodic the tracked input is, in 0..=1.
    ///
    /// The value is 1 for a signal that repeats exactly at the tracked
    /// period. It is 0 for a signal with no relation between cycles and
    /// during pitch acquisition. Use it as a confidence score for
    /// [`voiced`](Self::voiced). The tracker updates the related sums on each
    /// frame.
    pub clarity: f32,
    /// This field is `true` if the pitch tracker follows a period. It is
    /// `false` during pitch acquisition.
    pub tracking: bool,
    /// The number of valid entries in [`voice_ratios`](Self::voice_ratios)
    /// and [`voice_gains`](Self::voice_gains).
    ///
    /// The value is 5 in Harmony mode. In Choir mode, it is
    /// [`crate::ResynthesisConfig::choir_voices`], in 1..=16.
    pub voice_count: u8,
    /// The pitch ratio of each voice on the last frame, where 1 is the input
    /// pitch.
    ///
    /// Entry zero is the lead voice. In Harmony mode, entries 1 to 4 are the
    /// harmony voices. In Choir mode, the entries after the lead are the
    /// secondary voices. Each ratio includes the correction, the configured
    /// pitch shift and the ratio of the voice. The entries after
    /// [`voice_count`](Self::voice_count) are zero. In JavaScript, this field
    /// is a `Float32Array` of length `voiceCount`.
    #[cfg_attr(
        all(feature = "wasm", target_arch = "wasm32"),
        serde(deserialize_with = "crate::wasm::deserialize_voice_array"),
        tsify(type = "Float32Array")
    )]
    pub voice_ratios: [f32; 16],
    /// The linear gain of each voice, in the order of
    /// [`voice_ratios`](Self::voice_ratios).
    ///
    /// The lead and the choir voices have a gain of 1. The gain of a harmony
    /// voice is its controller envelope, in 0..=3.98095703125. This envelope
    /// includes the MIDI velocity gain, where velocity 127 gives the maximum,
    /// approximately +12 dB. The envelope is zero for an inactive harmony
    /// voice. The harmony controller updates its envelopes every 101 frames.
    ///
    /// These values are before [`crate::ResynthesisConfig::lead_gain`],
    /// [`crate::ResynthesisConfig::harmony_gain`],
    /// [`crate::HarmonyConfig::voice_gains`],
    /// [`crate::HarmonyConfig::voice_mutes`] and the stereo pan. In JavaScript,
    /// this field is a `Float32Array` of length `voiceCount`.
    #[cfg_attr(
        all(feature = "wasm", target_arch = "wasm32"),
        serde(deserialize_with = "crate::wasm::deserialize_voice_array"),
        tsify(type = "Float32Array")
    )]
    pub voice_gains: [f32; 16],
    /// The effective linear gain of Punch at the current envelope level.
    ///
    /// The value reflects the smoothed drive boost from the two input
    /// envelopes, the configured input gain and any attenuation from the
    /// output ceiling. Punch updates it on each enabled frame. The value is 1
    /// while Punch is disabled.
    pub punch_gain: f32,
    /// The linear gain that Warm applies before its saturation curve and
    /// removes after it.
    ///
    /// The value tracks the inverse of the input peak envelope, with +30 dB
    /// for input below -30 dB. Warm reduces it immediately on attacks, smooths
    /// it during release and updates it on each enabled frame. The value is 1
    /// while Warm is disabled.
    pub warm_gain: f32,
    /// The active length of the Alien loop in frames.
    ///
    /// It equals [`crate::AlienConfig::loop_frames`] after any active wet fade
    /// to zero finishes.
    pub alien_loop_frames: u32,
    /// The current frame in the Alien loop. It is less than
    /// [`alien_loop_frames`](Self::alien_loop_frames).
    ///
    /// The reverse reader is two times this number of frames behind the
    /// write position after loop capture completes.
    pub alien_phase_frames: u32,
    /// The wrapping count of formant analyses since construction.
    ///
    /// While the formant stage is enabled, the count increases every 441
    /// frames in standard mode and every 128 frames in low-latency mode.
    /// Compare two values to find if [`Processor::formant_envelope`] can give
    /// a new result.
    pub formant_generation: u32,
}

impl Telemetry {
    /// Returns the pitch ratios of the active voices, from `0` to
    /// [`voice_count`](Self::voice_count).
    ///
    /// If `voice_count` is more than 16, this method limits the slice length
    /// to 16.
    pub fn active_voice_ratios(&self) -> &[f32] {
        self.active_voice_slice(&self.voice_ratios)
    }

    /// Returns the linear gains of the active voices, from `0` to
    /// [`voice_count`](Self::voice_count).
    ///
    /// If `voice_count` is more than 16, this method limits the slice length
    /// to 16.
    pub fn active_voice_gains(&self) -> &[f32] {
        self.active_voice_slice(&self.voice_gains)
    }

    /// Limits a 16-voice array to [`voice_count`](Self::voice_count) entries.
    fn active_voice_slice<'a>(&self, values: &'a [f32; 16]) -> &'a [f32] {
        let count = usize::from(self.voice_count).min(values.len());
        &values[..count]
    }
}
