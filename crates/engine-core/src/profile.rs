//! Preset / profile serialization & persistence (TOML and JSON) for routing,
//! multi-band parametric EQ, crossovers, and per-output latency offsets.

use anyhow::{bail, Context, Result};
use core_dsp::biquad::{EqBandParams, FilterType};
use core_dsp::crossover::{CrossoverMode, CrossoverOrder};
use core_dsp::graph::{DspGraphConfig, OutputBusConfig};
use core_dsp::matrix::{InputChannel, MixCoefficients, RouteConfig};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Complete persisted configuration for an audio output bus.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutputBusProfile {
    pub bus_index: usize,
    pub label: String,
    /// Target OS audio device ID (empty string = unassigned).
    pub device_id: String,
    /// 0-based channel index on the target output device.
    #[serde(default)]
    pub device_channel: u16,
    pub routes: Vec<RouteConfig>,
    pub eq_bands: Vec<EqBandParams>,
    pub crossover_mode: CrossoverMode,
    pub crossover_order: CrossoverOrder,
    pub crossover_freq_hz: f32,
    pub delay_ms: f32,
    pub gain_db: f32,
    pub mute: bool,
    pub solo: bool,
    pub phase_invert: bool,
    /// Enable per-channel clock drift-lock resampling (opt-in to save CPU).
    #[serde(default)]
    pub auto_sync: bool,
    /// Enable automatic cross-output latency alignment (adds delay to faster outputs to match slower ones).
    #[serde(default)]
    pub auto_align: bool,
    /// Baseline OS/wireless latency measured by Acoustic Calibration Mode (ms).
    #[serde(default)]
    pub calibrated_os_latency_ms: f32,
    /// Prefer WASAPI Exclusive Mode for physical devices assigned to this bus.
    #[serde(default)]
    pub exclusive_mode: bool,
}

impl OutputBusProfile {
    /// Construct a default 5-band flat parametric EQ template for UI editing.
    #[must_use]
    pub fn default_eq_bands() -> Vec<EqBandParams> {
        vec![
            EqBandParams {
                filter_type: FilterType::LowShelf,
                freq_hz: 60.0,
                gain_db: 0.0,
                q: 0.707,
                enabled: true,
            },
            EqBandParams {
                filter_type: FilterType::PeakingEq,
                freq_hz: 250.0,
                gain_db: 0.0,
                q: 1.0,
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
            EqBandParams {
                filter_type: FilterType::HighShelf,
                freq_hz: 12000.0,
                gain_db: 0.0,
                q: 0.707,
                enabled: true,
            },
        ]
    }
}

/// Optional audio latency preset mapping to a recommended quantum / block size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LatencyPreset {
    /// Conservative buffering (512 frames, ~10.7 ms @ 48 kHz) for maximum stability.
    Safe,
    /// Low-latency desktop/gaming profile (256 frames, ~5.3 ms @ 48 kHz).
    LowLatency,
    /// Pro-audio / DAW-grade quantum (128 frames, ~2.7 ms @ 48 kHz).
    ProAudio,
}

impl LatencyPreset {
    /// Recommended callback quantum / DSP block size in frames.
    #[must_use]
    pub const fn block_size(self) -> u32 {
        match self {
            Self::Safe => 512,
            Self::LowLatency => 256,
            Self::ProAudio => 128,
        }
    }

    /// Human-readable display label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Safe => "Safe",
            Self::LowLatency => "Low Latency",
            Self::ProAudio => "Pro Audio",
        }
    }
}

/// Top-level serializable `SoundMaster` engine profile.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EngineProfile {
    pub name: String,
    pub sample_rate: u32,
    pub block_size: u32,
    #[serde(default)]
    pub latency_preset: Option<LatencyPreset>,
    pub virtual_input_pattern: String,
    #[serde(default)]
    pub master_gain_db: f32,
    #[serde(default = "default_limiter_enabled")]
    pub limiter_enabled: bool,
    #[serde(default)]
    pub mix_coefficients: MixCoefficients,
    /// Per-device acoustically measured baseline latencies (ms), keyed by stable device ID
    /// (e.g., PipeWire `pw:<node.name>`), persisted across reconnects and restarts.
    #[serde(default)]
    pub calibrated_latencies: BTreeMap<String, f32>,
    pub buses: Vec<OutputBusProfile>,
}

const fn default_limiter_enabled() -> bool {
    true
}

impl Default for EngineProfile {
    fn default() -> Self {
        Self::default_profile()
    }
}

impl EngineProfile {
    /// Sensible out-of-the-box profile:
    /// - Bus 0: Main Left (High-Pass optional, flat 5-band PEQ)
    /// - Bus 1: Main Right (High-Pass optional, flat 5-band PEQ)
    /// - Bus 2: Subwoofer (Mono Sub Sum, LR4 80 Hz Low-Pass)
    #[must_use]
    pub fn default_profile() -> Self {
        Self {
            name: "default".to_string(),
            sample_rate: 48_000,
            block_size: 480,
            latency_preset: None,
            virtual_input_pattern: "SoundMaster Virtual".to_string(),
            master_gain_db: 0.0,
            limiter_enabled: true,
            mix_coefficients: MixCoefficients::default(),
            calibrated_latencies: BTreeMap::new(),
            buses: vec![
                OutputBusProfile {
                    bus_index: 0,
                    label: "Main L".to_string(),
                    device_id: String::new(),
                    device_channel: 0,
                    routes: vec![RouteConfig::new(InputChannel::Left)],
                    eq_bands: OutputBusProfile::default_eq_bands(),
                    crossover_mode: CrossoverMode::Bypass,
                    crossover_order: CrossoverOrder::Lr4,
                    crossover_freq_hz: 80.0,
                    delay_ms: 0.0,
                    gain_db: 0.0,
                    mute: false,
                    solo: false,
                    phase_invert: false,
                    auto_sync: false,
                    auto_align: false,
                    calibrated_os_latency_ms: 0.0,
                    exclusive_mode: false,
                },
                OutputBusProfile {
                    bus_index: 1,
                    label: "Main R".to_string(),
                    device_id: String::new(),
                    device_channel: 1,
                    routes: vec![RouteConfig::new(InputChannel::Right)],
                    eq_bands: OutputBusProfile::default_eq_bands(),
                    crossover_mode: CrossoverMode::Bypass,
                    crossover_order: CrossoverOrder::Lr4,
                    crossover_freq_hz: 80.0,
                    delay_ms: 0.0,
                    gain_db: 0.0,
                    mute: false,
                    solo: false,
                    phase_invert: false,
                    auto_sync: false,
                    auto_align: false,
                    calibrated_os_latency_ms: 0.0,
                    exclusive_mode: false,
                },
                OutputBusProfile {
                    bus_index: 2,
                    label: "Subwoofer".to_string(),
                    device_id: String::new(),
                    device_channel: 0,
                    routes: vec![RouteConfig::new(InputChannel::SubSum)],
                    eq_bands: OutputBusProfile::default_eq_bands(),
                    crossover_mode: CrossoverMode::LowPass,
                    crossover_order: CrossoverOrder::Lr4,
                    crossover_freq_hz: 80.0,
                    delay_ms: 0.0,
                    gain_db: 0.0,
                    mute: false,
                    solo: false,
                    phase_invert: false,
                    auto_sync: false,
                    auto_align: false,
                    calibrated_os_latency_ms: 0.0,
                    exclusive_mode: false,
                },
            ],
        }
    }

    /// Compile this profile into a real-time [`DspGraphConfig`] snapshot,
    /// honoring any active `solo` flags across buses.
    #[must_use]
    pub fn to_dsp_config(&self, generation: u64) -> DspGraphConfig {
        let any_solo = self.buses.iter().any(|b| b.solo);
        let mut active_flags: Vec<bool> =
            self.buses.iter().map(|b| !b.device_id.is_empty()).collect();
        // Propagate activity backwards through Bus(src) routes so submix/group buses
        // feeding an active bus remain active even with an empty device_id.
        for _ in 0..self.buses.len() {
            let mut changed = false;
            for dst in 0..self.buses.len() {
                if !active_flags[dst] {
                    continue;
                }
                for route in &self.buses[dst].routes {
                    if let InputChannel::Bus(src) = route.source {
                        if src < active_flags.len()
                            && !active_flags[src]
                            && route.effective_gain() != 0.0
                        {
                            active_flags[src] = true;
                            changed = true;
                        }
                    }
                }
            }
            if !changed {
                break;
            }
        }

        let buses = self
            .buses
            .iter()
            .enumerate()
            .map(|(i, b)| OutputBusConfig {
                routes: b.routes.clone(),
                eq_bands: b.eq_bands.clone(),
                crossover_mode: b.crossover_mode,
                crossover_order: b.crossover_order,
                crossover_freq_hz: b.crossover_freq_hz,
                delay_ms: b.delay_ms.clamp(-2000.0, 2000.0),
                gain_db: b.gain_db.clamp(-120.0, 24.0),
                mute: b.mute || (any_solo && !b.solo),
                phase_invert: b.phase_invert,
                device_id: b.device_id.clone(),
                device_channel: b.device_channel,
                active: active_flags[i],
                auto_sync: b.auto_sync,
                auto_align: b.auto_align,
                calibrated_os_latency_ms: b.calibrated_os_latency_ms,
                exclusive_mode: b.exclusive_mode,
            })
            .collect();

        DspGraphConfig {
            generation,
            master_gain_db: self.master_gain_db.clamp(-60.0, 24.0),
            limiter_enabled: self.limiter_enabled,
            mix_coefficients: self.mix_coefficients,
            buses,
        }
    }

    /// Record a per-device measured acoustic latency (in ms) keyed by stable device ID.
    pub fn record_calibrated_latency(&mut self, device_id: impl Into<String>, latency_ms: f32) {
        let id = device_id.into();
        if !id.is_empty() && latency_ms.is_finite() && latency_ms >= 0.0 {
            self.calibrated_latencies.insert(id, latency_ms);
        }
    }

    /// Look up a persisted measured acoustic latency (in ms) for `device_id`.
    #[must_use]
    pub fn calibrated_latency_for(&self, device_id: &str) -> Option<f32> {
        self.calibrated_latencies.get(device_id).copied()
    }

    /// Serialize to pretty TOML.
    pub fn to_toml_string(&self) -> Result<String> {
        toml::to_string_pretty(self).context("failed to serialize profile as TOML")
    }

    /// Deserialize from TOML.
    pub fn from_toml_str(src: &str) -> Result<Self> {
        toml::from_str(src).context("failed to parse TOML profile")
    }

    /// Serialize to pretty JSON.
    pub fn to_json_string(&self) -> Result<String> {
        serde_json::to_string_pretty(self).context("failed to serialize profile as JSON")
    }

    /// Deserialize from JSON.
    pub fn from_json_str(src: &str) -> Result<Self> {
        serde_json::from_str(src).context("failed to parse JSON profile")
    }
}

/// Manages saving, loading, listing, and deleting profiles on disk.
#[derive(Debug, Clone)]
pub struct ProfileManager {
    profiles_dir: PathBuf,
}

impl ProfileManager {
    /// Create a profile manager rooted at `profiles_dir`, creating the folder if absent.
    pub fn new(profiles_dir: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&profiles_dir).with_context(|| {
            format!(
                "failed to create profiles directory {}",
                profiles_dir.display()
            )
        })?;
        Ok(Self { profiles_dir })
    }

    /// Directory where preset files are stored.
    #[must_use]
    pub fn profiles_dir(&self) -> &Path {
        &self.profiles_dir
    }

    fn sanitize_name(name: &str) -> Result<&str> {
        let trimmed = name.trim();
        if trimmed.is_empty()
            || trimmed.contains('/')
            || trimmed.contains('\\')
            || trimmed.contains("..")
        {
            bail!("invalid profile name: '{name}'");
        }
        Ok(trimmed)
    }

    fn profile_path(&self, name: &str) -> Result<PathBuf> {
        let clean = Self::sanitize_name(name)?;
        Ok(self.profiles_dir.join(format!("{clean}.toml")))
    }

    /// Save a profile as `{name}.toml`.
    pub fn save(&self, profile: &EngineProfile) -> Result<()> {
        let path = self.profile_path(&profile.name)?;
        let body = profile.to_toml_string()?;
        std::fs::write(&path, body)
            .with_context(|| format!("failed to write profile {}", path.display()))?;
        Ok(())
    }

    /// Load a profile by name (`.toml`, falling back to `.json` if present).
    pub fn load(&self, name: &str) -> Result<EngineProfile> {
        let toml_path = self.profile_path(name)?;
        if toml_path.exists() {
            let content = std::fs::read_to_string(&toml_path)
                .with_context(|| format!("failed to read profile {}", toml_path.display()))?;
            return EngineProfile::from_toml_str(&content);
        }
        let clean = Self::sanitize_name(name)?;
        let json_path = self.profiles_dir.join(format!("{clean}.json"));
        let content = std::fs::read_to_string(&json_path)
            .with_context(|| format!("profile '{name}' not found"))?;
        EngineProfile::from_json_str(&content)
    }

    /// List all saved profile names sorted alphabetically.
    pub fn list(&self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(&self.profiles_dir)? {
            let entry = entry?;
            let path = entry.path();
            if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                if ext == "toml" || ext == "json" {
                    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                        names.push(stem.to_string());
                    }
                }
            }
        }
        names.sort();
        names.dedup();
        Ok(names)
    }

    /// Delete a saved profile by name.
    pub fn delete(&self, name: &str) -> Result<()> {
        let path = self.profile_path(name)?;
        std::fs::remove_file(&path)
            .with_context(|| format!("failed to delete profile {}", path.display()))?;
        Ok(())
    }

    /// Return the default out-of-the-box engine profile.
    #[must_use]
    pub fn default_profile() -> EngineProfile {
        EngineProfile::default_profile()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_profiles_dir(suffix: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "soundmaster_profiles_test_{}_{}",
            std::process::id(),
            suffix
        ))
    }

    #[test]
    fn profile_round_trip_list_and_delete() {
        let dir = temp_profiles_dir("roundtrip");
        let _ = std::fs::remove_dir_all(&dir);
        let mgr = ProfileManager::new(dir.clone()).expect("manager init");

        let mut p1 = ProfileManager::default_profile();
        p1.name = "desk_2_1".to_string();
        p1.buses[0].delay_ms = 145.5;
        p1.buses[2].crossover_freq_hz = 95.0;

        let mut p2 = ProfileManager::default_profile();
        p2.name = "headphones".to_string();

        let mut p3 = ProfileManager::default_profile();
        p3.name = "bluetooth_party".to_string();

        mgr.save(&p1).expect("save p1");
        mgr.save(&p2).expect("save p2");
        mgr.save(&p3).expect("save p3");

        let loaded = mgr.load("desk_2_1").expect("load p1");
        assert_eq!(loaded, p1);

        let list = mgr.list().expect("list");
        assert_eq!(list, vec!["bluetooth_party", "desk_2_1", "headphones"]);

        mgr.delete("headphones").expect("delete");
        let list_after = mgr.list().expect("list after delete");
        assert_eq!(list_after, vec!["bluetooth_party", "desk_2_1"]);

        // Invalid TOML returns Err without panic
        assert!(EngineProfile::from_toml_str("not = [valid toml").is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn solo_mutes_other_buses_in_dsp_snapshot() {
        let mut p = EngineProfile::default_profile();
        p.buses[2].solo = true;
        let cfg = p.to_dsp_config(42);
        assert!(cfg.buses[0].mute);
        assert!(cfg.buses[1].mute);
        assert!(!cfg.buses[2].mute);
    }

    #[test]
    fn old_toml_profile_without_device_channel_loads_with_zero() {
        let mut p = EngineProfile::default_profile();
        p.buses[0].device_id = "dac-1".to_string();
        p.buses[1].device_id = "dac-1".to_string();
        let toml_with_ch = p.to_toml_string().expect("serialize");
        let old_toml: String = toml_with_ch
            .lines()
            .filter(|line| !line.trim_start().starts_with("device_channel"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!old_toml.contains("device_channel"));

        let parsed = EngineProfile::from_toml_str(&old_toml).expect("parse legacy TOML");
        assert_eq!(parsed.buses.len(), 3);
        assert!(parsed.buses.iter().all(|b| b.device_channel == 0));
        assert_eq!(parsed.buses[0].device_id, "dac-1");
    }

    #[test]
    fn default_profile_channels_and_to_dsp_config_active_flags() {
        let mut p = EngineProfile::default_profile();
        assert_eq!(p.buses[0].device_channel, 0);
        assert_eq!(p.buses[1].device_channel, 1);
        assert_eq!(p.buses[2].device_channel, 0);

        p.buses[0].device_id = "dev-a".to_string();
        p.buses[0].device_channel = 4;
        // Bus 1 & 2 remain unassigned (`device_id` empty)
        let cfg = p.to_dsp_config(7);
        assert_eq!(cfg.buses[0].device_id, "dev-a");
        assert_eq!(cfg.buses[0].device_channel, 4);
        assert!(cfg.buses[0].active);

        assert_eq!(cfg.buses[1].device_id, "");
        assert_eq!(cfg.buses[1].device_channel, 1);
        assert!(!cfg.buses[1].active);

        assert_eq!(cfg.buses[2].device_id, "");
        assert!(!cfg.buses[2].active);
    }

    #[test]
    fn old_toml_profile_without_auto_sync_loads_with_false() {
        let mut p = EngineProfile::default_profile();
        p.buses[0].device_id = "dac-1".to_string();
        let toml_full = p.to_toml_string().expect("serialize");
        let old_toml: String = toml_full
            .lines()
            .filter(|line| {
                let t = line.trim_start();
                !t.starts_with("auto_sync")
                    && !t.starts_with("calibrated_os_latency_ms")
                    && !t.starts_with("master_gain_db")
                    && !t.starts_with("limiter_enabled")
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!old_toml.contains("auto_sync"));

        let parsed = EngineProfile::from_toml_str(&old_toml).expect("parse legacy TOML");
        assert_eq!(parsed.master_gain_db, 0.0);
        assert!(parsed.limiter_enabled);
        assert!(parsed.buses.iter().all(|b| !b.auto_sync));
        assert!(parsed
            .buses
            .iter()
            .all(|b| b.calibrated_os_latency_ms == 0.0));
    }

    #[test]
    fn old_toml_profile_without_mix_coefficients_loads_with_defaults() {
        let p = EngineProfile::default_profile();
        let toml_full = p.to_toml_string().expect("serialize");
        let mut skip_section = false;
        let old_toml: String = toml_full
            .lines()
            .filter(|line| {
                let t = line.trim();
                if t == "[mix_coefficients]" {
                    skip_section = true;
                    return false;
                }
                if skip_section && t.starts_with('[') {
                    skip_section = false;
                }
                !skip_section
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!old_toml.contains("mix_coefficients"));

        let parsed = EngineProfile::from_toml_str(&old_toml).expect("parse legacy TOML");
        assert_eq!(parsed.mix_coefficients, MixCoefficients::default());
    }

    #[test]
    fn bus_to_bus_source_bus_stays_active_without_device_id() {
        let mut p = EngineProfile::default_profile();
        // Bus 0 is an unassigned submix group; Bus 1 routes from Bus 0 to a real device.
        p.buses[0].device_id.clear();
        p.buses[1].device_id = "dac-1".to_string();
        p.buses[1].routes = vec![RouteConfig::new(InputChannel::Bus(0))];

        let cfg = p.to_dsp_config(1);
        assert!(cfg.buses[0].active);
        assert!(cfg.buses[1].active);
        assert!(!cfg.buses[2].active);
    }

    #[test]
    fn old_toml_profile_without_exclusive_mode_loads_with_false() {
        let mut p = EngineProfile::default_profile();
        p.buses[0].device_id = "dac-1".to_string();
        p.buses[0].exclusive_mode = true;
        let toml_full = p.to_toml_string().expect("serialize");
        let old_toml: String = toml_full
            .lines()
            .filter(|line| !line.trim_start().starts_with("exclusive_mode"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!old_toml.contains("exclusive_mode"));

        let parsed = EngineProfile::from_toml_str(&old_toml).expect("parse legacy TOML");
        assert!(parsed.buses.iter().all(|b| !b.exclusive_mode));
        let cfg = parsed.to_dsp_config(2);
        assert!(cfg.buses.iter().all(|b| !b.exclusive_mode));
    }

    #[test]
    fn old_toml_profile_without_auto_align_loads_with_false() {
        let mut p = EngineProfile::default_profile();
        p.buses[0].device_id = "dac-1".to_string();
        p.buses[0].auto_align = true;
        let toml_full = p.to_toml_string().expect("serialize");
        let old_toml: String = toml_full
            .lines()
            .filter(|line| !line.trim_start().starts_with("auto_align"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!old_toml.contains("auto_align"));

        let parsed = EngineProfile::from_toml_str(&old_toml).expect("parse legacy TOML");
        assert!(parsed.buses.iter().all(|b| !b.auto_align));
        let cfg = parsed.to_dsp_config(2);
        assert!(cfg.buses.iter().all(|b| !b.auto_align));
    }

    #[test]
    fn latency_preset_maps_block_sizes_and_round_trips_in_toml() {
        assert_eq!(LatencyPreset::Safe.block_size(), 512);
        assert_eq!(LatencyPreset::LowLatency.block_size(), 256);
        assert_eq!(LatencyPreset::ProAudio.block_size(), 128);

        let mut p = EngineProfile::default_profile();
        p.latency_preset = Some(LatencyPreset::ProAudio);
        p.block_size = LatencyPreset::ProAudio.block_size();
        let toml = p.to_toml_string().expect("serialize");
        let parsed = EngineProfile::from_toml_str(&toml).expect("deserialize");
        assert_eq!(parsed.latency_preset, Some(LatencyPreset::ProAudio));
        assert_eq!(parsed.block_size, 128);
    }

    #[test]
    fn calibrated_latencies_persist_by_stable_pipewire_id() {
        let mut p = EngineProfile::default_profile();
        p.record_calibrated_latency("pw:alsa_output.usb-DAC-00.analog-stereo", 18.4);
        p.record_calibrated_latency("pw:bluez_output.AA_BB_CC.1", 164.2);

        let toml = p.to_toml_string().expect("serialize");
        let parsed = EngineProfile::from_toml_str(&toml).expect("deserialize");
        assert_eq!(
            parsed.calibrated_latency_for("pw:alsa_output.usb-DAC-00.analog-stereo"),
            Some(18.4)
        );
        assert_eq!(
            parsed.calibrated_latency_for("pw:bluez_output.AA_BB_CC.1"),
            Some(164.2)
        );
    }
}
