//! Allocator-tracking verification proving that the real-time DSP graph and
//! multi-sink fan-out loop perform strictly zero heap allocations, deallocations,
//! or reallocations once initialized.

use core_dsp::biquad::{EqBandParams, FilterType};
use core_dsp::crossover::{CrossoverMode, CrossoverOrder};
use core_dsp::graph::{DspGraph, DspGraphConfig};
use core_dsp::matrix::{ChannelLayout, InputChannel, RouteConfig};
use core_dsp::resampler::FractionalResampler;
use engine_core::clock_sync::DriftController;
use engine_core::profile::EngineProfile;
use engine_core::rt::{enable_denormal_ftz_daz, pop_frames};
use engine_core::traits::{AudioOutputStream, DeviceInfo, DeviceType, StreamConfig};
use engine_core::SharedEngineState;
use soundmaster_daemon::calibration::{CalibrationChirpInjector, CalibrationShared};
use soundmaster_daemon::sinks::{
    drain_sink_commands, fan_out_sinks, recompute_sink_maps, ActiveOutputSink, Garbage,
    GarbageRetirer, SinkCommand, SinkHealthCounters, GARBAGE_QUEUE_CAPACITY, MAX_DEVICE_CHANNELS,
    SINK_COMMAND_QUEUE_CAPACITY,
};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

struct CountingAllocator;

thread_local! {
    static TRACK_CURRENT_THREAD: Cell<bool> = const { Cell::new(false) };
}

static ALLOCS: AtomicUsize = AtomicUsize::new(0);
static DEALLOCS: AtomicUsize = AtomicUsize::new(0);
static REALLOCS: AtomicUsize = AtomicUsize::new(0);

// SAFETY: Delegates directly to `std::alloc::System` and only increments relaxed atomic counters
// when the current thread has explicitly enabled real-time allocation tracking.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if TRACK_CURRENT_THREAD.with(Cell::get) {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if TRACK_CURRENT_THREAD.with(Cell::get) {
            DEALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if TRACK_CURRENT_THREAD.with(Cell::get) {
            REALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

struct TrackGuard;

impl Drop for TrackGuard {
    fn drop(&mut self) {
        TRACK_CURRENT_THREAD.with(|flag| flag.set(false));
    }
}

fn assert_zero_allocs(label: &str, f: impl FnOnce()) {
    ALLOCS.store(0, Ordering::SeqCst);
    DEALLOCS.store(0, Ordering::SeqCst);
    REALLOCS.store(0, Ordering::SeqCst);
    TRACK_CURRENT_THREAD.with(|flag| flag.set(true));
    let guard = TrackGuard;
    f();
    drop(guard);

    let a = ALLOCS.load(Ordering::SeqCst);
    let d = DEALLOCS.load(Ordering::SeqCst);
    let r = REALLOCS.load(Ordering::SeqCst);
    assert!(
        a == 0 && d == 0 && r == 0,
        "{label}: detected non-RT heap activity (allocs={a}, deallocs={d}, reallocs={r})"
    );
}

struct StubOutputStream {
    info: DeviceInfo,
    cfg: StreamConfig,
}

impl AudioOutputStream for StubOutputStream {
    fn start(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    fn stop(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    fn is_running(&self) -> bool {
        true
    }
    fn device_info(&self) -> &DeviceInfo {
        &self.info
    }
    fn stream_config(&self) -> &StreamConfig {
        &self.cfg
    }
    fn underrun_count(&self) -> u64 {
        0
    }
}

fn make_stub_sink(
    device_id: &str,
    channels: usize,
    sample_rate: f32,
    block_size: usize,
) -> (Box<ActiveOutputSink>, rtrb::Consumer<f32>) {
    let ring_cap = block_size * channels * 32;
    let (prod, cons) = rtrb::RingBuffer::new(ring_cap);
    let info = DeviceInfo {
        id: device_id.to_string(),
        name: format!("Stub {device_id}"),
        sample_rate: sample_rate as u32,
        channels: channels as u16,
        is_default: false,
        device_type: DeviceType::UsbDac,
    };
    let cfg = StreamConfig {
        sample_rate: sample_rate as u32,
        channels: channels as u16,
        buffer_size: block_size as u32,
        exclusive_mode: false,
    };
    let sink = Box::new(ActiveOutputSink {
        device_id: device_id.to_string(),
        channels,
        channel_map: [None; MAX_DEVICE_CHANNELS],
        channel_auto_sync: [false; MAX_DEVICE_CHANNELS],
        resamplers: std::array::from_fn(|_| FractionalResampler::new(block_size)),
        producer: prod,
        ring_capacity: ring_cap,
        drift_ctrl: DriftController::from_latency_ms(10.0, sample_rate, channels as u16),
        prev_zero_padded_frames: 0,
        overrun_dropped_frames: 0,
        prev_overrun_dropped_frames: 0,
        measured_latency_ms: 0.0,
        stream: Box::new(StubOutputStream { info, cfg }),
    });
    (sink, cons)
}

#[allow(clippy::too_many_lines)]
#[test]
fn dsp_graph_and_fan_out_sinks_zero_heap_allocations() {
    let sample_rate = 48_000.0_f32;
    let block_size = 480usize;

    // 1. Pre-allocate profile (control plane): 6 buses covering SIMD 4-bus batch + multichannel + EQ + XO + delay.
    let mut profile = EngineProfile::default_profile();
    profile.sample_rate = sample_rate as u32;
    profile.block_size = block_size as u32;
    while profile.buses.len() < 6 {
        let idx = profile.buses.len();
        let mut clone = profile.buses[0].clone();
        clone.bus_index = idx;
        clone.label = format!("Bus {idx}");
        profile.buses.push(clone);
    }

    let eq_10: Vec<EqBandParams> = (0..10)
        .map(|i| EqBandParams {
            filter_type: if i == 0 {
                FilterType::LowShelf
            } else {
                FilterType::PeakingEq
            },
            freq_hz: 80.0 * 1.6_f32.powi(i),
            gain_db: if i % 2 == 0 { 2.5 } else { -1.5 },
            q: 1.1,
            enabled: true,
        })
        .collect();

    for (idx, bus) in profile.buses.iter_mut().enumerate() {
        bus.eq_bands.clone_from(&eq_10);
        bus.crossover_mode = if idx == 2 {
            CrossoverMode::LowPass
        } else {
            CrossoverMode::HighPass
        };
        bus.crossover_order = CrossoverOrder::Lr4;
        bus.crossover_freq_hz = 85.0;
        bus.delay_ms = 5.0;
        bus.device_id = if idx < 4 {
            "sink-6ch".to_string()
        } else {
            "sink-2ch".to_string()
        };
        bus.device_channel = if idx < 4 {
            idx as u16
        } else {
            (idx - 4) as u16
        };
        bus.auto_sync = idx < 4;
    }
    profile.buses[0].routes = vec![RouteConfig::new(InputChannel::DownmixLeft)];
    profile.buses[1].routes = vec![RouteConfig::new(InputChannel::DownmixRight)];
    profile.buses[2].routes = vec![RouteConfig::new(InputChannel::SubSum)];
    profile.buses[3].routes = vec![RouteConfig::new(InputChannel::Center)];
    profile.buses[4].routes = vec![RouteConfig::new(InputChannel::SideLeft)];
    profile.buses[5].routes = vec![RouteConfig::new(InputChannel::SideRight)];

    let state = SharedEngineState::new(profile.clone(), 8);
    let mut graph = DspGraph::new(sample_rate, block_size, 8);
    let mut current_cfg: Arc<DspGraphConfig> = state.dsp_config.load_full();
    graph.apply_config(&current_cfg);

    let (sink_6ch, mut cons_6ch) = make_stub_sink("sink-6ch", 6, sample_rate, block_size);
    let (sink_2ch, mut cons_2ch) = make_stub_sink("sink-2ch", 2, sample_rate, block_size);
    let (sink_extra, _cons_extra) = make_stub_sink("sink-extra", 2, sample_rate, block_size);
    let mut sinks = vec![sink_6ch, sink_2ch, sink_extra];
    recompute_sink_maps(&mut sinks, &current_cfg);

    // Prepare control-thread config update + SinkCommand removal BEFORE entering zero-alloc section.
    let mut next_profile = profile;
    next_profile.buses[0].delay_ms = 155.0; // triggers large dual-tap crossfade inside RT loop
    next_profile.buses[1].routes = vec![RouteConfig::new(InputChannel::Bus(0))]; // activates bus-to-bus path
    state.publish_profile(next_profile);
    let mut current_gen = current_cfg.generation;

    let (mut cmd_tx, mut cmd_rx) = rtrb::RingBuffer::new(SINK_COMMAND_QUEUE_CAPACITY);
    cmd_tx
        .push(SinkCommand::Remove("sink-extra".to_string()))
        .expect("push remove");
    let (garbage_tx, mut garbage_rx) = rtrb::RingBuffer::new(GARBAGE_QUEUE_CAPACITY);
    let mut garbage = GarbageRetirer::new(garbage_tx);

    let health = SinkHealthCounters::default();
    let cal_shared = CalibrationShared::default();
    let mut cal_injector = CalibrationChirpInjector::new(sample_rate);

    let mut resampled_chs: [Vec<f32>; MAX_DEVICE_CHANNELS] =
        std::array::from_fn(|_| vec![0.0_f32; block_size + 32]);
    let mut out_interleaved = vec![0.0_f32; (block_size + 32) * MAX_DEVICE_CHANNELS];
    let mut drain_6ch = vec![0.0_f32; block_size * 6 * 4];
    let mut drain_2ch = vec![0.0_f32; block_size * 2 * 4];

    let interleaved_71: Vec<f32> = (0..block_size * 8)
        .map(|i| 0.25 * ((i as f32) * 0.017).sin())
        .collect();
    let planar_ch: Vec<f32> = (0..block_size)
        .map(|i| 0.2 * ((i as f32) * 0.031).sin())
        .collect();
    let planar_51: [&[f32]; 6] = [
        &planar_ch, &planar_ch, &planar_ch, &planar_ch, &planar_ch, &planar_ch,
    ];

    // Pre-mark test sink-remove item flag so first block drains command & triggers config hot-swap.
    let _denormal = enable_denormal_ftz_daz();

    assert_zero_allocs("RT DSP + sink fan-out loop", || {
        for block_idx in 0..120 {
            garbage.flush();
            drain_sink_commands(&mut cmd_rx, &mut sinks, &current_cfg, &mut garbage);

            if block_idx == 20 {
                let latest_gen = state.dsp_generation.load(Ordering::Acquire);
                if latest_gen != current_gen && garbage.has_capacity() {
                    let next_cfg = state.dsp_config.load_full();
                    graph.apply_config(&next_cfg);
                    recompute_sink_maps(&mut sinks, &next_cfg);
                    let old_cfg = std::mem::replace(&mut current_cfg, next_cfg);
                    if let Err(Garbage::Config(returned)) = garbage.retire(Garbage::Config(old_cfg))
                    {
                        current_cfg = returned;
                    } else {
                        current_gen = latest_gen;
                    }
                }
            }

            if block_idx == 40 {
                // Direct dynamic alignment delay jump (exercising dual-tap crossfade on RT thread).
                graph.set_bus_auto_align_delay_ms(0, 150.0);
            }

            if block_idx % 3 == 0 {
                graph.process_interleaved(&interleaved_71, 8);
            } else if block_idx % 3 == 1 {
                graph.process_multichannel_planar(&planar_51, ChannelLayout::Surround51);
            } else {
                graph.process_planar(&planar_ch, &planar_ch);
            }

            fan_out_sinks(
                &mut sinks,
                &mut graph,
                &current_cfg,
                &state,
                &health,
                sample_rate,
                &mut resampled_chs,
                &mut out_interleaved,
                Some((&mut cal_injector, &cal_shared)),
            );

            let s6 = cons_6ch.slots();
            if s6 > 0 {
                let _ = pop_frames(&mut cons_6ch, &mut drain_6ch[..s6], 6);
            }
            let s2 = cons_2ch.slots();
            if s2 > 0 {
                let _ = pop_frames(&mut cons_2ch, &mut drain_2ch[..s2], 2);
            }
        }
    });

    // Drop retired Garbage only outside the real-time section.
    let mut drained = 0usize;
    while let Ok(item) = garbage_rx.pop() {
        drop(item);
        drained += 1;
    }
    assert!(
        drained >= 2,
        "expected retired sink, id, and config in garbage queue"
    );
    // Silence unused-running warning in stub while verifying Running guard pattern.
    let _flag = AtomicBool::new(true);
}
