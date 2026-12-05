//! Master real-time DSP execution pipeline (`DspGraph`) and input format
//! conditioning (`i16`, packed `i24`, `i32`, `f32` -> planar `f32`).
//!
//! Designed for strictly zero-allocation real-time audio callback execution.
//! Parameter snapshots ([`DspGraphConfig`]) are applied in-place into pre-allocated
//! bus slots, biquad arrays, and delay lines without touching the heap.

#![forbid(unsafe_code)]

use crate::biquad::{BiquadBank4, BiquadCoeffs, EqBandParams, SmoothedBiquad};
use crate::crossover::{CrossoverMode, CrossoverOrder, LinkwitzRileyCrossover};
use crate::db_to_linear;
use crate::delay_line::SmoothedDelayLine;
use crate::limiter::PeakLimiter;
use crate::matrix::{
    mix_scaled_add, mix_sum2_scaled_add, ChannelLayout, InputChannel, MixCoefficients, RouteConfig,
    RoutingMatrix, CH_FC, CH_FL, CH_FR, CH_LFE, CH_RL, CH_RR, CH_SL, CH_SR, MAX_INPUT_CHANNELS,
    MAX_ROUTES_PER_BUS,
};
use crate::metering::LevelMeter;
use serde::{Deserialize, Serialize};
use wide::f32x8;

/// Maximum parametric EQ bands per output bus (fixed pre-allocated capacity).
pub const MAX_EQ_BANDS: usize = 10;

/// Maximum delay supported per output bus in milliseconds (2000 ms per spec).
pub const MAX_DELAY_MS: f32 = 2000.0;

/// Minimum signed delay offset supported per output bus in milliseconds (-2000 ms).
/// Negative values advance a bus relative to all other active buses by shifting the
/// shared baseline delay upward automatically.
pub const MIN_DELAY_MS: f32 = -2000.0;

/// Immutable snapshot of a single output bus's DSP parameters.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutputBusConfig {
    pub routes: Vec<RouteConfig>,
    pub eq_bands: Vec<EqBandParams>,
    pub crossover_mode: CrossoverMode,
    pub crossover_order: CrossoverOrder,
    pub crossover_freq_hz: f32,
    pub delay_ms: f32,
    pub gain_db: f32,
    pub mute: bool,
    pub phase_invert: bool,
    pub device_id: String,
    pub device_channel: u16,
    pub active: bool,
    #[serde(default)]
    pub auto_sync: bool,
    #[serde(default)]
    pub auto_align: bool,
    #[serde(default)]
    pub calibrated_os_latency_ms: f32,
    #[serde(default)]
    pub exclusive_mode: bool,
}

impl Default for OutputBusConfig {
    fn default() -> Self {
        Self {
            routes: vec![RouteConfig::new(InputChannel::MonoSum)],
            eq_bands: Vec::new(),
            crossover_mode: CrossoverMode::Bypass,
            crossover_order: CrossoverOrder::Lr4,
            crossover_freq_hz: 80.0,
            delay_ms: 0.0,
            gain_db: 0.0,
            mute: false,
            phase_invert: false,
            device_id: String::new(),
            device_channel: 0,
            active: true,
            auto_sync: false,
            auto_align: false,
            calibrated_os_latency_ms: 0.0,
            exclusive_mode: false,
        }
    }
}

/// Complete real-time DSP parameter snapshot swapped atomically from control thread
/// to audio thread (e.g. via `arc-swap`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DspGraphConfig {
    /// Monotonically increasing generation counter so the audio thread skips
    /// redundant coefficient recalculations when nothing changed.
    pub generation: u64,
    #[serde(default)]
    pub master_gain_db: f32,
    #[serde(default = "default_limiter_enabled")]
    pub limiter_enabled: bool,
    #[serde(default)]
    pub mix_coefficients: MixCoefficients,
    pub buses: Vec<OutputBusConfig>,
}

impl Default for DspGraphConfig {
    fn default() -> Self {
        Self {
            generation: 0,
            master_gain_db: 0.0,
            limiter_enabled: true,
            mix_coefficients: MixCoefficients::default(),
            buses: Vec::new(),
        }
    }
}

const fn default_limiter_enabled() -> bool {
    true
}

impl DspGraphConfig {
    /// Default stereo passthrough graph (Bus 0 = Left, Bus 1 = Right).
    #[must_use]
    pub fn stereo_passthrough() -> Self {
        Self {
            generation: 1,
            master_gain_db: 0.0,
            limiter_enabled: false,
            mix_coefficients: MixCoefficients::default(),
            buses: vec![
                OutputBusConfig {
                    routes: vec![RouteConfig::new(InputChannel::Left)],
                    ..OutputBusConfig::default()
                },
                OutputBusConfig {
                    routes: vec![RouteConfig::new(InputChannel::Right)],
                    ..OutputBusConfig::default()
                },
            ],
        }
    }
}

/// Pre-allocated per-bus real-time DSP processing chain.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct OutputBus {
    eq_chain: [SmoothedBiquad; MAX_EQ_BANDS],
    crossover: LinkwitzRileyCrossover,
    crossover_mode: CrossoverMode,
    delay: SmoothedDelayLine,
    base_delay_ms: f32,
    auto_align_delay_ms: f32,
    sample_rate: f32,
    meter: LevelMeter,
    limiter: PeakLimiter,
    limiter_enabled: bool,
    gain_linear: f32,
    target_gain_linear: f32,
    mute: bool,
    phase_invert: bool,
    config_active: bool,
    has_audible_route: bool,
    silent: bool,
    output_buffer: Vec<f32>,
}

impl OutputBus {
    /// Allocate an output bus for `block_size` frames at `sample_rate`.
    #[must_use]
    pub fn new(sample_rate: f32, block_size: usize) -> Self {
        let max_delay_samples = ((MAX_DELAY_MS * 0.001) * sample_rate).ceil() as usize;
        Self {
            eq_chain: std::array::from_fn(|_| {
                SmoothedBiquad::new(BiquadCoeffs::UNITY, SmoothedBiquad::DEFAULT_RAMP_SAMPLES)
            }),
            crossover: LinkwitzRileyCrossover::new(CrossoverOrder::Lr4, 80.0, sample_rate),
            crossover_mode: CrossoverMode::Bypass,
            delay: SmoothedDelayLine::new(
                max_delay_samples,
                SmoothedDelayLine::DEFAULT_RAMP_SAMPLES,
            ),
            base_delay_ms: 0.0,
            auto_align_delay_ms: 0.0,
            sample_rate,
            meter: LevelMeter::new(sample_rate, 0.300),
            limiter: PeakLimiter::new(sample_rate),
            limiter_enabled: true,
            gain_linear: 1.0,
            target_gain_linear: 1.0,
            mute: false,
            phase_invert: false,
            config_active: false,
            has_audible_route: false,
            silent: true,
            output_buffer: vec![0.0; block_size],
        }
    }

    /// Apply configuration in-place without allocating.
    pub fn apply_config(
        &mut self,
        cfg: &OutputBusConfig,
        global_delay_offset_ms: f32,
        master_gain_linear: f32,
        limiter_enabled: bool,
        sample_rate: f32,
    ) {
        self.sample_rate = sample_rate;
        self.limiter.set_sample_rate(sample_rate);
        self.limiter_enabled = limiter_enabled;
        for (i, slot) in self.eq_chain.iter_mut().enumerate() {
            let target = cfg
                .eq_bands
                .get(i)
                .map_or(BiquadCoeffs::UNITY, |band| band.to_coeffs(sample_rate));
            slot.set_target_coefficients(target);
        }

        self.crossover_mode = cfg.crossover_mode;
        self.crossover
            .reconfigure(cfg.crossover_order, cfg.crossover_freq_hz, sample_rate);

        let shifted_delay =
            cfg.delay_ms.clamp(MIN_DELAY_MS, MAX_DELAY_MS) + global_delay_offset_ms.max(0.0);
        self.base_delay_ms = shifted_delay.clamp(0.0, MAX_DELAY_MS);
        if !cfg.auto_align {
            self.auto_align_delay_ms = 0.0;
        }
        let effective_delay_ms =
            (self.base_delay_ms + self.auto_align_delay_ms).clamp(0.0, MAX_DELAY_MS);
        self.delay.set_delay_ms(effective_delay_ms, sample_rate);

        self.mute = cfg.mute;
        self.phase_invert = cfg.phase_invert;
        let lin = if cfg.mute {
            0.0
        } else {
            let g = db_to_linear(cfg.gain_db) * master_gain_linear;
            if cfg.phase_invert {
                -g
            } else {
                g
            }
        };
        self.target_gain_linear = lin;

        self.config_active = cfg.active;
        self.has_audible_route = cfg
            .routes
            .iter()
            .take(MAX_ROUTES_PER_BUS)
            .any(|r| r.effective_gain() != 0.0);
    }

    /// Mark a bus slot beyond `config.buses.len()` as inactive.
    pub fn deactivate(&mut self) {
        self.config_active = false;
        self.has_audible_route = false;
    }

    /// Whether this bus needs DSP processing on the current block.
    #[inline]
    #[must_use]
    #[allow(clippy::float_cmp)] // `gain_linear` is assigned exact `0.0` at mute/silence completion.
    pub fn is_active(&self) -> bool {
        self.config_active && self.has_audible_route && !(self.mute && self.gain_linear == 0.0)
    }

    /// Whether this bus has already transitioned to silent and cleared its state.
    #[inline]
    #[must_use]
    pub fn is_silent(&self) -> bool {
        self.silent
    }

    /// Dynamically adjust cross-output auto-alignment delay (`extra_delay_ms`) on top
    /// of the user-configured base delay. Zero allocations.
    pub fn set_auto_align_delay_ms(&mut self, extra_delay_ms: f32) {
        let clamped = extra_delay_ms.clamp(0.0, MAX_DELAY_MS);
        if (self.auto_align_delay_ms - clamped).abs() > 0.01 {
            self.auto_align_delay_ms = clamped;
            let total = (self.base_delay_ms + clamped).clamp(0.0, MAX_DELAY_MS);
            self.delay.set_delay_ms(total, self.sample_rate);
        }
    }

    /// Current dynamic cross-output alignment delay in milliseconds.
    #[inline]
    #[must_use]
    pub fn auto_align_delay_ms(&self) -> f32 {
        self.auto_align_delay_ms
    }

    /// Effective total delay (`base_delay_ms + auto_align_delay_ms`) clamped to `[0, MAX_DELAY_MS]`.
    #[inline]
    #[must_use]
    pub fn total_delay_ms(&self) -> f32 {
        (self.base_delay_ms + self.auto_align_delay_ms).clamp(0.0, MAX_DELAY_MS)
    }

    /// Transition an inactive bus to silence once: clear filters/buffer and set `gain_linear = 0.0`
    /// so any subsequent reactivation fades in over one block rather than clicking.
    fn go_silent(&mut self) {
        self.reset();
        self.gain_linear = 0.0;
        self.silent = true;
    }

    /// Execute pre-EQ crossover stage on `output_buffer[..frames]`. Zero allocations.
    #[inline]
    pub fn process_pre_eq(&mut self, frames: usize) {
        let n = frames.min(self.output_buffer.len());
        self.crossover
            .process_in_place(&mut self.output_buffer[..n], self.crossover_mode);
    }

    /// Execute scalar multi-band EQ chain on `output_buffer[..frames]`, skipping
    /// identity slots. Zero allocations.
    #[inline]
    pub fn process_eq_scalar(&mut self, frames: usize) {
        let n = frames.min(self.output_buffer.len());
        let buf = &mut self.output_buffer[..n];
        for eq in &mut self.eq_chain {
            if !eq.is_identity() {
                eq.process_block_smoothed(buf);
            }
        }
    }

    /// Execute post-EQ stages (`Gain/Mute/Invert -> Delay -> Limiter -> Meter`) on
    /// `output_buffer[..frames]`. Zero allocations.
    pub fn process_post_eq(&mut self, frames: usize) {
        let n = frames.min(self.output_buffer.len());
        let buf = &mut self.output_buffer[..n];

        // 3. Smoothed bus gain / mute / polarity invert
        let target = self.target_gain_linear;
        let mut current = self.gain_linear;
        if (current - target).abs() > 1e-6 {
            let step = (target - current) / (n.max(1) as f32);
            for s in buf.iter_mut() {
                current += step;
                *s *= current;
            }
            self.gain_linear = target;
        } else if (target - 1.0).abs() > 1e-6 {
            if target == 0.0 {
                buf.fill(0.0);
            } else {
                scale_slice_simd(buf, target);
            }
        }

        // 4. Latency alignment delay line (linear micro-ramp or raised-cosine crossfade)
        self.delay.process_block(buf);

        // 5. Optional brickwall safety peak limiter (-0.3 dBFS)
        if self.limiter_enabled {
            self.limiter.process_in_place(buf);
        }

        // 6. Lock-free SIMD Peak & RMS meter update
        self.meter.update(buf);
    }

    /// Process the bus's `output_buffer[..frames]` in-place:
    /// Crossover -> EQ chain -> smoothed Gain/Mute/Invert -> Delay -> Limiter -> Metering.
    /// Zero allocations.
    pub fn process_in_place(&mut self, frames: usize) {
        self.process_pre_eq(frames);
        self.process_eq_scalar(frames);
        self.process_post_eq(frames);
    }

    /// Borrow the lock-free level meter for this bus.
    #[inline]
    #[must_use]
    pub fn meter(&self) -> &LevelMeter {
        &self.meter
    }

    /// Borrow the processed output buffer.
    #[inline]
    #[must_use]
    pub fn output_buffer(&self) -> &[f32] {
        &self.output_buffer
    }

    /// Reset all DSP states on this bus.
    pub fn reset(&mut self) {
        for eq in &mut self.eq_chain {
            eq.reset();
        }
        self.crossover.reset();
        self.delay.reset();
        self.limiter.reset();
        self.meter.reset();
        self.output_buffer.fill(0.0);
    }
}

/// Multiply `buf[i] *= gain` using 8-lane SIMD (`wide::f32x8`). Zero allocations.
#[inline]
pub fn scale_slice_simd(buf: &mut [f32], gain: f32) {
    let g = f32x8::splat(gain);
    let mut i = 0usize;
    while i + 8 <= buf.len() {
        let v = f32x8::new([
            buf[i],
            buf[i + 1],
            buf[i + 2],
            buf[i + 3],
            buf[i + 4],
            buf[i + 5],
            buf[i + 6],
            buf[i + 7],
        ]);
        let res = (v * g).to_array();
        buf[i..i + 8].copy_from_slice(&res);
        i += 8;
    }
    for s in &mut buf[i..] {
        *s *= gain;
    }
}

fn split_four_mut<T>(slice: &mut [T], i0: usize, i1: usize, i2: usize, i3: usize) -> [&mut T; 4] {
    debug_assert!(i0 < i1 && i1 < i2 && i2 < i3 && i3 < slice.len());
    let (head0, tail0) = slice.split_at_mut(i1);
    let (head1, tail1) = tail0.split_at_mut(i2 - i1);
    let (head2, tail2) = tail1.split_at_mut(i3 - i2);
    [&mut head0[i0], &mut head1[0], &mut head2[0], &mut tail2[0]]
}

fn process_four_buses_eq_simd(bank: &mut BiquadBank4, buses: [&mut OutputBus; 4], frames: usize) {
    let [b0, b1, b2, b3] = buses;
    for slot in 0..MAX_EQ_BANDS {
        let active0 = !b0.eq_chain[slot].is_identity();
        let active1 = !b1.eq_chain[slot].is_identity();
        let active2 = !b2.eq_chain[slot].is_identity();
        let active3 = !b3.eq_chain[slot].is_identity();
        if !(active0 || active1 || active2 || active3) {
            continue;
        }
        let any_ramping = b0.eq_chain[slot].is_ramping()
            || b1.eq_chain[slot].is_ramping()
            || b2.eq_chain[slot].is_ramping()
            || b3.eq_chain[slot].is_ramping();

        if any_ramping {
            if active0 {
                let n = frames.min(b0.output_buffer.len());
                b0.eq_chain[slot].process_block_smoothed(&mut b0.output_buffer[..n]);
            }
            if active1 {
                let n = frames.min(b1.output_buffer.len());
                b1.eq_chain[slot].process_block_smoothed(&mut b1.output_buffer[..n]);
            }
            if active2 {
                let n = frames.min(b2.output_buffer.len());
                b2.eq_chain[slot].process_block_smoothed(&mut b2.output_buffer[..n]);
            }
            if active3 {
                let n = frames.min(b3.output_buffer.len());
                b3.eq_chain[slot].process_block_smoothed(&mut b3.output_buffer[..n]);
            }
        } else {
            let coeffs = [
                b0.eq_chain[slot].filter().coefficients(),
                b1.eq_chain[slot].filter().coefficients(),
                b2.eq_chain[slot].filter().coefficients(),
                b3.eq_chain[slot].filter().coefficients(),
            ];
            let (s1_0, s2_0) = b0.eq_chain[slot].filter().state();
            let (s1_1, s2_1) = b1.eq_chain[slot].filter().state();
            let (s1_2, s2_2) = b2.eq_chain[slot].filter().state();
            let (s1_3, s2_3) = b3.eq_chain[slot].filter().state();
            bank.set_coefficients(coeffs);
            bank.set_states([s1_0, s1_1, s1_2, s1_3], [s2_0, s2_1, s2_2, s2_3]);
            bank.process_block_4([
                &mut b0.output_buffer[..frames],
                &mut b1.output_buffer[..frames],
                &mut b2.output_buffer[..frames],
                &mut b3.output_buffer[..frames],
            ]);
            let (ns1, ns2) = bank.states();
            b0.eq_chain[slot].filter_mut().set_state(ns1[0], ns2[0]);
            b1.eq_chain[slot].filter_mut().set_state(ns1[1], ns2[1]);
            b2.eq_chain[slot].filter_mut().set_state(ns1[2], ns2[2]);
            b3.eq_chain[slot].filter_mut().set_state(ns1[3], ns2[3]);
        }
    }
}

/// Master real-time DSP graph orchestrating up to 7.1 multichannel input
/// conditioning, routing matrix (including bus-to-bus chaining), and all output
/// bus DSP chains per audio quantum.
#[derive(Debug, Clone)]
pub struct DspGraph {
    sample_rate: f32,
    block_size: usize,
    applied_generation: u64,
    routing_matrix: RoutingMatrix,
    output_buses: Vec<OutputBus>,
    eq_simd_bank: BiquadBank4,
    scratch_inputs: [Vec<f32>; MAX_INPUT_CHANNELS],
    active_layout: ChannelLayout,
    viz_buffer: Vec<f32>,
    last_frames: usize,
}

impl DspGraph {
    const MAX_STACK_ACTIVE_BUSES: usize = 64;

    /// Construct a pre-allocated DSP graph supporting up to `num_buses` simultaneous
    /// output buses and audio blocks up to `max_block_size` frames.
    #[must_use]
    pub fn new(sample_rate: f32, max_block_size: usize, num_buses: usize) -> Self {
        let output_buses = (0..num_buses)
            .map(|_| OutputBus::new(sample_rate, max_block_size))
            .collect();
        Self {
            sample_rate,
            block_size: max_block_size,
            applied_generation: 0,
            routing_matrix: RoutingMatrix::new(num_buses),
            output_buses,
            eq_simd_bank: BiquadBank4::default(),
            scratch_inputs: std::array::from_fn(|_| vec![0.0; max_block_size]),
            active_layout: ChannelLayout::Stereo,
            viz_buffer: vec![0.0; max_block_size],
            last_frames: 0,
        }
    }

    /// Sample rate in Hz.
    #[inline]
    #[must_use]
    pub fn sample_rate(&self) -> f32 {
        self.sample_rate
    }

    /// Active capture speaker layout detected/supplied on the last block.
    #[inline]
    #[must_use]
    pub fn active_layout(&self) -> ChannelLayout {
        self.active_layout
    }

    /// Maximum block size in frames.
    #[inline]
    #[must_use]
    pub fn max_block_size(&self) -> usize {
        self.block_size
    }

    /// Number of pre-allocated output bus slots.
    #[inline]
    #[must_use]
    pub fn num_buses(&self) -> usize {
        self.output_buses.len()
    }

    /// Apply a [`DspGraphConfig`] snapshot in-place. Zero heap allocations; safe
    /// to call at the start of an audio block whenever `config.generation` advances.
    pub fn apply_config(&mut self, config: &DspGraphConfig) {
        if config.generation != 0 && config.generation == self.applied_generation {
            return;
        }
        self.applied_generation = config.generation;

        self.routing_matrix
            .set_mix_coefficients(config.mix_coefficients);
        let master_lin = db_to_linear(config.master_gain_db.clamp(-60.0, 24.0));
        let count = config.buses.len().min(self.output_buses.len());
        let min_active_delay = config
            .buses
            .iter()
            .take(count)
            .filter(|b| b.active)
            .map(|b| b.delay_ms.clamp(MIN_DELAY_MS, MAX_DELAY_MS))
            .fold(0.0_f32, f32::min);
        let global_delay_offset_ms = (-min_active_delay).max(0.0);

        for (idx, bus_cfg) in config.buses.iter().take(count).enumerate() {
            self.routing_matrix.set_routes_slice(idx, &bus_cfg.routes);
            self.output_buses[idx].apply_config(
                bus_cfg,
                global_delay_offset_ms,
                master_lin,
                config.limiter_enabled,
                self.sample_rate,
            );
        }
        for idx in count..self.output_buses.len() {
            self.routing_matrix.clear_routes(idx);
            self.output_buses[idx].deactivate();
        }
    }

    /// Reset all internal filter/delay/meter states.
    pub fn reset(&mut self) {
        for bus in &mut self.output_buses {
            bus.reset();
        }
        for buf in &mut self.scratch_inputs {
            buf.fill(0.0);
        }
        self.viz_buffer.fill(0.0);
    }

    /// Process interleaved `f32` audio (`num_channels >= 1`, supporting Mono, Stereo,
    /// 5.1, and 7.1 surround capture). Zero allocations.
    pub fn process_interleaved(&mut self, interleaved_input: &[f32], num_channels: usize) {
        if num_channels == 0 {
            self.last_frames = 0;
            return;
        }
        let frames = (interleaved_input.len() / num_channels).min(self.block_size);
        if frames == 0 {
            self.last_frames = 0;
            return;
        }

        self.active_layout = deinterleave_multichannel(
            interleaved_input,
            num_channels,
            &mut self.scratch_inputs,
            frames,
        );
        self.run_pipeline(frames);
    }

    /// Process planar stereo `f32` buffers directly. Zero allocations.
    pub fn process_planar(&mut self, left: &[f32], right: &[f32]) {
        let frames = left.len().min(right.len()).min(self.block_size);
        if frames == 0 {
            self.last_frames = 0;
            return;
        }
        self.scratch_inputs[CH_FL][..frames].copy_from_slice(&left[..frames]);
        self.scratch_inputs[CH_FR][..frames].copy_from_slice(&right[..frames]);
        for ch_buf in self.scratch_inputs.iter_mut().skip(2) {
            ch_buf[..frames].fill(0.0);
        }
        self.active_layout = ChannelLayout::Stereo;
        self.run_pipeline(frames);
    }

    /// Process planar multichannel `f32` buffers (`1..=8` channels in `[FL, FR, FC, LFE, RL, RR, SL, SR]`
    /// order matching `layout`). Missing trailing channels are zero-filled. Zero allocations.
    pub fn process_multichannel_planar(&mut self, channels: &[&[f32]], layout: ChannelLayout) {
        if channels.is_empty() {
            self.last_frames = 0;
            return;
        }
        let frames = channels
            .iter()
            .take(MAX_INPUT_CHANNELS)
            .map(|c| c.len())
            .min()
            .unwrap_or(0)
            .min(self.block_size);
        if frames == 0 {
            self.last_frames = 0;
            return;
        }

        let copy_count = channels.len().min(MAX_INPUT_CHANNELS);
        for (dst, src) in self.scratch_inputs[..copy_count]
            .iter_mut()
            .zip(channels[..copy_count].iter())
        {
            dst[..frames].copy_from_slice(&src[..frames]);
        }
        for dst in &mut self.scratch_inputs[copy_count..] {
            dst[..frames].fill(0.0);
        }
        if copy_count == 1 {
            let (fl, fr_and_rest) = self.scratch_inputs.split_at_mut(1);
            fr_and_rest[0][..frames].copy_from_slice(&fl[0][..frames]);
        }
        self.active_layout = layout;
        self.run_pipeline(frames);
    }

    fn run_pipeline(&mut self, frames: usize) {
        self.last_frames = frames;
        let layout = self.active_layout;
        let inputs_ref: [&[f32]; MAX_INPUT_CHANNELS] = [
            &self.scratch_inputs[CH_FL][..frames],
            &self.scratch_inputs[CH_FR][..frames],
            &self.scratch_inputs[CH_FC][..frames],
            &self.scratch_inputs[CH_LFE][..frames],
            &self.scratch_inputs[CH_RL][..frames],
            &self.scratch_inputs[CH_RR][..frames],
            &self.scratch_inputs[CH_SL][..frames],
            &self.scratch_inputs[CH_SR][..frames],
        ];
        self.viz_buffer[..frames].fill(0.0);

        let use_simd_batch = !self.routing_matrix.has_bus_routes()
            && self.output_buses.len() <= Self::MAX_STACK_ACTIVE_BUSES;

        let active_viz_buses = if use_simd_batch {
            run_pipeline_simd_batched(
                &self.routing_matrix,
                &mut self.output_buses,
                &mut self.eq_simd_bank,
                &mut self.viz_buffer[..frames],
                &inputs_ref,
                layout,
                frames,
            )
        } else {
            run_pipeline_sequential(
                &self.routing_matrix,
                &mut self.output_buses,
                &mut self.viz_buffer[..frames],
                &inputs_ref,
                layout,
                frames,
            )
        };

        if active_viz_buses > 0 {
            let inv = 1.0 / active_viz_buses as f32;
            scale_slice_simd(&mut self.viz_buffer[..frames], inv);
        } else {
            mix_sum2_scaled_add(
                &mut self.viz_buffer[..frames],
                inputs_ref[CH_FL],
                inputs_ref[CH_FR],
                0.5,
            );
        }
    }
}

fn run_pipeline_simd_batched(
    routing_matrix: &RoutingMatrix,
    output_buses: &mut [OutputBus],
    eq_simd_bank: &mut BiquadBank4,
    viz_buffer: &mut [f32],
    inputs_ref: &[&[f32]; MAX_INPUT_CHANNELS],
    layout: ChannelLayout,
    frames: usize,
) -> usize {
    let mut active_indices = [0usize; DspGraph::MAX_STACK_ACTIVE_BUSES];
    let mut active_count = 0usize;

    for (bus_idx, bus) in output_buses.iter_mut().enumerate() {
        if !bus.is_active() {
            if !bus.silent {
                bus.go_silent();
            }
            continue;
        }
        bus.silent = false;
        routing_matrix.process_single_bus_multichannel(
            bus_idx,
            inputs_ref,
            layout,
            &|_| None,
            &mut bus.output_buffer[..frames],
        );
        bus.process_pre_eq(frames);
        active_indices[active_count] = bus_idx;
        active_count += 1;
    }

    let groups = active_indices[..active_count].chunks_exact(4);
    let remainder = groups.remainder();

    for chunk in groups {
        let [b0, b1, b2, b3] = split_four_mut(output_buses, chunk[0], chunk[1], chunk[2], chunk[3]);
        process_four_buses_eq_simd(eq_simd_bank, [b0, b1, b2, b3], frames);
    }
    for &bus_idx in remainder {
        output_buses[bus_idx].process_eq_scalar(frames);
    }

    for &bus_idx in &active_indices[..active_count] {
        let bus = &mut output_buses[bus_idx];
        bus.process_post_eq(frames);
        mix_scaled_add(viz_buffer, &bus.output_buffer[..frames], 1.0);
    }

    active_count
}

fn run_pipeline_sequential(
    routing_matrix: &RoutingMatrix,
    output_buses: &mut [OutputBus],
    viz_buffer: &mut [f32],
    inputs_ref: &[&[f32]; MAX_INPUT_CHANNELS],
    layout: ChannelLayout,
    frames: usize,
) -> usize {
    let mut active_viz_buses = 0usize;
    let num_buses = output_buses.len();

    for bus_idx in 0..num_buses {
        let (before, mid_and_after) = output_buses.split_at_mut(bus_idx);
        let (bus_slice, after) = mid_and_after.split_at_mut(1);
        let bus = &mut bus_slice[0];

        if !bus.is_active() {
            if !bus.silent {
                bus.go_silent();
            }
            continue;
        }
        bus.silent = false;

        let bus_lookup = |src_idx: usize| -> Option<&[f32]> {
            match src_idx.cmp(&bus_idx) {
                std::cmp::Ordering::Less => Some(&before[src_idx].output_buffer[..frames]),
                std::cmp::Ordering::Greater => after
                    .get(src_idx - bus_idx - 1)
                    .map(|b| &b.output_buffer[..frames]),
                std::cmp::Ordering::Equal => None,
            }
        };

        routing_matrix.process_single_bus_multichannel(
            bus_idx,
            inputs_ref,
            layout,
            &bus_lookup,
            &mut bus.output_buffer[..frames],
        );
        bus.process_in_place(frames);

        active_viz_buses += 1;
        mix_scaled_add(viz_buffer, &bus.output_buffer[..frames], 1.0);
    }

    active_viz_buses
}

impl DspGraph {
    /// Processed mono mix from the most recent audio block for real-time visualization.
    #[inline]
    #[must_use]
    pub fn viz_mix(&self) -> &[f32] {
        &self.viz_buffer[..self.last_frames]
    }

    /// Retrieve the processed planar output slice for `bus_index` from the last block.
    #[inline]
    #[must_use]
    pub fn get_output_buffer(&self, bus_index: usize) -> &[f32] {
        match self.output_buses.get(bus_index) {
            Some(bus) => &bus.output_buffer[..self.last_frames],
            None => &[],
        }
    }

    /// Access the lock-free [`LevelMeter`] for `bus_index`.
    #[inline]
    #[must_use]
    pub fn bus_meter(&self, bus_index: usize) -> Option<&LevelMeter> {
        self.output_buses.get(bus_index).map(OutputBus::meter)
    }

    /// Set dynamic cross-output alignment delay (`extra_delay_ms`) for `bus_index`. Zero allocations.
    pub fn set_bus_auto_align_delay_ms(&mut self, bus_index: usize, extra_delay_ms: f32) {
        if let Some(bus) = self.output_buses.get_mut(bus_index) {
            bus.set_auto_align_delay_ms(extra_delay_ms);
        }
    }

    /// Current dynamic cross-output alignment delay for `bus_index` in milliseconds.
    #[inline]
    #[must_use]
    pub fn bus_auto_align_delay_ms(&self, bus_index: usize) -> f32 {
        self.output_buses
            .get(bus_index)
            .map_or(0.0, OutputBus::auto_align_delay_ms)
    }

    /// Current total delay (`base + auto_align`) for `bus_index` in milliseconds.
    #[inline]
    #[must_use]
    pub fn bus_total_delay_ms(&self, bus_index: usize) -> f32 {
        self.output_buses
            .get(bus_index)
            .map_or(0.0, OutputBus::total_delay_ms)
    }
}

/// De-interleave `f32` audio (`1..=8` channels: Mono, Stereo, 5.1 `[FL,FR,FC,LFE,SL,SR]`,
/// or 7.1 `[FL,FR,FC,LFE,RL,RR,SL,SR]`) into planar buffers `[0..MAX_INPUT_CHANNELS]`.
/// Zero heap allocations.
pub fn deinterleave_multichannel(
    interleaved: &[f32],
    num_channels: usize,
    planar_out: &mut [Vec<f32>; MAX_INPUT_CHANNELS],
    frames: usize,
) -> ChannelLayout {
    if num_channels == 0 || frames == 0 {
        return ChannelLayout::Stereo;
    }

    match num_channels {
        1 => {
            planar_out[CH_FL][..frames].copy_from_slice(&interleaved[..frames]);
            planar_out[CH_FR][..frames].copy_from_slice(&interleaved[..frames]);
            for ch_buf in planar_out.iter_mut().skip(2) {
                ch_buf[..frames].fill(0.0);
            }
            ChannelLayout::Mono
        }
        2 => {
            let (left_ch, rest) = planar_out.split_at_mut(1);
            let (right_ch, tail) = rest.split_at_mut(1);
            deinterleave_stereo(
                &interleaved[..frames * 2],
                &mut left_ch[0][..frames],
                &mut right_ch[0][..frames],
            );
            for ch_buf in tail {
                ch_buf[..frames].fill(0.0);
            }
            ChannelLayout::Stereo
        }
        6 => {
            // 5.1 interleaved order: [FL, FR, FC, LFE, SL, SR]
            for f in 0..frames {
                let base = f * 6;
                planar_out[CH_FL][f] = interleaved[base];
                planar_out[CH_FR][f] = interleaved[base + 1];
                planar_out[CH_FC][f] = interleaved[base + 2];
                planar_out[CH_LFE][f] = interleaved[base + 3];
                planar_out[CH_SL][f] = interleaved[base + 4];
                planar_out[CH_SR][f] = interleaved[base + 5];
            }
            planar_out[CH_RL][..frames].fill(0.0);
            planar_out[CH_RR][..frames].fill(0.0);
            ChannelLayout::Surround51
        }
        8 => {
            // 7.1 interleaved order: [FL, FR, FC, LFE, RL, RR, SL, SR]
            for f in 0..frames {
                let base = f * 8;
                planar_out[CH_FL][f] = interleaved[base];
                planar_out[CH_FR][f] = interleaved[base + 1];
                planar_out[CH_FC][f] = interleaved[base + 2];
                planar_out[CH_LFE][f] = interleaved[base + 3];
                planar_out[CH_RL][f] = interleaved[base + 4];
                planar_out[CH_RR][f] = interleaved[base + 5];
                planar_out[CH_SL][f] = interleaved[base + 6];
                planar_out[CH_SR][f] = interleaved[base + 7];
            }
            ChannelLayout::Surround71
        }
        n => {
            let copy_chs = n.min(MAX_INPUT_CHANNELS);
            for (ch, ch_buf) in planar_out.iter_mut().enumerate().take(copy_chs) {
                for (f, dst) in ch_buf.iter_mut().enumerate().take(frames) {
                    *dst = interleaved[f * n + ch];
                }
            }
            for ch_buf in &mut planar_out[copy_chs..] {
                ch_buf[..frames].fill(0.0);
            }
            ChannelLayout::from_channel_count(n)
        }
    }
}

/// De-interleave stereo `f32` `[L0, R0, L1, R1, ...]` into planar `left` and `right`.
#[inline]
pub fn deinterleave_stereo(interleaved: &[f32], left: &mut [f32], right: &mut [f32]) {
    let frames = (interleaved.len() / 2).min(left.len()).min(right.len());
    for i in 0..frames {
        left[i] = interleaved[i * 2];
        right[i] = interleaved[i * 2 + 1];
    }
}

/// Interleave planar `left` and `right` into stereo `f32` `[L0, R0, L1, R1, ...]`.
#[inline]
pub fn interleave_stereo(left: &[f32], right: &[f32], interleaved: &mut [f32]) {
    let frames = left.len().min(right.len()).min(interleaved.len() / 2);
    for i in 0..frames {
        interleaved[i * 2] = left[i];
        interleaved[i * 2 + 1] = right[i];
    }
}

/// Convert interleaved signed 16-bit PCM (`i16`) to planar stereo `f32` in `[-1.0, 1.0]`.
#[inline]
pub fn convert_i16_stereo_to_planar(interleaved: &[i16], left: &mut [f32], right: &mut [f32]) {
    const SCALE: f32 = 1.0 / 32_768.0;
    let frames = (interleaved.len() / 2).min(left.len()).min(right.len());
    for i in 0..frames {
        left[i] = f32::from(interleaved[i * 2]) * SCALE;
        right[i] = f32::from(interleaved[i * 2 + 1]) * SCALE;
    }
}

/// Convert interleaved packed little-endian 24-bit signed PCM (`[u8; 3]` per sample)
/// to planar stereo `f32` in `[-1.0, 1.0]`.
#[inline]
pub fn convert_i24_le_stereo_to_planar(bytes: &[u8], left: &mut [f32], right: &mut [f32]) {
    const SCALE: f32 = 1.0 / 8_388_608.0;
    let frames = (bytes.len() / 6).min(left.len()).min(right.len());
    for i in 0..frames {
        let base = i * 6;
        // Sign-extend 24-bit signed int by shifting into the top 24 bits of i32 then shifting down by 8.
        let l_raw = i32::from_le_bytes([0, bytes[base], bytes[base + 1], bytes[base + 2]]) >> 8;
        let r_raw = i32::from_le_bytes([0, bytes[base + 3], bytes[base + 4], bytes[base + 5]]) >> 8;
        left[i] = (l_raw as f32) * SCALE;
        right[i] = (r_raw as f32) * SCALE;
    }
}

/// Convert interleaved signed 32-bit PCM (`i32`) to planar stereo `f32` in `[-1.0, 1.0]`.
#[inline]
pub fn convert_i32_stereo_to_planar(interleaved: &[i32], left: &mut [f32], right: &mut [f32]) {
    const SCALE: f32 = 1.0 / 2_147_483_648.0;
    let frames = (interleaved.len() / 2).min(left.len()).min(right.len());
    for i in 0..frames {
        left[i] = (interleaved[i * 2] as f32) * SCALE;
        right[i] = (interleaved[i * 2 + 1] as f32) * SCALE;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::biquad::FilterType;
    use std::f32::consts::PI;

    #[test]
    fn stereo_passthrough_identity() {
        let mut graph = DspGraph::new(48_000.0, 256, 2);
        let cfg = DspGraphConfig::stereo_passthrough();
        graph.apply_config(&cfg);

        let left: Vec<f32> = (0..128).map(|i| (i as f32 * 0.05).sin()).collect();
        let right: Vec<f32> = (0..128).map(|i| (i as f32 * 0.07).cos()).collect();
        graph.process_planar(&left, &right);

        assert_eq!(graph.get_output_buffer(0), &left[..]);
        assert_eq!(graph.get_output_buffer(1), &right[..]);
    }

    #[test]
    fn deinterleave_interleave_round_trip() {
        let orig = [0.1_f32, -0.2, 0.3, -0.4, 0.5, -0.6];
        let mut l = [0.0; 3];
        let mut r = [0.0; 3];
        let mut out = [0.0; 6];
        deinterleave_stereo(&orig, &mut l, &mut r);
        interleave_stereo(&l, &r, &mut out);
        assert_eq!(orig, out);
    }

    #[test]
    fn eq_on_bus_0_does_not_affect_bus_1() {
        let sr = 48_000.0;
        let mut graph = DspGraph::new(sr, 512, 2);
        let mut cfg = DspGraphConfig::stereo_passthrough();
        cfg.generation = 2;
        cfg.buses[0].eq_bands.push(EqBandParams {
            filter_type: FilterType::PeakingEq,
            freq_hz: 1000.0,
            gain_db: 6.0,
            q: 1.0,
            enabled: true,
        });
        graph.apply_config(&cfg);

        let sine: Vec<f32> = (0..512)
            .map(|i| (2.0 * PI * 1000.0 * i as f32 / sr).sin())
            .collect();
        for _ in 0..5 {
            graph.process_planar(&sine, &sine);
        }

        // Bus 1 remains untouched identity
        assert_eq!(graph.get_output_buffer(1), &sine[..]);
        // Bus 0 was boosted noticeably
        let rms0: f32 = (graph
            .get_output_buffer(0)
            .iter()
            .map(|x| x * x)
            .sum::<f32>()
            / 512.0)
            .sqrt();
        let rms1: f32 = (graph
            .get_output_buffer(1)
            .iter()
            .map(|x| x * x)
            .sum::<f32>()
            / 512.0)
            .sqrt();
        assert!(
            rms0 > rms1 * 1.5,
            "expected bus 0 boost: rms0={rms0}, rms1={rms1}"
        );
    }

    #[test]
    fn pcm_format_conversions() {
        let mut l = [0.0_f32; 2];
        let mut r = [0.0_f32; 2];

        convert_i16_stereo_to_planar(&[i16::MIN, 16_384, 0, -16_384], &mut l, &mut r);
        assert!((l[0] + 1.0).abs() < 1e-6);
        assert!((r[0] - 0.5).abs() < 1e-6);
        assert!((r[1] + 0.5).abs() < 1e-6);

        // 24-bit: +0.5 = 0x400000 -> LE bytes [0x00, 0x00, 0x40]
        // 24-bit: -1.0 = 0x800000 -> LE bytes [0x00, 0x00, 0x80]
        let i24_bytes = [0x00, 0x00, 0x40, 0x00, 0x00, 0x80];
        convert_i24_le_stereo_to_planar(&i24_bytes, &mut l[..1], &mut r[..1]);
        assert!((l[0] - 0.5).abs() < 1e-5);
        assert!((r[0] + 1.0).abs() < 1e-5);

        convert_i32_stereo_to_planar(&[i32::MIN, 1_073_741_824], &mut l[..1], &mut r[..1]);
        assert!((l[0] + 1.0).abs() < 1e-6);
        assert!((r[0] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn inactive_bus_outputs_zeros_and_neighbor_unaffected() {
        let sr = 48_000.0;
        let frames = 256;
        let mut graph = DspGraph::new(sr, frames, 3);
        let mut cfg = DspGraphConfig::stereo_passthrough();
        cfg.generation = 1;
        cfg.buses[1].active = false;
        graph.apply_config(&cfg);

        let left: Vec<f32> = (0..frames)
            .map(|i| (2.0 * PI * 440.0 * i as f32 / sr).sin())
            .collect();
        let right: Vec<f32> = (0..frames)
            .map(|i| (2.0 * PI * 880.0 * i as f32 / sr).sin())
            .collect();

        graph.process_planar(&left, &right);
        assert_eq!(graph.get_output_buffer(0), &left[..]);
        assert!(graph.get_output_buffer(1).iter().all(|&s| s == 0.0));
        assert!(graph.get_output_buffer(2).iter().all(|&s| s == 0.0));
        assert!(graph.output_buses[1].is_silent());
        assert!(graph.output_buses[2].is_silent());

        // Reactivate bus 1 -> process blocks until fade-in finishes, then exact match.
        cfg.generation = 2;
        cfg.buses[1].active = true;
        graph.apply_config(&cfg);
        for _ in 0..3 {
            graph.process_planar(&left, &right);
        }
        assert_eq!(graph.get_output_buffer(1), &right[..]);
        assert!(!graph.output_buses[1].is_silent());

        // Deactivate bus 1 again -> immediate silence on next block, bus 0 still exact.
        cfg.generation = 3;
        cfg.buses[1].active = false;
        graph.apply_config(&cfg);
        graph.process_planar(&left, &right);
        assert!(graph.get_output_buffer(1).iter().all(|&s| s == 0.0));
        assert!(graph.output_buses[1].is_silent());
        assert_eq!(graph.get_output_buffer(0), &left[..]);

        // Bus with only a zero-gain route (muted route or -120 dB) is also inactive/silent.
        cfg.generation = 4;
        cfg.buses[1].active = true;
        cfg.buses[1].routes = vec![RouteConfig {
            source: InputChannel::Right,
            gain_db: -120.0,
            mute: false,
            phase_invert: false,
        }];
        graph.apply_config(&cfg);
        graph.process_planar(&left, &right);
        assert!(graph.get_output_buffer(1).iter().all(|&s| s == 0.0));
        assert!(graph.output_buses[1].is_silent());
    }

    #[test]
    fn muted_bus_fades_then_goes_silent() {
        let sr = 48_000.0;
        let frames = 256;
        let mut graph = DspGraph::new(sr, frames, 2);
        let mut cfg = DspGraphConfig::stereo_passthrough();
        cfg.generation = 1;
        graph.apply_config(&cfg);

        let left: Vec<f32> = (0..frames)
            .map(|i| (2.0 * PI * 440.0 * i as f32 / sr).sin())
            .collect();
        let right: Vec<f32> = (0..frames)
            .map(|i| (2.0 * PI * 880.0 * i as f32 / sr).sin())
            .collect();

        graph.process_planar(&left, &right);
        assert_eq!(graph.get_output_buffer(0), &left[..]);
        assert_eq!(graph.get_output_buffer(1), &right[..]);

        // Mute bus 1: block A fades smoothly to 0, still not silent during ramp.
        cfg.generation = 2;
        cfg.buses[1].mute = true;
        graph.apply_config(&cfg);
        graph.process_planar(&left, &right);
        assert!(graph.get_output_buffer(1).iter().any(|&s| s != 0.0));
        assert!(!graph.output_buses[1].is_silent());
        assert_eq!(graph.get_output_buffer(0), &left[..]);

        // Block B: gain_linear == 0.0 + mute -> transitions to silent and zeros buffer.
        graph.process_planar(&left, &right);
        assert!(graph.get_output_buffer(1).iter().all(|&s| s == 0.0));
        assert!(graph.output_buses[1].is_silent());
        assert_eq!(graph.get_output_buffer(0), &left[..]);
    }

    #[test]
    fn flat_or_disabled_eq_bands_are_exact_passthrough() {
        let sr = 48_000.0;
        let frames = 256;
        let mut graph = DspGraph::new(sr, frames, 2);
        let mut cfg = DspGraphConfig::stereo_passthrough();
        cfg.generation = 1;
        cfg.buses[0].eq_bands = vec![
            EqBandParams {
                filter_type: FilterType::PeakingEq,
                freq_hz: 200.0,
                gain_db: 0.0,
                q: 1.0,
                enabled: true,
            },
            EqBandParams {
                filter_type: FilterType::LowShelf,
                freq_hz: 80.0,
                gain_db: 0.0005,
                q: 0.707,
                enabled: true,
            },
            EqBandParams {
                filter_type: FilterType::HighShelf,
                freq_hz: 10_000.0,
                gain_db: -0.0005,
                q: 0.707,
                enabled: true,
            },
            EqBandParams {
                filter_type: FilterType::PeakingEq,
                freq_hz: 1000.0,
                gain_db: 0.0,
                q: 1.0,
                enabled: true,
            },
            EqBandParams {
                filter_type: FilterType::PeakingEq,
                freq_hz: 4000.0,
                gain_db: 0.0,
                q: 1.0,
                enabled: true,
            },
        ];
        cfg.buses[1].eq_bands = vec![
            EqBandParams {
                filter_type: FilterType::PeakingEq,
                freq_hz: 1000.0,
                gain_db: 6.0,
                q: 1.0,
                enabled: false,
            },
            EqBandParams {
                filter_type: FilterType::LowShelf,
                freq_hz: 120.0,
                gain_db: 6.0,
                q: 0.707,
                enabled: false,
            },
        ];
        graph.apply_config(&cfg);

        let left: Vec<f32> = (0..frames)
            .map(|i| (2.0 * PI * 330.0 * i as f32 / sr).sin())
            .collect();
        let right: Vec<f32> = (0..frames)
            .map(|i| (2.0 * PI * 660.0 * i as f32 / sr).cos())
            .collect();

        for _ in 0..3 {
            graph.process_planar(&left, &right);
        }
        assert_eq!(graph.get_output_buffer(0), &left[..]);
        assert_eq!(graph.get_output_buffer(1), &right[..]);
        assert!(graph.output_buses[0]
            .eq_chain
            .iter()
            .all(SmoothedBiquad::is_identity));
        assert!(graph.output_buses[1]
            .eq_chain
            .iter()
            .all(SmoothedBiquad::is_identity));
    }

    #[test]
    fn disabling_band_ramps_to_identity_then_skips() {
        let sr = 48_000.0;
        let frames = 512;
        let mut graph = DspGraph::new(sr, frames, 2);
        let mut cfg = DspGraphConfig::stereo_passthrough();
        cfg.generation = 1;
        cfg.buses[0].eq_bands.push(EqBandParams {
            filter_type: FilterType::PeakingEq,
            freq_hz: 1000.0,
            gain_db: 6.0,
            q: 1.0,
            enabled: true,
        });
        graph.apply_config(&cfg);

        let sine: Vec<f32> = (0..frames)
            .map(|i| (2.0 * PI * 1000.0 * i as f32 / sr).sin())
            .collect();
        for _ in 0..4 {
            graph.process_planar(&sine, &sine);
        }
        assert_ne!(graph.get_output_buffer(0), &sine[..]);

        // Disable band: right after apply_config, it is still ramping to identity.
        cfg.generation = 2;
        cfg.buses[0].eq_bands[0].enabled = false;
        graph.apply_config(&cfg);
        assert!(!graph.output_buses[0].eq_chain[0].is_identity());

        // One 512-sample block completes the 64-sample ramp to identity.
        graph.process_planar(&sine, &sine);
        assert!(graph.output_buses[0].eq_chain[0].is_identity());

        // Subsequent block skips EQ completely and outputs exact input.
        graph.process_planar(&sine, &sine);
        assert_eq!(graph.get_output_buffer(0), &sine[..]);
    }

    #[test]
    fn master_gain_and_limiter_apply_across_buses_cleanly() {
        let sr = 48_000.0;
        let frames = 256;
        let mut graph = DspGraph::new(sr, frames, 2);
        let mut cfg = DspGraphConfig::stereo_passthrough();
        cfg.generation = 2;
        cfg.master_gain_db = 12.0; // ~4x gain on 0.5 sine => ~2.0 amplitude before limiter
        cfg.limiter_enabled = true;
        graph.apply_config(&cfg);

        let sine: Vec<f32> = (0..frames)
            .map(|i| 0.5 * (2.0 * PI * 220.0 * i as f32 / sr).sin())
            .collect();
        for _ in 0..3 {
            graph.process_planar(&sine, &sine);
        }
        let max_sample = graph
            .get_output_buffer(0)
            .iter()
            .fold(0.0_f32, |m, &x| m.max(x.abs()));
        assert!(
            max_sample <= 0.967,
            "expected limiter to keep bus output <= -0.3 dBFS, got {max_sample}"
        );

        // Disable limiter and attenuate -6 dB master; run one ramp block then verify steady state.
        cfg.generation = 3;
        cfg.limiter_enabled = false;
        cfg.master_gain_db = -6.0206;
        graph.apply_config(&cfg);
        graph.process_planar(&sine, &sine);
        graph.process_planar(&sine, &sine);
        let attenuated_peak = graph
            .get_output_buffer(0)
            .iter()
            .fold(0.0_f32, |m, &x| m.max(x.abs()));
        assert!(
            (attenuated_peak - 0.25).abs() < 0.02,
            "expected ~0.25 peak after -6 dB master gain, got {attenuated_peak}"
        );
    }

    #[test]
    fn multichannel_51_and_71_interleaved_and_planar_routing() {
        let sr = 48_000.0;
        let frames = 64;
        let mut graph = DspGraph::new(sr, frames, 6);
        let cfg = DspGraphConfig {
            generation: 1,
            limiter_enabled: false,
            buses: vec![
                OutputBusConfig {
                    routes: vec![RouteConfig::new(InputChannel::Center)],
                    ..OutputBusConfig::default()
                },
                OutputBusConfig {
                    routes: vec![RouteConfig::new(InputChannel::Lfe)],
                    ..OutputBusConfig::default()
                },
                OutputBusConfig {
                    routes: vec![RouteConfig::new(InputChannel::SideLeft)],
                    ..OutputBusConfig::default()
                },
                OutputBusConfig {
                    routes: vec![RouteConfig::new(InputChannel::RearLeft)],
                    ..OutputBusConfig::default()
                },
                OutputBusConfig {
                    routes: vec![RouteConfig::new(InputChannel::SubSum)],
                    ..OutputBusConfig::default()
                },
                OutputBusConfig {
                    routes: vec![RouteConfig::new(InputChannel::DownmixLeft)],
                    ..OutputBusConfig::default()
                },
            ],
            ..DspGraphConfig::default()
        };
        graph.apply_config(&cfg);

        // 7.1 interleaved frame: [FL, FR, FC, LFE, RL, RR, SL, SR]
        let mut interleaved_71 = Vec::with_capacity(frames * 8);
        for _ in 0..frames {
            interleaved_71.extend_from_slice(&[0.2, -0.1, 0.4, 0.6, 0.3, 0.15, 0.5, 0.25]);
        }
        graph.process_interleaved(&interleaved_71, 8);
        assert_eq!(graph.active_layout(), ChannelLayout::Surround71);
        assert!((graph.get_output_buffer(0)[0] - 0.4).abs() < 1e-6); // FC
        assert!((graph.get_output_buffer(1)[0] - 0.6).abs() < 1e-6); // LFE
        assert!((graph.get_output_buffer(2)[0] - 0.5).abs() < 1e-6); // SL
        assert!((graph.get_output_buffer(3)[0] - 0.3).abs() < 1e-6); // RL
        let c = cfg.mix_coefficients;
        let expected_sub = c.sub_lr_gain * (0.2 - 0.1)
            + c.sub_lfe_gain * 0.6
            + c.sub_center_gain * 0.4
            + c.sub_surround_gain * (0.5 + 0.25 + 0.3 + 0.15);
        let expected_dl =
            0.2 + c.center_downmix * 0.4 + c.surround_downmix * 0.5 + c.rear_downmix * 0.3;
        assert!((graph.get_output_buffer(4)[0] - expected_sub).abs() < 1e-6);
        assert!((graph.get_output_buffer(5)[0] - expected_dl).abs() < 1e-6);

        // Also verify 5.1 interleaved (`[FL, FR, FC, LFE, SL, SR]`) maps SL -> Rear upmix cleanly.
        let mut interleaved_51 = Vec::with_capacity(frames * 6);
        for _ in 0..frames {
            interleaved_51.extend_from_slice(&[0.1, 0.2, 0.3, 0.4, 0.5, 0.6]);
        }
        graph.process_interleaved(&interleaved_51, 6);
        assert_eq!(graph.active_layout(), ChannelLayout::Surround51);
        assert!((graph.get_output_buffer(2)[0] - 0.5).abs() < 1e-6); // SL
        assert!((graph.get_output_buffer(3)[0] - 0.25).abs() < 1e-6); // 0.5 * SL

        // Direct planar 7.1 API matches interleaved.
        let fl = vec![0.2_f32; frames];
        let fr = vec![-0.1_f32; frames];
        let fc = vec![0.4_f32; frames];
        let lfe = vec![0.6_f32; frames];
        let rl = vec![0.3_f32; frames];
        let rr = vec![0.15_f32; frames];
        let sl = vec![0.5_f32; frames];
        let sr_ch = vec![0.25_f32; frames];
        graph.process_multichannel_planar(
            &[&fl, &fr, &fc, &lfe, &rl, &rr, &sl, &sr_ch],
            ChannelLayout::Surround71,
        );
        assert!((graph.get_output_buffer(3)[0] - 0.3).abs() < 1e-6);
    }

    #[test]
    fn bus_to_bus_routing_chains_dsp_and_ignores_self_loop() {
        let sr = 48_000.0;
        let frames = 128;
        let mut graph = DspGraph::new(sr, frames, 2);
        let cfg = DspGraphConfig {
            generation: 1,
            limiter_enabled: false,
            buses: vec![
                OutputBusConfig {
                    routes: vec![RouteConfig::new(InputChannel::Left)],
                    gain_db: -6.0206, // 0.5x
                    ..OutputBusConfig::default()
                },
                OutputBusConfig {
                    // Self-reference Bus(1) must be ignored while Bus(0) delivers post-DSP 0.5x signal.
                    routes: vec![
                        RouteConfig::new(InputChannel::Bus(0)),
                        RouteConfig::new(InputChannel::Bus(1)),
                    ],
                    phase_invert: true,
                    ..OutputBusConfig::default()
                },
            ],
            ..DspGraphConfig::default()
        };
        graph.apply_config(&cfg);

        let left = vec![0.8_f32; frames];
        let right = vec![0.0_f32; frames];
        // Two blocks so bus gain fade finishes and settles to steady state.
        graph.process_planar(&left, &right);
        graph.process_planar(&left, &right);

        assert!((graph.get_output_buffer(0)[frames - 1] - 0.4).abs() < 1e-3);
        assert!((graph.get_output_buffer(1)[frames - 1] + 0.4).abs() < 1e-3);
    }

    #[test]
    fn simd_four_bus_eq_matches_scalar_bus_output() {
        let sr = 48_000.0;
        let frames = 256;
        let eq_sets = [
            vec![EqBandParams {
                filter_type: FilterType::PeakingEq,
                freq_hz: 400.0,
                gain_db: 5.0,
                q: 1.2,
                enabled: true,
            }],
            vec![EqBandParams {
                filter_type: FilterType::LowShelf,
                freq_hz: 120.0,
                gain_db: -4.0,
                q: 0.707,
                enabled: true,
            }],
            vec![EqBandParams {
                filter_type: FilterType::HighShelf,
                freq_hz: 5000.0,
                gain_db: 3.5,
                q: 0.8,
                enabled: true,
            }],
            vec![EqBandParams {
                filter_type: FilterType::Notch,
                freq_hz: 1500.0,
                gain_db: 0.0,
                q: 3.0,
                enabled: true,
            }],
        ];

        let cfg_4 = DspGraphConfig {
            generation: 1,
            limiter_enabled: false,
            buses: eq_sets
                .iter()
                .map(|eq| OutputBusConfig {
                    routes: vec![RouteConfig::new(InputChannel::Left)],
                    eq_bands: eq.clone(),
                    ..OutputBusConfig::default()
                })
                .collect(),
            ..DspGraphConfig::default()
        };

        let mut simd_graph = DspGraph::new(sr, frames, 4);
        simd_graph.apply_config(&cfg_4);

        let left: Vec<f32> = (0..frames)
            .map(|i| {
                0.35 * (2.0 * PI * 300.0 * i as f32 / sr).sin()
                    + 0.35 * (2.0 * PI * 1500.0 * i as f32 / sr).sin()
                    + 0.25 * (2.0 * PI * 6000.0 * i as f32 / sr).sin()
            })
            .collect();
        let right = vec![0.0_f32; frames];

        // Run 3 blocks (first block finishes 64-sample EQ ramp; subsequent blocks use SIMD BiquadBank4).
        for _ in 0..3 {
            simd_graph.process_planar(&left, &right);
        }

        // Compare each bus against an independent single-bus scalar DspGraph.
        for (bus_idx, eq) in eq_sets.iter().enumerate() {
            let mut single = DspGraph::new(sr, frames, 1);
            let single_cfg = DspGraphConfig {
                generation: 1,
                limiter_enabled: false,
                buses: vec![OutputBusConfig {
                    routes: vec![RouteConfig::new(InputChannel::Left)],
                    eq_bands: eq.clone(),
                    ..OutputBusConfig::default()
                }],
                ..DspGraphConfig::default()
            };
            single.apply_config(&single_cfg);
            for _ in 0..3 {
                single.process_planar(&left, &right);
            }

            let out_simd = simd_graph.get_output_buffer(bus_idx);
            let out_scalar = single.get_output_buffer(0);
            for (s_idx, (&a, &b)) in out_simd.iter().zip(out_scalar.iter()).enumerate() {
                assert!(
                    (a - b).abs() < 5e-5,
                    "bus {bus_idx} sample {s_idx}: simd={a}, scalar={b}"
                );
            }
        }
    }

    #[test]
    fn negative_delay_advances_bus_by_shifting_other_buses() {
        let sr = 48_000.0;
        let mut graph = DspGraph::new(sr, 256, 3);
        let mut cfg = DspGraphConfig::stereo_passthrough();
        cfg.generation = 2;
        cfg.buses[0].delay_ms = 0.0;
        cfg.buses[1].delay_ms = -650.0;
        graph.apply_config(&cfg);

        // Bus 1 (-650 ms) runs at 0 ms physical delay while Bus 0 shifts to +650 ms.
        assert!((graph.bus_total_delay_ms(0) - 650.0).abs() < 0.01);
        assert!((graph.bus_total_delay_ms(1) - 0.0).abs() < 0.01);

        // Up to 2000 ms shift supported without clipping at 500 ms.
        cfg.generation = 3;
        cfg.buses[0].delay_ms = 0.0;
        cfg.buses[1].delay_ms = -1500.0;
        graph.apply_config(&cfg);
        assert!((graph.bus_total_delay_ms(0) - 1500.0).abs() < 0.01);
        assert!((graph.bus_total_delay_ms(1) - 0.0).abs() < 0.01);
    }
}
