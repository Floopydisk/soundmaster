//! N-input to M-output audio routing matrix supporting Left, Right, Mono sum,
//! Difference (`L - R`), and LFE/Sub sum with per-route gain trim, mute, and
//! 180° phase inversion.

#![forbid(unsafe_code)]

use crate::db_to_linear;
use serde::{Deserialize, Serialize};

/// Logical source channel derived from the virtual master stereo input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputChannel {
    /// Master Left channel (`L`).
    Left,
    /// Master Right channel (`R`).
    Right,
    /// Mono sum (`0.5 * (L + R)`).
    MonoSum,
    /// Stereo difference (`L - R`).
    Difference,
    /// Subwoofer / LFE mono sum (`0.5 * (L + R)`).
    SubSum,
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
pub const MAX_ROUTES_PER_BUS: usize = 5;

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

/// N-input to M-output real-time routing matrix.
#[derive(Debug, Clone)]
pub struct RoutingMatrix {
    buses: Vec<BusRoutes>,
}

impl RoutingMatrix {
    /// Create a routing matrix with `num_output_buses` pre-allocated output bus slots.
    #[must_use]
    pub fn new(num_output_buses: usize) -> Self {
        Self {
            buses: vec![BusRoutes::empty(); num_output_buses],
        }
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
    /// Zero heap allocations; loops are structured for LLVM auto-vectorization.
    pub fn process_block(&self, left_in: &[f32], right_in: &[f32], outputs: &mut [&mut [f32]]) {
        let frames = left_in.len().min(right_in.len());
        let l = &left_in[..frames];
        let r = &right_in[..frames];

        for (bus_idx, out_buf) in outputs.iter_mut().enumerate() {
            let n = frames.min(out_buf.len());
            let out = &mut out_buf[..n];
            out.fill(0.0);

            let Some(bus) = self.buses.get(bus_idx) else {
                continue;
            };

            for i in 0..bus.len {
                let Some(route) = bus.routes[i] else {
                    continue;
                };
                let gain = route.effective_gain();
                if gain == 0.0 {
                    continue;
                }

                match route.source {
                    InputChannel::Left => {
                        for (dst, &lv) in out.iter_mut().zip(l) {
                            *dst += lv * gain;
                        }
                    }
                    InputChannel::Right => {
                        for (dst, &rv) in out.iter_mut().zip(r) {
                            *dst += rv * gain;
                        }
                    }
                    InputChannel::MonoSum | InputChannel::SubSum => {
                        let half_gain = 0.5 * gain;
                        for (dst, (&lv, &rv)) in out.iter_mut().zip(l.iter().zip(r.iter())) {
                            *dst += (lv + rv) * half_gain;
                        }
                    }
                    InputChannel::Difference => {
                        for (dst, (&lv, &rv)) in out.iter_mut().zip(l.iter().zip(r.iter())) {
                            *dst += (lv - rv) * gain;
                        }
                    }
                }
            }
        }
    }

    /// Process a single bus output directly (avoids constructing a `&mut [&mut [f32]]` slice).
    /// Zero heap allocations.
    pub fn process_single_bus(
        &self,
        bus_idx: usize,
        left_in: &[f32],
        right_in: &[f32],
        out_buf: &mut [f32],
    ) {
        let n = left_in.len().min(right_in.len()).min(out_buf.len());
        let out = &mut out_buf[..n];
        out.fill(0.0);

        let Some(bus) = self.buses.get(bus_idx) else {
            return;
        };

        for i in 0..bus.len {
            let Some(route) = bus.routes[i] else {
                continue;
            };
            let gain = route.effective_gain();
            if gain == 0.0 {
                continue;
            }

            match route.source {
                InputChannel::Left => {
                    for (dst, &lv) in out.iter_mut().zip(&left_in[..n]) {
                        *dst += lv * gain;
                    }
                }
                InputChannel::Right => {
                    for (dst, &rv) in out.iter_mut().zip(&right_in[..n]) {
                        *dst += rv * gain;
                    }
                }
                InputChannel::MonoSum | InputChannel::SubSum => {
                    let half_gain = 0.5 * gain;
                    for (dst, (&lv, &rv)) in out
                        .iter_mut()
                        .zip(left_in[..n].iter().zip(right_in[..n].iter()))
                    {
                        *dst += (lv + rv) * half_gain;
                    }
                }
                InputChannel::Difference => {
                    for (dst, (&lv, &rv)) in out
                        .iter_mut()
                        .zip(left_in[..n].iter().zip(right_in[..n].iter()))
                    {
                        *dst += (lv - rv) * gain;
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
}
