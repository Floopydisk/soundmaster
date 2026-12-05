//! Long-running deterministic clock-drift convergence and multi-sink
//! synchronization verification suite.

use core_dsp::graph::DspGraph;
use core_dsp::matrix::{InputChannel, RouteConfig};
use core_dsp::resampler::FractionalResampler;
use engine_core::clock_sync::DriftController;
use engine_core::profile::EngineProfile;
use engine_core::rt::{pop_frames, push_frames, trim_capture_backlog};
use engine_core::traits::{
    AudioOutputStream, DeviceInfo, DeviceType, OutputTimingSnapshot, StreamConfig,
};
use engine_core::SharedEngineState;
use soundmaster_daemon::sinks::{
    fan_out_sinks, update_sink_channel_map, ActiveOutputSink, SinkHealthCounters,
    MAX_DEVICE_CHANNELS,
};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

struct SimulatedClockStream {
    info: DeviceInfo,
    cfg: StreamConfig,
    rendered_frames: AtomicU64,
    zero_padded_frames: AtomicU64,
    os_padding_frames: AtomicU64,
    stream_latency_ms_bits: AtomicU64,
}

impl SimulatedClockStream {
    fn new(id: &str, channels: u16, sample_rate: u32, block_size: u32, stream_lat_ms: f32) -> Self {
        Self {
            info: DeviceInfo {
                id: id.to_string(),
                name: format!("Sim {id}"),
                sample_rate,
                channels,
                is_default: false,
                device_type: DeviceType::UsbDac,
            },
            cfg: StreamConfig {
                sample_rate,
                channels,
                buffer_size: block_size,
                exclusive_mode: false,
            },
            rendered_frames: AtomicU64::new(0),
            zero_padded_frames: AtomicU64::new(0),
            os_padding_frames: AtomicU64::new(0),
            stream_latency_ms_bits: AtomicU64::new(u64::from(stream_lat_ms.to_bits())),
        }
    }

    fn set_timing(&self, os_padding: u32) {
        self.os_padding_frames
            .store(u64::from(os_padding), Ordering::Release);
    }
}

impl AudioOutputStream for SimulatedClockStream {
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
    fn rendered_frames(&self) -> u64 {
        self.rendered_frames.load(Ordering::Relaxed)
    }
    fn zero_padded_frames(&self) -> u64 {
        self.zero_padded_frames.load(Ordering::Relaxed)
    }
    fn timing_snapshot(&self) -> OutputTimingSnapshot {
        OutputTimingSnapshot {
            os_padding_frames: self.os_padding_frames.load(Ordering::Acquire) as u32,
            os_buffer_frames: 960,
            stream_latency_ms: f32::from_bits(
                self.stream_latency_ms_bits.load(Ordering::Acquire) as u32
            ),
            zero_padded_frames: self.zero_padded_frames(),
            valid: true,
        }
    }
}

#[test]
fn long_running_wired_clock_drift_converges_without_underrun_or_overrun() {
    let sample_rate = 48_000.0_f32;
    let block_frames = 480usize; // 10 ms/block
    let total_blocks = 60_000usize; // 10 minutes of simulated continuous audio

    for true_ppm in [75.0_f64, -80.0_f64] {
        let mut ctrl = DriftController::from_latency_ms(10.0, sample_rate, 2);
        let mut resamp_l = FractionalResampler::new(block_frames);
        let mut resamp_r = FractionalResampler::new(block_frames);

        let ring_cap = block_frames * 2 * 16;
        let (mut prod, mut cons) = rtrb::RingBuffer::<f32>::new(ring_cap);
        let target_frames = (ctrl.base_target_watermark().round() as usize) / 2;
        let prefill = vec![0.0_f32; target_frames * 2];
        let _ = push_frames(&mut prod, &prefill, 2);

        let in_l = vec![0.1_f32; block_frames];
        let in_r = vec![-0.1_f32; block_frames];
        let mut out_l = vec![0.0_f32; block_frames + 32];
        let mut out_r = vec![0.0_f32; block_frames + 32];
        let mut interleaved = vec![0.0_f32; (block_frames + 32) * 2];
        let mut pop_scratch = vec![0.0_f32; (block_frames + 32) * 2];

        let mut phase_acc = 0.0_f64;
        let frames_per_tick = (block_frames as f64) * (1.0 + true_ppm * 1.0e-6);
        let mut underruns = 0u64;
        let mut overruns = 0u64;

        for _ in 0..total_blocks {
            let fill_samples = ring_cap.saturating_sub(prod.slots());
            let timing = OutputTimingSnapshot {
                os_padding_frames: 480,
                os_buffer_frames: 960,
                stream_latency_ms: 4.0,
                zero_padded_frames: 0,
                valid: true,
            };
            let ratio = ctrl.update_pipeline(fill_samples, 2, &timing, 0, 0);

            let n_l = resamp_l.process_block(&in_l, &mut out_l, ratio);
            let n_r = resamp_r.process_block(&in_r, &mut out_r, ratio);
            let produced = n_l.min(n_r);
            for i in 0..produced {
                interleaved[i * 2] = out_l[i];
                interleaved[i * 2 + 1] = out_r[i];
            }
            let pushed = push_frames(&mut prod, &interleaved[..produced * 2], 2);
            if pushed < produced * 2 {
                overruns += 1;
            }

            // Simulate asynchronous consumer endpoint clock.
            phase_acc += frames_per_tick;
            let want_frames = phase_acc.floor() as usize;
            phase_acc -= want_frames as f64;
            let want_samples = want_frames * 2;
            let got = pop_frames(&mut cons, &mut pop_scratch[..want_samples], 2);
            if got < want_samples {
                underruns += 1;
            }
        }

        assert_eq!(underruns, 0, "true_ppm={true_ppm}: underruns={underruns}");
        assert_eq!(overruns, 0, "true_ppm={true_ppm}: overruns={overruns}");
        assert!(
            ctrl.is_stable(),
            "true_ppm={true_ppm}: controller did not lock"
        );
        assert!(
            (ctrl.current_drift_ppm() - true_ppm).abs() < 5.0,
            "true_ppm={true_ppm}: converged to {:.2} ppm",
            ctrl.current_drift_ppm()
        );
        assert!(
            (ctrl.target_watermark() - ctrl.base_target_watermark()).abs() <= 1.0,
            "target_watermark failed to return to base: {} vs {}",
            ctrl.target_watermark(),
            ctrl.base_target_watermark()
        );
    }
}

struct SharedSimStream(Arc<SimulatedClockStream>);

impl AudioOutputStream for SharedSimStream {
    fn start(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    fn stop(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    fn is_running(&self) -> bool {
        self.0.is_running()
    }
    fn device_info(&self) -> &DeviceInfo {
        self.0.device_info()
    }
    fn stream_config(&self) -> &StreamConfig {
        self.0.stream_config()
    }
    fn underrun_count(&self) -> u64 {
        0
    }
    fn rendered_frames(&self) -> u64 {
        self.0.rendered_frames()
    }
    fn zero_padded_frames(&self) -> u64 {
        self.0.zero_padded_frames()
    }
    fn timing_snapshot(&self) -> OutputTimingSnapshot {
        self.0.timing_snapshot()
    }
}

#[allow(clippy::too_many_lines)]
#[test]
fn heterogeneous_wired_and_bluetooth_sinks_stay_locked_and_aligned() {
    let sample_rate = 48_000.0_f32;
    let block_size = 480usize;
    let total_blocks = 12_000usize; // ~2 minutes continuous playback

    let mut profile = EngineProfile::default_profile();
    profile.block_size = block_size as u32;
    profile.buses[0].device_id = "wired-dac".to_string();
    profile.buses[0].device_channel = 0;
    profile.buses[0].auto_sync = true;
    profile.buses[0].auto_align = true;
    profile.buses[0].routes = vec![RouteConfig::new(InputChannel::Left)];

    profile.buses[1].device_id = "bt-headset".to_string();
    profile.buses[1].device_channel = 0;
    profile.buses[1].auto_sync = true;
    profile.buses[1].auto_align = true;
    profile.buses[1].routes = vec![RouteConfig::new(InputChannel::Right)];

    let state = SharedEngineState::new(profile, 8);
    let cfg = state.dsp_config.load_full();
    let mut graph = DspGraph::new(sample_rate, block_size, 8);
    graph.apply_config(&cfg);

    let wired_ring_cap = block_size * 2 * 16;
    let (wired_prod, mut wired_cons) = rtrb::RingBuffer::new(wired_ring_cap);
    let wired_stream = Arc::new(SimulatedClockStream::new(
        "wired-dac",
        2,
        48_000,
        block_size as u32,
        4.0,
    ));
    let mut wired_sink = Box::new(ActiveOutputSink {
        device_id: "wired-dac".to_string(),
        channels: 2,
        channel_map: [None; MAX_DEVICE_CHANNELS],
        channel_auto_sync: [false; MAX_DEVICE_CHANNELS],
        resamplers: std::array::from_fn(|_| FractionalResampler::new(block_size)),
        producer: wired_prod,
        ring_capacity: wired_ring_cap,
        drift_ctrl: DriftController::from_latency_ms(10.0, sample_rate, 2),
        prev_zero_padded_frames: 0,
        overrun_dropped_frames: 0,
        prev_overrun_dropped_frames: 0,
        measured_latency_ms: 0.0,
        stream: Box::new(SharedSimStream(Arc::clone(&wired_stream))),
    });
    // Borrow producer briefly to pre-fill wired ring to 10 ms target watermark (480 frames).
    let prefill_w = vec![0.0_f32; 480 * 2];
    let _ = push_frames(&mut wired_sink.producer, &prefill_w, 2);

    let bt_ring_cap = block_size * 2 * 32;
    let (bt_prod, mut bt_cons) = rtrb::RingBuffer::new(bt_ring_cap);
    let bt_stream = Arc::new(SimulatedClockStream::new(
        "bt-headset",
        2,
        48_000,
        block_size as u32,
        24.0,
    ));
    let mut bt_sink = Box::new(ActiveOutputSink {
        device_id: "bt-headset".to_string(),
        channels: 2,
        channel_map: [None; MAX_DEVICE_CHANNELS],
        channel_auto_sync: [false; MAX_DEVICE_CHANNELS],
        resamplers: std::array::from_fn(|_| FractionalResampler::new(block_size)),
        producer: bt_prod,
        ring_capacity: bt_ring_cap,
        drift_ctrl: DriftController::from_latency_ms(50.0, sample_rate, 2),
        prev_zero_padded_frames: 0,
        overrun_dropped_frames: 0,
        prev_overrun_dropped_frames: 0,
        measured_latency_ms: 0.0,
        stream: Box::new(SharedSimStream(Arc::clone(&bt_stream))),
    });
    let prefill_b = vec![0.0_f32; 2400 * 2]; // 50 ms SPSC + 24 ms stream + ~10 ms padding ≈ 84 ms
    let _ = push_frames(&mut bt_sink.producer, &prefill_b, 2);

    update_sink_channel_map(&mut wired_sink, &cfg);
    update_sink_channel_map(&mut bt_sink, &cfg);
    let mut sinks = vec![wired_sink, bt_sink];

    let mut resampled_chs: [Vec<f32>; MAX_DEVICE_CHANNELS] =
        std::array::from_fn(|_| vec![0.0_f32; block_size + 32]);
    let mut out_interleaved = vec![0.0_f32; (block_size + 32) * MAX_DEVICE_CHANNELS];
    let mut pop_buf = vec![0.0_f32; (block_size + 32) * 2];
    let silence = vec![0.0_f32; block_size];
    let health = SinkHealthCounters::default();

    let mut wired_phase = 0.0_f64;
    let mut bt_phase = 0.0_f64;
    let wired_rate = (block_size as f64) * (1.0 - 30.0e-6);
    let bt_rate = (block_size as f64) * (1.0 + 120.0e-6);
    let mut underruns = 0_u64;

    for block_idx in 0..total_blocks {
        let bt_jitter_frames = ((block_idx as f64 * 0.05).sin() * 16.0).round() as i64; // ±0.33 ms jitter
        let bt_pad = (480_i64 + bt_jitter_frames).max(0) as u32;
        wired_stream.set_timing(240); // ~15 ms raw (10 SPSC + max(5 pad, 4 stream))
        bt_stream.set_timing(bt_pad); // ~74 ms raw (50 SPSC + max(10 pad, 24 stream))

        graph.process_planar(&silence, &silence);
        fan_out_sinks(
            &mut sinks,
            &mut graph,
            &cfg,
            &state,
            &health,
            sample_rate,
            &mut resampled_chs,
            &mut out_interleaved,
            None,
        );

        wired_phase += wired_rate;
        let w_frames = wired_phase.floor() as usize;
        wired_phase -= w_frames as f64;
        if pop_frames(&mut wired_cons, &mut pop_buf[..w_frames * 2], 2) < w_frames * 2 {
            underruns += 1;
        }

        bt_phase += bt_rate;
        let b_frames = bt_phase.floor() as usize;
        bt_phase -= b_frames as f64;
        if pop_frames(&mut bt_cons, &mut pop_buf[..b_frames * 2], 2) < b_frames * 2 {
            underruns += 1;
        }
    }

    assert_eq!(underruns, 0);
    assert_eq!(sinks[0].overrun_dropped_frames, 0);
    assert_eq!(sinks[1].overrun_dropped_frames, 0);

    let tel = state.collect_telemetry();
    assert!(
        tel[0].sync_locked,
        "wired sink failed to achieve sync_locked"
    );
    assert!(tel[1].sync_locked, "bt sink failed to achieve sync_locked");
    assert!(
        (55.0..=75.0).contains(&tel[0].auto_align_delay_ms),
        "unexpected wired auto_align_delay_ms: {}",
        tel[0].auto_align_delay_ms
    );
    assert_eq!(tel[1].auto_align_delay_ms, 0.0);
}

#[test]
fn transient_stall_recovers_to_base_watermark_without_permanent_offset() {
    let mut ctrl = DriftController::from_latency_ms(10.0, 48_000.0, 2);
    let base = ctrl.base_target_watermark();
    let sample_rate = 48_000.0_f64;
    let block_frames = 480.0_f64;

    // Warm up cleanly at +40 ppm.
    let mut fill = base;
    for _ in 0..400 {
        let ratio = ctrl.update_pipeline(
            fill.round() as usize,
            2,
            &OutputTimingSnapshot {
                os_padding_frames: 480,
                os_buffer_frames: 960,
                stream_latency_ms: 4.0,
                zero_padded_frames: 0,
                valid: true,
            },
            0,
            0,
        );
        fill += (ratio - (1.0 + 40.0e-6)) * block_frames * 2.0;
        fill = fill.max(0.0);
    }

    // Inject transient OS zero-padding stall (480 frames).
    let _ = ctrl.update_pipeline(
        0,
        2,
        &OutputTimingSnapshot {
            os_padding_frames: 0,
            os_buffer_frames: 960,
            stream_latency_ms: 4.0,
            zero_padded_frames: 480,
            valid: true,
        },
        480,
        0,
    );
    assert!(ctrl.target_watermark() > base);

    // Recover over 15,000 normal blocks (150 s) so the 2nd-order PI transient settles completely.
    fill = base;
    for _ in 401..15_401 {
        let _ = sample_rate;
        let ratio = ctrl.update_pipeline(
            fill.round() as usize,
            2,
            &OutputTimingSnapshot {
                os_padding_frames: 480,
                os_buffer_frames: 960,
                stream_latency_ms: 4.0,
                zero_padded_frames: 480,
                valid: true,
            },
            0,
            0,
        );
        fill += (ratio - (1.0 + 40.0e-6)) * block_frames * 2.0;
        fill = fill.clamp(0.0, base * 4.0);
    }

    assert!(
        (ctrl.target_watermark() - base).abs() <= 1.0,
        "target_watermark did not decay cleanly after stall: {} vs {base}",
        ctrl.target_watermark()
    );
    assert!(
        (ctrl.current_drift_ppm() - 40.0).abs() < 5.0,
        "steady-state ppm failed to recover after stall: {}",
        ctrl.current_drift_ppm()
    );
}

#[test]
fn capture_to_render_latency_budget_caps_backlog_within_20ms() {
    let sample_rate = 48_000usize;
    let channels = 2usize;
    let block_frames = 480usize; // 10 ms
    let quantum_samples = block_frames * channels;
    let max_backlog_samples = quantum_samples * 2; // 20 ms cap

    // Simulate a large stall burst (200 ms = 20 blocks) arriving into the capture ring.
    let (mut cap_prod, mut cap_cons) = rtrb::RingBuffer::<f32>::new(sample_rate * channels / 2);
    let burst = vec![0.25_f32; quantum_samples * 20];
    let pushed = push_frames(&mut cap_prod, &burst, channels);
    assert_eq!(pushed, quantum_samples * 20);

    // Trimming drops oldest excess frames down to 1 block (10 ms), preserving frame alignment.
    let dropped = trim_capture_backlog(
        &mut cap_cons,
        quantum_samples,
        max_backlog_samples,
        channels,
    );
    assert_eq!(dropped, quantum_samples * 19);
    assert_eq!(cap_cons.slots(), quantum_samples);
    assert_eq!(cap_cons.slots() % channels, 0);

    // Verify end-to-end raw pipeline latency stays within budget (<= 30 ms wired) even with a
    // +400 ms manual delay applied to the bus, because raw latency is reported separately.
    let mut profile = EngineProfile::default_profile();
    profile.block_size = block_frames as u32;
    profile.buses[0].device_id = "wired-dac".to_string();
    profile.buses[0].device_channel = 0;
    profile.buses[0].delay_ms = 400.0;
    profile.buses[0].auto_sync = false;
    profile.buses[0].auto_align = false;
    profile.buses[0].routes = vec![RouteConfig::new(InputChannel::Left)];

    let state = SharedEngineState::new(profile, 8);
    let cfg = state.dsp_config.load_full();
    let mut graph = DspGraph::new(sample_rate as f32, block_frames, 8);
    graph.apply_config(&cfg);

    let ring_cap = block_frames * channels * 8;
    let (out_prod, _out_cons) = rtrb::RingBuffer::new(ring_cap);
    let stream = Arc::new(SimulatedClockStream::new(
        "wired-dac",
        2,
        sample_rate as u32,
        block_frames as u32,
        10.0,
    ));
    stream.set_timing(480); // 10 ms OS padding

    let mut sink = Box::new(ActiveOutputSink {
        device_id: "wired-dac".to_string(),
        channels: 2,
        channel_map: [None; MAX_DEVICE_CHANNELS],
        channel_auto_sync: [false; MAX_DEVICE_CHANNELS],
        resamplers: std::array::from_fn(|_| FractionalResampler::new(block_frames)),
        producer: out_prod,
        ring_capacity: ring_cap,
        drift_ctrl: DriftController::from_latency_ms(10.0, sample_rate as f32, 2),
        prev_zero_padded_frames: 0,
        overrun_dropped_frames: 0,
        prev_overrun_dropped_frames: 0,
        measured_latency_ms: 0.0,
        stream: Box::new(SharedSimStream(Arc::clone(&stream))),
    });
    let prefill = vec![0.0_f32; quantum_samples]; // 10 ms SPSC
    let _ = push_frames(&mut sink.producer, &prefill, channels);
    update_sink_channel_map(&mut sink, &cfg);

    let mut sinks = vec![sink];
    let mut input_interleaved = vec![0.0_f32; quantum_samples];
    let read = pop_frames(&mut cap_cons, &mut input_interleaved, channels);
    assert_eq!(read, quantum_samples);

    let mut resampled_chs: [Vec<f32>; MAX_DEVICE_CHANNELS] =
        std::array::from_fn(|_| vec![0.0_f32; block_frames + 32]);
    let mut out_interleaved = vec![0.0_f32; (block_frames + 32) * MAX_DEVICE_CHANNELS];
    let health = SinkHealthCounters::default();

    graph.process_interleaved(&input_interleaved, channels);
    fan_out_sinks(
        &mut sinks,
        &mut graph,
        &cfg,
        &state,
        &health,
        sample_rate as f32,
        &mut resampled_chs,
        &mut out_interleaved,
        None,
    );

    let tel = state.collect_telemetry();
    // Raw render latency = 10 ms SPSC + max(10 ms padding, 10 ms stream) = 20 ms (<< 400 ms manual delay).
    assert!(
        (tel[0].measured_latency_ms - 20.0).abs() < 1.0,
        "expected ~20 ms raw pipeline latency separate from 400 ms manual delay, got {}",
        tel[0].measured_latency_ms
    );
    assert_eq!(tel[0].delay_samples, 400 * 48);
    assert_eq!(tel[0].auto_align_delay_ms, 0.0);
}
