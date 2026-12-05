//! N-input to M-output audio routing matrix supporting stereo, 5.1, and 7.1
//! virtual layouts (`FL`, `FR`, `FC`, `LFE`, `RL`, `RR`, `SL`, `SR`), configurable
//! ITU/custom downmix & upmix coefficients, distinct `SubSum`, and bus-to-bus
//! routing — accelerated via safe `wide::f32x8` SIMD kernels.

#![forbid(unsafe_code)]

use crate::db_to_linear;
use serde::{Deserialize, Serialize};
use std::f32::consts::FRAC_1_SQRT_2;
use wide::f32x8;

/// Maximum logical input channels supported per frame (7.1 surround).
pub const MAX_INPUT_CHANNELS: usize = 8;

/// Standard planar channel slot indices for up to 7.1 surround capture.
pub const CH_FL: usize = 0;
pub const CH_FR: usize = 1;
pub const CH_FC: usize = 2;
pub const CH_LFE: usize = 3;
pub const CH_RL: usize = 4;
pub const CH_RR: usize = 5;
pub const CH_SL: usize = 6;
pub const CH_SR: usize = 7;

/// Capture stream speaker layout determining discrete channels vs upmix/downmix behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ChannelLayout {
    Mono,
    #[default]
    Stereo,
    Surround51,
    Surround71,
}

impl ChannelLayout {
    /// Map a capture channel count to the matching logical [`ChannelLayout`].
    #[must_use]
    pub const fn from_channel_count(channels: usize) -> Self {
        match channels {
            0 | 1 => Self::Mono,
            2 => Self::Stereo,
            3..=6 => Self::Surround51,
            _ => Self::Surround71,
        }
    }

    /// Canonical number of channels carried by this layout.
    #[must_use]
    pub const fn channel_count(self) -> usize {
        match self {
            Self::Mono => 1,
            Self::Stereo => 2,
            Self::Surround51 => 6,
            Self::Surround71 => 8,
        }
    }
}

const fn default_center_downmix() -> f32 {
    FRAC_1_SQRT_2
}
const fn default_surround_downmix() -> f32 {
    FRAC_1_SQRT_2
}
const fn default_rear_downmix() -> f32 {
    FRAC_1_SQRT_2
}
const fn default_lfe_downmix() -> f32 {
    0.0
}
const fn default_sub_lfe_gain() -> f32 {
    1.0
}
const fn default_sub_lr_gain() -> f32 {
    0.5
}
const fn default_sub_center_gain() -> f32 {
    0.5 * FRAC_1_SQRT_2
}
const fn default_sub_surround_gain() -> f32 {
    0.25
}
const fn default_upmix_gain() -> f32 {
    0.5
}

/// Configurable downmix, LFE/subwoofer, and stereo-to-surround upmix coefficients.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MixCoefficients {
    #[serde(default = "default_center_downmix")]
    pub center_downmix: f32,
    #[serde(default = "default_surround_downmix")]
    pub surround_downmix: f32,
    #[serde(default = "default_rear_downmix")]
    pub rear_downmix: f32,
    #[serde(default = "default_lfe_downmix")]
    pub lfe_downmix: f32,
    #[serde(default = "default_sub_lfe_gain")]
    pub sub_lfe_gain: f32,
    #[serde(default = "default_sub_lr_gain")]
    pub sub_lr_gain: f32,
    #[serde(default = "default_sub_center_gain")]
    pub sub_center_gain: f32,
    #[serde(default = "default_sub_surround_gain")]
    pub sub_surround_gain: f32,
    #[serde(default = "default_upmix_gain")]
    pub upmix_center_gain: f32,
    #[serde(default = "default_upmix_gain")]
    pub upmix_surround_gain: f32,
    #[serde(default = "default_upmix_gain")]
    pub upmix_rear_gain: f32,
}

impl Default for MixCoefficients {
    fn default() -> Self {
        Self {
            center_downmix: default_center_downmix(),
            surround_downmix: default_surround_downmix(),
            rear_downmix: default_rear_downmix(),
            lfe_downmix: default_lfe_downmix(),
            sub_lfe_gain: default_sub_lfe_gain(),
            sub_lr_gain: default_sub_lr_gain(),
            sub_center_gain: default_sub_center_gain(),
            sub_surround_gain: default_sub_surround_gain(),
            upmix_center_gain: default_upmix_gain(),
            upmix_surround_gain: default_upmix_gain(),
            upmix_rear_gain: default_upmix_gain(),
        }
    }
}

/// Logical source channel derived from up to 7.1 virtual capture or another output bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputChannel {
    /// Front Left channel (`FL`).
    Left,
    /// Front Right channel (`FR`).
    Right,
    /// Mono downmix (`0.5 * (DownmixLeft + DownmixRight)`).
    MonoSum,
    /// Stereo difference (`FL - FR`).
    Difference,
    /// Dedicated Subwoofer / LFE sum (`LFE + FL/FR/FC/Surround` weighted by [`MixCoefficients`]).
    SubSum,
    /// Discrete Center (`FC`) or phantom-center upmix in Stereo.
    Center,
    /// Discrete Low-Frequency Effects (`LFE`), or silence in Stereo/Mono.
    Lfe,
    /// Discrete Side Left (`SL`) or Hafler ambience `FL - FR` upmix in Stereo.
    SideLeft,
    /// Discrete Side Right (`SR`) or Hafler ambience `FR - FL` upmix in Stereo.
    SideRight,
    /// Discrete Rear Left (`RL` in 7.1), derived from `SL` in 5.1 or `FL - FR` in Stereo.
    RearLeft,
    /// Discrete Rear Right (`RR` in 7.1), derived from `SR` in 5.1 or `FR - FL` in Stereo.
    RearRight,
    /// Configurable ITU/custom stereo Left downmix from active surround channels.
    DownmixLeft,
    /// Configurable ITU/custom stereo Right downmix from active surround channels.
    DownmixRight,
    /// Bus-to-bus feed from processed output of bus index `usize` (cycles self-ignored).
    Bus(usize),
}

/// Single route from an [`InputChannel`] into a target output bus.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RouteConfig {
    pub source: InputChannel,
    pub gain_db: f32,
    pub mute: bool,
    pub phase_invert: bool,
}

impl RouteConfig {
    /// Construct an active 0 dB, non-inverted route for `source`.
    #[must_use]
    pub const fn new(source: InputChannel) -> Self {
        Self {
            source,
            gain_db: 0.0,
            mute: false,
            phase_invert: false,
        }
    }

    /// Compute effective signed linear gain (`0.0` when muted).
    #[inline]
    #[must_use]
    pub fn effective_gain(&self) -> f32 {
        if self.mute {
            return 0.0;
        }
        let lin = db_to_linear(self.gain_db);
        if self.phase_invert {
            -lin
        } else {
            lin
        }
    }
}

/// Maximum number of routes per logical output bus in real-time fixed-capacity mode.
pub const MAX_ROUTES_PER_BUS: usize = 12;

/// Fixed-capacity route list per bus so updates never allocate on the audio thread.
#[derive(Debug, Clone)]
struct BusRoutes {
    routes: [Option<RouteConfig>; MAX_ROUTES_PER_BUS],
    len: usize,
}

impl BusRoutes {
    const fn empty() -> Self {
        Self {
            routes: [None; MAX_ROUTES_PER_BUS],
            len: 0,
        }
    }

    fn set_from_slice(&mut self, src: &[RouteConfig]) {
        self.len = src.len().min(MAX_ROUTES_PER_BUS);
        for i in 0..self.len {
            self.routes[i] = Some(src[i]);
        }
        for i in self.len..MAX_ROUTES_PER_BUS {
            self.routes[i] = None;
        }
    }
}

/// Compute `dst[idx] += src[idx] * gain` via 8-lane SIMD (`wide::f32x8`). Zero allocations.
#[inline]
pub fn mix_scaled_add(dst: &mut [f32], src: &[f32], gain: f32) {
    if gain == 0.0 {
        return;
    }
    let frames = dst.len().min(src.len());
    let gain_vec = f32x8::splat(gain);
    let mut idx = 0usize;
    while idx + 8 <= frames {
        let dst_vec = f32x8::new([
            dst[idx],
            dst[idx + 1],
            dst[idx + 2],
            dst[idx + 3],
            dst[idx + 4],
            dst[idx + 5],
            dst[idx + 6],
            dst[idx + 7],
        ]);
        let src_vec = f32x8::new([
            src[idx],
            src[idx + 1],
            src[idx + 2],
            src[idx + 3],
            src[idx + 4],
            src[idx + 5],
            src[idx + 6],
            src[idx + 7],
        ]);
        let res = src_vec.mul_add(gain_vec, dst_vec).to_array();
        dst[idx..idx + 8].copy_from_slice(&res);
        idx += 8;
    }
    while idx < frames {
        dst[idx] = src[idx].mul_add(gain, dst[idx]);
        idx += 1;
    }
}

/// Compute `dst[idx] += (src_a[idx] + src_b[idx]) * gain` via 8-lane SIMD (`wide::f32x8`). Zero allocations.
#[inline]
pub fn mix_sum2_scaled_add(dst: &mut [f32], src_a: &[f32], src_b: &[f32], gain: f32) {
    if gain == 0.0 {
        return;
    }
    let frames = dst.len().min(src_a.len()).min(src_b.len());
    let gain_vec = f32x8::splat(gain);
    let mut idx = 0usize;
    while idx + 8 <= frames {
        let dst_vec = f32x8::new([
            dst[idx],
            dst[idx + 1],
            dst[idx + 2],
            dst[idx + 3],
            dst[idx + 4],
            dst[idx + 5],
            dst[idx + 6],
            dst[idx + 7],
        ]);
        let vec_a = f32x8::new([
            src_a[idx],
            src_a[idx + 1],
            src_a[idx + 2],
            src_a[idx + 3],
            src_a[idx + 4],
            src_a[idx + 5],
            src_a[idx + 6],
            src_a[idx + 7],
        ]);
        let vec_b = f32x8::new([
            src_b[idx],
            src_b[idx + 1],
            src_b[idx + 2],
            src_b[idx + 3],
            src_b[idx + 4],
            src_b[idx + 5],
            src_b[idx + 6],
            src_b[idx + 7],
        ]);
        let res = (vec_a + vec_b).mul_add(gain_vec, dst_vec).to_array();
        dst[idx..idx + 8].copy_from_slice(&res);
        idx += 8;
    }
    while idx < frames {
        dst[idx] = (src_a[idx] + src_b[idx]).mul_add(gain, dst[idx]);
        idx += 1;
    }
}

/// Compute `dst[idx] += (src_a[idx] - src_b[idx]) * gain` via 8-lane SIMD (`wide::f32x8`). Zero allocations.
#[inline]
pub fn mix_diff_scaled_add(dst: &mut [f32], src_a: &[f32], src_b: &[f32], gain: f32) {
    if gain == 0.0 {
        return;
    }
    let frames = dst.len().min(src_a.len()).min(src_b.len());
    let gain_vec = f32x8::splat(gain);
    let mut idx = 0usize;
    while idx + 8 <= frames {
        let dst_vec = f32x8::new([
            dst[idx],
            dst[idx + 1],
            dst[idx + 2],
            dst[idx + 3],
            dst[idx + 4],
            dst[idx + 5],
            dst[idx + 6],
            dst[idx + 7],
        ]);
        let vec_a = f32x8::new([
            src_a[idx],
            src_a[idx + 1],
            src_a[idx + 2],
            src_a[idx + 3],
            src_a[idx + 4],
            src_a[idx + 5],
            src_a[idx + 6],
            src_a[idx + 7],
        ]);
        let vec_b = f32x8::new([
            src_b[idx],
            src_b[idx + 1],
            src_b[idx + 2],
            src_b[idx + 3],
            src_b[idx + 4],
            src_b[idx + 5],
            src_b[idx + 6],
            src_b[idx + 7],
        ]);
        let res = (vec_a - vec_b).mul_add(gain_vec, dst_vec).to_array();
        dst[idx..idx + 8].copy_from_slice(&res);
        idx += 8;
    }
    while idx < frames {
        dst[idx] = (src_a[idx] - src_b[idx]).mul_add(gain, dst[idx]);
        idx += 1;
    }
}

/// N-input to M-output real-time routing matrix.
#[derive(Debug, Clone)]
pub struct RoutingMatrix {
    buses: Vec<BusRoutes>,
    mix_coeffs: MixCoefficients,
}

impl RoutingMatrix {
    /// Create a routing matrix with `num_output_buses` pre-allocated output bus slots.
    #[must_use]
    pub fn new(num_output_buses: usize) -> Self {
        Self {
            buses: vec![BusRoutes::empty(); num_output_buses],
            mix_coeffs: MixCoefficients::default(),
        }
    }

    /// Current configurable up/downmix & LFE coefficients.
    #[inline]
    #[must_use]
    pub fn mix_coefficients(&self) -> MixCoefficients {
        self.mix_coeffs
    }

    /// Update configurable up/downmix & LFE coefficients in-place. Zero allocations.
    #[inline]
    pub fn set_mix_coefficients(&mut self, coeffs: MixCoefficients) {
        self.mix_coeffs = coeffs;
    }

    /// Returns `true` if any active non-zero route references another bus (`InputChannel::Bus`).
    #[must_use]
    pub fn has_bus_routes(&self) -> bool {
        self.buses.iter().any(|bus| {
            bus.routes[..bus.len]
                .iter()
                .flatten()
                .any(|r| matches!(r.source, InputChannel::Bus(_)) && r.effective_gain() != 0.0)
        })
    }

    /// Number of configured output bus slots.
    #[inline]
    #[must_use]
    pub fn num_buses(&self) -> usize {
        self.buses.len()
    }

    /// Replace all routes feeding `output_bus`. Zero allocations.
    pub fn set_routes_slice(&mut self, output_bus: usize, routes: &[RouteConfig]) {
        if let Some(bus) = self.buses.get_mut(output_bus) {
            bus.set_from_slice(routes);
        }
    }

    /// Convenience helper accepting a `Vec<RouteConfig>` (control thread).
    pub fn set_route(&mut self, output_bus: usize, routes: Vec<RouteConfig>) {
        self.set_routes_slice(output_bus, &routes);
    }

    /// Clear all routes feeding `output_bus`. Zero allocations.
    pub fn clear_routes(&mut self, output_bus: usize) {
        if let Some(bus) = self.buses.get_mut(output_bus) {
            bus.len = 0;
            bus.routes = [None; MAX_ROUTES_PER_BUS];
        }
    }

    /// Update gain (dB) on a specific route. Zero allocations.
    pub fn set_route_gain(&mut self, output_bus: usize, route_index: usize, gain_db: f32) {
        if let Some(bus) = self.buses.get_mut(output_bus) {
            if route_index < bus.len {
                if let Some(route) = bus.routes[route_index].as_mut() {
                    route.gain_db = gain_db;
                }
            }
        }
    }

    /// Update mute state on a specific route. Zero allocations.
    pub fn set_route_mute(&mut self, output_bus: usize, route_index: usize, mute: bool) {
        if let Some(bus) = self.buses.get_mut(output_bus) {
            if route_index < bus.len {
                if let Some(route) = bus.routes[route_index].as_mut() {
                    route.mute = mute;
                }
            }
        }
    }

    /// Mix `left_in` and `right_in` into each bus slice in `outputs`.
    ///
    /// Every output slice is cleared before accumulating active routes.
    /// Zero heap allocations; accelerated via `wide::f32x8` SIMD kernels.
    pub fn process_block(&self, left_in: &[f32], right_in: &[f32], outputs: &mut [&mut [f32]]) {
        for (bus_idx, out_buf) in outputs.iter_mut().enumerate() {
            self.process_single_bus(bus_idx, left_in, right_in, out_buf);
        }
    }

    /// Process a single bus output directly from stereo inputs.
    /// Zero heap allocations.
    pub fn process_single_bus(
        &self,
        bus_idx: usize,
        left_in: &[f32],
        right_in: &[f32],
        out_buf: &mut [f32],
    ) {
        let frames = left_in.len().min(right_in.len());
        let l = &left_in[..frames];
        let r = &right_in[..frames];
        let inputs: [&[f32]; MAX_INPUT_CHANNELS] = [l, r, &[], &[], &[], &[], &[], &[]];
        self.process_single_bus_multichannel(
            bus_idx,
            &inputs,
            ChannelLayout::Stereo,
            &|_| None,
            out_buf,
        );
    }

    /// Mix up to 7.1 planar inputs + optional bus-to-bus feeds into `out_buf` for `bus_idx`.
    ///
    /// - `Self`-references (`InputChannel::Bus(bus_idx)`) are safely ignored.
    /// - `SubSum` combines `LFE` (in 5.1/7.1), `FL + FR`, `FC`, and surround channels
    ///   using [`MixCoefficients`], making it distinct from [`InputChannel::MonoSum`].
    /// - Strictly zero heap allocations.
    #[allow(clippy::too_many_lines)]
    pub fn process_single_bus_multichannel<'a>(
        &self,
        bus_idx: usize,
        inputs: &[&[f32]; MAX_INPUT_CHANNELS],
        layout: ChannelLayout,
        bus_sources: &dyn Fn(usize) -> Option<&'a [f32]>,
        out_buf: &mut [f32],
    ) {
        let fl = inputs[CH_FL];
        let fr = inputs[CH_FR];
        let n = fl.len().min(fr.len()).min(out_buf.len());
        let out = &mut out_buf[..n];
        out.fill(0.0);

        let Some(bus) = self.buses.get(bus_idx) else {
            return;
        };

        let c = self.mix_coeffs;
        let is_51_plus = matches!(
            layout,
            ChannelLayout::Surround51 | ChannelLayout::Surround71
        );
        let is_71 = layout == ChannelLayout::Surround71;

        for route in bus.routes[..bus.len].iter().flatten() {
            let gain = route.effective_gain();
            if gain == 0.0 {
                continue;
            }

            match route.source {
                InputChannel::Left => mix_scaled_add(out, fl, gain),
                InputChannel::Right => mix_scaled_add(out, fr, gain),
                InputChannel::Difference => mix_diff_scaled_add(out, fl, fr, gain),
                InputChannel::Center => {
                    if is_51_plus {
                        mix_scaled_add(out, inputs[CH_FC], gain);
                    } else {
                        mix_sum2_scaled_add(out, fl, fr, gain * c.upmix_center_gain);
                    }
                }
                InputChannel::Lfe => {
                    if is_51_plus {
                        mix_scaled_add(out, inputs[CH_LFE], gain);
                    }
                }
                InputChannel::SideLeft => {
                    if is_51_plus {
                        mix_scaled_add(out, inputs[CH_SL], gain);
                    } else {
                        mix_diff_scaled_add(out, fl, fr, gain * c.upmix_surround_gain);
                    }
                }
                InputChannel::SideRight => {
                    if is_51_plus {
                        mix_scaled_add(out, inputs[CH_SR], gain);
                    } else {
                        mix_diff_scaled_add(out, fr, fl, gain * c.upmix_surround_gain);
                    }
                }
                InputChannel::RearLeft => {
                    if is_71 {
                        mix_scaled_add(out, inputs[CH_RL], gain);
                    } else if is_51_plus {
                        mix_scaled_add(out, inputs[CH_SL], gain * c.upmix_rear_gain);
                    } else {
                        mix_diff_scaled_add(out, fl, fr, gain * c.upmix_rear_gain);
                    }
                }
                InputChannel::RearRight => {
                    if is_71 {
                        mix_scaled_add(out, inputs[CH_RR], gain);
                    } else if is_51_plus {
                        mix_scaled_add(out, inputs[CH_SR], gain * c.upmix_rear_gain);
                    } else {
                        mix_diff_scaled_add(out, fr, fl, gain * c.upmix_rear_gain);
                    }
                }
                InputChannel::DownmixLeft => {
                    mix_scaled_add(out, fl, gain);
                    if is_51_plus {
                        mix_scaled_add(out, inputs[CH_FC], gain * c.center_downmix);
                        mix_scaled_add(out, inputs[CH_SL], gain * c.surround_downmix);
                        mix_scaled_add(out, inputs[CH_LFE], gain * c.lfe_downmix);
                        if is_71 {
                            mix_scaled_add(out, inputs[CH_RL], gain * c.rear_downmix);
                        }
                    }
                }
                InputChannel::DownmixRight => {
                    mix_scaled_add(out, fr, gain);
                    if is_51_plus {
                        mix_scaled_add(out, inputs[CH_FC], gain * c.center_downmix);
                        mix_scaled_add(out, inputs[CH_SR], gain * c.surround_downmix);
                        mix_scaled_add(out, inputs[CH_LFE], gain * c.lfe_downmix);
                        if is_71 {
                            mix_scaled_add(out, inputs[CH_RR], gain * c.rear_downmix);
                        }
                    }
                }
                InputChannel::MonoSum => {
                    mix_sum2_scaled_add(out, fl, fr, 0.5 * gain);
                    if is_51_plus {
                        mix_scaled_add(out, inputs[CH_FC], gain * c.center_downmix);
                        mix_sum2_scaled_add(
                            out,
                            inputs[CH_SL],
                            inputs[CH_SR],
                            0.5 * gain * c.surround_downmix,
                        );
                        mix_scaled_add(out, inputs[CH_LFE], gain * c.lfe_downmix);
                        if is_71 {
                            mix_sum2_scaled_add(
                                out,
                                inputs[CH_RL],
                                inputs[CH_RR],
                                0.5 * gain * c.rear_downmix,
                            );
                        }
                    }
                }
                InputChannel::SubSum => {
                    mix_sum2_scaled_add(out, fl, fr, gain * c.sub_lr_gain);
                    if is_51_plus {
                        mix_scaled_add(out, inputs[CH_LFE], gain * c.sub_lfe_gain);
                        mix_scaled_add(out, inputs[CH_FC], gain * c.sub_center_gain);
                        mix_sum2_scaled_add(
                            out,
                            inputs[CH_SL],
                            inputs[CH_SR],
                            gain * c.sub_surround_gain,
                        );
                        if is_71 {
                            mix_sum2_scaled_add(
                                out,
                                inputs[CH_RL],
                                inputs[CH_RR],
                                gain * c.sub_surround_gain,
                            );
                        }
                    }
                }
                InputChannel::Bus(src_bus) => {
                    if src_bus != bus_idx {
                        if let Some(src_slice) = bus_sources(src_bus) {
                            mix_scaled_add(out, src_slice, gain);
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_left_mono_invert_additive_mute_and_gain() {
        let mut matrix = RoutingMatrix::new(5);
        matrix.set_route(0, vec![RouteConfig::new(InputChannel::Left)]);
        matrix.set_route(1, vec![RouteConfig::new(InputChannel::MonoSum)]);
        matrix.set_route(
            2,
            vec![RouteConfig {
                source: InputChannel::Left,
                gain_db: 0.0,
                mute: false,
                phase_invert: true,
            }],
        );
        matrix.set_route(
            3,
            vec![
                RouteConfig::new(InputChannel::Left),
                RouteConfig::new(InputChannel::Right),
            ],
        );
        matrix.set_route(
            4,
            vec![RouteConfig {
                source: InputChannel::Right,
                gain_db: -6.0206,
                mute: false,
                phase_invert: false,
            }],
        );

        let left = [0.4_f32, -0.2, 0.8, 0.0];
        let right = [0.2_f32, 0.6, -0.4, 1.0];

        let mut b0 = [0.0; 4];
        let mut b1 = [0.0; 4];
        let mut b2 = [0.0; 4];
        let mut b3 = [0.0; 4];
        let mut b4 = [0.0; 4];

        let mut outs: [&mut [f32]; 5] = [&mut b0, &mut b1, &mut b2, &mut b3, &mut b4];
        matrix.process_block(&left, &right, &mut outs);

        for i in 0..4 {
            assert!((b0[i] - left[i]).abs() < 1e-6);
            assert!((b1[i] - 0.5 * (left[i] + right[i])).abs() < 1e-6);
            assert!((b2[i] + left[i]).abs() < 1e-6);
            assert!((b3[i] - (left[i] + right[i])).abs() < 1e-6);
            assert!((b4[i] - 0.5 * right[i]).abs() < 1e-3);
        }

        // Mute bus 0 and re-verify silence
        matrix.set_route_mute(0, 0, true);
        let mut outs2: [&mut [f32]; 1] = [&mut b0];
        matrix.process_block(&left, &right, &mut outs2);
        assert_eq!(b0, [0.0; 4]);
    }

    #[test]
    fn sub_sum_is_distinct_from_mono_sum_in_51_and_71() {
        let mut matrix = RoutingMatrix::new(2);
        matrix.set_route(0, vec![RouteConfig::new(InputChannel::MonoSum)]);
        matrix.set_route(1, vec![RouteConfig::new(InputChannel::SubSum)]);

        let zeros = [0.0_f32; 16];
        let lfe = [0.6_f32; 16];
        let sl = [0.2_f32; 16];
        let rl = [0.4_f32; 16];
        let inputs: [&[f32]; MAX_INPUT_CHANNELS] =
            [&zeros, &zeros, &zeros, &lfe, &rl, &zeros, &sl, &zeros];

        let mut mono_out = [0.0_f32; 16];
        let mut sub_out = [0.0_f32; 16];
        matrix.process_single_bus_multichannel(
            0,
            &inputs,
            ChannelLayout::Surround71,
            &|_| None,
            &mut mono_out,
        );
        matrix.process_single_bus_multichannel(
            1,
            &inputs,
            ChannelLayout::Surround71,
            &|_| None,
            &mut sub_out,
        );

        let c = matrix.mix_coefficients();
        let expected_mono = 0.5 * c.surround_downmix * 0.2 + 0.5 * c.rear_downmix * 0.4;
        let expected_sub = c.sub_lfe_gain * 0.6 + c.sub_surround_gain * (0.2 + 0.4);
        assert!((mono_out[0] - expected_mono).abs() < 1e-6);
        assert!((sub_out[0] - expected_sub).abs() < 1e-6);
        assert!(
            (sub_out[0] - mono_out[0]).abs() > 0.4,
            "SubSum ({}) must be distinct from MonoSum ({})",
            sub_out[0],
            mono_out[0]
        );
    }

    #[test]
    fn surround_51_and_71_downmix_uses_configurable_coefficients() {
        let mut matrix = RoutingMatrix::new(2);
        let coeffs = MixCoefficients {
            center_downmix: 0.5,
            surround_downmix: 0.4,
            rear_downmix: 0.3,
            lfe_downmix: 0.2,
            ..MixCoefficients::default()
        };
        matrix.set_mix_coefficients(coeffs);
        matrix.set_route(0, vec![RouteConfig::new(InputChannel::DownmixLeft)]);
        matrix.set_route(1, vec![RouteConfig::new(InputChannel::DownmixRight)]);

        let fl = [0.5_f32; 10];
        let fr = [0.25_f32; 10];
        let fc = [0.4_f32; 10];
        let lfe = [0.5_f32; 10];
        let rl = [0.2_f32; 10];
        let rr = [0.1_f32; 10];
        let sl = [0.3_f32; 10];
        let sr = [0.6_f32; 10];
        let inputs: [&[f32]; MAX_INPUT_CHANNELS] = [&fl, &fr, &fc, &lfe, &rl, &rr, &sl, &sr];

        let mut dl = [0.0_f32; 10];
        let mut dr = [0.0_f32; 10];
        matrix.process_single_bus_multichannel(
            0,
            &inputs,
            ChannelLayout::Surround71,
            &|_| None,
            &mut dl,
        );
        matrix.process_single_bus_multichannel(
            1,
            &inputs,
            ChannelLayout::Surround71,
            &|_| None,
            &mut dr,
        );

        let expected_left = 0.5 + 0.5 * 0.4 + 0.4 * 0.3 + 0.2 * 0.5 + 0.3 * 0.2;
        let expected_right = 0.25 + 0.5 * 0.4 + 0.4 * 0.6 + 0.2 * 0.5 + 0.3 * 0.1;
        for i in 0..10 {
            assert!((dl[i] - expected_left).abs() < 1e-6);
            assert!((dr[i] - expected_right).abs() < 1e-6);
        }
    }

    #[test]
    fn stereo_to_surround_upmix_derives_center_side_and_rear() {
        let mut matrix = RoutingMatrix::new(5);
        matrix.set_route(0, vec![RouteConfig::new(InputChannel::Center)]);
        matrix.set_route(1, vec![RouteConfig::new(InputChannel::SideLeft)]);
        matrix.set_route(2, vec![RouteConfig::new(InputChannel::SideRight)]);
        matrix.set_route(3, vec![RouteConfig::new(InputChannel::RearLeft)]);
        matrix.set_route(4, vec![RouteConfig::new(InputChannel::Lfe)]);

        let l = [0.8_f32; 9];
        let r = [0.2_f32; 9];
        let inputs: [&[f32]; MAX_INPUT_CHANNELS] = [&l, &r, &[], &[], &[], &[], &[], &[]];
        let mut out = [0.0_f32; 9];

        matrix.process_single_bus_multichannel(
            0,
            &inputs,
            ChannelLayout::Stereo,
            &|_| None,
            &mut out,
        );
        assert!((out[0] - 0.5).abs() < 1e-6); // 0.5 * (0.8 + 0.2)

        matrix.process_single_bus_multichannel(
            1,
            &inputs,
            ChannelLayout::Stereo,
            &|_| None,
            &mut out,
        );
        assert!((out[0] - 0.3).abs() < 1e-6); // 0.5 * (0.8 - 0.2)

        matrix.process_single_bus_multichannel(
            2,
            &inputs,
            ChannelLayout::Stereo,
            &|_| None,
            &mut out,
        );
        assert!((out[0] + 0.3).abs() < 1e-6); // 0.5 * (0.2 - 0.8)

        matrix.process_single_bus_multichannel(
            3,
            &inputs,
            ChannelLayout::Stereo,
            &|_| None,
            &mut out,
        );
        assert!((out[0] - 0.3).abs() < 1e-6);

        matrix.process_single_bus_multichannel(
            4,
            &inputs,
            ChannelLayout::Stereo,
            &|_| None,
            &mut out,
        );
        assert_eq!(out, [0.0_f32; 9]);
    }

    #[test]
    fn simd_matrix_mixing_handles_non_multiple_of_8_lengths() {
        for len in [1usize, 7, 8, 9, 15, 29] {
            let a: Vec<f32> = (0..len).map(|i| i as f32 * 0.03).collect();
            let b: Vec<f32> = (0..len).map(|i| -(i as f32) * 0.015 + 0.2).collect();
            let mut dst_add = vec![0.1_f32; len];
            let mut dst_sum = vec![0.1_f32; len];
            let mut dst_diff = vec![0.1_f32; len];

            mix_scaled_add(&mut dst_add, &a, 0.75);
            mix_sum2_scaled_add(&mut dst_sum, &a, &b, 0.5);
            mix_diff_scaled_add(&mut dst_diff, &a, &b, 1.25);

            for i in 0..len {
                assert!((dst_add[i] - (0.1 + a[i] * 0.75)).abs() < 1e-6);
                assert!((dst_sum[i] - (0.1 + (a[i] + b[i]) * 0.5)).abs() < 1e-6);
                assert!((dst_diff[i] - (0.1 + (a[i] - b[i]) * 1.25)).abs() < 1e-6);
            }
        }
    }
}
