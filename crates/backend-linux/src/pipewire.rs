//! Native Linux PipeWire backend:
//! - Registry discovery of `Audio/Sink` and `Audio/Source` nodes with stable node identifiers
//! - Live hot-plug (add, remove, default-route, format-change) forwarded to [`DeviceChangeListener`]
//! - User-space virtual sink (`soundmaster_virtual`) + monitor capture + default-route restoration
//! - Real-time `pw_stream` capture and render callbacks transferring samples solely via preallocated
//!   SPSC rings (`rtrb`), with zero allocations, locks, logging, or IPC in the process callback.

use crate::rt_sched::{apply_realtime_scheduling, quantum_budget_us, CallbackMetrics};
use anyhow::{anyhow, bail, Context, Result};
use engine_core::rt::{enable_denormal_ftz_daz, pop_frames, push_frames, Wakeup};
use engine_core::traits::{
    AudioBackend, AudioInputStream, AudioOutputStream, DeviceChangeListener, DeviceEnumerator,
    DeviceEvent, DeviceInfo, DeviceType, OutputTimingSnapshot, StreamConfig, StreamFactory,
};
use libspa::param::audio::{AudioFormat, AudioInfoRaw};
use libspa::param::ParamType;
use libspa::pod::serialize::PodSerializer;
use libspa::pod::{Pod, Value};
use libspa::utils::Direction;
use pipewire::context::ContextRc;
use pipewire::keys;
use pipewire::main_loop::MainLoopRc;
use pipewire::metadata::{Metadata, MetadataListener};
use pipewire::node::{Node, NodeListener};
use pipewire::properties::properties;
use pipewire::registry::GlobalObject;
use pipewire::spa;
use pipewire::stream::{StreamBox as Stream, StreamFlags, StreamState};
use pipewire::types::ObjectType;
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Cursor;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, Once, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// PipeWire `node.name` for SoundMaster's user-space virtual sink.
pub const VIRTUAL_SINK_NODE_NAME: &str = "soundmaster_virtual";

/// Human-readable description for SoundMaster's user-space virtual sink.
pub const VIRTUAL_SINK_DESCRIPTION: &str = "SoundMaster Virtual Output";

/// Stable [`DeviceInfo::id`] prefix for `PipeWire` nodes.
pub const PW_ID_PREFIX: &str = "pw:";

/// Stable [`DeviceInfo::id`] prefix for `PipeWire` sink monitor (loopback) calibration sources.
pub const PW_MONITOR_PREFIX: &str = "pw:monitor:";

static PW_INIT: Once = Once::new();

fn ensure_pw_init() {
    PW_INIT.call_once(|| {
        pipewire::init();
    });
}

/// Construct a stable PipeWire device identifier from node properties.
///
/// Prefers `node.name` (stable across restarts and hot-plugs), falls back to
/// `object.serial`, and only uses the transient registry `global_id` if neither
/// metadata property is present.
#[must_use]
pub fn stable_node_id(node_name: Option<&str>, serial: Option<&str>, global_id: u32) -> String {
    if let Some(name) = node_name.map(str::trim).filter(|s| !s.is_empty()) {
        return format!("{PW_ID_PREFIX}{name}");
    }
    if let Some(ser) = serial.map(str::trim).filter(|s| !s.is_empty()) {
        return format!("{PW_ID_PREFIX}serial:{ser}");
    }
    format!("{PW_ID_PREFIX}id:{global_id}")
}

/// Extract the underlying `PipeWire` `node.name` from a `pw:<node_name>` or
/// `pw:monitor:<node_name>` device ID.
#[must_use]
pub fn node_name_from_id(device_id: &str) -> Option<&str> {
    if let Some(mon) = device_id.strip_prefix(PW_MONITOR_PREFIX) {
        return (!mon.is_empty()).then_some(mon);
    }
    let stripped = device_id.strip_prefix(PW_ID_PREFIX)?;
    if stripped.starts_with("serial:") || stripped.starts_with("id:") || stripped.is_empty() {
        return None;
    }
    Some(stripped)
}

/// Returns `true` when `device_id` explicitly targets a `PipeWire` sink monitor loopback source.
#[must_use]
pub fn is_monitor_source_id(device_id: &str) -> bool {
    device_id.starts_with(PW_MONITOR_PREFIX)
        || node_name_from_id(device_id) == Some(VIRTUAL_SINK_NODE_NAME)
}

/// Parse a PipeWire `"default"` metadata JSON value (e.g. `{"name":"alsa_output..."}`)
/// to extract the target `node.name`.
#[must_use]
pub fn parse_metadata_sink_name(raw_value: &str) -> Option<String> {
    let trimmed = raw_value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(trimmed) {
        if let Some(name) = json.get("name").and_then(serde_json::Value::as_str) {
            let clean = name.trim();
            if !clean.is_empty() {
                return Some(clean.to_string());
            }
        }
    }
    None
}

/// Format a PipeWire `"default"` metadata JSON value for a given `node.name`.
#[must_use]
pub fn format_metadata_sink_json(node_name: &str) -> String {
    serde_json::json!({ "name": node_name }).to_string()
}

/// Classify a PipeWire audio node into a [`DeviceType`].
#[must_use]
pub fn classify_pw_node(
    node_name: &str,
    description: &str,
    device_bus: Option<&str>,
    device_api: Option<&str>,
) -> DeviceType {
    let lower_name = node_name.to_ascii_lowercase();
    let lower_desc = description.to_ascii_lowercase();
    let lower_bus = device_bus.unwrap_or_default().to_ascii_lowercase();
    let lower_api = device_api.unwrap_or_default().to_ascii_lowercase();

    if lower_name == VIRTUAL_SINK_NODE_NAME
        || lower_name.starts_with("soundmaster")
        || lower_desc.contains("soundmaster virtual")
        || lower_name.contains("null-audio-sink")
    {
        return DeviceType::Virtual;
    }
    if lower_api.contains("bluez")
        || lower_bus.contains("bluetooth")
        || lower_name.contains("bluez")
        || lower_desc.contains("bluetooth")
        || lower_desc.contains("a2dp")
    {
        return DeviceType::Bluetooth;
    }
    if lower_name.contains("hdmi")
        || lower_desc.contains("hdmi")
        || lower_name.contains("displayport")
        || lower_desc.contains("displayport")
    {
        return DeviceType::Hdmi;
    }
    if lower_bus == "usb"
        || lower_name.contains("usb")
        || lower_desc.contains("usb")
        || lower_desc.contains("dac")
    {
        return DeviceType::UsbDac;
    }
    if lower_name.contains("headphone")
        || lower_desc.contains("headphone")
        || lower_name.contains("headset")
        || lower_desc.contains("headset")
    {
        return DeviceType::Headphones;
    }
    if lower_name.contains("speaker")
        || lower_desc.contains("speaker")
        || lower_name.contains("analog")
    {
        return DeviceType::Speakers;
    }
    DeviceType::Unknown
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NodeKind {
    Sink,
    Source,
}

#[derive(Debug, Clone)]
struct TrackedNode {
    global_id: u32,
    node_name: String,
    kind: NodeKind,
    info: DeviceInfo,
}

#[derive(Debug, Default, Clone)]
struct RegistrySnapshot {
    sinks: Vec<DeviceInfo>,
    sources: Vec<DeviceInfo>,
    default_sink_name: Option<String>,
    default_configured_sink_name: Option<String>,
    default_source_name: Option<String>,
    last_physical_default_sink_name: Option<String>,
    last_physical_default_sink_description: Option<String>,
}

impl RegistrySnapshot {
    fn effective_default_sink_name(&self) -> Option<&str> {
        self.default_sink_name
            .as_deref()
            .or(self.default_configured_sink_name.as_deref())
    }
}

enum ControlCommand {
    CreateVirtualSink {
        sample_rate: u32,
        channels: u16,
        reply: mpsc::SyncSender<Result<DeviceInfo>>,
    },
    DestroyVirtualSink {
        reply: mpsc::SyncSender<()>,
    },
    SetDefaultSink {
        node_name: String,
        reply: mpsc::SyncSender<Result<()>>,
    },
    Shutdown,
}

struct BoundNodeProxy {
    _node: Node,
    _listener: NodeListener,
}

struct BoundMetadataProxy {
    metadata: Metadata,
    _listener: MetadataListener,
}

struct RegistryState {
    nodes: HashMap<u32, TrackedNode>,
    bound_nodes: HashMap<u32, BoundNodeProxy>,
    default_metadata: Option<(u32, BoundMetadataProxy)>,
    default_sink_name: Option<String>,
    default_configured_sink_name: Option<String>,
    default_source_name: Option<String>,
    last_physical_default_sink_name: Option<String>,
    virtual_sink_node: Option<Node>,
    snapshot: Arc<RwLock<RegistrySnapshot>>,
    event_tx: mpsc::Sender<DeviceEvent>,
}

impl RegistryState {
    fn new(snapshot: Arc<RwLock<RegistrySnapshot>>, event_tx: mpsc::Sender<DeviceEvent>) -> Self {
        Self {
            nodes: HashMap::new(),
            bound_nodes: HashMap::new(),
            default_metadata: None,
            default_sink_name: None,
            default_configured_sink_name: None,
            default_source_name: None,
            last_physical_default_sink_name: None,
            virtual_sink_node: None,
            snapshot,
            event_tx,
        }
    }

    fn effective_default_sink_name(&self) -> Option<&str> {
        self.default_sink_name
            .as_deref()
            .or(self.default_configured_sink_name.as_deref())
    }

    /// Apply a PipeWire `"default"` metadata property update, tracking the most
    /// recent non-virtual physical default sink and emitting `DefaultChanged` events.
    fn apply_default_metadata(&mut self, key: &str, raw_value: Option<&str>) {
        if key != "default.audio.sink"
            && key != "default.configured.audio.sink"
            && key != "default.audio.source"
        {
            return;
        }
        let parsed = raw_value.and_then(parse_metadata_sink_name);
        let prev_default_sink = self.effective_default_sink_name().map(str::to_owned);
        let prev_default_source = self.default_source_name.clone();
        match key {
            "default.audio.sink" => self.default_sink_name = parsed,
            "default.configured.audio.sink" => self.default_configured_sink_name = parsed,
            "default.audio.source" => self.default_source_name = parsed,
            _ => {}
        }
        let next_default_sink = self.effective_default_sink_name().map(str::to_owned);
        if let Some(ref sink_name) = next_default_sink {
            if sink_name != VIRTUAL_SINK_NODE_NAME {
                self.last_physical_default_sink_name = Some(sink_name.clone());
            }
        }
        let next_default_source = self.default_source_name.clone();
        self.sync_snapshot();
        if next_default_sink != prev_default_sink {
            if let Some(ref target_name) = next_default_sink {
                if let Some(dev) = self
                    .nodes
                    .values()
                    .find(|n| n.kind == NodeKind::Sink && n.node_name == *target_name)
                    .map(|n| n.info.clone())
                {
                    self.emit(DeviceEvent::DefaultChanged(dev));
                }
            }
        }
        if next_default_source != prev_default_source {
            if let Some(ref target_name) = next_default_source {
                if let Some(dev) = self
                    .nodes
                    .values()
                    .find(|n| n.kind == NodeKind::Source && n.node_name == *target_name)
                    .map(|n| n.info.clone())
                {
                    self.emit(DeviceEvent::DefaultChanged(dev));
                }
            }
        }
    }

    fn sync_snapshot(&mut self) {
        let def_sink = self.effective_default_sink_name().map(str::to_owned);
        let def_source = self.default_source_name.clone();

        let mut sinks = Vec::new();
        let mut sources = Vec::new();
        let mut monitor_sources = Vec::new();
        for tracked in self.nodes.values_mut() {
            match tracked.kind {
                NodeKind::Sink => {
                    tracked.info.is_default =
                        def_sink.as_deref() == Some(tracked.node_name.as_str());
                    sinks.push(tracked.info.clone());
                    if tracked.info.device_type != DeviceType::Virtual
                        && !tracked.node_name.is_empty()
                    {
                        monitor_sources.push(DeviceInfo {
                            id: format!("{PW_MONITOR_PREFIX}{}", tracked.node_name),
                            name: format!("{} (Monitor Loopback)", tracked.info.name),
                            sample_rate: tracked.info.sample_rate,
                            channels: tracked.info.channels,
                            is_default: false,
                            device_type: DeviceType::Virtual,
                        });
                    }
                }
                NodeKind::Source => {
                    tracked.info.is_default =
                        def_source.as_deref() == Some(tracked.node_name.as_str());
                    sources.push(tracked.info.clone());
                }
            }
        }
        sinks.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
        sources.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
        monitor_sources.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
        sources.extend(monitor_sources);

        let last_phys_desc = self
            .last_physical_default_sink_name
            .as_deref()
            .map(|phys_name| {
                sinks
                    .iter()
                    .find(|s| node_name_from_id(&s.id) == Some(phys_name))
                    .map_or_else(|| phys_name.to_string(), |s| s.name.clone())
            });

        if let Ok(mut guard) = self.snapshot.write() {
            guard.sinks = sinks;
            guard.sources = sources;
            guard.default_sink_name.clone_from(&self.default_sink_name);
            guard
                .default_configured_sink_name
                .clone_from(&self.default_configured_sink_name);
            guard
                .default_source_name
                .clone_from(&self.default_source_name);
            guard
                .last_physical_default_sink_name
                .clone_from(&self.last_physical_default_sink_name);
            guard.last_physical_default_sink_description = last_phys_desc;
        }
    }

    fn emit(&self, ev: DeviceEvent) {
        let _ = self.event_tx.send(ev);
    }

    /// Insert a discovered sink or source node, update the thread-safe snapshot,
    /// and emit a hot-plug [`DeviceEvent::Added`] notification.
    fn register_node(&mut self, tracked: TrackedNode) {
        let global_id = tracked.global_id;
        self.nodes.insert(global_id, tracked);
        self.sync_snapshot();
        if let Some(dev) = self.nodes.get(&global_id).map(|n| n.info.clone()) {
            self.emit(DeviceEvent::Added(dev));
        }
    }

    /// Remove a disconnected sink or source node, update the thread-safe snapshot,
    /// and emit a hot-plug [`DeviceEvent::Removed`] notification.
    fn unregister_node(&mut self, global_id: u32) {
        if let Some(removed) = self.nodes.remove(&global_id) {
            self.sync_snapshot();
            self.emit(DeviceEvent::Removed(removed.info.id));
        }
    }
}

/// Shared PipeWire control runtime owning the registry MainLoop thread and hot-plug dispatcher.
struct PipeWireRuntime {
    snapshot: Arc<RwLock<RegistrySnapshot>>,
    listeners: Arc<Mutex<Vec<Arc<dyn DeviceChangeListener>>>>,
    event_tx: mpsc::Sender<DeviceEvent>,
    cmd_tx: pipewire::channel::Sender<ControlCommand>,
    loop_thread: Mutex<Option<JoinHandle<()>>>,
    dispatch_thread: Mutex<Option<JoinHandle<()>>>,
}

impl PipeWireRuntime {
    fn connect() -> Result<Arc<Self>> {
        ensure_pw_init();
        let snapshot = Arc::new(RwLock::new(RegistrySnapshot::default()));
        let listeners: Arc<Mutex<Vec<Arc<dyn DeviceChangeListener>>>> =
            Arc::new(Mutex::new(Vec::new()));
        let (event_tx, event_rx) = mpsc::channel::<DeviceEvent>();
        let (cmd_tx, cmd_rx) = pipewire::channel::channel::<ControlCommand>();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<()>>(1);

        let listeners_for_dispatch = Arc::clone(&listeners);
        let dispatch_thread = thread::Builder::new()
            .name("pw-hotplug-dispatch".to_string())
            .spawn(move || {
                while let Ok(event) = event_rx.recv() {
                    let targets = listeners_for_dispatch
                        .lock()
                        .map(|g| g.clone())
                        .unwrap_or_default();
                    for listener in targets {
                        match &event {
                            DeviceEvent::Added(dev) => listener.on_device_added(dev),
                            DeviceEvent::Removed(id) => listener.on_device_removed(id),
                            DeviceEvent::DefaultChanged(dev) => listener.on_default_changed(dev),
                            DeviceEvent::FormatChanged {
                                device_id,
                                sample_rate,
                                channels,
                            } => listener.on_format_changed(device_id, *sample_rate, *channels),
                            DeviceEvent::StreamFailed { device_id, reason } => {
                                listener.on_stream_failed(device_id, reason);
                            }
                        }
                    }
                }
            })
            .context("spawning PipeWire hot-plug dispatcher thread")?;

        let snapshot_for_loop = Arc::clone(&snapshot);
        let event_tx_for_loop = event_tx.clone();
        let loop_thread = thread::Builder::new()
            .name("pw-control-loop".to_string())
            .spawn(move || {
                run_control_loop(snapshot_for_loop, event_tx_for_loop, cmd_rx, ready_tx);
            })
            .context("spawning PipeWire control main loop thread")?;

        match ready_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(())) => Ok(Arc::new(Self {
                snapshot,
                listeners,
                event_tx,
                cmd_tx,
                loop_thread: Mutex::new(Some(loop_thread)),
                dispatch_thread: Mutex::new(Some(dispatch_thread)),
            })),
            Ok(Err(err)) => {
                let _ = loop_thread.join();
                let _ = dispatch_thread.join();
                Err(err)
            }
            Err(_) => {
                let _ = cmd_tx.send(ControlCommand::Shutdown);
                let _ = loop_thread.join();
                let _ = dispatch_thread.join();
                bail!("timed out connecting to PipeWire daemon")
            }
        }
    }

    fn register_listener(&self, listener: Arc<dyn DeviceChangeListener>) {
        if let Ok(mut guard) = self.listeners.lock() {
            guard.push(listener);
        }
    }

    fn event_sender(&self) -> mpsc::Sender<DeviceEvent> {
        self.event_tx.clone()
    }

    fn enumerate_outputs(&self) -> Vec<DeviceInfo> {
        self.snapshot
            .read()
            .map(|s| s.sinks.clone())
            .unwrap_or_default()
    }

    fn enumerate_inputs(&self) -> Vec<DeviceInfo> {
        self.snapshot
            .read()
            .map(|s| s.sources.clone())
            .unwrap_or_default()
    }

    fn default_output(&self) -> Option<DeviceInfo> {
        self.snapshot
            .read()
            .ok()
            .and_then(|s| s.sinks.iter().find(|d| d.is_default).cloned())
    }

    fn current_default_sink_name(&self) -> Option<String> {
        let snap = self.snapshot.read().ok()?;
        snap.effective_default_sink_name().map(str::to_owned)
    }

    fn current_physical_default_sink(&self) -> Option<(String, String)> {
        let snap = self.snapshot.read().ok()?;
        let def_name = snap.effective_default_sink_name()?;
        if def_name == VIRTUAL_SINK_NODE_NAME {
            return None;
        }
        let desc = snap
            .sinks
            .iter()
            .find(|s| node_name_from_id(&s.id) == Some(def_name))
            .map_or_else(|| def_name.to_string(), |s| s.name.clone());
        Some((def_name.to_string(), desc))
    }

    fn last_physical_default_sink(&self) -> Option<(String, String)> {
        let snap = self.snapshot.read().ok()?;
        if let Some(ref name) = snap.last_physical_default_sink_name {
            let desc = snap
                .last_physical_default_sink_description
                .clone()
                .unwrap_or_else(|| name.clone());
            return Some((name.clone(), desc));
        }
        let def_name = snap.effective_default_sink_name()?;
        if def_name == VIRTUAL_SINK_NODE_NAME {
            return None;
        }
        let desc = snap
            .sinks
            .iter()
            .find(|s| node_name_from_id(&s.id) == Some(def_name))
            .map_or_else(|| def_name.to_string(), |s| s.name.clone());
        Some((def_name.to_string(), desc))
    }

    fn ensure_virtual_sink(&self, sample_rate: u32, channels: u16) -> Result<DeviceInfo> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.cmd_tx
            .send(ControlCommand::CreateVirtualSink {
                sample_rate,
                channels,
                reply: reply_tx,
            })
            .map_err(|_| anyhow!("PipeWire control loop is not running"))?;
        reply_rx
            .recv_timeout(Duration::from_secs(3))
            .context("timed out creating PipeWire virtual sink")?
    }

    fn destroy_virtual_sink(&self) {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if self
            .cmd_tx
            .send(ControlCommand::DestroyVirtualSink { reply: reply_tx })
            .is_ok()
        {
            let _ = reply_rx.recv_timeout(Duration::from_secs(2));
        }
    }

    fn set_default_sink_name(&self, node_name: &str) -> Result<()> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.cmd_tx
            .send(ControlCommand::SetDefaultSink {
                node_name: node_name.to_string(),
                reply: reply_tx,
            })
            .map_err(|_| anyhow!("PipeWire control loop is not running"))?;
        reply_rx
            .recv_timeout(Duration::from_secs(3))
            .context("timed out updating PipeWire default sink metadata")?
    }
}

impl Drop for PipeWireRuntime {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(ControlCommand::Shutdown);
        if let Ok(mut guard) = self.loop_thread.lock() {
            if let Some(handle) = guard.take() {
                let _ = handle.join();
            }
        }
        if let Ok(mut guard) = self.dispatch_thread.lock() {
            if let Some(handle) = guard.take() {
                let _ = handle.join();
            }
        }
    }
}

#[allow(clippy::too_many_lines)]
fn run_control_loop(
    snapshot: Arc<RwLock<RegistrySnapshot>>,
    event_tx: mpsc::Sender<DeviceEvent>,
    cmd_rx: pipewire::channel::Receiver<ControlCommand>,
    ready_tx: mpsc::SyncSender<Result<()>>,
) {
    let mainloop = match MainLoopRc::new(None) {
        Ok(ml) => ml,
        Err(err) => {
            let _ = ready_tx.send(Err(anyhow!("creating PipeWire main loop: {err}")));
            return;
        }
    };
    let context = match ContextRc::new(&mainloop, None) {
        Ok(ctx) => ctx,
        Err(err) => {
            let _ = ready_tx.send(Err(anyhow!("creating PipeWire context: {err}")));
            return;
        }
    };
    let core = match context.connect_rc(None) {
        Ok(core) => core,
        Err(err) => {
            let _ = ready_tx.send(Err(anyhow!("connecting to PipeWire daemon: {err}")));
            return;
        }
    };
    let registry = match core.get_registry_rc() {
        Ok(reg) => reg,
        Err(err) => {
            let _ = ready_tx.send(Err(anyhow!("getting PipeWire registry: {err}")));
            return;
        }
    };

    let state = Rc::new(RefCell::new(RegistryState::new(snapshot, event_tx)));
    let initial_sync_seq = core.sync(0).ok().map(|s| s.raw());
    let ready_slot = Rc::new(RefCell::new(Some(ready_tx)));

    let _core_listener = core
        .add_listener_local()
        .done({
            let ready_slot = Rc::clone(&ready_slot);
            move |_id, seq| {
                if initial_sync_seq.map_or(true, |target| seq.raw() >= target) {
                    if let Some(tx) = ready_slot.borrow_mut().take() {
                        let _ = tx.send(Ok(()));
                    }
                }
            }
        })
        .error({
            let ready_slot = Rc::clone(&ready_slot);
            move |id, seq, res, message| {
                tracing::debug!(id, seq, res, message, "PipeWire core error");
                if let Some(tx) = ready_slot.borrow_mut().take() {
                    let _ = tx.send(Err(anyhow!("PipeWire core error ({res}): {message}")));
                }
            }
        })
        .register();

    let reg_for_global = Rc::new(registry);
    let _reg_listener = reg_for_global
        .add_listener_local()
        .global({
            let state = Rc::clone(&state);
            let registry = Rc::clone(&reg_for_global);
            move |global| {
                handle_registry_global(&registry, &state, global);
            }
        })
        .global_remove({
            let state = Rc::clone(&state);
            move |id| {
                handle_registry_remove(&state, id);
            }
        })
        .register();

    let ml_weak = mainloop.downgrade();
    let core_rc = core.clone();
    let _cmd_attached = cmd_rx.attach(mainloop.loop_(), {
        let state = Rc::clone(&state);
        let core = core_rc.clone();
        move |cmd| match cmd {
            ControlCommand::CreateVirtualSink {
                sample_rate,
                channels,
                reply,
            } => {
                let res = create_virtual_sink_on_loop(&core, &state, sample_rate, channels);
                let _ = reply.send(res);
            }
            ControlCommand::DestroyVirtualSink { reply } => {
                state.borrow_mut().virtual_sink_node = None;
                let _ = reply.send(());
            }
            ControlCommand::SetDefaultSink { node_name, reply } => {
                let res = set_default_sink_on_loop(&state, &node_name);
                let _ = reply.send(res);
            }
            ControlCommand::Shutdown => {
                state.borrow_mut().virtual_sink_node = None;
                if let Some(ml) = ml_weak.upgrade() {
                    ml.quit();
                }
            }
        }
    });

    mainloop.run();
}

fn handle_registry_global(
    registry: &pipewire::registry::Registry,
    state: &Rc<RefCell<RegistryState>>,
    global: &GlobalObject<&spa::utils::dict::DictRef>,
) {
    let Some(props) = global.props else {
        return;
    };

    if global.type_ == ObjectType::Metadata {
        if props.get("metadata.name") != Some("default") {
            return;
        }
        let Ok(metadata) = registry.bind::<Metadata, _>(global) else {
            return;
        };
        let state_cb = Rc::clone(state);
        let listener = metadata
            .add_listener_local()
            .property(move |_subject, key, _type_, value| {
                let Some(key) = key else {
                    return 0;
                };
                state_cb.borrow_mut().apply_default_metadata(key, value);
                0
            })
            .register();

        state.borrow_mut().default_metadata = Some((
            global.id,
            BoundMetadataProxy {
                metadata,
                _listener: listener,
            },
        ));
        return;
    }

    if global.type_ != ObjectType::Node {
        return;
    }

    let media_class = props.get("media.class").unwrap_or_default();
    let kind = match media_class {
        "Audio/Sink" => NodeKind::Sink,
        "Audio/Source" | "Audio/Source/Virtual" => NodeKind::Source,
        _ => return,
    };

    let node_name = props
        .get("node.name")
        .unwrap_or_default()
        .trim()
        .to_string();
    let serial = props.get("object.serial");
    let id = stable_node_id(Some(&node_name), serial, global.id);
    let friendly = props
        .get("node.description")
        .or_else(|| props.get("node.nick"))
        .or_else(|| props.get("node.name"))
        .unwrap_or("PipeWire Audio Device")
        .to_string();
    let sample_rate = props
        .get("audio.rate")
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|&r| r > 0)
        .unwrap_or(48_000);
    let channels = props
        .get("audio.channels")
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|&c| c > 0)
        .unwrap_or(2);
    let device_type = classify_pw_node(
        &node_name,
        &friendly,
        props.get("device.bus"),
        props.get("device.api"),
    );

    let info = DeviceInfo {
        id,
        name: friendly,
        sample_rate,
        channels,
        is_default: false,
        device_type,
    };

    let tracked = TrackedNode {
        global_id: global.id,
        node_name,
        kind,
        info,
    };

    // Bind node proxy to receive format change notifications (`ParamType::Format`).
    if let Ok(node) = registry.bind::<Node, _>(global) {
        let global_id = global.id;
        let state_cb = Rc::clone(state);
        let listener = node
            .add_listener_local()
            .param(move |_seq, param_id, _index, _next, param| {
                if param_id != ParamType::Format {
                    return;
                }
                let Some(pod) = param else {
                    return;
                };
                let mut audio_info = AudioInfoRaw::new();
                if audio_info.parse(pod).is_err() {
                    return;
                }
                let new_rate = audio_info.rate();
                let new_channels = audio_info.channels() as u16;
                if new_rate == 0 || new_channels == 0 {
                    return;
                }
                let mut st = state_cb.borrow_mut();
                let changed = if let Some(entry) = st.nodes.get_mut(&global_id) {
                    if entry.info.sample_rate != new_rate || entry.info.channels != new_channels {
                        entry.info.sample_rate = new_rate;
                        entry.info.channels = new_channels;
                        Some(entry.info.id.clone())
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some(device_id) = changed {
                    st.sync_snapshot();
                    st.emit(DeviceEvent::FormatChanged {
                        device_id,
                        sample_rate: new_rate,
                        channels: new_channels,
                    });
                }
            })
            .register();
        node.subscribe_params(&[ParamType::Format]);
        state.borrow_mut().bound_nodes.insert(
            global.id,
            BoundNodeProxy {
                _node: node,
                _listener: listener,
            },
        );
    }

    let mut st = state.borrow_mut();
    st.register_node(tracked);
}

fn handle_registry_remove(state: &Rc<RefCell<RegistryState>>, id: u32) {
    let mut st = state.borrow_mut();
    st.bound_nodes.remove(&id);
    if st
        .default_metadata
        .as_ref()
        .is_some_and(|(meta_id, _)| *meta_id == id)
    {
        st.default_metadata = None;
    }
    st.unregister_node(id);
}

fn create_virtual_sink_on_loop(
    core: &pipewire::core::Core,
    state: &Rc<RefCell<RegistryState>>,
    sample_rate: u32,
    channels: u16,
) -> Result<DeviceInfo> {
    let channels = channels.clamp(2, 8);
    let position = match channels {
        2 => "[FL,FR]",
        4 => "[FL,FR,RL,RR]",
        6 => "[FL,FR,FC,LFE,RL,RR]",
        8 => "[FL,FR,FC,LFE,RL,RR,SL,SR]",
        _ => "[FL,FR]",
    };
    let rate_str = sample_rate.to_string();
    let channels_str = channels.to_string();

    // Recreate cleanly if already present.
    state.borrow_mut().virtual_sink_node = None;

    let props = properties! {
        "factory.name" => "support.null-audio-sink",
        "node.name" => VIRTUAL_SINK_NODE_NAME,
        "node.description" => VIRTUAL_SINK_DESCRIPTION,
        "media.class" => "Audio/Sink",
        "object.linger" => "false",
        "audio.rate" => rate_str.as_str(),
        "audio.channels" => channels_str.as_str(),
        "audio.position" => position,
        "monitor.channel-volumes" => "true",
        "monitor.passthrough" => "true",
    };

    let node = core
        .create_object::<Node>("adapter", &props)
        .map_err(|err| {
            anyhow!("creating PipeWire virtual sink '{VIRTUAL_SINK_NODE_NAME}': {err}")
        })?;
    state.borrow_mut().virtual_sink_node = Some(node);

    Ok(DeviceInfo {
        id: stable_node_id(Some(VIRTUAL_SINK_NODE_NAME), None, 0),
        name: VIRTUAL_SINK_DESCRIPTION.to_string(),
        sample_rate,
        channels,
        is_default: false,
        device_type: DeviceType::Virtual,
    })
}

fn set_default_sink_on_loop(state: &Rc<RefCell<RegistryState>>, node_name: &str) -> Result<()> {
    let mut st = state.borrow_mut();
    let Some((_, ref bound)) = st.default_metadata else {
        bail!(
            "PipeWire 'default' metadata object is unavailable; route audio to '{VIRTUAL_SINK_NODE_NAME}' manually with `wpctl set-default` or `pw-metadata`"
        );
    };
    let json = format_metadata_sink_json(node_name);
    bound.metadata.set_property(
        0,
        "default.configured.audio.sink",
        Some("Spa:String:JSON"),
        Some(&json),
    );
    bound.metadata.set_property(
        0,
        "default.audio.sink",
        Some("Spa:String:JSON"),
        Some(&json),
    );
    st.default_sink_name = Some(node_name.to_string());
    st.default_configured_sink_name = Some(node_name.to_string());
    if node_name != VIRTUAL_SINK_NODE_NAME {
        st.last_physical_default_sink_name = Some(node_name.to_string());
    }
    st.sync_snapshot();
    Ok(())
}

/// Decide which PipeWire sink name (if any) to restore when disabling interception or
/// stopping the daemon.
///
/// Restores only while `soundmaster_virtual` still owns PipeWire's active default route,
/// so an external user switch to another sink is never overwritten. When restoring,
/// prefers the most recent user-selected physical sink over the initial startup sink.
#[must_use]
pub fn decide_default_sink_restore<'a>(
    engaged: bool,
    current_default_sink: Option<&'a str>,
    latest_physical_sink: Option<&'a str>,
    initial_physical_sink: Option<&'a str>,
) -> Option<&'a str> {
    if !engaged || current_default_sink != Some(VIRTUAL_SINK_NODE_NAME) {
        return None;
    }
    latest_physical_sink
        .filter(|s| !s.is_empty() && *s != VIRTUAL_SINK_NODE_NAME)
        .or_else(|| initial_physical_sink.filter(|s| !s.is_empty() && *s != VIRTUAL_SINK_NODE_NAME))
}

/// RAII guard managing PipeWire's default audio sink routing (`soundmaster_virtual`)
/// and restoring the user's most recent physical sink only if SoundMaster still owns
/// PipeWire's active default route.
pub struct PipeWireDefaultGuard {
    runtime: Arc<PipeWireRuntime>,
    previous_sink_name: Option<String>,
    previous_sink_description: Option<String>,
    engaged: bool,
}

impl PipeWireDefaultGuard {
    fn new(
        runtime: Arc<PipeWireRuntime>,
        previous_sink_name: Option<String>,
        previous_sink_description: Option<String>,
    ) -> Self {
        Self {
            runtime,
            previous_sink_name,
            previous_sink_description,
            engaged: false,
        }
    }

    /// Route PipeWire default desktop audio into `soundmaster_virtual`.
    pub fn engage(&mut self) -> Result<()> {
        if let Some((phys_name, phys_desc)) = self.runtime.current_physical_default_sink() {
            self.previous_sink_name = Some(phys_name);
            self.previous_sink_description = Some(phys_desc);
        }
        self.runtime.set_default_sink_name(VIRTUAL_SINK_NODE_NAME)?;
        self.engaged = true;
        tracing::info!(
            virtual_sink = VIRTUAL_SINK_NODE_NAME,
            previous = ?self.previous_sink_name,
            "PipeWire default sink switched to SoundMaster virtual sink"
        );
        Ok(())
    }

    /// Restore the user's most recently selected physical PipeWire sink, but only if
    /// `soundmaster_virtual` still owns the active default route.
    pub fn restore(&mut self) -> Result<()> {
        let was_engaged = self.engaged;
        self.engaged = false;
        if !was_engaged {
            return Ok(());
        }
        let current_default = self.runtime.current_default_sink_name();
        let latest_physical = self.runtime.last_physical_default_sink();
        let target = decide_default_sink_restore(
            true,
            current_default.as_deref(),
            latest_physical.as_ref().map(|(n, _)| n.as_str()),
            self.previous_sink_name.as_deref(),
        );
        if let Some(sink_name) = target {
            self.runtime.set_default_sink_name(sink_name)?;
            tracing::info!(
                restored_sink = %sink_name,
                "restored previous PipeWire default audio sink"
            );
        } else {
            tracing::info!(
                current_default = ?current_default,
                "preserving user's current PipeWire default sink on restore"
            );
        }
        Ok(())
    }

    #[must_use]
    pub fn is_engaged(&self) -> bool {
        self.engaged
            && self.runtime.current_default_sink_name().as_deref() == Some(VIRTUAL_SINK_NODE_NAME)
    }

    #[must_use]
    pub fn previous_physical_name(&self) -> Option<String> {
        if let Some((_, desc)) = self.runtime.last_physical_default_sink() {
            return Some(desc);
        }
        self.previous_sink_description
            .clone()
            .or_else(|| self.previous_sink_name.clone())
    }
}

impl Drop for PipeWireDefaultGuard {
    fn drop(&mut self) {
        if let Err(err) = self.restore() {
            tracing::warn!("failed to restore PipeWire default sink on drop: {err:#}");
        }
        self.runtime.destroy_virtual_sink();
    }
}

/// Native PipeWire audio backend implementing discovery, hot-plug, virtual sink
/// interception, and real-time `pw_stream` capture/render.
#[derive(Clone)]
pub struct PipeWireBackend {
    runtime: Arc<PipeWireRuntime>,
}

impl std::fmt::Debug for PipeWireBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PipeWireBackend").finish_non_exhaustive()
    }
}

impl PipeWireBackend {
    /// Connect to the running PipeWire daemon and start the registry/metadata loop.
    pub fn connect() -> Result<Self> {
        let runtime = PipeWireRuntime::connect()?;
        Ok(Self { runtime })
    }

    /// Register a [`DeviceChangeListener`] to receive live PipeWire add, remove,
    /// default-sink, and format-change notifications.
    pub fn register_hotplug_listener(&self, listener: Arc<dyn DeviceChangeListener>) {
        self.runtime.register_listener(listener);
    }

    /// Create (or recreate) the `soundmaster_virtual` user-space PipeWire sink,
    /// capture its monitor source into `producer`, and return a [`PipeWireDefaultGuard`]
    /// for managing default-route interception and restoration.
    pub fn create_virtual_capture_and_guard(
        &self,
        config: &StreamConfig,
        producer: rtrb::Producer<f32>,
        wakeup: Option<Arc<Wakeup>>,
    ) -> Result<(DeviceInfo, Box<dyn AudioInputStream>, PipeWireDefaultGuard)> {
        let prev = self.runtime.current_physical_default_sink();
        let (prev_name, prev_desc) = match prev {
            Some((name, desc)) => (Some(name), Some(desc)),
            None => (None, None),
        };
        let virtual_dev = self
            .runtime
            .ensure_virtual_sink(config.sample_rate, config.channels)?;
        let guard = PipeWireDefaultGuard::new(Arc::clone(&self.runtime), prev_name, prev_desc);
        let stream = PipeWireInputStream::new(
            virtual_dev.clone(),
            config.clone(),
            producer,
            wakeup,
            true,
            Some(self.runtime.event_sender()),
        );
        Ok((virtual_dev, Box::new(stream), guard))
    }

    /// Create a capture stream with an optional DSP wakeup primitive.
    pub fn create_capture_stream_with_wakeup(
        &self,
        device: &DeviceInfo,
        config: &StreamConfig,
        producer: rtrb::Producer<f32>,
        wakeup: Option<Arc<Wakeup>>,
    ) -> Result<Box<dyn AudioInputStream>> {
        let capture_sink_monitor =
            device.device_type == DeviceType::Virtual || is_monitor_source_id(&device.id);
        Ok(Box::new(PipeWireInputStream::new(
            device.clone(),
            config.clone(),
            producer,
            wakeup,
            capture_sink_monitor,
            Some(self.runtime.event_sender()),
        )))
    }
}

impl AudioBackend for PipeWireBackend {
    #[allow(clippy::unnecessary_literal_bound)]
    fn name(&self) -> &str {
        "linux-pipewire"
    }
}

impl DeviceEnumerator for PipeWireBackend {
    fn enumerate_outputs(&self) -> Result<Vec<DeviceInfo>> {
        Ok(self.runtime.enumerate_outputs())
    }

    fn default_output(&self) -> Result<Option<DeviceInfo>> {
        Ok(self.runtime.default_output())
    }

    fn enumerate_inputs(&self) -> Result<Vec<DeviceInfo>> {
        Ok(self.runtime.enumerate_inputs())
    }
}

impl StreamFactory for PipeWireBackend {
    fn create_output_stream(
        &self,
        device: &DeviceInfo,
        config: &StreamConfig,
        consumer: rtrb::Consumer<f32>,
    ) -> Result<Box<dyn AudioOutputStream>> {
        Ok(Box::new(PipeWireOutputStream::new(
            device.clone(),
            config.clone(),
            consumer,
            Some(self.runtime.event_sender()),
        )))
    }

    fn create_loopback_stream(
        &self,
        device: &DeviceInfo,
        config: &StreamConfig,
        producer: rtrb::Producer<f32>,
    ) -> Result<Box<dyn AudioInputStream>> {
        self.create_capture_stream_with_wakeup(device, config, producer, None)
    }
}

fn build_audio_format_pod(sample_rate: u32, channels: u16) -> Result<Vec<u8>> {
    let mut audio_info = AudioInfoRaw::new();
    audio_info.set_format(AudioFormat::F32LE);
    audio_info.set_rate(sample_rate.max(8_000));
    audio_info.set_channels(u32::from(channels.max(1)));

    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties: audio_info.into(),
    };

    let bytes = PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(obj))
        .map_err(|err| anyhow!("serializing PipeWire SPA audio format pod: {err:?}"))?
        .0
        .into_inner();
    Ok(bytes)
}

struct PwTimingAtoms {
    padding_frames: AtomicU64,
    latency_ms_bits: AtomicU64,
    valid: AtomicBool,
}

impl Default for PwTimingAtoms {
    fn default() -> Self {
        Self {
            padding_frames: AtomicU64::new(0),
            latency_ms_bits: AtomicU64::new(0.0_f64.to_bits()),
            valid: AtomicBool::new(false),
        }
    }
}

/// Real-time PipeWire render stream (`pw_stream` output) draining a preallocated SPSC ring.
pub struct PipeWireOutputStream {
    device: DeviceInfo,
    config: StreamConfig,
    consumer: Option<rtrb::Consumer<f32>>,
    event_tx: Option<mpsc::Sender<DeviceEvent>>,
    stop_tx: Option<pipewire::channel::Sender<()>>,
    thread: Option<JoinHandle<rtrb::Consumer<f32>>>,
    running: Arc<AtomicBool>,
    stopping: Arc<AtomicBool>,
    underruns: Arc<AtomicU64>,
    rendered: Arc<AtomicU64>,
    zero_padded: Arc<AtomicU64>,
    timing: Arc<PwTimingAtoms>,
    metrics: Arc<CallbackMetrics>,
    negotiated_quantum: Arc<AtomicU32>,
    negotiated_sample_rate: Arc<AtomicU32>,
    last_error: Arc<Mutex<Option<String>>>,
}

impl PipeWireOutputStream {
    fn new(
        device: DeviceInfo,
        config: StreamConfig,
        consumer: rtrb::Consumer<f32>,
        event_tx: Option<mpsc::Sender<DeviceEvent>>,
    ) -> Self {
        let negotiated_quantum = Arc::new(AtomicU32::new(config.buffer_size));
        let negotiated_sample_rate = Arc::new(AtomicU32::new(config.sample_rate));
        Self {
            device,
            config,
            consumer: Some(consumer),
            event_tx,
            stop_tx: None,
            thread: None,
            running: Arc::new(AtomicBool::new(false)),
            stopping: Arc::new(AtomicBool::new(false)),
            underruns: Arc::new(AtomicU64::new(0)),
            rendered: Arc::new(AtomicU64::new(0)),
            zero_padded: Arc::new(AtomicU64::new(0)),
            timing: Arc::new(PwTimingAtoms::default()),
            metrics: Arc::new(CallbackMetrics::default()),
            negotiated_quantum,
            negotiated_sample_rate,
            last_error: Arc::new(Mutex::new(None)),
        }
    }
}

struct OutputRtState {
    consumer: rtrb::Consumer<f32>,
    engine_channels: usize,
    stream_channels: usize,
    sample_rate: u32,
    scratch: Vec<f32>,
}

/// Determine how many frames to fill into a dequeued PipeWire playback buffer.
///
/// PipeWire >= 0.3.49 provides `pw_buffer.requested` when the graph/resampler
/// asks for an exact frame count for the current quantum. When `pw_requested`
/// is `0`, the entire dequeued buffer capacity must be serviced. Never cap this
/// to the originally configured quantum, because PipeWire may renegotiate to a
/// larger quantum at runtime.
#[inline]
#[must_use]
fn compute_output_target_frames(max_frames_in_buf: usize, pw_requested: usize) -> usize {
    if pw_requested > 0 {
        pw_requested.min(max_frames_in_buf)
    } else {
        max_frames_in_buf
    }
}

/// Map one interleaved engine frame into a target PipeWire output channel sample.
#[inline]
fn output_frame_sample(src_frame: &[f32], stream_channels: usize, ch: usize) -> f32 {
    if stream_channels == 1 && ch == 0 {
        if src_frame.len() >= 2 {
            return (src_frame[0] + src_frame[1]) * 0.5;
        }
        return src_frame.first().copied().unwrap_or(0.0);
    }
    if src_frame.len() == 1 && ch < 2 {
        src_frame[0]
    } else if ch < src_frame.len() {
        src_frame[ch]
    } else {
        0.0
    }
}

/// Drain `target_frames` from `consumer` into `raw_bytes` in `scratch`-sized chunks
/// without heap allocations or truncating buffers larger than `scratch`.
///
/// Returns `(frames_written, zero_padded_frames)`.
fn fill_output_buffer_chunked(
    consumer: &mut rtrb::Consumer<f32>,
    scratch: &mut [f32],
    raw_bytes: &mut [u8],
    target_frames: usize,
    engine_ch: usize,
    stream_ch: usize,
) -> (usize, u64) {
    let engine_ch = engine_ch.max(1);
    let stream_ch = stream_ch.max(1);
    let stride = stream_ch * std::mem::size_of::<f32>();
    let max_frames = raw_bytes.len() / stride.max(1);
    let frames_to_write = target_frames.min(max_frames);
    let scratch_cap_frames = scratch.len() / engine_ch;
    if frames_to_write == 0 || scratch_cap_frames == 0 {
        return (0, 0);
    }

    let mut offset_frame = 0usize;
    let mut total_read_frames = 0usize;
    while offset_frame < frames_to_write {
        let chunk_frames = (frames_to_write - offset_frame).min(scratch_cap_frames);
        let engine_samples = chunk_frames * engine_ch;
        let read = pop_frames(consumer, &mut scratch[..engine_samples], engine_ch);
        total_read_frames += read / engine_ch;

        for f in 0..chunk_frames {
            let src_base = f * engine_ch;
            let src_frame = &scratch[src_base..src_base + engine_ch];
            let dst_base = (offset_frame + f) * stream_ch;
            for ch in 0..stream_ch {
                let sample = output_frame_sample(src_frame, stream_ch, ch);
                let byte_off = (dst_base + ch) * std::mem::size_of::<f32>();
                raw_bytes[byte_off..byte_off + 4].copy_from_slice(&sample.to_ne_bytes());
            }
        }
        offset_frame += chunk_frames;
    }

    let zero_padded = frames_to_write.saturating_sub(total_read_frames) as u64;
    (frames_to_write, zero_padded)
}

impl AudioOutputStream for PipeWireOutputStream {
    #[allow(clippy::too_many_lines)]
    fn start(&mut self) -> Result<()> {
        if self.running.load(Ordering::Acquire) {
            return Ok(());
        }
        let consumer = self
            .consumer
            .take()
            .ok_or_else(|| anyhow!("PipeWire output ring buffer is unavailable"))?;
        ensure_pw_init();

        let (stop_tx, stop_rx) = pipewire::channel::channel::<()>();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<()>>(1);
        self.stopping.store(false, Ordering::Release);
        self.running.store(true, Ordering::Release);

        let device = self.device.clone();
        let config = self.config.clone();
        let event_tx = self.event_tx.clone();
        let running = Arc::clone(&self.running);
        let stopping = Arc::clone(&self.stopping);
        let underruns = Arc::clone(&self.underruns);
        let rendered = Arc::clone(&self.rendered);
        let zero_padded = Arc::clone(&self.zero_padded);
        let timing = Arc::clone(&self.timing);
        let metrics = Arc::clone(&self.metrics);
        let negotiated_quantum = Arc::clone(&self.negotiated_quantum);
        let negotiated_sample_rate = Arc::clone(&self.negotiated_sample_rate);
        let last_error = Arc::clone(&self.last_error);

        let handle = thread::Builder::new()
            .name("pw-render-stream".to_string())
            .spawn(move || -> rtrb::Consumer<f32> {
                let _ = apply_realtime_scheduling(65);
                let _denormal = enable_denormal_ftz_daz();

                let mainloop = match MainLoopRc::new(None) {
                    Ok(ml) => ml,
                    Err(err) => {
                        let _ = ready_tx.send(Err(anyhow!("PipeWire render MainLoop: {err}")));
                        running.store(false, Ordering::Release);
                        return consumer;
                    }
                };
                let context = match ContextRc::new(&mainloop, None) {
                    Ok(ctx) => ctx,
                    Err(err) => {
                        let _ = ready_tx.send(Err(anyhow!("PipeWire render Context: {err}")));
                        running.store(false, Ordering::Release);
                        return consumer;
                    }
                };
                let core = match context.connect(None) {
                    Ok(core) => core,
                    Err(err) => {
                        let _ = ready_tx.send(Err(anyhow!("PipeWire render connect: {err}")));
                        running.store(false, Ordering::Release);
                        return consumer;
                    }
                };

                let target_node = node_name_from_id(&device.id)
                    .unwrap_or(device.name.as_str())
                    .to_string();
                let latency_prop = format!(
                    "{}/{}",
                    config.buffer_size.max(32),
                    config.sample_rate.max(8_000)
                );
                let rate_prop = config.sample_rate.max(8_000).to_string();
                let stream_name = format!("SoundMaster Out ({})", device.name);

                let mut props = properties! {
                    *keys::MEDIA_TYPE => "Audio",
                    *keys::MEDIA_CATEGORY => "Playback",
                    *keys::MEDIA_ROLE => "DSP",
                    *keys::NODE_NAME => stream_name.as_str(),
                    "target.object" => target_node.as_str(),
                    *keys::NODE_LATENCY => latency_prop.as_str(),
                    "node.force-rate" => rate_prop.as_str(),
                    *keys::NODE_AUTOCONNECT => "true",
                    *keys::NODE_DONT_RECONNECT => "true",
                };
                if config.exclusive_mode {
                    props.insert("node.exclusive", "true");
                }

                let stream = match Stream::new(&core, &stream_name, props) {
                    Ok(s) => s,
                    Err(err) => {
                        let _ =
                            ready_tx.send(Err(anyhow!("creating PipeWire output stream: {err}")));
                        running.store(false, Ordering::Release);
                        return consumer;
                    }
                };

                let engine_channels = usize::from(config.channels.max(1));
                let max_scratch_frames = (config.buffer_size as usize).max(2048);
                let rt_state = OutputRtState {
                    consumer,
                    engine_channels,
                    stream_channels: engine_channels,
                    sample_rate: config.sample_rate.max(8_000),
                    scratch: vec![0.0_f32; max_scratch_frames * engine_channels],
                };

                let negotiated_rate_param = Arc::clone(&negotiated_sample_rate);
                let negotiated_quantum_proc = Arc::clone(&negotiated_quantum);
                let timing_proc = Arc::clone(&timing);
                let metrics_proc = Arc::clone(&metrics);
                let metrics_xrun = Arc::clone(&metrics);
                let underruns_proc = Arc::clone(&underruns);
                let rendered_proc = Arc::clone(&rendered);
                let zeros_proc = Arc::clone(&zero_padded);
                let err_state = Arc::clone(&last_error);
                let running_state = Arc::clone(&running);
                let stopping_state = Arc::clone(&stopping);
                let failed_device_id = device.id.clone();
                let failed_event_tx = event_tx.clone();
                let ml_for_state = mainloop.downgrade();

                let listener = match stream
                    .add_local_listener_with_user_data(rt_state)
                    .state_changed(move |_stream, _data, old_state, new_state| {
                        // Control-thread callback (non-RT): detect fatal errors or unexpected
                        // disconnects so SinkManager can retire and recreate the sink.
                        let failure_reason = match new_state {
                            StreamState::Error(msg) => {
                                Some(format!("PipeWire output error: {msg}"))
                            }
                            StreamState::Unconnected
                                if matches!(
                                    old_state,
                                    StreamState::Streaming | StreamState::Paused
                                ) && !stopping_state.load(Ordering::Acquire) =>
                            {
                                Some("PipeWire output stream disconnected unexpectedly".to_string())
                            }
                            _ => None,
                        };
                        if let Some(reason) = failure_reason {
                            metrics_xrun.record_xrun();
                            running_state.store(false, Ordering::Release);
                            if let Ok(mut slot) = err_state.lock() {
                                *slot = Some(reason.clone());
                            }
                            if let Some(ref tx) = failed_event_tx {
                                let _ = tx.send(DeviceEvent::StreamFailed {
                                    device_id: failed_device_id.clone(),
                                    reason,
                                });
                            }
                            if let Some(ml) = ml_for_state.upgrade() {
                                ml.quit();
                            }
                        }
                    })
                    .param_changed(move |_stream, data, id, param| {
                        if id != ParamType::Format.as_raw() {
                            return;
                        }
                        let Some(pod) = param else {
                            return;
                        };
                        let mut info = AudioInfoRaw::new();
                        if info.parse(pod).is_ok() {
                            if info.rate() > 0 {
                                data.sample_rate = info.rate();
                                negotiated_rate_param.store(info.rate(), Ordering::Relaxed);
                            }
                            if info.channels() > 0 {
                                data.stream_channels = info.channels() as usize;
                            }
                        }
                    })
                    .process(move |stream, data| {
                        // STRICT REAL-TIME CALLBACK: zero allocations, zero locks, zero logging, zero IPC.
                        let started = Instant::now();
                        let Some(mut pw_buf) = stream.dequeue_buffer() else {
                            return;
                        };
                        let pw_requested = usize::try_from(pw_buf.requested()).unwrap_or(0);
                        let datas = pw_buf.datas_mut();
                        if datas.is_empty() {
                            return;
                        }
                        let stream_ch = data.stream_channels.max(1);
                        let engine_ch = data.engine_channels.max(1);
                        let stride = stream_ch * std::mem::size_of::<f32>();
                        let Some(raw_bytes) = datas[0].data() else {
                            return;
                        };
                        let max_frames_in_buf = raw_bytes.len() / stride.max(1);
                        let target_frames =
                            compute_output_target_frames(max_frames_in_buf, pw_requested);

                        if target_frames == 0 {
                            let chunk = datas[0].chunk_mut();
                            *chunk.offset_mut() = 0;
                            *chunk.stride_mut() = stride as i32;
                            *chunk.size_mut() = 0;
                            return;
                        }

                        negotiated_quantum_proc.store(target_frames as u32, Ordering::Relaxed);

                        let (written_frames, zero_padded) = fill_output_buffer_chunked(
                            &mut data.consumer,
                            &mut data.scratch,
                            raw_bytes,
                            target_frames,
                            engine_ch,
                            stream_ch,
                        );
                        if zero_padded > 0 {
                            underruns_proc.fetch_add(1, Ordering::Relaxed);
                            zeros_proc.fetch_add(zero_padded, Ordering::Relaxed);
                        }

                        let chunk = datas[0].chunk_mut();
                        *chunk.offset_mut() = 0;
                        *chunk.stride_mut() = stride as i32;
                        *chunk.size_mut() = (written_frames * stride) as u32;

                        rendered_proc.fetch_add(written_frames as u64, Ordering::Relaxed);

                        // Update lock-free output timing snapshot from PipeWire stream time.
                        let sr = data.sample_rate.max(8_000);
                        let mut pw_time = std::mem::MaybeUninit::<pipewire::sys::pw_time>::zeroed();
                        // SAFETY: `stream.as_raw_ptr()` is valid during the process callback and
                        // `pw_time` is a properly sized out-buffer for `pw_stream_get_time_n`.
                        let time_ok = unsafe {
                            pipewire::sys::pw_stream_get_time_n(
                                stream.as_raw_ptr(),
                                pw_time.as_mut_ptr(),
                                std::mem::size_of::<pipewire::sys::pw_time>(),
                            ) == 0
                        };
                        let delay_frames = if time_ok {
                            // SAFETY: `pw_stream_get_time_n` returned 0 and initialized `pw_time`.
                            let t = unsafe { pw_time.assume_init() };
                            if t.size > 0 {
                                negotiated_quantum_proc.store(t.size as u32, Ordering::Relaxed);
                            }
                            t.queued.saturating_add(t.buffered)
                        } else {
                            target_frames as u64
                        };
                        let latency_ms = (delay_frames as f64 / f64::from(sr)) * 1000.0
                            + (target_frames as f64 / f64::from(sr)) * 1000.0;
                        timing_proc
                            .padding_frames
                            .store(delay_frames, Ordering::Relaxed);
                        timing_proc
                            .latency_ms_bits
                            .store(latency_ms.to_bits(), Ordering::Relaxed);
                        timing_proc.valid.store(true, Ordering::Release);

                        let budget_us = quantum_budget_us(target_frames as u32, sr);
                        metrics_proc
                            .record_duration(started.elapsed().as_micros() as u64, budget_us);
                    })
                    .register()
                {
                    Ok(l) => l,
                    Err(err) => {
                        let _ = ready_tx
                            .send(Err(anyhow!("registering PipeWire output listener: {err}")));
                        running.store(false, Ordering::Release);
                        // Consumer was moved into listener builder; fallback empty ring.
                        let (_, empty_cons) = rtrb::RingBuffer::<f32>::new(2);
                        return empty_cons;
                    }
                };

                let format_bytes = match build_audio_format_pod(config.sample_rate, config.channels)
                {
                    Ok(b) => b,
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        running.store(false, Ordering::Release);
                        drop(listener);
                        let (_, empty_cons) = rtrb::RingBuffer::<f32>::new(2);
                        return empty_cons;
                    }
                };
                let mut params = [Pod::from_bytes(&format_bytes).expect("valid SPA format pod")];
                if let Err(err) = stream.connect(
                    Direction::Output,
                    None,
                    StreamFlags::AUTOCONNECT
                        | StreamFlags::MAP_BUFFERS
                        | StreamFlags::RT_PROCESS
                        | StreamFlags::DONT_RECONNECT,
                    &mut params,
                ) {
                    let _ = ready_tx.send(Err(anyhow!("connecting PipeWire output stream: {err}")));
                    running.store(false, Ordering::Release);
                    drop(listener);
                    let (_, empty_cons) = rtrb::RingBuffer::<f32>::new(2);
                    return empty_cons;
                }

                let ml_weak = mainloop.downgrade();
                let _stop_attached = stop_rx.attach(mainloop.loop_(), move |()| {
                    if let Some(ml) = ml_weak.upgrade() {
                        ml.quit();
                    }
                });

                let _ = ready_tx.send(Ok(()));
                mainloop.run();

                let _ = stream.disconnect();
                drop(listener);
                running.store(false, Ordering::Release);
                let (_, empty_cons) = rtrb::RingBuffer::<f32>::new(2);
                empty_cons
            })
            .context("spawning PipeWire output stream thread")?;

        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => {
                self.stop_tx = Some(stop_tx);
                self.thread = Some(handle);
                Ok(())
            }
            Ok(Err(err)) => {
                self.running.store(false, Ordering::Release);
                let _ = stop_tx.send(());
                let _ = handle.join();
                Err(err)
            }
            Err(err) => {
                self.running.store(false, Ordering::Release);
                let _ = stop_tx.send(());
                let _ = handle.join();
                Err(anyhow!("PipeWire output stream did not start: {err}"))
            }
        }
    }

    fn stop(&mut self) -> Result<()> {
        self.stopping.store(true, Ordering::Release);
        self.running.store(false, Ordering::Release);
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        self.timing.valid.store(false, Ordering::Release);
        Ok(())
    }

    fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    fn device_info(&self) -> &DeviceInfo {
        &self.device
    }

    fn stream_config(&self) -> &StreamConfig {
        &self.config
    }

    fn underrun_count(&self) -> u64 {
        self.underruns.load(Ordering::Relaxed)
    }

    fn zero_padded_frames(&self) -> u64 {
        self.zero_padded.load(Ordering::Relaxed)
    }

    fn rendered_frames(&self) -> u64 {
        self.rendered.load(Ordering::Relaxed)
    }

    fn xrun_count(&self) -> u64 {
        self.metrics.xrun_count()
    }

    fn callback_overruns(&self) -> u64 {
        self.metrics.overruns()
    }

    fn worst_callback_us(&self) -> u64 {
        self.metrics.worst_us()
    }

    fn negotiated_quantum(&self) -> u32 {
        self.negotiated_quantum.load(Ordering::Relaxed)
    }

    fn negotiated_sample_rate(&self) -> u32 {
        self.negotiated_sample_rate.load(Ordering::Relaxed)
    }

    fn timing_snapshot(&self) -> OutputTimingSnapshot {
        OutputTimingSnapshot {
            os_padding_frames: self.timing.padding_frames.load(Ordering::Relaxed) as u32,
            os_buffer_frames: self.negotiated_quantum.load(Ordering::Relaxed),
            stream_latency_ms: f64::from_bits(self.timing.latency_ms_bits.load(Ordering::Relaxed))
                as f32,
            zero_padded_frames: self.zero_padded_frames(),
            valid: self.timing.valid.load(Ordering::Acquire),
        }
    }

    fn last_error(&self) -> Option<String> {
        self.last_error.lock().ok().and_then(|v| v.clone())
    }
}

impl Drop for PipeWireOutputStream {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// Real-time PipeWire capture stream (`pw_stream` input) pushing into a preallocated SPSC ring.
pub struct PipeWireInputStream {
    device: DeviceInfo,
    config: StreamConfig,
    producer: Option<rtrb::Producer<f32>>,
    wakeup: Option<Arc<Wakeup>>,
    capture_sink_monitor: bool,
    event_tx: Option<mpsc::Sender<DeviceEvent>>,
    stop_tx: Option<pipewire::channel::Sender<()>>,
    thread: Option<JoinHandle<()>>,
    running: Arc<AtomicBool>,
    stopping: Arc<AtomicBool>,
    captured: Arc<AtomicU64>,
    non_silent: Arc<AtomicU64>,
    metrics: Arc<CallbackMetrics>,
    negotiated_quantum: Arc<AtomicU32>,
    negotiated_sample_rate: Arc<AtomicU32>,
    last_error: Arc<Mutex<Option<String>>>,
}

impl PipeWireInputStream {
    fn new(
        device: DeviceInfo,
        config: StreamConfig,
        producer: rtrb::Producer<f32>,
        wakeup: Option<Arc<Wakeup>>,
        capture_sink_monitor: bool,
        event_tx: Option<mpsc::Sender<DeviceEvent>>,
    ) -> Self {
        let negotiated_quantum = Arc::new(AtomicU32::new(config.buffer_size));
        let negotiated_sample_rate = Arc::new(AtomicU32::new(config.sample_rate));
        Self {
            device,
            config,
            producer: Some(producer),
            wakeup,
            capture_sink_monitor,
            event_tx,
            stop_tx: None,
            thread: None,
            running: Arc::new(AtomicBool::new(false)),
            stopping: Arc::new(AtomicBool::new(false)),
            captured: Arc::new(AtomicU64::new(0)),
            non_silent: Arc::new(AtomicU64::new(0)),
            metrics: Arc::new(CallbackMetrics::default()),
            negotiated_quantum,
            negotiated_sample_rate,
            last_error: Arc::new(Mutex::new(None)),
        }
    }
}

struct InputRtState {
    producer: rtrb::Producer<f32>,
    engine_channels: usize,
    stream_channels: usize,
    sample_rate: u32,
    scratch: Vec<f32>,
    wakeup: Option<Arc<Wakeup>>,
}

#[inline]
fn read_ne_f32(bytes: &[u8], byte_offset: usize) -> f32 {
    f32::from_ne_bytes([
        bytes[byte_offset],
        bytes[byte_offset + 1],
        bytes[byte_offset + 2],
        bytes[byte_offset + 3],
    ])
}

/// Convert one interleaved `f32` capture frame (from PipeWire shared memory bytes) into
/// engine channel `ch`. When `engine_ch == 1` (e.g. mono calibration capture) and the
/// PipeWire source delivers stereo or multichannel audio, downmixes L+R via `(L + R) * 0.5`
/// to match the ALSA backend.
#[inline]
fn capture_frame_sample(frame_bytes: &[u8], stream_ch: usize, engine_ch: usize, ch: usize) -> f32 {
    if stream_ch == 0 {
        return 0.0;
    }
    if engine_ch == 1 && ch == 0 {
        if stream_ch >= 2 {
            return (read_ne_f32(frame_bytes, 0) + read_ne_f32(frame_bytes, 4)) * 0.5;
        }
        return read_ne_f32(frame_bytes, 0);
    }
    if stream_ch == 1 {
        read_ne_f32(frame_bytes, 0)
    } else if ch < stream_ch {
        read_ne_f32(frame_bytes, ch * 4)
    } else {
        0.0
    }
}

impl AudioInputStream for PipeWireInputStream {
    #[allow(clippy::too_many_lines)]
    fn start(&mut self) -> Result<()> {
        if self.running.load(Ordering::Acquire) {
            return Ok(());
        }
        let producer = self
            .producer
            .take()
            .ok_or_else(|| anyhow!("PipeWire capture ring buffer is unavailable"))?;
        ensure_pw_init();

        let (stop_tx, stop_rx) = pipewire::channel::channel::<()>();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<()>>(1);
        self.stopping.store(false, Ordering::Release);
        self.running.store(true, Ordering::Release);

        let device = self.device.clone();
        let config = self.config.clone();
        let wakeup = self.wakeup.clone();
        let capture_sink_monitor = self.capture_sink_monitor;
        let event_tx = self.event_tx.clone();
        let running = Arc::clone(&self.running);
        let stopping = Arc::clone(&self.stopping);
        let captured = Arc::clone(&self.captured);
        let non_silent = Arc::clone(&self.non_silent);
        let metrics = Arc::clone(&self.metrics);
        let negotiated_quantum = Arc::clone(&self.negotiated_quantum);
        let negotiated_sample_rate = Arc::clone(&self.negotiated_sample_rate);
        let last_error = Arc::clone(&self.last_error);

        let handle = thread::Builder::new()
            .name("pw-capture-stream".to_string())
            .spawn(move || {
                let _ = apply_realtime_scheduling(65);
                let _denormal = enable_denormal_ftz_daz();

                let mainloop = match MainLoopRc::new(None) {
                    Ok(ml) => ml,
                    Err(err) => {
                        let _ = ready_tx.send(Err(anyhow!("PipeWire capture MainLoop: {err}")));
                        running.store(false, Ordering::Release);
                        return;
                    }
                };
                let context = match ContextRc::new(&mainloop, None) {
                    Ok(ctx) => ctx,
                    Err(err) => {
                        let _ = ready_tx.send(Err(anyhow!("PipeWire capture Context: {err}")));
                        running.store(false, Ordering::Release);
                        return;
                    }
                };
                let core = match context.connect(None) {
                    Ok(core) => core,
                    Err(err) => {
                        let _ = ready_tx.send(Err(anyhow!("PipeWire capture connect: {err}")));
                        running.store(false, Ordering::Release);
                        return;
                    }
                };

                let target_node = node_name_from_id(&device.id)
                    .unwrap_or(VIRTUAL_SINK_NODE_NAME)
                    .to_string();
                let latency_prop = format!(
                    "{}/{}",
                    config.buffer_size.max(32),
                    config.sample_rate.max(8_000)
                );
                let rate_prop = config.sample_rate.max(8_000).to_string();
                let stream_name = if capture_sink_monitor {
                    "SoundMaster Virtual Monitor Capture".to_string()
                } else {
                    format!("SoundMaster In ({})", device.name)
                };

                let mut props = properties! {
                    *keys::MEDIA_TYPE => "Audio",
                    *keys::MEDIA_CATEGORY => "Capture",
                    *keys::MEDIA_ROLE => "DSP",
                    *keys::NODE_NAME => stream_name.as_str(),
                    "target.object" => target_node.as_str(),
                    *keys::NODE_LATENCY => latency_prop.as_str(),
                    "node.force-rate" => rate_prop.as_str(),
                    *keys::NODE_AUTOCONNECT => "true",
                };
                if capture_sink_monitor {
                    props.insert(*keys::STREAM_CAPTURE_SINK, "true");
                }

                let stream = match Stream::new(&core, &stream_name, props) {
                    Ok(s) => s,
                    Err(err) => {
                        let _ =
                            ready_tx.send(Err(anyhow!("creating PipeWire capture stream: {err}")));
                        running.store(false, Ordering::Release);
                        return;
                    }
                };

                let engine_channels = usize::from(config.channels.max(1));
                let max_scratch_frames = (config.buffer_size as usize).max(2048);
                let rt_state = InputRtState {
                    producer,
                    engine_channels,
                    stream_channels: engine_channels,
                    sample_rate: config.sample_rate.max(8_000),
                    scratch: vec![0.0_f32; max_scratch_frames * engine_channels],
                    wakeup,
                };

                let negotiated_rate_param = Arc::clone(&negotiated_sample_rate);
                let negotiated_quantum_proc = Arc::clone(&negotiated_quantum);
                let metrics_proc = Arc::clone(&metrics);
                let metrics_xrun = Arc::clone(&metrics);
                let captured_proc = Arc::clone(&captured);
                let non_silent_proc = Arc::clone(&non_silent);
                let err_state = Arc::clone(&last_error);
                let running_state = Arc::clone(&running);
                let stopping_state = Arc::clone(&stopping);
                let failed_device_id = device.id.clone();
                let failed_event_tx = event_tx.clone();
                let ml_for_state = mainloop.downgrade();

                let listener = match stream
                    .add_local_listener_with_user_data(rt_state)
                    .state_changed(move |_stream, _data, old_state, new_state| {
                        // Control-thread callback (non-RT): detect fatal errors or unexpected
                        // disconnects (e.g. PipeWire restart) so the daemon can recreate capture.
                        let failure_reason = match new_state {
                            StreamState::Error(msg) => {
                                Some(format!("PipeWire capture error: {msg}"))
                            }
                            StreamState::Unconnected
                                if matches!(
                                    old_state,
                                    StreamState::Streaming | StreamState::Paused
                                ) && !stopping_state.load(Ordering::Acquire) =>
                            {
                                Some(
                                    "PipeWire capture stream disconnected unexpectedly".to_string(),
                                )
                            }
                            _ => None,
                        };
                        if let Some(reason) = failure_reason {
                            metrics_xrun.record_xrun();
                            running_state.store(false, Ordering::Release);
                            if let Ok(mut slot) = err_state.lock() {
                                *slot = Some(reason.clone());
                            }
                            if let Some(ref tx) = failed_event_tx {
                                let _ = tx.send(DeviceEvent::StreamFailed {
                                    device_id: failed_device_id.clone(),
                                    reason,
                                });
                            }
                            if let Some(ml) = ml_for_state.upgrade() {
                                ml.quit();
                            }
                        }
                    })
                    .param_changed(move |_stream, data, id, param| {
                        if id != ParamType::Format.as_raw() {
                            return;
                        }
                        let Some(pod) = param else {
                            return;
                        };
                        let mut info = AudioInfoRaw::new();
                        if info.parse(pod).is_ok() {
                            if info.rate() > 0 {
                                data.sample_rate = info.rate();
                                negotiated_rate_param.store(info.rate(), Ordering::Relaxed);
                            }
                            if info.channels() > 0 {
                                data.stream_channels = info.channels() as usize;
                            }
                        }
                    })
                    .process(move |stream, data| {
                        // STRICT REAL-TIME CALLBACK: zero allocations, zero locks, zero logging, zero IPC.
                        let started = Instant::now();
                        let Some(mut pw_buf) = stream.dequeue_buffer() else {
                            return;
                        };
                        let datas = pw_buf.datas_mut();
                        if datas.is_empty() {
                            return;
                        }
                        let chunk_offset = datas[0].chunk().offset() as usize;
                        let chunk_size = datas[0].chunk().size() as usize;
                        let Some(raw_bytes) = datas[0].data() else {
                            return;
                        };
                        let end = chunk_offset.saturating_add(chunk_size).min(raw_bytes.len());
                        if end <= chunk_offset {
                            return;
                        }
                        let slice = &raw_bytes[chunk_offset..end];
                        let stream_ch = data.stream_channels.max(1);
                        let engine_ch = data.engine_channels.max(1);
                        let stride = stream_ch * std::mem::size_of::<f32>();
                        let total_frames = slice.len() / stride.max(1);
                        if total_frames == 0 {
                            return;
                        }

                        negotiated_quantum_proc.store(total_frames as u32, Ordering::Relaxed);

                        let scratch_cap_frames = data.scratch.len() / engine_ch;
                        let mut offset_frame = 0usize;
                        while offset_frame < total_frames {
                            let chunk_frames =
                                (total_frames - offset_frame).min(scratch_cap_frames);
                            let mut active_in_chunk = 0u64;
                            for f in 0..chunk_frames {
                                let src_frame_byte = (offset_frame + f) * stride;
                                let frame_bytes = &slice[src_frame_byte..src_frame_byte + stride];
                                let mut frame_active = false;
                                for ch in 0..engine_ch {
                                    let sample =
                                        capture_frame_sample(frame_bytes, stream_ch, engine_ch, ch);
                                    if sample.abs() > 1.0e-5 {
                                        frame_active = true;
                                    }
                                    data.scratch[f * engine_ch + ch] = sample;
                                }
                                if frame_active {
                                    active_in_chunk += 1;
                                }
                            }
                            let sample_count = chunk_frames * engine_ch;
                            let written = push_frames(
                                &mut data.producer,
                                &data.scratch[..sample_count],
                                engine_ch,
                            );
                            let written_frames = written / engine_ch;
                            if written_frames < chunk_frames {
                                metrics_proc
                                    .record_capture_drops((chunk_frames - written_frames) as u64);
                            }
                            captured_proc.fetch_add(written_frames as u64, Ordering::Relaxed);
                            non_silent_proc.fetch_add(active_in_chunk, Ordering::Relaxed);
                            offset_frame += chunk_frames;
                        }

                        if let Some(ref w) = data.wakeup {
                            w.notify();
                        }

                        let budget_us = quantum_budget_us(total_frames as u32, data.sample_rate);
                        metrics_proc
                            .record_duration(started.elapsed().as_micros() as u64, budget_us);
                    })
                    .register()
                {
                    Ok(l) => l,
                    Err(err) => {
                        let _ = ready_tx
                            .send(Err(anyhow!("registering PipeWire capture listener: {err}")));
                        running.store(false, Ordering::Release);
                        return;
                    }
                };

                let format_bytes = match build_audio_format_pod(config.sample_rate, config.channels)
                {
                    Ok(b) => b,
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        running.store(false, Ordering::Release);
                        drop(listener);
                        return;
                    }
                };
                let mut params = [Pod::from_bytes(&format_bytes).expect("valid SPA format pod")];
                if let Err(err) = stream.connect(
                    Direction::Input,
                    None,
                    StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS | StreamFlags::RT_PROCESS,
                    &mut params,
                ) {
                    let _ =
                        ready_tx.send(Err(anyhow!("connecting PipeWire capture stream: {err}")));
                    running.store(false, Ordering::Release);
                    drop(listener);
                    return;
                }

                let ml_weak = mainloop.downgrade();
                let _stop_attached = stop_rx.attach(mainloop.loop_(), move |()| {
                    if let Some(ml) = ml_weak.upgrade() {
                        ml.quit();
                    }
                });

                let _ = ready_tx.send(Ok(()));
                mainloop.run();

                let _ = stream.disconnect();
                drop(listener);
                running.store(false, Ordering::Release);
            })
            .context("spawning PipeWire capture stream thread")?;

        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => {
                self.stop_tx = Some(stop_tx);
                self.thread = Some(handle);
                Ok(())
            }
            Ok(Err(err)) => {
                self.running.store(false, Ordering::Release);
                let _ = stop_tx.send(());
                let _ = handle.join();
                Err(err)
            }
            Err(err) => {
                self.running.store(false, Ordering::Release);
                let _ = stop_tx.send(());
                let _ = handle.join();
                Err(anyhow!("PipeWire capture stream did not start: {err}"))
            }
        }
    }

    fn stop(&mut self) -> Result<()> {
        self.stopping.store(true, Ordering::Release);
        self.running.store(false, Ordering::Release);
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        Ok(())
    }

    fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    fn stream_config(&self) -> &StreamConfig {
        &self.config
    }

    fn captured_frames(&self) -> u64 {
        self.captured.load(Ordering::Relaxed)
    }

    fn non_silent_frames(&self) -> u64 {
        self.non_silent.load(Ordering::Relaxed)
    }

    fn dropped_frames(&self) -> u64 {
        self.metrics.capture_drops()
    }

    fn xrun_count(&self) -> u64 {
        self.metrics.xrun_count()
    }

    fn callback_overruns(&self) -> u64 {
        self.metrics.overruns()
    }

    fn worst_callback_us(&self) -> u64 {
        self.metrics.worst_us()
    }

    fn negotiated_quantum(&self) -> u32 {
        self.negotiated_quantum.load(Ordering::Relaxed)
    }

    fn negotiated_sample_rate(&self) -> u32 {
        self.negotiated_sample_rate.load(Ordering::Relaxed)
    }

    fn last_error(&self) -> Option<String> {
        self.last_error.lock().ok().and_then(|v| v.clone())
    }
}

impl Drop for PipeWireInputStream {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_node_ids_prefer_node_name_over_serial_and_global_id() {
        assert_eq!(
            stable_node_id(
                Some("alsa_output.pci-0000_00_1f.3.analog-stereo"),
                Some("42"),
                7
            ),
            "pw:alsa_output.pci-0000_00_1f.3.analog-stereo"
        );
        assert_eq!(stable_node_id(None, Some("99"), 7), "pw:serial:99");
        assert_eq!(stable_node_id(Some("  "), None, 7), "pw:id:7");
    }

    #[test]
    fn node_name_extraction_rejects_serial_and_id_fallbacks() {
        assert_eq!(
            node_name_from_id("pw:soundmaster_virtual"),
            Some("soundmaster_virtual")
        );
        assert_eq!(node_name_from_id("pw:serial:42"), None);
        assert_eq!(node_name_from_id("pw:id:7"), None);
        assert_eq!(node_name_from_id("alsa:default"), None);
    }

    #[test]
    fn metadata_sink_json_round_trips() {
        let json = format_metadata_sink_json("alsa_output.usb-DAC-00.analog-stereo");
        assert_eq!(
            parse_metadata_sink_name(&json).as_deref(),
            Some("alsa_output.usb-DAC-00.analog-stereo")
        );
        assert_eq!(parse_metadata_sink_name(""), None);
        assert_eq!(parse_metadata_sink_name("{}"), None);
    }

    #[test]
    fn node_classification_identifies_virtual_and_hardware_types() {
        assert_eq!(
            classify_pw_node(VIRTUAL_SINK_NODE_NAME, VIRTUAL_SINK_DESCRIPTION, None, None),
            DeviceType::Virtual
        );
        assert_eq!(
            classify_pw_node(
                "bluez_output.AA_BB_CC.1",
                "WH-1000XM5",
                None,
                Some("bluez5")
            ),
            DeviceType::Bluetooth
        );
        assert_eq!(
            classify_pw_node(
                "alsa_output.usb-Schiit",
                "Schiit Modi",
                Some("usb"),
                Some("alsa")
            ),
            DeviceType::UsbDac
        );
        assert_eq!(
            classify_pw_node("alsa_output.pci-0000.hdmi-stereo", "HDMI", None, None),
            DeviceType::Hdmi
        );
    }

    #[test]
    fn spa_audio_format_pod_serializes_valid_f32_48k_stereo() {
        let bytes = build_audio_format_pod(48_000, 2).expect("serialize SPA pod");
        assert!(!bytes.is_empty());
        let pod = Pod::from_bytes(&bytes).expect("valid pod header");
        let mut parsed = AudioInfoRaw::new();
        parsed.parse(pod).expect("parse AudioInfoRaw");
        assert_eq!(parsed.format(), AudioFormat::F32LE);
        assert_eq!(parsed.rate(), 48_000);
        assert_eq!(parsed.channels(), 2);
    }

    #[test]
    fn monitor_source_ids_extract_underlying_sink_node_name() {
        assert_eq!(
            node_name_from_id("pw:monitor:alsa_output.usb-DAC-00.analog-stereo"),
            Some("alsa_output.usb-DAC-00.analog-stereo")
        );
        assert!(is_monitor_source_id(
            "pw:monitor:alsa_output.usb-DAC-00.analog-stereo"
        ));
        assert!(is_monitor_source_id("pw:soundmaster_virtual"));
        assert!(!is_monitor_source_id("pw:alsa_input.usb-Mic-00.mono"));
    }

    #[test]
    fn registry_state_tracks_add_default_format_remove_and_monitor_sources() {
        let snapshot = Arc::new(RwLock::new(RegistrySnapshot::default()));
        let (tx, rx) = mpsc::channel();
        let mut st = RegistryState::new(Arc::clone(&snapshot), tx);

        st.nodes.insert(
            10,
            TrackedNode {
                global_id: 10,
                node_name: "alsa_output.usb-DAC-00.analog-stereo".to_string(),
                kind: NodeKind::Sink,
                info: DeviceInfo {
                    id: stable_node_id(Some("alsa_output.usb-DAC-00.analog-stereo"), None, 10),
                    name: "USB DAC".to_string(),
                    sample_rate: 48_000,
                    channels: 2,
                    is_default: false,
                    device_type: DeviceType::UsbDac,
                },
            },
        );
        st.nodes.insert(
            11,
            TrackedNode {
                global_id: 11,
                node_name: "alsa_input.usb-Mic-00.mono".to_string(),
                kind: NodeKind::Source,
                info: DeviceInfo {
                    id: stable_node_id(Some("alsa_input.usb-Mic-00.mono"), None, 11),
                    name: "USB Mic".to_string(),
                    sample_rate: 48_000,
                    channels: 1,
                    is_default: false,
                    device_type: DeviceType::UsbDac,
                },
            },
        );
        st.default_sink_name = Some("alsa_output.usb-DAC-00.analog-stereo".to_string());
        st.default_source_name = Some("alsa_input.usb-Mic-00.mono".to_string());
        st.sync_snapshot();

        {
            let snap = snapshot.read().expect("read snapshot");
            assert_eq!(snap.sinks.len(), 1);
            assert!(snap.sinks[0].is_default);
            assert_eq!(snap.sources.len(), 2);
            assert!(snap
                .sources
                .iter()
                .any(|s| s.id == "pw:alsa_input.usb-Mic-00.mono" && s.is_default));
            assert!(snap
                .sources
                .iter()
                .any(|s| s.id == "pw:monitor:alsa_output.usb-DAC-00.analog-stereo"));
        }

        let changed_id = st.nodes.get_mut(&10).map(|node| {
            node.info.channels = 6;
            node.info.id.clone()
        });
        if let Some(device_id) = changed_id {
            st.emit(DeviceEvent::FormatChanged {
                device_id,
                sample_rate: 48_000,
                channels: 6,
            });
        }
        st.sync_snapshot();
        assert_eq!(snapshot.read().expect("read").sinks[0].channels, 6);
        assert!(matches!(
            rx.try_recv().expect("format event"),
            DeviceEvent::FormatChanged { channels: 6, .. }
        ));

        let removed = st.nodes.remove(&10).expect("remove sink");
        st.sync_snapshot();
        st.emit(DeviceEvent::Removed(removed.info.id));
        assert!(snapshot.read().expect("read").sinks.is_empty());
        assert!(matches!(
            rx.try_recv().expect("remove event"),
            DeviceEvent::Removed(id) if id == "pw:alsa_output.usb-DAC-00.analog-stereo"
        ));
    }

    #[test]
    fn source_hotplug_emits_added_and_removed_events_and_updates_snapshot() {
        let snapshot = Arc::new(RwLock::new(RegistrySnapshot::default()));
        let (tx, rx) = mpsc::channel();
        let mut st = RegistryState::new(Arc::clone(&snapshot), tx);

        let mic = TrackedNode {
            global_id: 42,
            node_name: "alsa_input.usb-Blue_Yeti.analog-stereo".to_string(),
            kind: NodeKind::Source,
            info: DeviceInfo {
                id: stable_node_id(Some("alsa_input.usb-Blue_Yeti.analog-stereo"), None, 42),
                name: "Blue Yeti".to_string(),
                sample_rate: 48_000,
                channels: 2,
                is_default: false,
                device_type: DeviceType::UsbDac,
            },
        };
        st.register_node(mic);
        assert!(matches!(
            rx.try_recv().expect("source added event"),
            DeviceEvent::Added(dev) if dev.id == "pw:alsa_input.usb-Blue_Yeti.analog-stereo"
        ));
        assert_eq!(snapshot.read().expect("read").sources.len(), 1);

        st.unregister_node(42);
        assert!(matches!(
            rx.try_recv().expect("source removed event"),
            DeviceEvent::Removed(id) if id == "pw:alsa_input.usb-Blue_Yeti.analog-stereo"
        ));
        assert!(snapshot.read().expect("read").sources.is_empty());
    }

    #[test]
    fn output_buffer_chunked_fills_oversized_buffers_without_truncation() {
        // PipeWire renegotiated a 1024-frame buffer while our scratch buffer only holds 256 frames.
        let engine_ch = 2usize;
        let stream_ch = 2usize;
        let target_frames = 1024usize;
        let (mut prod, mut cons) = rtrb::RingBuffer::<f32>::new(target_frames * engine_ch + 64);

        for frame in 0..target_frames {
            let l = (frame as f32) * 0.0005;
            let r = -l;
            prod.push(l).expect("push L");
            prod.push(r).expect("push R");
        }

        let mut scratch = vec![0.0_f32; 256 * engine_ch];
        let mut raw_bytes = vec![0u8; target_frames * stream_ch * std::mem::size_of::<f32>()];
        let (written, zero_padded) = fill_output_buffer_chunked(
            &mut cons,
            &mut scratch,
            &mut raw_bytes,
            target_frames,
            engine_ch,
            stream_ch,
        );

        assert_eq!(written, target_frames);
        assert_eq!(zero_padded, 0);
        // Verify first, middle, and final frames (proving tail past scratch size is intact).
        for check_frame in [0usize, 255, 256, 511, 512, 1023] {
            let base = check_frame * stream_ch * 4;
            let got_l = read_ne_f32(&raw_bytes, base);
            let got_r = read_ne_f32(&raw_bytes, base + 4);
            let expected_l = (check_frame as f32) * 0.0005;
            assert!((got_l - expected_l).abs() < 1e-6);
            assert!((got_r + expected_l).abs() < 1e-6);
        }

        // Verify target-frame computation never caps to a small configured quantum.
        assert_eq!(compute_output_target_frames(2048, 0), 2048);
        assert_eq!(compute_output_target_frames(2048, 1024), 1024);
        assert_eq!(compute_output_target_frames(512, 1024), 512);
    }

    #[test]
    fn capture_frame_sample_downmixes_stereo_to_mono_and_duplicates_mono_to_stereo() {
        let mut stereo_frame = [0u8; 8];
        stereo_frame[0..4].copy_from_slice(&0.25_f32.to_ne_bytes());
        stereo_frame[4..8].copy_from_slice(&(-0.5_f32).to_ne_bytes());

        // Mono calibration capture downmixes stereo L+R by averaging.
        assert_eq!(capture_frame_sample(&stereo_frame, 2, 1, 0), -0.125);
        // Stereo capture preserves both channels.
        assert_eq!(capture_frame_sample(&stereo_frame, 2, 2, 0), 0.25);
        assert_eq!(capture_frame_sample(&stereo_frame, 2, 2, 1), -0.5);

        // Mono mic duplicates into both stereo channels.
        let mono_frame = 0.75_f32.to_ne_bytes();
        assert_eq!(capture_frame_sample(&mono_frame, 1, 2, 0), 0.75);
        assert_eq!(capture_frame_sample(&mono_frame, 1, 2, 1), 0.75);
        assert_eq!(capture_frame_sample(&mono_frame, 1, 1, 0), 0.75);
    }

    #[test]
    fn default_sink_restore_preserves_user_choice_and_prefers_latest_physical_sink() {
        // 1. Still on soundmaster_virtual -> restore most recent physical sink.
        assert_eq!(
            decide_default_sink_restore(
                true,
                Some(VIRTUAL_SINK_NODE_NAME),
                Some("alsa_output.usb-Headphones"),
                Some("alsa_output.pci-Speakers"),
            ),
            Some("alsa_output.usb-Headphones")
        );

        // 2. User manually switched default away from soundmaster_virtual -> do NOT overwrite!
        assert_eq!(
            decide_default_sink_restore(
                true,
                Some("alsa_output.usb-Headphones"),
                Some("alsa_output.usb-Headphones"),
                Some("alsa_output.pci-Speakers"),
            ),
            None
        );

        // 3. Not engaged -> no-op.
        assert_eq!(
            decide_default_sink_restore(
                false,
                Some(VIRTUAL_SINK_NODE_NAME),
                Some("alsa_output.pci-Speakers"),
                Some("alsa_output.pci-Speakers"),
            ),
            None
        );

        // 4. RegistryState tracks latest non-virtual default sink across external switches.
        let snapshot = Arc::new(RwLock::new(RegistrySnapshot::default()));
        let (tx, _rx) = mpsc::channel();
        let mut st = RegistryState::new(Arc::clone(&snapshot), tx);
        st.apply_default_metadata(
            "default.audio.sink",
            Some(&format_metadata_sink_json("alsa_output.pci-Speakers")),
        );
        assert_eq!(
            snapshot
                .read()
                .expect("read")
                .last_physical_default_sink_name
                .as_deref(),
            Some("alsa_output.pci-Speakers")
        );
        // Switching to soundmaster_virtual must NOT overwrite last_physical_default_sink_name.
        st.apply_default_metadata(
            "default.audio.sink",
            Some(&format_metadata_sink_json(VIRTUAL_SINK_NODE_NAME)),
        );
        assert_eq!(
            snapshot
                .read()
                .expect("read")
                .last_physical_default_sink_name
                .as_deref(),
            Some("alsa_output.pci-Speakers")
        );
        // External user switch to USB headphones updates last_physical_default_sink_name.
        st.apply_default_metadata(
            "default.audio.sink",
            Some(&format_metadata_sink_json("alsa_output.usb-Headphones")),
        );
        assert_eq!(
            snapshot
                .read()
                .expect("read")
                .last_physical_default_sink_name
                .as_deref(),
            Some("alsa_output.usb-Headphones")
        );
    }
}
