//! Preset / profile serialization & persistence (TOML and JSON) for routing,
//! multi-band parametric EQ, crossovers, and per-output latency offsets.

use anyhow::{bail, Context, Result};
use core_dsp::biquad::{EqBandParams, FilterType};
use core_dsp::crossover::{CrossoverMode, CrossoverOrder};
use core_dsp::graph::{DspGraphConfig, OutputBusConfig};
use core_dsp::matrix::{InputChannel, RouteConfig};
use serde::{Deserialize, Serialize};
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
    /// Enable per-channel drift-lock resampling & cross-output alignment (opt-in to save CPU).
    #[serde(default)]
    pub auto_sync: bool,
    /// Baseline OS/wireless latency measured by Acoustic Calibration Mode (ms).
    #[serde(default)]
    pub calibrated_os_latency_ms: f32,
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

/// Top-level serializable `SoundMaster` engine profile.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EngineProfile {
    pub name: String,
    pub sample_rate: u32,
    pub block_size: u32,
    pub virtual_input_pattern: String,
    #[serde(default)]
    pub master_gain_db: f32,
    #[serde(default = "default_limiter_enabled")]
    pub limiter_enabled: bool,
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
            virtual_input_pattern: "SoundMaster Virtual".to_string(),
            master_gain_db: 0.0,
            limiter_enabled: true,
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
                    calibrated_os_latency_ms: 0.0,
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
                    calibrated_os_latency_ms: 0.0,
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
                    calibrated_os_latency_ms: 0.0,
                },
            ],
        }
    }

    /// Compile this profile into a real-time [`DspGraphConfig`] snapshot,
    /// honoring any active `solo` flags across buses.
    #[must_use]
    pub fn to_dsp_config(&self, generation: u64) -> DspGraphConfig {
        let any_solo = self.buses.iter().any(|b| b.solo);
        let buses = self
            .buses
            .iter()
            .map(|b| OutputBusConfig {
                routes: b.routes.clone(),
                eq_bands: b.eq_bands.clone(),
                crossover_mode: b.crossover_mode,
                crossover_order: b.crossover_order,
                crossover_freq_hz: b.crossover_freq_hz,
                delay_ms: b.delay_ms.clamp(0.0, 2000.0),
                gain_db: b.gain_db.clamp(-120.0, 24.0),
                mute: b.mute || (any_solo && !b.solo),
                phase_invert: b.phase_invert,
                device_id: b.device_id.clone(),
                device_channel: b.device_channel,
                active: !b.device_id.is_empty(),
                auto_sync: b.auto_sync,
                calibrated_os_latency_ms: b.calibrated_os_latency_ms,
            })
            .collect();

        DspGraphConfig {
            generation,
            master_gain_db: self.master_gain_db.clamp(-60.0, 24.0),
            limiter_enabled: self.limiter_enabled,
            buses,
        }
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
}
