//! Owns every PipeWire object, on its own thread. The audio itself is processed
//! by PipeWire's filter-chain module running the LSP plugins; the UI only sends
//! settings and reads the meters.
use pipewire as pw;
use pw::metadata::{Metadata, MetadataListener};
use pw::node::{Node, NodeChangeMask, NodeState};
use pw::properties::properties;
use pw::registry::GlobalObject;
use pw::spa;
use pw::spa::node::command::{NodeCommand, NodeCommandId};
use pw::spa::param::ParamInfoFlags;
use pw::spa::pod::{Object, Pod, Property, PropertyFlags, Value, ValueArray, deserialize::PodDeserializer, serialize::PodSerializer};
use pw::spa::utils::dict::DictRef;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::CString;
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::dsp::Analyzer;
use crate::model::{Direction, SINK_NAME, SOURCE_NAME, effect};

/// When tracing started, or `None` if `EQUALIZER_TRACE` isn't set to something but 0.
fn trace_start() -> Option<Instant> {
    static START: std::sync::OnceLock<Option<Instant>> = std::sync::OnceLock::new();
    *START.get_or_init(|| {
        std::env::var("EQUALIZER_TRACE")
            .ok()
            .filter(|v| !v.is_empty() && v != "0")
            .map(|_| Instant::now())
    })
}

/// With `EQUALIZER_TRACE=1`, prints one line to stderr for a decision the engine made:
/// `equalizer-trace: +SECONDS what`. Costs one cached check when off, and the
/// arguments aren't evaluated.
macro_rules! trace {
    ($($arg:tt)*) => {
        if let Some(start) = trace_start() {
            eprintln!("equalizer-trace: +{:.3} {}", start.elapsed().as_secs_f64(), format_args!($($arg)*));
        }
    };
}

/// A volume for the trace, in dB per channel.
fn db_text(v: &Volume) -> String {
    let db = |x: f32| {
        if x > 1e-5 {
            format!("{:.1}", 20.0 * x.log10())
        } else {
            "-inf".to_string()
        }
    };
    let ch: Vec<String> = v.channels.iter().map(|x| db(*x)).collect();
    format!("[{}] dB{}", ch.join(" "), if v.mute { " muted" } else { "" })
}

mod volume;
use volume::{Action, RealDevice, VolumeSync};

const OUT_STREAM: &str = "equalizer_out";
const MIC_STREAM: &str = "equalizer_mic_in";
/// The graph controls that receive the virtual output's volume, one per channel.
/// Nothing passes through them: the real device's volume is the one that's applied.
const VOLUME_L: &str = "volume_l";
const VOLUME_R: &str = "volume_r";
/// How long streams get to leave the virtual output before it's removed anyway.
/// Applying the volume after the effects needs filter-chain's `capture.volumes`, which
/// works from PipeWire 1.6.7. Older versions ignore it without an error, and the volume
/// goes back to being applied before the effects.
const MIN_PIPEWIRE: (u32, u32, u32) = (1, 6, 7);

const DRAIN_TIMEOUT: Duration = Duration::from_secs(3);
/// How long the output stays after the last stream has left. WirePlumber updates its
/// own record of links a moment after they go, and pauses any media player that record
/// still shows on an output when it's removed.
const DRAIN_SETTLE: Duration = Duration::from_millis(500);
/// How often a draining output is checked, to notice that one of those times has passed.
const DRAIN_TICK: Duration = Duration::from_millis(100);
/// How long a chain's stream may be running without an audio format before it's
/// suspended, to have PipeWire set it up again.
const UNSTICK_WAIT: Duration = Duration::from_millis(300);
/// How many times in a row that's tried.
const UNSTICK_TRIES: u32 = 5;

pub enum Cmd {
    Enable {
        dir: Direction,
        device: Option<String>,
        controls: BTreeMap<String, f32>,
        plugin: PathBuf,
    },
    Disable(Direction),
    Params(Direction, Vec<(String, f32)>),
    Device(Direction, Option<String>),
    Meters(Option<Direction>),
    Quit,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    pub name: String,
    pub description: String,
}

pub enum Event {
    Devices {
        sinks: Vec<Device>,
        sources: Vec<Device>,
        /// Whether the Output and the Microphone use, or would use when turned on,
        /// Bluetooth headphones that have to switch to their headset profile for it:
        /// WirePlumber's stand-in microphone for headphones playing music.
        headset_switch: [bool; 2],
    },
    /// The person chose a different default device in system settings.
    TurnedOffExternally(Direction),
    Error(String),
    /// PipeWire went away (it was restarted or stopped) and the connection to it broke.
    /// The engine doesn't reconnect: sent once, and again for each attempt to turn a
    /// chain on afterwards.
    Disconnected,
}

pub struct Handle {
    tx: pw::channel::Sender<Cmd>,
    pub pre: Arc<Mutex<Analyzer>>,
    pub post: Arc<Mutex<Analyzer>>,
    thread: RefCell<Option<std::thread::JoinHandle<()>>>,
}

impl Handle {
    pub fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
    }

    pub fn shutdown(&self) {
        self.send(Cmd::Quit);
        if let Some(t) = self.thread.borrow_mut().take() {
            let _ = t.join();
        }
    }
}

pub fn spawn(events: async_channel::Sender<Event>) -> Handle {
    let (tx, rx) = pw::channel::channel();
    let pre = Arc::new(Mutex::new(Analyzer::new()));
    let post = Arc::new(Mutex::new(Analyzer::new()));
    let (p1, p2) = (pre.clone(), post.clone());
    let errors = events.clone();
    let thread = std::thread::Builder::new()
        .name("pipewire".into())
        .spawn(move || {
            if let Err(e) = run(rx, events, p1, p2) {
                let _ = errors.send_blocking(Event::Error(format!("Can't connect to PipeWire: {e}")));
            }
        })
        .expect("thread starts");
    Handle {
        tx,
        pre,
        post,
        thread: RefCell::new(Some(thread)),
    }
}

/// Where the LSP plugin file is, if it's installed.
pub fn find_plugin() -> Option<PathBuf> {
    let home = gtk::glib::home_dir();
    let mut dirs: Vec<PathBuf> = std::env::var("LADSPA_PATH")
        .unwrap_or_default()
        .split(':')
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .collect();
    dirs.extend([
        home.join(".local/lib/ladspa"),
        home.join(".ladspa"),
        "/usr/lib64/ladspa".into(),
        "/usr/lib/ladspa".into(),
        "/usr/local/lib/ladspa".into(),
        "/app/lib/ladspa".into(),
        "/usr/lib/x86_64-linux-gnu/ladspa".into(),
    ]);
    dirs.into_iter().map(|d| d.join("lsp-plugins-ladspa.so")).find(|p| p.exists())
}

/// Quotes a string for PipeWire's config format, which reads the same escapes as JSON.
/// Other programs choose device names, so without this a name could add its own settings.
fn quoted(s: &str) -> String {
    serde_json::to_string(s).expect("strings serialize")
}

/// Builds the arguments for libpipewire-module-filter-chain.
pub fn module_args(dir: Direction, hw: &str, controls: &BTreeMap<String, f32>, plugin: &Path) -> String {
    let plugin = quoted(&plugin.to_string_lossy());
    let hw = quoted(hw);
    let mut nodes = String::new();
    let mut links = String::new();
    let chain = dir.chain();
    for (i, id) in chain.iter().enumerate() {
        let label = if *id == "eq" {
            "para_equalizer_x32_stereo"
        } else {
            effect(id).plugin
        };
        let prefix = format!("{id}:");
        let mut ctl = String::new();
        for (k, v) in controls.iter().filter(|(k, _)| k.starts_with(&prefix)) {
            let _ = write!(ctl, "\"{}\" = {v:?} ", &k[prefix.len()..]);
        }
        let _ = writeln!(
            nodes,
            "{{ type = ladspa name = {id} plugin = {plugin} label =\"http://lsp-plug.in/plugins/ladspa/{label}\" control = {{ {ctl} }} }}"
        );
        if let Some(next) = chain.get(i + 1) {
            let _ = writeln!(
                links,
                "{{ output = \"{id}:Output L\" input = \"{next}:Input L\" }} {{ output = \"{id}:Output R\" input = \"{next}:Input R\" }}"
            );
        }
    }
    let first = chain[0];
    let outputs = format!("\"{0}:Output L\" \"{0}:Output R\"", chain[chain.len() - 1]);
    let mut volumes = String::new();
    // The virtual output's volume isn't applied anywhere: the real device's volume
    // is the only one that changes the sound, and the virtual one shows it and passes
    // changes on to it (see `Inner::forward_volume`). Without these controls the
    // virtual device's volume would be applied as the sound enters the chain, so it
    // goes to controls that nothing passes through. The microphone needs nothing: a
    // source's volume is already applied after its chain.
    if dir == Direction::Output {
        let _ = writeln!(
            nodes,
            "{{ type = builtin name = {VOLUME_L} label = linear }} {{ type = builtin name = {VOLUME_R} label = linear }}"
        );
        // One per channel, in audio.position order.
        volumes = format!("capture.volumes = [ {{ control = \"{VOLUME_L}:Mult\" }} {{ control = \"{VOLUME_R}:Mult\" }} ] ");
    }
    let (capture, playback, description) = match dir {
        Direction::Output => (
            // WirePlumber would otherwise put back the volume it had last time, which
            // would then be passed on to the real device.
            format!("node.name = \"{SINK_NAME}\" node.description = \"Equalizer\" media.class = Audio/Sink state.restore-props = false"),
            format!("node.name = \"{OUT_STREAM}\" node.description = \"Equalizer output\" node.passive = true target.object = {hw}"),
            "Equalizer",
        ),
        Direction::Mic => (
            format!(
                "node.name = \"{MIC_STREAM}\" node.description = \"Equalizer microphone input\" node.passive = true target.object = {hw}"
            ),
            format!("node.name = \"{SOURCE_NAME}\" node.description = \"Equalizer Microphone\" media.class = Audio/Source"),
            "Equalizer Microphone",
        ),
    };
    format!(
        "{{ node.description = \"{description}\" media.name = \"{description}\" \
         filter.graph = {{ nodes = [ {nodes} ] links = [ {links} ] \
         inputs = [ \"{first}:Input L\" \"{first}:Input R\" ] outputs = [ {outputs} ] {volumes}}} \
         audio.channels = 2 audio.position = [ FL FR ] \
         capture.props = {{ {capture} }} playback.props = {{ {playback} }} }}"
    )
}

#[derive(Clone)]
struct NodeInfo {
    name: String,
    description: String,
    class: String,
    serial: String,
    /// Whether the stream asked not to be sent anywhere else (`node.dont-fallback`). The
    /// registry doesn't announce that property, so the flag is set from the node's full
    /// properties by `watch_stream`; it's shared so that doesn't need `Inner`.
    dont_fallback: Rc<Cell<bool>>,
    /// What WirePlumber files a stream's remembered settings under (`restore_key`). Also
    /// only in the full properties, so it's set by `watch_stream`, and shared like the flag.
    key: Rc<RefCell<Option<String>>>,
    /// The device it belongs to, such as a sound card or Bluetooth headphones.
    device: Option<u32>,
}

/// The key WirePlumber files a stream's remembered settings, its target among them, under
/// (`formKey` in its `state-stream.lua`): a notification by its role, any other stream by the
/// first of its application id, application name, media name and node name.
fn restore_key(class: &str, prop: impl Fn(&str) -> Option<String>) -> Option<String> {
    let class = class.strip_prefix("Stream/")?;
    if prop("media.role").as_deref() == Some("Notification") {
        return Some(format!("{class}:media.role:Notification"));
    }
    ["application.id", "application.name", "media.name", "node.name"]
        .iter()
        .find_map(|k| prop(k).map(|v| format!("{class}:{k}:{v}")))
}

/// Whether a stream just got, from WirePlumber's memory, a target that a stream of the same
/// key left behind: it ended while it was being moved to `left[key]`, before the app could
/// let go of it, and WirePlumber saved that target for the key. Only that exact target is
/// taken back: a device someone picked for the application is something else.
fn leftover_target(left: &HashMap<String, String>, key: &str, restored_to: &str) -> bool {
    left.get(key).is_some_and(|device| device == restored_to)
}

/// The real device a chain should use, from those there are now (in the order they're
/// listed): the chosen one, or another one of the same device; otherwise the default
/// from before Equalizer, or another one of its device; otherwise the current defaults;
/// otherwise the first. Bluetooth headphones replace their output with another when they
/// switch to their headset profile and back, and the other may not have the same name.
fn pick_device(
    devices: &[(String, Option<u32>)],
    wanted: Option<&str>,
    previous: Option<&str>,
    defaults: [Option<&str>; 2],
    device_of: &HashMap<String, u32>,
) -> Option<String> {
    pick_device_rule(devices, wanted, previous, defaults, device_of).map(|(name, _)| name)
}

/// `pick_device`, and which rule chose the device (for the trace).
fn pick_device_rule(
    devices: &[(String, Option<u32>)],
    wanted: Option<&str>,
    previous: Option<&str>,
    defaults: [Option<&str>; 2],
    device_of: &HashMap<String, u32>,
) -> Option<(String, &'static str)> {
    let exists = |n: &str| devices.iter().any(|(d, _)| d == n);
    let same_device = |n: &str| {
        let device = device_of.get(n)?;
        devices
            .iter()
            .find(|(_, d)| d.as_ref() == Some(device))
            .map(|(name, _)| name.clone())
    };
    [(wanted, "the chosen device"), (previous, "the default from before Equalizer")]
        .into_iter()
        .find_map(|(n, what)| {
            let n = n?;
            if exists(n) {
                Some((n.to_string(), what))
            } else {
                same_device(n).map(|name| (name, "another output of the same device as the chosen or previous one"))
            }
        })
        .or_else(|| {
            defaults
                .into_iter()
                .flatten()
                .find(|n| exists(n))
                .map(|n| (n.to_string(), "the desktop's default"))
        })
        .or_else(|| devices.first().map(|(n, _)| (n.clone(), "the first device listed")))
}

struct LinkEnds {
    input: u32,
    output: u32,
}

/// The progress of streams leaving an output that's turning off.
struct Drain {
    limit: Instant,
    left_at: Option<Instant>,
}

impl Drain {
    fn new(now: Instant) -> Self {
        Self {
            limit: now + DRAIN_TIMEOUT,
            left_at: None,
        }
    }

    /// Whether the output can be removed yet.
    fn ready(&mut self, now: Instant, in_use: bool) -> bool {
        if now >= self.limit {
            return true;
        }
        if in_use {
            self.left_at = None;
            return false;
        }
        now >= *self.left_at.get_or_insert(now) + DRAIN_SETTLE
    }
}

/// How close two volumes must be to count as the same, in dB.
const SAME_DB: f32 = 0.05;
/// How close the real device's volume must be to one just sent to it to count as that
/// change coming back. Hardware mixers round to their own steps.
const ECHO_DB: f32 = 0.75;
/// How long a volume sent to the real device is waited for.
const ECHO_WAIT: Duration = Duration::from_millis(1500);
/// How long after a volume is sent to the real device it may still report the volume it
/// had before. Bluetooth headphones do, within 11 ms of the change on real ones. Kept
/// short because the desktop and the headphones step by the same amounts: a button press
/// right after the volume keys often goes back to exactly the volume before.
const STALE_WAIT: Duration = Duration::from_millis(100);
/// How close a report must be to the volume the device had before to count as that volume
/// reported once more. As tight as `SAME_DB`: a stale report is the old volume exactly.
const STALE_DB: f32 = SAME_DB;

/// A volume as PipeWire's Props carry it: a linear gain per channel, and mute.
#[derive(Clone, Debug, PartialEq)]
struct Volume {
    channels: Vec<f32>,
    mute: bool,
}

impl Volume {
    /// The same volume for `n` channels. When the counts differ, every channel gets the
    /// loudest one.
    fn for_channels(&self, n: usize) -> Volume {
        let channels = if self.channels.len() == n {
            self.channels.clone()
        } else {
            vec![self.channels.iter().copied().fold(0.0f32, f32::max); n.max(1)]
        };
        Volume { channels, mute: self.mute }
    }

    /// Whether the two sound the same: the same mute, and each channel within `db`.
    fn close(&self, other: &Volume, db: f32) -> bool {
        let level = |v: f32| if v > 1e-5 { 20.0 * v.log10() } else { -100.0 };
        self.mute == other.mute
            && self.channels.len() == other.channels.len()
            && self
                .channels
                .iter()
                .zip(&other.channels)
                .all(|(a, b)| (level(*a) - level(*b)).abs() <= db)
    }

    /// The gain, per channel, that undoes this volume. Silence stays silence.
    fn undo(&self) -> [f32; 2] {
        let v = self.for_channels(2).channels;
        let gain = |x: f32| if self.mute || x.is_nan() || x <= 0.0 { 0.0 } else { 1.0 / x };
        [gain(v[0]), gain(v[1])]
    }
}

/// The volume, and the volume of the monitor, in a node's Props.
fn props_volumes(props: &Value) -> (Option<Volume>, Option<Volume>) {
    let Value::Object(obj) = props else { return (None, None) };
    let (mut volume, mut mute, mut monitor, mut monitor_mute) = (None, false, None, false);
    for p in &obj.properties {
        match (p.key, &p.value) {
            (spa_sys::SPA_PROP_channelVolumes, Value::ValueArray(ValueArray::Float(v))) if !v.is_empty() => volume = Some(v.clone()),
            (spa_sys::SPA_PROP_mute, Value::Bool(m)) => mute = *m,
            (spa_sys::SPA_PROP_monitorVolumes, Value::ValueArray(ValueArray::Float(v))) if !v.is_empty() => monitor = Some(v.clone()),
            (spa_sys::SPA_PROP_monitorMute, Value::Bool(m)) => monitor_mute = *m,
            _ => {}
        }
    }
    (
        volume.map(|channels| Volume { channels, mute }),
        monitor.map(|channels| Volume {
            channels,
            mute: monitor_mute,
        }),
    )
}

fn prop(key: u32, value: Value) -> Property {
    Property {
        key,
        flags: PropertyFlags::empty(),
        value,
    }
}

/// Props that set a volume. Inside a Route, they carry the Route's id.
fn volume_props(v: &Volume, id: spa::param::ParamType) -> Value {
    Value::Object(Object {
        type_: spa::utils::SpaTypes::ObjectParamProps.as_raw(),
        id: id.as_raw(),
        properties: vec![
            prop(
                spa_sys::SPA_PROP_channelVolumes,
                Value::ValueArray(ValueArray::Float(v.channels.clone())),
            ),
            prop(spa_sys::SPA_PROP_mute, Value::Bool(v.mute)),
        ],
    })
}

/// Sets a device's volume on its active route, as the desktop's own volume control
/// does, so that its hardware mixer is used and the volume is remembered.
fn route_volume(route: &Route, v: &Volume) -> Value {
    Value::Object(Object {
        type_: spa::utils::SpaTypes::ObjectParamRoute.as_raw(),
        id: spa::param::ParamType::Route.as_raw(),
        properties: vec![
            prop(spa_sys::SPA_PARAM_ROUTE_index, Value::Int(route.index)),
            prop(spa_sys::SPA_PARAM_ROUTE_device, Value::Int(route.device)),
            prop(spa_sys::SPA_PARAM_ROUTE_props, volume_props(v, spa::param::ParamType::Route)),
            prop(spa_sys::SPA_PARAM_ROUTE_save, Value::Bool(true)),
        ],
    })
}

/// The volume in a route's props.
fn route_props_volume(value: &Value) -> Option<Volume> {
    let Value::Object(obj) = value else { return None };
    let props = obj.properties.iter().find(|p| p.key == spa_sys::SPA_PARAM_ROUTE_props)?;
    props_volumes(&props.value).0
}

/// A route's index, its device, and whether it's an output.
fn route_of(value: &Value) -> Option<(i32, i32, bool)> {
    let Value::Object(obj) = value else { return None };
    let (mut index, mut device, mut output) = (None, None, false);
    for p in &obj.properties {
        match (p.key, &p.value) {
            (spa_sys::SPA_PARAM_ROUTE_index, Value::Int(i)) => index = Some(*i),
            (spa_sys::SPA_PARAM_ROUTE_device, Value::Int(d)) => device = Some(*d),
            (spa_sys::SPA_PARAM_ROUTE_direction, Value::Id(d)) => output = d.0 == spa_sys::SPA_DIRECTION_OUTPUT,
            _ => {}
        }
    }
    Some((index?, device?, output))
}

fn send_param(value: &Value, send: impl FnOnce(&Pod)) {
    match PodSerializer::serialize(std::io::Cursor::new(Vec::new()), value) {
        Ok((bytes, _)) => {
            if let Some(pod) = Pod::from_bytes(&bytes.into_inner()) {
                send(pod);
            }
        }
        Err(e) => eprintln!("equalizer: couldn't encode a volume: {e:?}"),
    }
}

fn set_volume(node: &Node, v: &Volume) {
    send_param(&volume_props(v, spa::param::ParamType::Props), |pod| {
        node.set_param(spa::param::ParamType::Props, 0, pod)
    });
}

/// Props that set Equalizer's own output volume, which must never be applied to the
/// sound. Filter-chain normally adds the soft volumes that keep it out, but only when
/// the volume changes: given the volume it already has, it passes the volume on without
/// them, and the volume is then applied before the effects (PipeWire 1.6.11). So they
/// go along every time, as filter-chain would set them: full, or silent when muted.
fn own_volume_props(v: &Volume) -> Value {
    let Value::Object(mut obj) = volume_props(v, spa::param::ParamType::Props) else {
        unreachable!("volume_props makes an object")
    };
    let soft = v.channels.iter().map(|&c| if v.mute || c == 0.0 { 0.0 } else { 1.0 }).collect();
    obj.properties
        .push(prop(spa_sys::SPA_PROP_softVolumes, Value::ValueArray(ValueArray::Float(soft))));
    obj.properties.push(prop(spa_sys::SPA_PROP_softMute, Value::Bool(v.mute)));
    Value::Object(obj)
}

/// A volume sent to the real device, to recognize it coming back.
struct Sent {
    volume: Volume,
    /// The device's volume before, which it may still report for a moment.
    before: Volume,
    at: Instant,
    /// Whether this volume has stopped being the one the device is expected to have: it
    /// has reported it back, or it has reported another change since. (It still counts as
    /// an echo for a while after that, and so does the volume before it: the device may
    /// report the old volume once more *after* the new one, so a report doesn't end that.)
    settled: bool,
    /// Whether the device has reported it.
    back: bool,
}

/// Whether a volume the real device reports is only the result of volumes sent to it:
/// one of them coming back, perhaps rounded to the device's steps, or the volume it had
/// before, reported once more just after.
#[cfg(test)]
fn is_echo(sent: &VecDeque<Sent>, v: &Volume, now: Instant) -> bool {
    echo_kind(sent, v, now).is_some()
}

/// Which kind of echo a reported volume is, if it is one. A volume sent coming back wins
/// over the volume before, so the trace shows the second only when nothing else explains it.
fn echo_kind(sent: &VecDeque<Sent>, v: &Volume, now: Instant) -> Option<Echo> {
    if sent.iter().any(|s| s.volume.close(v, ECHO_DB)) {
        Some(Echo::Sent)
    } else if sent
        .iter()
        .any(|s| now.duration_since(s.at) < STALE_WAIT && s.before.close(v, STALE_DB))
    {
        Some(Echo::Before)
    } else {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Echo {
    /// A volume sent to the device coming back, perhaps rounded to its steps.
    Sent,
    /// The volume the device had before, reported once more.
    Before,
}

struct Route {
    index: i32,
    device: i32,
}

/// The real output while the Output chain is on. Its volume is the only one that
/// changes the sound: Equalizer's device shows it and passes changes on to it.
struct RealOutput {
    name: String,
    /// The node this follows. A device that goes and comes back under its name is a new
    /// node, and this one is dead.
    id: u32,
    /// Declared before the proxies they listen to, so they're dropped first.
    _node_listener: pw::node::NodeListener,
    _device_listener: Option<pw::device::DeviceListener>,
    node: Node,
    device: Option<pw::device::Device>,
    card_device: Option<i32>,
    route: Option<Route>,
    /// The volume in the node's own Props.
    volume: Option<Volume>,
    /// The volume of the card's active route.
    route_volume: Option<Volume>,
    /// Whether this is a sound card's node with routes, whose volume is the active
    /// route's, as desktops read it. The node's own can be wrong: one made when plugging
    /// in headphones switches the card's profile says 100% until the first change, though
    /// the card has the remembered volume (PipeWire 1.6.11).
    by_route: bool,
    monitor: Option<Volume>,
    /// Whether the device's monitor is also turned down with its volume
    /// (`monitor.channel-volumes`). ALSA devices don't do that, null sinks do.
    monitor_follows_volume: bool,
}

impl RealOutput {
    /// The device's volume, if it's known yet.
    fn volume(&self) -> Option<&Volume> {
        if self.by_route {
            self.route_volume.as_ref()
        } else {
            self.volume.as_ref()
        }
    }

    /// The gain the monitor applies, which the post meter undoes.
    fn monitor_gain(&self) -> Option<Volume> {
        monitor_gain(self.volume.as_ref(), self.monitor.as_ref(), self.monitor_follows_volume)
    }
}

/// A device's monitor applies its `monitorVolumes`, times its volume when the monitor
/// follows the volume.
fn monitor_gain(volume: Option<&Volume>, monitor: Option<&Volume>, follows_volume: bool) -> Option<Volume> {
    let mut m = monitor?.clone();
    if follows_volume && let Some(v) = volume {
        let v = v.for_channels(m.channels.len());
        for (a, b) in m.channels.iter_mut().zip(&v.channels) {
            *a *= b;
        }
        m.mute |= v.mute;
    }
    Some(m)
}

/// Whether the real output being followed is the one wanted, on the node it has now. The
/// name alone isn't enough: WirePlumber restarting, or a card changing profile, removes a
/// device and brings it back under the same name as a new node. What's sent to the old
/// one gets "unknown resource" and is lost, so the volume stops reaching the device.
fn real_output_is_current(bound: Option<(&str, u32)>, want: Option<&str>, id_now: Option<u32>) -> bool {
    match (bound, want) {
        (None, None) => true,
        (Some((name, id)), Some(want)) => name == want && id_now == Some(id),
        _ => false,
    }
}

/// The default device to hand back, if it still exists. WirePlumber remembers every
/// default it's been given, including our virtual device. So if it were given a device
/// that's gone, it could fall back on ours, and streams would have no reason to leave.
fn hand_back_device(previous: Option<&str>, devices: &[Device]) -> Option<String> {
    previous.filter(|p| devices.iter().any(|d| d.name == *p)).map(str::to_owned)
}

/// The streams on a device that should be moved off it. A stream told to have no
/// fallback is left alone, as it asked not to be sent anywhere else.
fn streams_to_move(links: &HashMap<u32, LinkEnds>, nodes: &HashMap<u32, NodeInfo>, device: u32) -> Vec<u32> {
    let mut streams: Vec<u32> = links
        .values()
        .filter(|link| link.input == device)
        .map(|link| link.output)
        .filter(|id| {
            nodes
                .get(id)
                .is_some_and(|n| n.class.starts_with("Stream/Output") && !n.dont_fallback.get())
        })
        .collect();
    streams.sort_unstable();
    streams.dedup();
    streams
}

/// Whether anything is still linked into the device that has to leave before it can be
/// removed. A stream that asked for no fallback stays, and goes with the device, as it
/// asked: waiting for it would only run out the clock.
fn must_leave(links: &HashMap<u32, LinkEnds>, nodes: &HashMap<u32, NodeInfo>, device: u32) -> bool {
    links.values().any(|link| {
        link.input == device
            && !nodes
                .get(&link.output)
                .is_some_and(|n| n.class.starts_with("Stream/Output") && n.dont_fallback.get())
    })
}

/// Watches a filter-chain module, which removes itself when its device is destroyed by
/// another program or its connection to PipeWire breaks. The app's pointer to it is
/// then no longer usable.
struct ModuleWatch {
    hook: spa_sys::spa_hook,
    /// Set once the module is being destroyed, by the app or by itself.
    gone: Cell<bool>,
    /// Set when the app destroys the module, so that isn't reported.
    expected: Cell<bool>,
    dir: Direction,
    events: async_channel::Sender<Event>,
}

static MODULE_EVENTS: pw_sys::pw_impl_module_events = pw_sys::pw_impl_module_events {
    version: pw_sys::PW_VERSION_IMPL_MODULE_EVENTS,
    destroy: Some(module_destroyed),
    free: None,
    initialized: None,
    registered: None,
};

unsafe extern "C" fn module_destroyed(data: *mut std::ffi::c_void) {
    // SAFETY: `data` is the watch given to pw_impl_module_add_listener in `watch_module`,
    // which stays allocated until `Inner::unload` frees it, after the module has gone.
    let watch = unsafe { &*data.cast::<ModuleWatch>() };
    watch.gone.set(true);
    trace!(
        "module: the {} chain's module is gone, expected: {}",
        own(watch.dir as usize),
        watch.expected.get()
    );
    if !watch.expected.get() {
        let what = match watch.dir {
            Direction::Output => "device",
            Direction::Mic => "microphone",
        };
        let message = format!("PipeWire removed Equalizer's {what}, so it's off now");
        let _ = watch.events.try_send(Event::Error(message));
        let _ = watch.events.try_send(Event::TurnedOffExternally(watch.dir));
    }
}

/// Starts watching a module that was just loaded. The result is freed in `Inner::unload`.
fn watch_module(module: *mut pw_sys::pw_impl_module, dir: Direction, events: async_channel::Sender<Event>) -> *mut ModuleWatch {
    let watch = Box::into_raw(Box::new(ModuleWatch {
        // SAFETY: a hook is plain data that starts out zeroed, as in C.
        hook: unsafe { std::mem::zeroed() },
        gone: Cell::new(false),
        expected: Cell::new(false),
        dir,
        events,
    }));
    // SAFETY: the module is live, the events are static, and the watch is on the heap,
    // so the hook keeps its address for as long as the module refers to it.
    unsafe { pw_sys::pw_impl_module_add_listener(module, &raw mut (*watch).hook, &raw const MODULE_EVENTS, watch.cast()) };
    watch
}

struct Chain {
    module: *mut pw_sys::pw_impl_module,
    /// Set whenever `module` is: says whether the module has removed itself.
    watch: *mut ModuleWatch,
    wanted: Option<String>,
    hw: Option<String>,
    /// Watches the virtual device's volume. Declared before `control`, so that it's
    /// dropped first: it unhooks itself from the node.
    volume_listener: Option<pw::node::NodeListener>,
    control: Option<Node>,
    /// What the post meter needs, per channel, to undo the volume in what it records:
    /// the virtual microphone's, or the real output's monitor.
    gain: [f32; 2],
    claim_default: bool,
    previous_default: Option<String>,
    /// Set while turning off, until the streams have left.
    draining: Option<Drain>,
    /// Streams sent to a real device while turning off, to let go of afterward.
    pinned: Vec<u32>,
    /// The device `pinned` were sent to.
    pinned_to: Option<String>,
    /// Settings that arrived before the plugin chain finished starting.
    pending: Vec<(String, f32)>,
}

impl Chain {
    fn new() -> Self {
        Self {
            module: std::ptr::null_mut(),
            watch: std::ptr::null_mut(),
            wanted: None,
            hw: None,
            volume_listener: None,
            control: None,
            gain: [1.0; 2],
            claim_default: false,
            previous_default: None,
            draining: None,
            pinned: vec![],
            pinned_to: None,
            pending: vec![],
        }
    }

    fn on(&self) -> bool {
        !self.module.is_null()
    }

    /// Whether the module removed itself, leaving the chain to be cleared by `Inner::unload`.
    fn module_gone(&self) -> bool {
        // SAFETY: a watch that isn't null is live until `Inner::unload` frees it.
        !self.watch.is_null() && unsafe { (*self.watch).gone.get() }
    }
}

struct Meter {
    /// Declared before the stream it listens to, so it's dropped first: dropping it unhooks
    /// it from the stream, which writes into the stream's memory. The other way round
    /// that's a write into freed memory (found by AddressSanitizer, tests/asan.py).
    _listener: pw::stream::StreamListener<MeterData>,
    stream: pw::stream::StreamRc,
}

struct MeterData {
    analyzer: Arc<Mutex<Analyzer>>,
    format: spa::param::audio::AudioInfoRaw,
    buf: Vec<f32>,
}

struct Inner {
    nodes: HashMap<u32, NodeInfo>,
    /// Every link in the graph, by id.
    links: HashMap<u32, LinkEnds>,
    quitting: bool,
    chains: [Chain; 2],
    metadata: Option<Metadata>,
    meta_listener: Option<MetadataListener>,
    configured: [Option<String>; 2],
    effective: [Option<String>; 2],
    metering: Option<Direction>,
    meters: Vec<Meter>,
    last_devices: (Vec<Device>, Vec<Device>, [bool; 2]),
    /// The device each real node belongs to, by node name, kept after the node goes,
    /// to find another node of the same device.
    device_of: HashMap<String, u32>,
    /// Watches every microphone's full properties, by node id: the registry doesn't
    /// pass on the one that marks WirePlumber's stand-in.
    source_props: HashMap<u32, (pw::node::NodeListener, Node)>,
    /// The same for every stream playing, for `node.dont-fallback`, by node id.
    stream_props: HashMap<u32, (pw::node::NodeListener, Node)>,
    /// The chains' own streams to the real devices, by node id (see `StreamState`).
    chain_streams: HashMap<u32, (pw::node::NodeListener, Node, Rc<RefCell<StreamState>>)>,
    /// Streams that ended while they were pinned to a device, so before the app could let
    /// go of them: WirePlumber keeps that target for their key (`restore_key`), and sends
    /// the next stream with it there, past the app. Key to device name, until one is put right.
    left_pinned: HashMap<String, String>,
    /// The target WirePlumber last set on each stream (`target.object`: a device's serial).
    restored: HashMap<u32, String>,
    /// WirePlumber's stand-in microphones for Bluetooth headphones playing music, by
    /// node id (`bluez5.loopback`). They only work once an app records and the
    /// headphones switch to their headset profile. Headphones that don't need to
    /// switch, such as LE Audio ones, have none.
    stand_ins: HashSet<u32>,
    registry: pw::registry::RegistryRc,
    post: Arc<Mutex<Analyzer>>,
    real: Option<RealOutput>,
    /// Keeps Equalizer's output volume and the real device's the same.
    sync: VolumeSync,
}

const DEFAULT_KEYS: [&str; 2] = ["default.configured.audio.sink", "default.configured.audio.source"];
const EFFECTIVE_KEYS: [&str; 2] = ["default.audio.sink", "default.audio.source"];

fn own(dir: usize) -> &'static str {
    if dir == 0 { SINK_NAME } else { SOURCE_NAME }
}

/// Virtual devices count too: people often route through them on purpose.
fn device_class(dir: usize, class: &str) -> bool {
    match dir {
        0 => class == "Audio/Sink",
        _ => class == "Audio/Source" || class == "Audio/Source/Virtual",
    }
}

const fn libc_enoent() -> i32 {
    2
}

/// The error PipeWire's core reports when its server has gone away.
const fn libc_epipe() -> i32 {
    32
}

fn name_json(v: Option<&str>) -> Option<String> {
    let parsed: serde_json::Value = serde_json::from_str(v?).ok()?;
    parsed.get("name")?.as_str().map(str::to_owned)
}

fn default_device_json(name: &str) -> String {
    serde_json::json!({ "name": name }).to_string()
}

impl Inner {
    fn devices(&self, dir: usize) -> Vec<Device> {
        let mut v: Vec<Device> = self
            .nodes
            .values()
            .filter(|n| device_class(dir, &n.class) && n.name != own(dir))
            .map(|n| Device {
                name: n.name.clone(),
                description: n.description.clone(),
            })
            .collect();
        v.sort_by(|a, b| a.description.cmp(&b.description));
        v
    }

    /// This direction's real devices, in the order they're listed, with the device each
    /// belongs to.
    fn candidates(&self, dir: usize) -> Vec<(String, Option<u32>)> {
        self.devices(dir)
            .into_iter()
            .map(|d| {
                let device = self.nodes.values().find(|n| n.name == d.name).and_then(|n| n.device);
                (d.name, device)
            })
            .collect()
    }

    /// The real device a chain should use (see `pick_device`).
    fn resolve_hw(&self, dir: usize) -> Option<String> {
        self.resolve_hw_rule(dir).map(|(name, _)| name)
    }

    /// `resolve_hw`, and the rule that chose the device.
    fn resolve_hw_rule(&self, dir: usize) -> Option<(String, &'static str)> {
        let c = &self.chains[dir];
        pick_device_rule(
            &self.candidates(dir),
            c.wanted.as_deref(),
            c.previous_default.as_deref(),
            [self.configured[dir].as_deref(), self.effective[dir].as_deref()],
            &self.device_of,
        )
    }

    /// The real device a chain uses, or would use if it were turned on now.
    fn device_in_use(&self, dir: usize) -> Option<String> {
        let c = &self.chains[dir];
        if c.on() {
            return c.hw.clone();
        }
        pick_device(
            &self.candidates(dir),
            c.wanted.as_deref(),
            None,
            [self.configured[dir].as_deref(), self.effective[dir].as_deref()],
            &self.device_of,
        )
    }

    /// Whether each direction uses, or would use when turned on, a stand-in microphone.
    fn headset_switch(&self) -> [bool; 2] {
        [0, 1].map(|d| {
            self.device_in_use(d)
                .is_some_and(|name| self.nodes.iter().any(|(id, n)| n.name == name && self.stand_ins.contains(id)))
        })
    }

    fn set_default(&self, dir: usize, name: Option<&str>) {
        trace!("default: setting the {} default to {name:?}", own(dir));
        if let Some(m) = &self.metadata {
            match name {
                Some(n) => m.set_property(0, DEFAULT_KEYS[dir], Some("Spa:String:JSON"), Some(&default_device_json(n))),
                None => m.set_property(0, DEFAULT_KEYS[dir], None, None),
            }
        }
    }

    /// The gain the post meter needs for what it's measuring now. With the chain off or
    /// draining, sound reaches the device without passing through the virtual one.
    fn post_gain(&self) -> [f32; 2] {
        let Some(dir) = self.metering else { return [1.0; 2] };
        let c = &self.chains[dir as usize];
        if c.on() && c.draining.is_none() { c.gain } else { [1.0; 2] }
    }

    /// The post meter records the real device's monitor, which some devices turn down
    /// with their volume. Undoing it shows only what the effects do.
    fn update_post_gain(&mut self) {
        let gain = self.real.as_ref().and_then(RealOutput::monitor_gain).map_or([1.0; 2], |m| m.undo());
        self.chains[0].gain = gain;
        if let Ok(mut a) = self.post.lock() {
            a.gain = self.post_gain();
        }
    }

    /// Shows a change to the real device's volume, made anywhere, on Equalizer's output.
    fn follow_real(&mut self) {
        let volume = self.real.as_ref().and_then(RealOutput::volume);
        let action = self.sync.device_reported(volume, self.chains[0].control.is_some(), Instant::now());
        self.act(action);
    }

    /// Passes a change to Equalizer's output volume on to the real device.
    fn forward_volume(&mut self, v: Volume) {
        let device = match &self.real {
            None => RealDevice::Absent,
            Some(r) => r.volume().map_or(RealDevice::NoVolume, RealDevice::Volume),
        };
        let action = self.sync.sink_reported(v, device, self.chains[0].control.is_some(), Instant::now());
        self.act(action);
    }

    /// Does what `VolumeSync` asked for.
    fn act(&self, action: Option<Action>) {
        match action {
            None => {}
            Some(Action::ShowOnSink(v)) => {
                if let Some(node) = &self.chains[0].control {
                    send_param(&own_volume_props(&v), |pod| node.set_param(spa::param::ParamType::Props, 0, pod));
                }
            }
            Some(Action::SetDevice(out)) => {
                let Some(real) = &self.real else { return };
                match (&real.device, &real.route) {
                    (Some(device), Some(route)) => send_param(&route_volume(route, &out), |pod| {
                        device.set_param(spa::param::ParamType::Route, 0, pod)
                    }),
                    _ => set_volume(&real.node, &out),
                }
            }
        }
    }

    fn node_id(&self, name: &str) -> Option<u32> {
        self.nodes.iter().find(|(_, n)| n.name == name).map(|(id, _)| *id)
    }

    /// Moves a running chain to another real device without restarting it.
    /// Moves a running chain to the real device it should use now. Returns whether it moved.
    fn retarget(&mut self, dir: usize) -> bool {
        if !self.chains[dir].on() {
            return false;
        }
        let Some((hw, rule)) = self.resolve_hw_rule(dir) else {
            return false;
        };
        if self.chains[dir].hw.as_deref() == Some(&hw) {
            return false;
        }
        trace!("device: {} should use {hw}: {rule}", own(dir));
        if self.point_at(dir, &hw) {
            trace!("device: {} moves from {:?} to {hw}", own(dir), self.chains[dir].hw);
            self.chains[dir].hw = Some(hw);
            return true;
        }
        false
    }

    /// Tells WirePlumber, through the default metadata, that this chain's output goes to the
    /// device called `hw`. Returns whether it could: the device and the stream must be listed.
    fn point_at(&self, dir: usize, hw: &str) -> bool {
        let stream = if dir == 0 { OUT_STREAM } else { MIC_STREAM };
        let serial = self.nodes.values().find(|n| n.name == hw).map(|n| n.serial.as_str());
        let (Some(id), Some(serial), Some(m)) = (self.node_id(stream), serial, &self.metadata) else {
            return false;
        };
        m.set_property(id, "target.object", Some("Spa:Id"), Some(serial));
        true
    }

    /// Says again where a running chain's output goes, when what WirePlumber was told
    /// is gone. A restart of WirePlumber forgets its metadata and removes the devices it
    /// owns, which come back under the same name with a new node and serial. The chain
    /// still names that device, so `retarget` finds nothing to change, and the stream is
    /// left with a target that no longer exists.
    fn reassert_target(&self, dir: usize, why: &str) {
        let chain = &self.chains[dir];
        if !chain.on() || chain.draining.is_some() {
            return;
        }
        let Some(hw) = chain.hw.as_deref() else { return };
        if self.point_at(dir, hw) {
            trace!("device: {} told again to use {hw}: {why}", own(dir));
        }
    }

    fn unload(&mut self, dir: usize) {
        let chain = &mut self.chains[dir];
        if !chain.on() {
            return;
        }
        trace!("module: unloading {}'s chain", own(dir));
        chain.volume_listener = None;
        chain.control = None;
        chain.gain = [1.0; 2];
        if dir == 0 {
            self.sync.sink_gone();
        }
        chain.pending.clear();
        chain.claim_default = false;
        chain.draining = None;
        if !chain.module_gone() {
            // SAFETY: the watch is live while the chain is on. The module pointer came
            // from pw_context_load_module, the module hasn't removed itself, and the
            // pointer is cleared here.
            unsafe {
                (*chain.watch).expected.set(true);
                pw_sys::pw_impl_module_destroy(chain.module);
            }
        }
        // SAFETY: the watch came from Box::into_raw in `watch_module`. The module is
        // gone either way, and dropped its hook as it went, so nothing refers to it.
        drop(unsafe { Box::from_raw(chain.watch) });
        chain.watch = std::ptr::null_mut();
        chain.module = std::ptr::null_mut();
        chain.hw = None;
        // Only now, as until the device is gone they could go straight back to it.
        self.unpin_streams(dir);
    }

    /// Whether any streams are still playing into this chain's virtual device.
    fn in_use(&self, dir: usize) -> bool {
        self.node_id(own(dir)).is_some_and(|id| must_leave(&self.links, &self.nodes, id))
    }

    /// Sends the streams on this chain's virtual device to a real one. Handing back the
    /// default isn't enough, because a stream won't follow it if it has its own target,
    /// or if WirePlumber doesn't choose a new default until our device is gone.
    fn pin_streams(&mut self, dir: usize, destination: Option<&str>) {
        let serial = destination
            .and_then(|name| self.nodes.values().find(|n| n.name == name))
            .map(|n| n.serial.as_str())
            .filter(|serial| !serial.is_empty());
        let (Some(serial), Some(device), Some(metadata)) = (serial, self.node_id(own(dir)), &self.metadata) else {
            return;
        };
        let streams = streams_to_move(&self.links, &self.nodes, device);
        for id in &streams {
            trace!(
                "streams: pinning stream {id} ({}) to {}, which the app thinks {} dont-fallback",
                self.nodes.get(id).map_or("?", |n| n.name.as_str()),
                destination.unwrap_or("?"),
                if self.nodes.get(id).is_some_and(|n| n.dont_fallback.get()) {
                    "has"
                } else {
                    "doesn't have"
                }
            );
            metadata.set_property(*id, "target.object", Some("Spa:Id"), Some(serial));
        }
        self.chains[dir].pinned = streams;
        self.chains[dir].pinned_to = destination.map(str::to_string);
    }

    /// Notes that a stream ended while it was pinned: the app can't let go of it any more,
    /// and WirePlumber keeps the target it was given for its key.
    fn note_pinned_ended(&mut self, id: u32, key: Option<String>) {
        for chain in &mut self.chains {
            let Some(at) = chain.pinned.iter().position(|&p| p == id) else {
                continue;
            };
            chain.pinned.remove(at);
            if let (Some(key), Some(to)) = (key.clone(), chain.pinned_to.clone()) {
                trace!("streams: stream {id} ({key}) ended while pinned to {to}: its target is left in WirePlumber");
                self.left_pinned.insert(key, to);
            }
        }
    }

    /// Puts right a stream that WirePlumber has just sent to the device that a stream of
    /// its key left behind (`left_pinned`): the target is cleared, so it follows the default
    /// again, and WirePlumber forgets it. Needs the stream's key and its restored target,
    /// which arrive separately, so it's tried when either does. A stream the app pinned itself
    /// is left alone.
    fn heal(&mut self, id: u32) {
        let (Some(serial), Some(info)) = (self.restored.get(&id), self.nodes.get(&id)) else {
            return;
        };
        let Some(key) = info.key.borrow().clone() else { return };
        if self.chains.iter().any(|c| c.pinned.contains(&id)) {
            return;
        }
        let Some(to) = self.nodes.values().find(|n| n.serial == *serial).map(|n| n.name.clone()) else {
            return;
        };
        if !leftover_target(&self.left_pinned, &key, &to) {
            return;
        }
        trace!("streams: stream {id} ({key}) was sent to {to} by a target WirePlumber kept from one that ended while moved: clearing it");
        self.left_pinned.remove(&key);
        self.restored.remove(&id);
        if let Some(metadata) = &self.metadata {
            metadata.set_property(id, "target.object", None, None);
        }
    }

    /// Lets pinned streams follow the default device again. This also clears the target
    /// that WirePlumber remembers for them, so it won't be used the next time they play.
    fn unpin_streams(&mut self, dir: usize) {
        let streams = std::mem::take(&mut self.chains[dir].pinned);
        if let Some(metadata) = &self.metadata {
            for id in streams {
                metadata.set_property(id, "target.object", None, None);
            }
        }
    }

    /// Hands the default device back and stops the chain. Returns true if the output
    /// is draining, in which case `finish_drains` removes it once the streams have moved.
    ///
    /// WirePlumber pauses media players that are still linked to a sink when it's
    /// removed, which is meant for unplugged headphones. So the sink has to outlive
    /// the move. Nothing like that happens for sources, so they stop right away.
    fn stop(&mut self, dir: usize) -> bool {
        if !self.chains[dir].on() || self.chains[dir].draining.is_some() {
            return false;
        }
        // Only hand the default back if it's still ours.
        let default = if self.configured[dir].as_deref() == Some(own(dir)) {
            let previous = self.chains[dir].previous_default.as_deref();
            let device = hand_back_device(previous, &self.devices(dir));
            self.set_default(dir, device.as_deref());
            device
        } else {
            self.configured[dir].clone()
        };
        self.chains[dir].claim_default = false;
        if dir == 0 && self.chains[dir].control.is_some() && self.in_use(dir) {
            let destination = default.or_else(|| self.chains[dir].hw.clone());
            self.pin_streams(dir, destination.as_deref());
            self.chains[dir].draining = Some(Drain::new(Instant::now()));
            true
        } else {
            self.unload(dir);
            false
        }
    }
}

/// Keeps `flag` the same as the stream's `node.dont-fallback`, from the properties it
/// reports when it's bound and whenever they change.
fn watch_stream(
    node: &Node,
    id: u32,
    flag: Rc<Cell<bool>>,
    key: Rc<RefCell<Option<String>>>,
    key_known: pw::channel::Sender<u32>,
) -> pw::node::NodeListener {
    node.add_listener_local()
        .info(move |info| {
            // Only an event that carries the properties says anything about them.
            if !info.change_mask().contains(pw::node::NodeChangeMask::PROPS) {
                return;
            }
            if let Some(props) = info.props() {
                flag.set(matches!(props.get("node.dont-fallback"), Some("true" | "1")));
                let now = restore_key(props.get("media.class").unwrap_or_default(), |k| props.get(k).map(str::to_string));
                if *key.borrow() != now {
                    *key.borrow_mut() = now;
                    // The loop looks at the stream again: its restored target may be known already.
                    let _ = key_known.send(id);
                }
            }
        })
        .register()
}

/// What's known of one of the chains' own streams to a real device. When WirePlumber
/// restarts, such a stream can come back linked and running but with no audio format of
/// its own: it then plays (or records) silence, the graph looking as it should, until
/// the chain is loaded again. Seen on real hardware and with `tests/restart.py`, on
/// about one restart in five (PipeWire 1.6.11, WirePlumber 0.5.19).
#[derive(Default)]
struct StreamState {
    running: bool,
    format: bool,
    /// A look at it is booked.
    booked: bool,
    /// How many times in a row it's been suspended.
    tries: u32,
}

impl StreamState {
    fn stuck(&self) -> bool {
        self.running && !self.format
    }

    /// Takes in what the node said about itself, `None` for what it didn't mention.
    /// True when a look at it is to be booked: a healthy stream can be running for an
    /// instant before its format is heard of, so nothing is done at once.
    fn note(&mut self, running: Option<bool>, format: Option<bool>) -> bool {
        self.running = running.unwrap_or(self.running);
        self.format = format.unwrap_or(self.format);
        if self.running && self.format {
            self.tries = 0;
        }
        let book = self.stuck() && !self.booked && self.tries < UNSTICK_TRIES;
        self.booked |= book;
        book
    }

    /// The booked look. True when the stream is still stuck and is to be suspended, and
    /// then another look is booked, in case that changed nothing.
    fn look(&mut self) -> bool {
        self.booked = self.stuck() && self.tries < UNSTICK_TRIES;
        self.tries += u32::from(self.booked);
        self.booked
    }
}

/// Sends a stream's id back to the loop after `UNSTICK_WAIT`.
fn wake_later(wake: pw::channel::Sender<u32>, id: u32) {
    std::thread::spawn(move || {
        std::thread::sleep(UNSTICK_WAIT);
        let _ = wake.send(id);
    });
}

/// Keeps a chain stream's `StreamState` up to date, and has it looked at when it seems
/// stuck. A node has a format when its Format param can be read.
fn watch_chain_stream(node: &Node, id: u32, state: Rc<RefCell<StreamState>>, wake: pw::channel::Sender<u32>) -> pw::node::NodeListener {
    node.add_listener_local()
        .info(move |info| {
            let changed = info.change_mask();
            let running = changed
                .contains(NodeChangeMask::STATE)
                .then(|| matches!(info.state(), NodeState::Running));
            let format = changed.contains(NodeChangeMask::PARAMS).then(|| {
                info.params()
                    .iter()
                    .any(|p| p.id() == spa::param::ParamType::Format && p.flags().contains(ParamInfoFlags::READ))
            });
            if state.borrow_mut().note(running, format) {
                wake_later(wake.clone(), id);
            }
        })
        .register()
}

fn set_params(node: &Node, params: &[(String, f32)]) {
    let mut values = Vec::with_capacity(params.len() * 2);
    for (k, v) in params {
        values.push(Value::String(k.clone()));
        values.push(Value::Float(*v));
    }
    let value = Value::Object(Object {
        type_: spa::utils::SpaTypes::ObjectParamProps.as_raw(),
        id: spa::param::ParamType::Props.as_raw(),
        properties: vec![Property {
            key: spa_sys::SPA_PROP_params,
            flags: PropertyFlags::empty(),
            value: Value::Struct(values),
        }],
    });
    match PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &value) {
        Ok((bytes, _)) => {
            let bytes = bytes.into_inner();
            if let Some(pod) = Pod::from_bytes(&bytes) {
                node.set_param(spa::param::ParamType::Props, 0, pod);
            }
        }
        Err(e) => eprintln!("equalizer: couldn't encode settings: {e:?}"),
    }
}

fn bind_global<T: pw::proxy::ProxyT>(registry: &pw::registry::RegistryRc, id: u32, type_: pw::types::ObjectType) -> Result<T, pw::Error> {
    registry.bind(&GlobalObject {
        id,
        permissions: pw::permissions::PermissionFlags::empty(),
        type_,
        version: 0,
        props: None::<&DictRef>,
    })
}

/// Keeps `Inner::real` on the Output chain's real device while the chain is on.
fn track_real_output(inner: &Rc<RefCell<Inner>>) {
    let mut s = inner.borrow_mut();
    let chain = &s.chains[0];
    let want = if chain.on() && chain.draining.is_none() {
        chain.hw.clone()
    } else {
        None
    };
    let id_now = want.as_deref().and_then(|n| s.node_id(n));
    let bound = s.real.as_ref().map(|r| (r.name.as_str(), r.id));
    if real_output_is_current(bound, want.as_deref(), id_now) {
        return;
    }
    s.real = None;
    // A different device, or the same one come back as a new node: Equalizer's output
    // shows its volume before passing changes on.
    s.sync.device_changed();
    s.update_post_gain();
    let Some(name) = want else { return };
    let Some(id) = id_now else { return };
    let node: Node = match bind_global(&s.registry, id, pw::types::ObjectType::Node) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("equalizer: can't follow the volume of {name}: {e}");
            return;
        }
    };
    let (weak, weak2) = (Rc::downgrade(inner), Rc::downgrade(inner));
    let listener = node
        .add_listener_local()
        .info(move |info| {
            let Some(props) = info.props() else { return };
            // Later info events can leave it out, so only one that has it counts.
            if let Some(follows) = props.get("monitor.channel-volumes").map(|v| matches!(v, "true" | "1"))
                && let Some(inner) = weak2.upgrade()
                && let Ok(mut s) = inner.try_borrow_mut()
                && let Some(real) = s.real.as_mut()
            {
                real.monitor_follows_volume = follows;
                s.update_post_gain();
            }
            if let Some(routes) = props.get("device.routes")
                && props.get("device.api") == Some("alsa")
                && let Some(inner) = weak2.upgrade()
                && let Ok(mut s) = inner.try_borrow_mut()
                && let Some(real) = s.real.as_mut()
            {
                real.by_route = routes.parse::<u32>().is_ok_and(|n| n > 0);
            }
            let device = props.get("device.id").and_then(|v| v.parse().ok());
            let card_device = props.get("card.profile.device").and_then(|v| v.parse().ok());
            if let (Some(inner), Some(device), Some(card_device)) = (weak2.upgrade(), device, card_device) {
                bind_route(&inner, device, card_device);
            }
        })
        .param(move |_, id, _, _, param| {
            if id != spa::param::ParamType::Props {
                return;
            }
            let Some(param) = param else { return };
            let Ok((_, value)) = PodDeserializer::deserialize_any_from(param.as_bytes()) else {
                return;
            };
            let (volume, monitor) = props_volumes(&value);
            let Some(inner) = weak.upgrade() else { return };
            let Ok(mut s) = inner.try_borrow_mut() else { return };
            let Some(real) = s.real.as_mut() else { return };
            if monitor.is_some() {
                real.monitor = monitor;
            }
            if volume.is_some() {
                real.volume = volume;
            }
            let by_route = real.by_route;
            s.update_post_gain();
            if !by_route {
                s.follow_real();
            }
        })
        .register();
    node.subscribe_params(&[spa::param::ParamType::Props]);
    trace!("volume: following {name}'s node {id}");
    s.real = Some(RealOutput {
        name,
        id,
        _node_listener: listener,
        _device_listener: None,
        node,
        device: None,
        card_device: None,
        route: None,
        volume: None,
        route_volume: None,
        by_route: false,
        monitor: None,
        monitor_follows_volume: false,
    });
}

/// Finds the route the real output plays through, to set its volume there.
fn bind_route(inner: &Rc<RefCell<Inner>>, device_id: u32, card_device: i32) {
    let Ok(mut s) = inner.try_borrow_mut() else { return };
    let registry = s.registry.clone();
    let Some(real) = s.real.as_mut() else { return };
    if real.device.is_some() {
        return;
    }
    let device: pw::device::Device = match bind_global(&registry, device_id, pw::types::ObjectType::Device) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("equalizer: can't set the volume through the device: {e}");
            real.by_route = false;
            return;
        }
    };
    let (weak, weak2) = (Rc::downgrade(inner), Rc::downgrade(inner));
    let listener = device
        .add_listener_local()
        // The routes are asked for each time the device says its params changed, as
        // pipewire-pulse does. Subscribing to them brings only the first answer for a
        // sound card, whose device WirePlumber owns (PipeWire 1.6.11): a switch to
        // headphones went unnoticed, and the next volume change, sent to the old route,
        // switched the card back to it.
        .info(move |info| {
            if info.change_mask().contains(pw::device::DeviceChangeMask::PARAMS)
                && let Some(inner) = weak2.upgrade()
                && let Ok(s) = inner.try_borrow()
                && let Some(device) = s.real.as_ref().and_then(|r| r.device.as_ref())
            {
                device.enum_params(0, Some(spa::param::ParamType::Route), 0, u32::MAX);
            }
        })
        .param(move |_, id, _, _, param| {
            if id != spa::param::ParamType::Route {
                return;
            }
            let Some(param) = param else { return };
            let Ok((_, value)) = PodDeserializer::deserialize_any_from(param.as_bytes()) else {
                return;
            };
            let Some((index, device, output)) = route_of(&value) else { return };
            let Some(inner) = weak.upgrade() else { return };
            let Ok(mut s) = inner.try_borrow_mut() else { return };
            if let Some(real) = s.real.as_mut()
                && output
                && real.card_device == Some(device)
            {
                let before = real.route.replace(Route { index, device });
                real.route_volume = route_props_volume(&value);
                let by_route = real.by_route;
                let switched = before.is_some_and(|r| r.index != index);
                if switched {
                    trace!("volume: the real device switched to route {index}");
                    // Another port, with a volume of its own: as for another device.
                    s.sync.device_changed();
                }
                if switched || by_route {
                    s.follow_real();
                }
            }
        })
        .register();
    real.card_device = Some(card_device);
    real.device = Some(device);
    real._device_listener = Some(listener);
}

fn make_meter(
    core: &pw::core::CoreRc,
    target: &str,
    monitor: bool,
    passive: bool,
    label: &str,
    analyzer: Arc<Mutex<Analyzer>>,
) -> Result<Meter, pw::Error> {
    let mut props = properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "DSP",
        *pw::keys::NODE_NAME => format!("equalizer_meter_{label}"),
        "target.object" => target,
        "node.dont-reconnect" => "true",
        "node.dont-fallback" => "true",
        // A level meter, as pavucontrol's. WirePlumber doesn't count it as an app
        // recording: on its own it doesn't switch Bluetooth headphones to their headset
        // profile (the Microphone's chain doesn't either, being a filter), and doesn't
        // take part in role-based ducking.
        "stream.monitor" => "true",
    };
    if passive {
        props.insert("node.passive", "true");
    }
    if monitor {
        props.insert(*pw::keys::STREAM_CAPTURE_SINK, "true");
        // GNOME and KDE show every PulseAudio source output as an app using the
        // microphone, including one that records a speaker's monitor. pipewire-pulse
        // only lists Stream/Input/Audio nodes as source outputs, and WirePlumber still
        // links this class. A meter on the microphone keeps the usual class, as it
        // really does use it.
        props.insert(*pw::keys::MEDIA_CLASS, "Stream/Input/Audio/Internal");
    }
    let stream = pw::stream::StreamRc::new(core.clone(), "Equalizer meter", props)?;
    let data = MeterData {
        analyzer,
        format: Default::default(),
        buf: Vec::new(),
    };
    let listener = stream
        .add_local_listener_with_user_data(data)
        .param_changed(|_, d, id, param| {
            let Some(param) = param else { return };
            if id == spa::param::ParamType::Format.as_raw()
                && d.format.parse(param).is_ok()
                && d.format.rate() > 0
                && let Ok(mut a) = d.analyzer.lock()
            {
                a.rate = d.format.rate();
            }
        })
        .process(|stream, d| {
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            let Some(data) = buffer.datas_mut().first_mut() else { return };
            let (offset, size) = (data.chunk().offset() as usize, data.chunk().size() as usize);
            let Some(bytes) = data.data() else { return };
            let Some(bytes) = bytes.get(offset..offset + size) else { return };
            d.buf.clear();
            d.buf.extend(
                bytes
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])),
            );
            if let Ok(mut a) = d.analyzer.lock() {
                a.feed(&d.buf);
            }
        })
        .register()?;

    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::F32LE);
    info.set_channels(2);
    let mut position = [0u32; spa_sys::SPA_AUDIO_MAX_CHANNELS as usize];
    position[0] = spa_sys::SPA_AUDIO_CHANNEL_FL;
    position[1] = spa_sys::SPA_AUDIO_CHANNEL_FR;
    info.set_position(position);
    let value = Value::Object(Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    });
    let bytes = PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &value)
        .map_err(|_| pw::Error::CreationFailed)?
        .0
        .into_inner();
    let pod = Pod::from_bytes(&bytes).ok_or(pw::Error::CreationFailed)?;
    stream.connect(
        spa::utils::Direction::Input,
        None,
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut [pod],
    )?;
    Ok(Meter {
        stream,
        _listener: listener,
    })
}

/// The filter-chain module loads into this process, so the libpipewire the app runs
/// with is the one that counts.
fn warn_if_old_pipewire() {
    // SAFETY: returns a static string owned by libpipewire.
    let version = unsafe { std::ffi::CStr::from_ptr(pw::sys::pw_get_library_version()) }.to_string_lossy();
    if pipewire_older_than_minimum(&version) {
        let (a, b, c) = MIN_PIPEWIRE;
        eprintln!(
            "equalizer: PipeWire {version} is older than {a}.{b}.{c}, so the volume is applied before the effects instead of after them. Update PipeWire to fix this."
        );
    }
}

/// Whether a version like "1.6.10" is older than `MIN_PIPEWIRE`. One that can't be read
/// isn't counted as older, as the warning would then be a guess.
fn pipewire_older_than_minimum(version: &str) -> bool {
    let mut parts = version.split('.').map(|p| p.trim().parse::<u32>());
    match (parts.next(), parts.next(), parts.next()) {
        (Some(Ok(a)), Some(Ok(b)), Some(Ok(c))) => (a, b, c) < MIN_PIPEWIRE,
        _ => false,
    }
}

fn run(
    rx: pw::channel::Receiver<Cmd>,
    events: async_channel::Sender<Event>,
    pre: Arc<Mutex<Analyzer>>,
    post: Arc<Mutex<Analyzer>>,
) -> Result<(), pw::Error> {
    pw::init();
    warn_if_old_pipewire();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    // Inside Flatpak, only a "Manager" can route audio and change the default device.
    // On the context so that it also covers the filter-chain module's own connection.
    let context = pw::context::ContextRc::new(&mainloop, Some(properties! { "media.category" => "Manager" }))?;
    let core = context.connect_rc(None)?;
    let registry = core.get_registry_rc()?;

    trace!(
        "app: version {}, the volume before counts within {STALE_DB} dB for {} ms",
        env!("CARGO_PKG_VERSION"),
        STALE_WAIT.as_millis()
    );
    let inner = Rc::new(RefCell::new(Inner {
        nodes: HashMap::new(),
        links: HashMap::new(),
        quitting: false,
        chains: [Chain::new(), Chain::new()],
        metadata: None,
        meta_listener: None,
        configured: [None, None],
        effective: [None, None],
        metering: None,
        meters: vec![],
        last_devices: (vec![], vec![], [false; 2]),
        device_of: HashMap::new(),
        source_props: HashMap::new(),
        stream_props: HashMap::new(),
        chain_streams: HashMap::new(),
        left_pinned: HashMap::new(),
        restored: HashMap::new(),
        stand_ins: HashSet::new(),
        registry: registry.clone(),
        post: post.clone(),
        real: None,
        sync: VolumeSync::default(),
    }));

    // Rebuilds the meter streams to match the current state.
    let rebuild_meters: Rc<dyn Fn()> = {
        let (inner, core, pre, post) = (inner.clone(), core.clone(), pre.clone(), post.clone());
        Rc::new(move || {
            track_real_output(&inner);
            let mut s = inner.borrow_mut();
            for m in s.meters.drain(..) {
                let _ = m.stream.disconnect();
            }
            if let Ok(mut a) = pre.lock() {
                a.clear();
            }
            if let Ok(mut a) = post.lock() {
                a.clear();
                a.gain = s.post_gain();
            }
            let Some(dir) = s.metering else { return };
            let d = dir as usize;
            let on = s.chains[d].on() && s.chains[d].draining.is_none();
            let hw = s.chains[d].hw.clone().or_else(|| s.resolve_hw(d));
            let mut wanted: Vec<(String, bool, Arc<Mutex<Analyzer>>, &str)> = vec![];
            match dir {
                Direction::Output => {
                    let processing = on && s.node_id(SINK_NAME).is_some();
                    if processing {
                        wanted.push((SINK_NAME.to_string(), true, pre.clone(), "pre"));
                    }
                    // Without the chain, what reaches the device is the sound before
                    // processing, and there's nothing after it to show.
                    if let Some(hw) = hw {
                        if processing {
                            wanted.push((hw, true, post.clone(), "post"));
                        } else {
                            wanted.push((hw, true, pre.clone(), "pre"));
                        }
                    }
                }
                // Looking at this page must never open the microphone by itself.
                Direction::Mic if on => {
                    if let Some(hw) = hw {
                        wanted.push((hw, false, pre.clone(), "pre"));
                    }
                    if s.node_id(SOURCE_NAME).is_some() {
                        wanted.push((SOURCE_NAME.to_string(), false, post.clone(), "post"));
                    }
                }
                Direction::Mic => {}
            }
            let passive = dir == Direction::Output;
            trace!(
                "meters: rebuilt for {:?}: {}",
                dir,
                wanted.iter().map(|w| format!("{} {}", w.3, w.0)).collect::<Vec<_>>().join(", ")
            );
            for (target, monitor, analyzer, label) in wanted {
                match make_meter(&core, &target, monitor, passive, label, analyzer) {
                    Ok(m) => s.meters.push(m),
                    Err(e) => eprintln!("equalizer: meter for {target} failed: {e}"),
                }
            }
        })
    };

    // Removes any draining output that's ready, and ends the loop once quitting is done.
    let quit_seq: Rc<Cell<Option<i32>>> = Rc::new(Cell::new(None));
    // Set when the connection to PipeWire breaks: nothing is answered after that.
    let lost = Rc::new(Cell::new(false));
    let finish_drains: Rc<dyn Fn()> = {
        let (inner, core, ml, rebuild, quit_seq, lost) = (
            inner.clone(),
            core.clone(),
            mainloop.clone(),
            rebuild_meters.clone(),
            quit_seq.clone(),
            lost.clone(),
        );
        Rc::new(move || {
            let mut s = inner.borrow_mut();
            let mut removed = false;
            for d in 0..2 {
                let in_use = s.in_use(d);
                let Some(drain) = s.chains[d].draining.as_mut() else { continue };
                if drain.ready(Instant::now(), in_use) {
                    if in_use {
                        eprintln!("equalizer: streams didn't leave the output in time, so it's being removed with them attached");
                    }
                    s.unload(d);
                    removed = true;
                }
            }
            let quit = s.quitting && !s.chains.iter().any(Chain::on) && quit_seq.get().is_none();
            drop(s);
            if quit {
                if lost.get() {
                    // There's no server to answer, so waiting for it would never end.
                    ml.quit();
                    return;
                }
                // Let the server see these changes before the connection closes.
                match core.sync(0) {
                    Ok(seq) => quit_seq.set(Some(seq.seq())),
                    Err(_) => ml.quit(),
                }
            } else if removed {
                rebuild();
            }
        })
    };

    let send_devices: Rc<dyn Fn()> = {
        let (inner, events) = (inner.clone(), events.clone());
        Rc::new(move || {
            let mut s = inner.borrow_mut();
            let current = (s.devices(0), s.devices(1), s.headset_switch());
            if current != s.last_devices {
                s.last_devices = current.clone();
                let _ = events.try_send(Event::Devices {
                    sinks: current.0,
                    sources: current.1,
                    headset_switch: current.2,
                });
            }
        })
    };

    // Looks again at a chain's stream a moment after it seemed stuck, and sets it up
    // again if it still is: a suspend drops its links' buffers, and PipeWire negotiates
    // the format afresh as it starts it again.
    // Looks at a stream again once its key is known, to see if WirePlumber has sent it to a
    // device that a stream of its key left behind (`Inner::heal`).
    let (heal_tx, heal_rx) = pw::channel::channel::<u32>();
    let _heal = {
        let inner = inner.clone();
        heal_rx.attach(mainloop.loop_(), move |id| inner.borrow_mut().heal(id))
    };
    let (stuck_tx, stuck_rx) = pw::channel::channel::<u32>();
    let _stuck = {
        let (inner, again) = (inner.clone(), stuck_tx.clone());
        stuck_rx.attach(mainloop.loop_(), move |id| {
            let s = inner.borrow();
            let Some((_, node, state)) = s.chain_streams.get(&id) else { return };
            let suspend = state.borrow_mut().look();
            if suspend {
                trace!(
                    "stream: {} is running without an audio format, suspending it so it's set up again",
                    s.nodes.get(&id).map_or("?", |n| n.name.as_str())
                );
                node.send_command(&NodeCommand::new(NodeCommandId::SUSPEND));
                wake_later(again.clone(), id);
            }
        })
    };

    let reg2 = registry.clone();
    let _reg_listener = {
        let (inner, events, rebuild, send_devices, reg) = (
            inner.clone(),
            events.clone(),
            rebuild_meters.clone(),
            send_devices.clone(),
            registry.clone(),
        );
        let post = post.clone();
        let inner_rm = inner.clone();
        let (rebuild_rm, send_rm, finish_rm) = (rebuild_meters.clone(), send_devices.clone(), finish_drains.clone());
        reg2.add_listener_local()
            .global(move |g: &GlobalObject<&DictRef>| {
                let Some(props) = g.props else { return };
                match g.type_ {
                    pw::types::ObjectType::Link => {
                        let input = props.get("link.input.node").and_then(|v| v.parse().ok());
                        let output = props.get("link.output.node").and_then(|v| v.parse().ok());
                        if let (Some(input), Some(output)) = (input, output) {
                            inner.borrow_mut().links.insert(g.id, LinkEnds { input, output });
                        }
                    }
                    pw::types::ObjectType::Node => {
                        let name = props.get("node.name").unwrap_or_default().to_string();
                        let info = NodeInfo {
                            description: props
                                .get("node.description")
                                .or(props.get("node.nick"))
                                .unwrap_or(&name)
                                .to_string(),
                            class: props.get("media.class").unwrap_or_default().to_string(),
                            serial: props.get("object.serial").unwrap_or_default().to_string(),
                            dont_fallback: Rc::new(Cell::new(matches!(props.get("node.dont-fallback"), Some("true" | "1")))),
                            key: Rc::new(RefCell::new(restore_key(props.get("media.class").unwrap_or_default(), |k| {
                                props.get(k).map(str::to_string)
                            }))),
                            device: props.get("device.id").and_then(|v| v.parse().ok()),
                            name: name.clone(),
                        };
                        let no_fallback = info.dont_fallback.clone();
                        let stream_key = info.key.clone();
                        let dir = if name == SINK_NAME {
                            Some(0)
                        } else if name == SOURCE_NAME {
                            Some(1)
                        } else {
                            None
                        };
                        let is_real = inner.borrow().chains[0].hw.as_deref() == Some(name.as_str());
                        let mut moved = false;
                        {
                            let mut s = inner.borrow_mut();
                            if let Some(device) = info.device {
                                s.device_of.insert(name.clone(), device);
                            }
                            let class = info.class.clone();
                            s.nodes.insert(g.id, info);
                            // A device coming back, or Bluetooth headphones' output after
                            // a profile switch: a running chain goes back to it, as it
                            // moved away when the device went. Only to the device it
                            // prefers, not to any device that happens to be listed first.
                            if dir.is_none() {
                                for d in 0..2 {
                                    if device_class(d, &class)
                                        && s.chains[d].draining.is_none()
                                        && s.resolve_hw(d).as_deref() == Some(name.as_str())
                                    {
                                        moved |= s.retarget(d);
                                    }
                                    // The device the chain already names, back under a new node.
                                    if s.chains[d].hw.as_deref() == Some(name.as_str()) {
                                        s.reassert_target(d, "its device came back as a new node");
                                    }
                                }
                            }
                        }
                        if (is_real || moved) && dir.is_none() {
                            rebuild();
                        }
                        // Which microphones are WirePlumber's stand-ins is only in their
                        // full properties.
                        if dir.is_none() && device_class(1, props.get("media.class").unwrap_or_default()) {
                            match reg.bind::<Node, _>(g) {
                                Ok(node) => {
                                    let (weak, send, id) = (Rc::downgrade(&inner), send_devices.clone(), g.id);
                                    let listener = node
                                        .add_listener_local()
                                        .info(move |info| {
                                            // Only an event that carries the properties says
                                            // anything: the others, such as the microphone
                                            // starting or stopping, come with none.
                                            if !info.change_mask().contains(pw::node::NodeChangeMask::PROPS) {
                                                return;
                                            }
                                            let Some(props) = info.props() else { return };
                                            let stand_in = matches!(props.get("bluez5.loopback"), Some("true" | "1"));
                                            let Some(inner) = weak.upgrade() else { return };
                                            let Ok(mut s) = inner.try_borrow_mut() else { return };
                                            let changed = if stand_in {
                                                s.stand_ins.insert(id)
                                            } else {
                                                s.stand_ins.remove(&id)
                                            };
                                            drop(s);
                                            if changed {
                                                send();
                                            }
                                        })
                                        .register();
                                    inner.borrow_mut().source_props.insert(g.id, (listener, node));
                                }
                                Err(e) => eprintln!("equalizer: can't read the properties of a microphone: {e}"),
                            }
                        }
                        if name == OUT_STREAM || name == MIC_STREAM {
                            match reg.bind::<Node, _>(g) {
                                Ok(node) => {
                                    let state = Rc::new(RefCell::new(StreamState::default()));
                                    let listener = watch_chain_stream(&node, g.id, state.clone(), stuck_tx.clone());
                                    inner.borrow_mut().chain_streams.insert(g.id, (listener, node, state));
                                }
                                Err(e) => eprintln!("equalizer: can't watch {name}: {e}"),
                            }
                        }
                        // Whether a stream asked for no fallback is only in its full
                        // properties too, and it decides if it may be moved.
                        if dir.is_none() && props.get("media.class").unwrap_or_default().starts_with("Stream/Output") {
                            match reg.bind::<Node, _>(g) {
                                Ok(node) => {
                                    let listener = watch_stream(&node, g.id, no_fallback, stream_key, heal_tx.clone());
                                    inner.borrow_mut().stream_props.insert(g.id, (listener, node));
                                }
                                Err(e) => eprintln!("equalizer: can't read the properties of a stream: {e}"),
                            }
                        }
                        if let Some(d) = dir {
                            let mut s = inner.borrow_mut();
                            match reg.bind::<Node, _>(g) {
                                Ok(node) => {
                                    let pending = std::mem::take(&mut s.chains[d].pending);
                                    if !pending.is_empty() {
                                        set_params(&node, &pending);
                                    }
                                    // The Output passes changes to its volume on to the
                                    // real device. The microphone's post meter measures
                                    // after the virtual device's volume, and following it
                                    // lets the graphs show only what the effects do.
                                    // Weak, as the listener is kept inside `inner` itself.
                                    let (weak, meter) = (Rc::downgrade(&inner), post.clone());
                                    let listener = node
                                        .add_listener_local()
                                        .param(move |_, id, _, _, param| {
                                            if id != spa::param::ParamType::Props {
                                                return;
                                            }
                                            let Some(param) = param else { return };
                                            let Ok((_, value)) = PodDeserializer::deserialize_any_from(param.as_bytes()) else {
                                                return;
                                            };
                                            let Some(inner) = weak.upgrade() else { return };
                                            let Ok(mut s) = inner.try_borrow_mut() else { return };
                                            if d == 0 {
                                                if let (Some(volume), _) = props_volumes(&value) {
                                                    s.forward_volume(volume);
                                                }
                                                return;
                                            }
                                            let (Some(volume), _) = props_volumes(&value) else { return };
                                            let gain = volume.undo();
                                            s.chains[d].gain = gain;
                                            if let Ok(mut a) = meter.lock() {
                                                a.gain = s.post_gain();
                                            }
                                        })
                                        .register();
                                    node.subscribe_params(&[spa::param::ParamType::Props]);
                                    s.chains[d].volume_listener = Some(listener);
                                    s.chains[d].control = Some(node);
                                }
                                Err(e) => {
                                    let _ = events.try_send(Event::Error(format!("Can't control the equalizer: {e}")));
                                }
                            }
                            if s.chains[d].claim_default {
                                s.chains[d].claim_default = false;
                                s.set_default(d, Some(own(d)));
                            }
                            drop(s);
                            rebuild();
                        }
                        send_devices();
                    }
                    pw::types::ObjectType::Metadata if props.get("metadata.name") == Some("default") => {
                        let meta: Metadata = match reg.bind(g) {
                            Ok(m) => m,
                            Err(e) => {
                                let _ = events.try_send(Event::Error(format!("Can't read default devices: {e}")));
                                return;
                            }
                        };
                        let (inner2, events2, send2) = (inner.clone(), events.clone(), send_devices.clone());
                        let listener = meta
                            .add_listener_local()
                            .property(move |subject, key, _type, value| {
                                if subject != 0 {
                                    // A stream's own target: WirePlumber's memory restoring one,
                                    // or the app's own pin and let go.
                                    if key == Some("target.object") {
                                        let mut s = inner2.borrow_mut();
                                        match value {
                                            Some(serial) => {
                                                s.restored.insert(subject, serial.to_string());
                                                s.heal(subject);
                                            }
                                            None => {
                                                s.restored.remove(&subject);
                                            }
                                        }
                                    }
                                    return 0;
                                }
                                let Some(key) = key else { return 0 };
                                let mut s = inner2.borrow_mut();
                                for d in 0..2 {
                                    if key == EFFECTIVE_KEYS[d] {
                                        s.effective[d] = name_json(value);
                                        trace!("default: the effective {} default is now {:?}", own(d), s.effective[d]);
                                    } else if key == DEFAULT_KEYS[d] {
                                        let name = name_json(value);
                                        trace!("default: the {} default is now {name:?}", own(d));
                                        if name.as_deref() == Some(own(d)) {
                                            s.chains[d].claim_default = false;
                                        }
                                        // Someone picked another device while we were active: step aside.
                                        if s.chains[d].on()
                                            && s.chains[d].draining.is_none()
                                            && !s.chains[d].claim_default
                                            && name.is_some()
                                            && name.as_deref() != Some(own(d))
                                        {
                                            s.chains[d].previous_default = None;
                                            trace!("default: someone chose {name:?}, so the {} chain steps aside", own(d));
                                            let dir = if d == 0 { Direction::Output } else { Direction::Mic };
                                            let _ = events2.try_send(Event::TurnedOffExternally(dir));
                                        }
                                        s.configured[d] = name;
                                    }
                                }
                                drop(s);
                                // A new default can be a Bluetooth device, or stop being one.
                                send2();
                                0
                            })
                            .register();
                        let mut s = inner.borrow_mut();
                        // A second one means the session manager started again: what it was
                        // told through the first (the chains' targets, pinned streams) is gone.
                        trace!(
                            "metadata: the default metadata is bound{}",
                            if s.metadata.is_some() { " again" } else { "" }
                        );
                        let again = s.metadata.is_some();
                        s.metadata = Some(meta);
                        s.meta_listener = Some(listener);
                        if again {
                            for d in 0..2 {
                                s.reassert_target(d, "the metadata was bound again");
                            }
                        }
                    }
                    _ => {}
                }
            })
            .global_remove(move |id| {
                if inner_rm.borrow_mut().links.remove(&id).is_some() {
                    finish_rm();
                    return;
                }
                {
                    let mut s = inner_rm.borrow_mut();
                    s.source_props.remove(&id);
                    s.stream_props.remove(&id);
                    s.chain_streams.remove(&id);
                    s.stand_ins.remove(&id);
                    s.restored.remove(&id);
                }
                let removed = inner_rm.borrow_mut().nodes.remove(&id);
                let Some(removed) = removed else { return };
                if removed.class.starts_with("Stream/Output") {
                    // One that ends while pinned leaves its target in WirePlumber.
                    let key = removed.key.borrow().clone();
                    inner_rm.borrow_mut().note_pinned_ended(id, key);
                }
                let mut needs_rebuild = false;
                {
                    let mut s = inner_rm.borrow_mut();
                    // A device in use was unplugged: move to whatever is next best.
                    for d in 0..2 {
                        if s.chains[d].hw.as_deref() == Some(&removed.name) {
                            s.retarget(d);
                            needs_rebuild = true;
                        } else if !s.chains[d].on() && device_class(d, &removed.class) {
                            needs_rebuild = true;
                        }
                    }
                }
                if needs_rebuild {
                    rebuild_rm();
                }
                send_rm();
            })
            .register()
    };

    // Wait for the current objects to arrive, twice over: the first round finds
    // the metadata object and the second receives its values.
    let phase = Rc::new(Cell::new(0));
    let first = core.sync(0)?;
    let _core_listener = {
        let (ml, core2, phase, events, quit_seq, lost) = (
            mainloop.clone(),
            core.clone(),
            phase.clone(),
            events.clone(),
            quit_seq.clone(),
            lost.clone(),
        );
        let second: Rc<Cell<Option<spa::utils::result::AsyncSeq>>> = Rc::new(Cell::new(None));
        core.add_listener_local()
            .done(move |id, seq| {
                if id != pw::core::PW_ID_CORE {
                    return;
                }
                if phase.get() == 0 && seq == first {
                    phase.set(1);
                    second.set(core2.sync(0).ok());
                } else if phase.get() == 1 && Some(seq) == second.get() {
                    phase.set(2);
                    ml.quit();
                } else if quit_seq.get() == Some(seq.seq()) {
                    ml.quit();
                }
            })
            .error(move |id, _seq, res, message| {
                if id != pw::core::PW_ID_CORE {
                    return;
                }
                trace!("core: error {res}: {message}");
                if res == -libc_epipe() {
                    // PipeWire was restarted or stopped. The chains' modules go with the
                    // connection, and the window is told once.
                    if !lost.replace(true) {
                        let _ = events.try_send(Event::Disconnected);
                    }
                    return;
                }
                // -ENOENT only means an object we referred to has already gone, such
                // as a meter on a device that was just unplugged. The meters get
                // rebuilt anyway, so there's nothing to tell the person about.
                if res == -libc_enoent() {
                    eprintln!("equalizer: {message}");
                } else {
                    let _ = events.try_send(Event::Error(format!("PipeWire reported a problem: {message}")));
                }
            })
            .register()
    };
    mainloop.run();
    send_devices();

    // Wakes the loop while an output drains, as waiting for it to settle or for its time
    // limit to pass doesn't produce any other event.
    let (wake_tx, wake_rx) = pw::channel::channel::<()>();
    let _wake = {
        let finish = finish_drains.clone();
        wake_rx.attach(mainloop.loop_(), move |()| finish())
    };
    let wake_after_limit = move || {
        let tx = wake_tx.clone();
        std::thread::spawn(move || {
            let end = Instant::now() + DRAIN_TIMEOUT + DRAIN_TICK;
            while Instant::now() < end {
                std::thread::sleep(DRAIN_TICK);
                if tx.send(()).is_err() {
                    break;
                }
            }
        });
    };

    let _receiver = {
        let (inner, context, rebuild, events, finish, send, lost) = (
            inner.clone(),
            context.clone(),
            rebuild_meters.clone(),
            events.clone(),
            finish_drains.clone(),
            send_devices.clone(),
            lost.clone(),
        );
        let handle = move |cmd| match cmd {
            Cmd::Enable {
                dir,
                device,
                controls,
                plugin,
            } => {
                let d = dir as usize;
                if lost.get() {
                    trace!("module: not loading the {} chain, PipeWire is gone", own(d));
                    let _ = events.try_send(Event::Disconnected);
                    let _ = events.try_send(Event::TurnedOffExternally(dir));
                    return;
                }
                let mut s = inner.borrow_mut();
                let configured = s.configured[d].clone().filter(|n| n != own(d));
                // The module removed itself, and the Disable that follows hasn't come yet.
                if s.chains[d].module_gone() {
                    s.unload(d);
                }
                if s.chains[d].on() {
                    // Turned back on before the old device was removed: just keep it.
                    if s.chains[d].draining.take().is_some() {
                        s.chains[d].wanted = device;
                        if configured.is_some() {
                            s.chains[d].previous_default = configured;
                        }
                        // Ignore the hand-back still on its way, until our claim comes back.
                        s.chains[d].claim_default = true;
                        s.set_default(d, Some(own(d)));
                        // Now that the default is ours again, they can follow it back.
                        s.unpin_streams(d);
                        if let Some(node) = &s.chains[d].control {
                            set_params(node, &controls.into_iter().collect::<Vec<_>>());
                        }
                        s.retarget(d);
                        drop(s);
                        rebuild();
                    }
                    return;
                }
                s.chains[d].wanted = device;
                s.chains[d].previous_default = configured;
                let Some((hw, rule)) = s.resolve_hw_rule(d) else {
                    trace!("device: no device for the {} chain to use", own(d));
                    let what = if d == 0 { "output" } else { "microphone" };
                    let _ = events.try_send(Event::Error(format!("No {what} device is connected")));
                    let _ = events.try_send(Event::TurnedOffExternally(dir));
                    return;
                };
                let args = CString::new(module_args(dir, &hw, &controls, &plugin)).expect("no nul bytes");
                // SAFETY: the context outlives the module, and the strings live through the call.
                let module = unsafe {
                    pw_sys::pw_context_load_module(
                        context.as_raw_ptr(),
                        c"libpipewire-module-filter-chain".as_ptr(),
                        args.as_ptr(),
                        std::ptr::null_mut(),
                    )
                };
                if module.is_null() {
                    let why = std::io::Error::last_os_error();
                    let _ = events.try_send(Event::Error(format!("The audio engine couldn't start: {why}")));
                    let _ = events.try_send(Event::TurnedOffExternally(dir));
                    return;
                }
                trace!("module: loaded the {} chain on {hw}: {rule}", own(d));
                s.chains[d].module = module;
                s.chains[d].watch = watch_module(module, dir, events.clone());
                s.chains[d].hw = Some(hw);
                s.chains[d].claim_default = true;
            }
            Cmd::Disable(dir) => {
                let d = dir as usize;
                let mut s = inner.borrow_mut();
                // Meters first: the session manager removes a stream whose device
                // disappears, and we mustn't be holding one when that happens.
                for m in s.meters.drain(..) {
                    let _ = m.stream.disconnect();
                }
                if s.stop(d) {
                    wake_after_limit();
                }
                drop(s);
                finish();
                rebuild();
            }
            Cmd::Params(dir, params) => {
                let mut s = inner.borrow_mut();
                let chain = &mut s.chains[dir as usize];
                match &chain.control {
                    Some(node) => set_params(node, &params),
                    None if chain.on() => chain.pending.extend(params),
                    None => {}
                }
            }
            Cmd::Device(dir, device) => {
                let d = dir as usize;
                let mut s = inner.borrow_mut();
                s.chains[d].wanted = device;
                s.retarget(d);
                drop(s);
                rebuild();
            }
            Cmd::Meters(dir) => {
                inner.borrow_mut().metering = dir;
                rebuild();
            }
            Cmd::Quit => {
                let mut s = inner.borrow_mut();
                s.metering = None;
                for m in s.meters.drain(..) {
                    let _ = m.stream.disconnect();
                }
                s.quitting = true;
                for d in 0..2 {
                    if s.stop(d) {
                        wake_after_limit();
                    }
                }
                drop(s);
                finish();
            }
        };
        // Turning a chain on or off, or choosing its device, can change whether it uses
        // a Bluetooth device.
        rx.attach(mainloop.loop_(), move |cmd| {
            handle(cmd);
            send();
        })
    };
    mainloop.run();

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Sound, plugin_controls};

    #[test]
    fn a_stream_running_without_a_format_is_suspended_and_a_healthy_one_left_alone() {
        let mut s = StreamState::default();
        // Starting up as a healthy stream does.
        assert!(!s.note(Some(false), Some(false)));
        assert!(!s.note(None, Some(true)));
        assert!(!s.note(Some(true), None));
        assert!(!s.look());

        // Running before its format is heard of: looked at later, and by then fine.
        let mut s = StreamState::default();
        assert!(s.note(Some(true), Some(false)));
        assert!(!s.note(None, None), "one look at a time");
        assert!(!s.note(None, Some(true)));
        assert!(!s.look());

        // Stuck: suspended, again if that changes nothing, and not for ever.
        assert!(s.note(None, Some(false)));
        for _ in 0..UNSTICK_TRIES {
            assert!(s.look());
        }
        assert!(!s.look());
        assert!(!s.note(Some(true), Some(false)), "given up");

        // Healthy once more, it gets all its tries back.
        assert!(!s.note(None, Some(true)));
        assert!(s.note(None, Some(false)));
        assert!(s.look());
    }

    #[test]
    fn a_device_that_comes_back_under_its_name_is_a_new_node_to_follow() {
        // Nothing wanted, nothing followed: nothing to do.
        assert!(real_output_is_current(None, None, None));
        // Something wanted and nothing followed yet, or the other way round.
        assert!(!real_output_is_current(None, Some("hw"), Some(7)));
        assert!(!real_output_is_current(Some(("hw", 7)), None, None));
        // The same node.
        assert!(real_output_is_current(Some(("hw", 7)), Some("hw"), Some(7)));
        // WirePlumber restarting, or a card changing profile, makes a new node with the
        // same name: the old one is dead, and what's sent to it is lost (the sweep's I4).
        assert!(!real_output_is_current(Some(("hw", 7)), Some("hw"), Some(9)));
        // While it's gone, nothing is followed, so nothing is sent into the gap.
        assert!(!real_output_is_current(Some(("hw", 7)), Some("hw"), None));
        // Another device.
        assert!(!real_output_is_current(Some(("hw", 7)), Some("other"), Some(7)));
    }

    #[test]
    fn pipewire_before_1_6_7_is_too_old_for_the_volume_after_the_effects() {
        assert!(pipewire_older_than_minimum("1.6.6"));
        assert!(pipewire_older_than_minimum("1.4.9"));
        assert!(pipewire_older_than_minimum("0.3.81"));
        assert!(!pipewire_older_than_minimum("1.6.7"));
        assert!(!pipewire_older_than_minimum("1.6.10"), "compared as numbers, not text");
        assert!(!pipewire_older_than_minimum("2.0.0"));
        assert!(!pipewire_older_than_minimum("1.7"), "unreadable, so not counted as older");
        assert!(!pipewire_older_than_minimum("something"));
    }

    #[test]
    fn args_route_the_chain_in_order() {
        let c = plugin_controls(&Sound::flat(), Direction::Output);
        let a = module_args(Direction::Output, "hw_sink", &c, Path::new("/x/lsp.so"));
        assert!(a.contains("inputs = [ \"autogain:Input L\""));
        assert!(a.contains("{ output = \"eq:Output R\" input = \"loudness:Input R\" }"));
        assert!(a.contains("outputs = [ \"limiter:Output L\" \"limiter:Output R\" ]"));
        assert!(a.contains("target.object = \"hw_sink\""));
        assert!(a.contains(SINK_NAME));
        assert!(a.contains("\"Gain 0 (G)\" = 1.0"));
    }

    #[test]
    fn the_output_volume_changes_nothing_in_the_chain() {
        let c = plugin_controls(&Sound::flat(), Direction::Output);
        let a = module_args(Direction::Output, "hw_sink", &c, Path::new("/x/lsp.so"));
        // The volume goes to controls that nothing passes through, so the virtual
        // device doesn't apply it as the sound enters the chain either.
        assert!(a.contains("{ type = builtin name = volume_l label = linear }"));
        assert!(a.contains("{ type = builtin name = volume_r label = linear }"));
        assert!(!a.contains("volume_l:In") && !a.contains("volume_l:Out"), "{a}");
        // Left then right, matching audio.position, and inside filter.graph.
        let vols = "capture.volumes = [ { control = \"volume_l:Mult\" } { control = \"volume_r:Mult\" } ] }";
        assert!(a.contains(vols), "{a}");
        assert!(a.find(vols) < a.find("audio.channels"));
        assert!(!a.contains("playback.volumes"));
        // WirePlumber mustn't put back an old volume, which would be passed on.
        let capture = &a[a.find("capture.props").unwrap()..a.find("playback.props").unwrap()];
        assert!(capture.contains("state.restore-props = false"), "{capture}");
    }

    fn vol(channels: &[f32], mute: bool) -> Volume {
        Volume {
            channels: channels.to_vec(),
            mute,
        }
    }

    #[test]
    fn volumes_match_across_channel_counts() {
        assert_eq!(vol(&[0.5, 0.3], false).for_channels(2), vol(&[0.5, 0.3], false));
        // A mono or surround device gets the loudest channel on every channel.
        assert_eq!(vol(&[0.5, 0.3], true).for_channels(1), vol(&[0.5], true));
        assert_eq!(vol(&[0.4], false).for_channels(2), vol(&[0.4, 0.4], false));
        assert_eq!(vol(&[0.2, 0.6], false).for_channels(6).channels, vec![0.6; 6]);
    }

    #[test]
    fn volumes_count_as_the_same_within_a_few_tenths_of_a_db() {
        let a = vol(&[0.5, 0.5], false);
        assert!(a.close(&vol(&[0.502, 0.5], false), SAME_DB));
        assert!(!a.close(&vol(&[0.55, 0.5], false), SAME_DB));
        // A hardware mixer's rounding still counts as our own change coming back.
        assert!(a.close(&vol(&[0.47, 0.53], false), ECHO_DB));
        assert!(!a.close(&vol(&[0.4, 0.5], false), ECHO_DB));
        assert!(!a.close(&vol(&[0.5, 0.5], true), ECHO_DB), "mute differs");
        assert!(!a.close(&vol(&[0.5], false), ECHO_DB), "channel counts differ");
        assert!(
            vol(&[0.0, 0.0], false).close(&vol(&[0.0, 0.0], false), SAME_DB),
            "silence equals silence"
        );
    }

    fn volume_props_with_monitor(channels: Vec<f32>, monitor: Vec<f32>) -> Value {
        let mut v = volume_props(&vol(&channels, false), spa::param::ParamType::Props);
        if let Value::Object(o) = &mut v {
            o.properties.push(prop(
                spa_sys::SPA_PROP_monitorVolumes,
                Value::ValueArray(ValueArray::Float(monitor)),
            ));
            o.properties.push(prop(spa_sys::SPA_PROP_monitorMute, Value::Bool(false)));
        }
        v
    }

    #[test]
    fn a_devices_props_give_its_volume_and_its_monitors() {
        let (v, m) = props_volumes(&volume_props_with_monitor(vec![0.25, 0.5], vec![1.0, 1.0]));
        assert_eq!(v, Some(vol(&[0.25, 0.5], false)));
        assert_eq!(m, Some(vol(&[1.0, 1.0], false)));
        assert_eq!(props_volumes(&Value::Bool(true)), (None, None));
    }

    #[test]
    fn the_post_meter_undoes_what_the_monitor_applies() {
        // ALSA: the volume is in the hardware, after the monitor.
        let full = vol(&[1.0, 1.0], false);
        let gain = |volume: Volume, follows| monitor_gain(Some(&volume), Some(&full), follows).unwrap().undo();
        assert_eq!(gain(vol(&[0.4, 0.4], false), false), [1.0, 1.0]);
        // A null sink turns its monitor down with its volume.
        assert_eq!(gain(vol(&[0.25, 0.5], false), true), [4.0, 2.0]);
        assert_eq!(gain(vol(&[0.5, 0.5], true), true), [0.0, 0.0]);
        assert_eq!(monitor_gain(Some(&full), None, true), None, "no monitor volume known yet");
    }

    #[test]
    fn a_route_volume_sets_and_saves_the_routes_props() {
        let v = route_volume(&Route { index: 1, device: 3 }, &vol(&[0.3, 0.3], false));
        let Value::Object(o) = &v else { panic!("not an object") };
        assert_eq!(o.type_, spa::utils::SpaTypes::ObjectParamRoute.as_raw());
        assert_eq!(route_of(&v), Some((1, 3, false)), "no direction given");
        let value = |key| o.properties.iter().find(|p| p.key == key).map(|p| p.value.clone());
        assert_eq!(value(spa_sys::SPA_PARAM_ROUTE_save), Some(Value::Bool(true)));
        let props = value(spa_sys::SPA_PARAM_ROUTE_props).unwrap();
        assert_eq!(props_volumes(&props).0, Some(vol(&[0.3, 0.3], false)));
    }

    #[test]
    fn a_routes_volume_is_read_from_its_props() {
        let v = route_volume(&Route { index: 1, device: 3 }, &vol(&[0.3, 0.2], true));
        assert_eq!(route_props_volume(&v), Some(vol(&[0.3, 0.2], true)));
        assert_eq!(
            route_props_volume(&volume_props(&vol(&[0.3], false), spa::param::ParamType::Props)),
            None
        );
    }

    fn soft_volumes(v: &Value) -> (Option<Vec<f32>>, Option<bool>) {
        let Value::Object(o) = v else { panic!("not an object") };
        let value = |key| o.properties.iter().find(|p| p.key == key).map(|p| p.value.clone());
        let soft = match value(spa_sys::SPA_PROP_softVolumes) {
            Some(Value::ValueArray(ValueArray::Float(f))) => Some(f),
            _ => None,
        };
        let mute = match value(spa_sys::SPA_PROP_softMute) {
            Some(Value::Bool(b)) => Some(b),
            _ => None,
        };
        (soft, mute)
    }

    #[test]
    fn equalizers_own_volume_is_kept_out_of_the_sound_every_time() {
        // Without these, filter-chain applies a volume it's given twice before the effects.
        let v = own_volume_props(&vol(&[0.27, 0.27], false));
        assert_eq!(props_volumes(&v).0, Some(vol(&[0.27, 0.27], false)));
        assert_eq!(soft_volumes(&v), (Some(vec![1.0, 1.0]), Some(false)));
        // As filter-chain sets them itself: muted, or at zero, is silent.
        assert_eq!(
            soft_volumes(&own_volume_props(&vol(&[0.27, 0.27], true))),
            (Some(vec![0.0, 0.0]), Some(true))
        );
        assert_eq!(
            soft_volumes(&own_volume_props(&vol(&[0.0, 0.5], false))),
            (Some(vec![0.0, 1.0]), Some(false))
        );
        // The real device's volume is applied however its node does it, so it has none.
        assert_eq!(
            soft_volumes(&volume_props(&vol(&[0.27, 0.27], false), spa::param::ParamType::Props)),
            (None, None)
        );
    }

    #[test]
    fn the_devices_reports_after_a_change_are_echoes() {
        let start = Instant::now();
        let sent = VecDeque::from([Sent {
            volume: vol(&[0.343, 0.343], false),
            before: vol(&[0.279, 0.279], false),
            at: start,
            settled: false,
            back: false,
        }]);
        let soon = start + Duration::from_millis(10);
        // The change coming back, rounded to the headphones' steps.
        assert!(is_echo(&sent, &vol(&[0.34416, 0.34416], false), start + Duration::from_millis(230)));
        // The volume it had before, reported once more just after.
        assert!(is_echo(&sent, &vol(&[0.279, 0.279], false), soon));
        // Later, going back to it is a real change, made on the device.
        assert!(!is_echo(&sent, &vol(&[0.279, 0.279], false), start + STALE_WAIT));
        // Any other volume is a real change.
        assert!(!is_echo(&sent, &vol(&[0.125, 0.125], false), soon));
        assert!(!is_echo(&sent, &vol(&[0.343, 0.343], true), soon));
    }

    fn props(volumes: Option<Vec<f32>>, mute: Option<bool>) -> Value {
        let mut properties = vec![];
        let mut add = |key, value| {
            properties.push(Property {
                key,
                flags: PropertyFlags::empty(),
                value,
            })
        };
        add(spa_sys::SPA_PROP_volume, Value::Float(1.0));
        if let Some(v) = volumes {
            add(spa_sys::SPA_PROP_channelVolumes, Value::ValueArray(ValueArray::Float(v)));
        }
        if let Some(m) = mute {
            add(spa_sys::SPA_PROP_mute, Value::Bool(m));
        }
        Value::Object(Object {
            type_: spa::utils::SpaTypes::ObjectParamProps.as_raw(),
            id: spa::param::ParamType::Props.as_raw(),
            properties,
        })
    }

    /// What the microphone's post meter does with its virtual device's Props.
    fn volume_gain(props: &Value) -> Option<[f32; 2]> {
        props_volumes(props).0.map(|v| v.undo())
    }

    #[test]
    fn the_post_meter_undoes_each_channels_volume() {
        assert_eq!(volume_gain(&props(Some(vec![0.125, 0.5]), Some(false))), Some([8.0, 2.0]));
        assert_eq!(volume_gain(&props(Some(vec![1.0, 1.0]), None)), Some([1.0, 1.0]));
        assert_eq!(volume_gain(&props(Some(vec![0.25]), None)), Some([4.0, 4.0]));
    }

    #[test]
    fn muted_or_silent_stays_silent_on_the_post_meter() {
        assert_eq!(volume_gain(&props(Some(vec![0.5, 0.5]), Some(true))), Some([0.0, 0.0]));
        assert_eq!(volume_gain(&props(Some(vec![0.0, 0.5]), None)), Some([0.0, 2.0]));
    }

    #[test]
    fn props_without_a_volume_leave_the_post_meter_alone() {
        assert_eq!(volume_gain(&props(None, Some(true))), None);
        assert_eq!(volume_gain(&props(Some(vec![]), None)), None);
        assert_eq!(volume_gain(&Value::Bool(true)), None);
    }

    #[test]
    fn the_mic_chain_makes_a_source_not_a_sink() {
        let c = plugin_controls(&Sound::flat(), Direction::Mic);
        let a = module_args(Direction::Mic, "hw_mic", &c, Path::new("/x/lsp.so"));
        assert!(a.contains("media.class = Audio/Source"));
        assert!(!a.contains("Audio/Sink"));
        assert!(a.contains("inputs = [ \"gate:Input L\""));
        // The source's own volume is already applied after the chain.
        assert!(a.contains("outputs = [ \"limiter:Output L\" \"limiter:Output R\" ]"));
        assert!(!a.contains("volumes") && !a.contains("builtin"), "{a}");
    }

    #[test]
    fn a_device_name_cannot_add_its_own_settings() {
        let evil = r#"x" } filter.graph = { nodes = [ ] } playback.props = { a = "b"#;
        let escaped = r#"target.object = "x\" } filter.graph = { nodes = [ ] } playback.props = { a = \"b""#;
        for dir in [Direction::Output, Direction::Mic] {
            let c = plugin_controls(&Sound::flat(), dir);
            let a = module_args(dir, evil, &c, Path::new("/x/lsp.so"));
            assert!(a.contains(escaped), "{a}");
            assert_eq!(a.matches("filter.graph = {").count(), 1 + a.matches(escaped).count());
        }
    }

    #[test]
    fn the_plugin_path_is_escaped_too() {
        let c = plugin_controls(&Sound::flat(), Direction::Output);
        let a = module_args(Direction::Output, "hw", &c, Path::new(r#"/x"y\z/lsp.so"#));
        assert!(a.contains(r#"plugin = "/x\"y\\z/lsp.so""#), "{a}");
    }

    #[test]
    fn a_default_device_name_is_escaped() {
        let name = r#"x","other":"y"#;
        assert_eq!(name_json(Some(&default_device_json(name))).as_deref(), Some(name));
    }

    #[test]
    fn default_device_json_parses() {
        assert_eq!(name_json(Some("{\"name\":\"abc\"}")).as_deref(), Some("abc"));
        assert_eq!(name_json(Some("nonsense")), None);
        assert_eq!(name_json(None), None);
    }

    #[test]
    fn an_output_waits_for_streams_to_leave_and_then_to_settle() {
        let start = Instant::now();
        let mut drain = Drain::new(start);
        assert!(!drain.ready(start, true), "a stream is still attached");

        let left = start + Duration::from_millis(100);
        assert!(!drain.ready(left, false), "the stream has only just left");
        assert!(!drain.ready(left + DRAIN_SETTLE - Duration::from_millis(1), false));
        assert!(drain.ready(left + DRAIN_SETTLE, false));
    }

    #[test]
    fn a_stream_coming_back_restarts_the_settling() {
        let start = Instant::now();
        let mut drain = Drain::new(start);
        assert!(!drain.ready(start, false));
        let back = start + Duration::from_millis(400);
        assert!(!drain.ready(back, true));
        let left = back + Duration::from_millis(50);
        assert!(!drain.ready(left, false));
        assert!(!drain.ready(start + DRAIN_SETTLE, false), "the first departure no longer counts");
        assert!(drain.ready(left + DRAIN_SETTLE, false));
    }

    #[test]
    fn an_output_is_removed_at_the_limit_even_with_streams_attached() {
        let start = Instant::now();
        let mut drain = Drain::new(start);
        assert!(!drain.ready(start + DRAIN_TIMEOUT - Duration::from_millis(1), true));
        assert!(drain.ready(start + DRAIN_TIMEOUT, true));
    }

    fn listed(devices: &[(&str, Option<u32>)]) -> Vec<(String, Option<u32>)> {
        devices.iter().map(|(n, d)| (n.to_string(), *d)).collect()
    }

    #[test]
    fn a_chain_uses_the_chosen_device_then_the_old_default_then_the_current_ones() {
        let none = HashMap::new();
        let devices = listed(&[("builtin", Some(1)), ("hdmi", Some(2)), ("usb", Some(3))]);
        let pick = |w, p, c, e| pick_device(&devices, w, p, [c, e], &none);
        assert_eq!(pick(Some("usb"), Some("hdmi"), None, None).as_deref(), Some("usb"));
        assert_eq!(pick(Some("gone"), Some("hdmi"), None, None).as_deref(), Some("hdmi"));
        assert_eq!(pick(None, Some("gone"), Some("usb"), Some("hdmi")).as_deref(), Some("usb"));
        assert_eq!(pick(None, None, Some("gone"), Some("hdmi")).as_deref(), Some("hdmi"));
        assert_eq!(pick(None, None, None, None).as_deref(), Some("builtin"));
        assert_eq!(pick_device(&[], Some("usb"), None, [None, None], &none), None);
    }

    #[test]
    fn a_chain_stays_with_bluetooth_headphones_when_they_switch_profile() {
        // The A2DP output is gone; the headset output of the same headphones is there,
        // under another name.
        let devices = listed(&[("builtin", Some(1)), ("bluez_output.hfp", Some(74))]);
        let device_of = HashMap::from([("bluez_output.a2dp".to_string(), 74), ("builtin".to_string(), 1)]);
        let pick = |w, p| pick_device(&devices, w, p, [None, None], &device_of);
        // The default from before Equalizer...
        assert_eq!(pick(None, Some("bluez_output.a2dp")).as_deref(), Some("bluez_output.hfp"));
        // ...or the chosen device, which comes before another default that's still there.
        assert_eq!(
            pick(Some("bluez_output.a2dp"), Some("builtin")).as_deref(),
            Some("bluez_output.hfp")
        );
        // Back in A2DP, its own output again.
        let back = listed(&[
            ("bluez_output.a2dp", Some(74)),
            ("bluez_output.hfp", Some(74)),
            ("builtin", Some(1)),
        ]);
        assert_eq!(
            pick_device(&back, Some("bluez_output.a2dp"), None, [None, None], &device_of).as_deref(),
            Some("bluez_output.a2dp")
        );
        // A device never seen gives no hint.
        assert_eq!(pick(Some("unknown"), None).as_deref(), Some("builtin"));
    }

    #[test]
    fn a_device_is_only_handed_back_if_it_still_exists() {
        let device = |name: &str| Device {
            name: name.to_string(),
            description: String::new(),
        };
        let devices = [device("speakers"), device("headphones")];
        assert_eq!(hand_back_device(Some("headphones"), &devices).as_deref(), Some("headphones"));
        assert_eq!(hand_back_device(Some("unplugged"), &devices), None);
        assert_eq!(hand_back_device(None, &devices), None);
    }

    #[test]
    fn only_ordinary_streams_on_the_device_are_moved() {
        let node = |class: &str, dont_fallback| NodeInfo {
            name: String::new(),
            description: String::new(),
            class: class.to_string(),
            serial: String::new(),
            dont_fallback: Rc::new(Cell::new(dont_fallback)),
            key: Default::default(),
            device: None,
        };
        let nodes = HashMap::from([
            (1, node("Audio/Sink", false)),
            (2, node("Stream/Output/Audio", false)),
            (3, node("Stream/Output/Audio", false)),
            (4, node("Stream/Output/Audio", true)),
            (5, node("Audio/Source", false)),
            (6, node("Stream/Output/Audio", false)),
        ]);
        let link = |input, output| LinkEnds { input, output };
        let links = HashMap::from([
            (10, link(1, 3)),
            (11, link(1, 2)),
            (12, link(1, 2)), // A stereo stream has one link for each channel.
            (13, link(1, 4)),
            (14, link(1, 5)),
            (15, link(9, 6)),  // Plays to another device.
            (16, link(1, 99)), // A node that's already gone.
        ]);
        assert_eq!(streams_to_move(&links, &nodes, 1), vec![2, 3]);
    }

    /// The registry doesn't announce `node.dont-fallback`: it arrives later, from the
    /// node's own properties, into the flag the registry's copy of the node shares.
    #[test]
    fn a_stream_that_says_so_later_is_left_alone_and_not_waited_for() {
        let flag = Rc::new(Cell::new(false));
        let stream = NodeInfo {
            name: String::new(),
            description: String::new(),
            class: "Stream/Output/Audio".to_string(),
            serial: String::new(),
            dont_fallback: flag.clone(),
            key: Default::default(),
            device: None,
        };
        let nodes = HashMap::from([(2, stream)]);
        let links = HashMap::from([(10, LinkEnds { input: 1, output: 2 })]);
        assert_eq!(streams_to_move(&links, &nodes, 1), vec![2]);
        assert!(must_leave(&links, &nodes, 1));
        flag.set(true);
        assert!(streams_to_move(&links, &nodes, 1).is_empty());
        assert!(!must_leave(&links, &nodes, 1), "it stays and goes with the device");
        // Anything else linked in still has to leave, even if only a no-fallback stream is too.
        let mut nodes = nodes;
        nodes.insert(
            3,
            NodeInfo {
                name: String::new(),
                description: String::new(),
                class: "Stream/Output/Audio".to_string(),
                serial: String::new(),
                dont_fallback: Rc::new(Cell::new(false)),
                key: Default::default(),
                device: None,
            },
        );
        let links = HashMap::from([(10, LinkEnds { input: 1, output: 2 }), (11, LinkEnds { input: 1, output: 3 })]);
        assert!(must_leave(&links, &nodes, 1));
    }

    /// WirePlumber files a stream's remembered target under the first of these that it has.
    #[test]
    fn a_stream_is_filed_under_the_first_name_it_has() {
        let props = |pairs: &'static [(&str, &str)]| move |k: &str| pairs.iter().find(|(key, _)| *key == k).map(|(_, v)| v.to_string());
        let class = "Stream/Output/Audio";
        assert_eq!(
            restore_key(
                class,
                props(&[("application.name", "mpv"), ("media.name", "song"), ("node.name", "n")])
            ),
            Some("Output/Audio:application.name:mpv".to_string())
        );
        assert_eq!(
            restore_key(class, props(&[("application.id", "org.x"), ("application.name", "mpv")])),
            Some("Output/Audio:application.id:org.x".to_string())
        );
        assert_eq!(
            restore_key(class, props(&[("media.name", "song"), ("node.name", "n")])),
            Some("Output/Audio:media.name:song".to_string())
        );
        // A notification is told by its role, not its application.
        assert_eq!(
            restore_key(class, props(&[("media.role", "Notification"), ("application.name", "mpv")])),
            Some("Output/Audio:media.role:Notification".to_string())
        );
        assert_eq!(restore_key(class, props(&[])), None);
        assert_eq!(restore_key("Audio/Sink", props(&[("node.name", "n")])), None);
    }

    /// Only the exact device a stream was left pinned to, for its own key, is taken back.
    #[test]
    fn only_a_target_that_was_left_behind_is_taken_back() {
        let left = HashMap::from([("Output/Audio:application.name:mpv".to_string(), "speakers".to_string())]);
        let key = "Output/Audio:application.name:mpv";
        assert!(leftover_target(&left, key, "speakers"));
        // Another device is somebody's choice.
        assert!(!leftover_target(&left, key, "headphones"));
        // Another application is not the one that left it.
        assert!(!leftover_target(&left, "Output/Audio:application.name:firefox", "speakers"));
        assert!(!leftover_target(&HashMap::new(), key, "speakers"));
    }
}

/// `pick_device` for any list of devices and any wishes.
#[cfg(test)]
mod pick_device_random {
    use super::*;
    use proptest::prelude::*;

    const OWN: &str = "equalizer_sink";

    fn name() -> impl Strategy<Value = String> {
        prop_oneof![Just("a"), Just("b"), Just("c"), Just("d"), Just("e"), Just("gone")].prop_map(String::from)
    }

    /// The devices there are now: never Equalizer's own (the caller leaves it out), and
    /// each with the sound card it belongs to, if it has one.
    fn devices() -> impl Strategy<Value = Vec<(String, Option<u32>)>> {
        proptest::collection::vec((name(), proptest::option::of(0u32..3)), 0..6).prop_map(|mut v| {
            let mut seen = HashSet::new();
            v.retain(|(n, _)| seen.insert(n.clone()));
            v
        })
    }

    /// A wish: a device that's there, one that isn't, Equalizer's own, or nothing.
    fn wish() -> impl Strategy<Value = Option<String>> {
        prop_oneof![
            3 => proptest::option::of(name()),
            1 => Just(Some(OWN.to_string())),
        ]
    }

    fn device_of() -> impl Strategy<Value = HashMap<String, u32>> {
        proptest::collection::hash_map(name(), 0u32..3, 0..6)
    }

    fn pick(
        devices: &[(String, Option<u32>)],
        wanted: &Option<String>,
        previous: &Option<String>,
        defaults: &[Option<String>; 2],
        card: &HashMap<String, u32>,
    ) -> Option<String> {
        pick_device(
            devices,
            wanted.as_deref(),
            previous.as_deref(),
            [defaults[0].as_deref(), defaults[1].as_deref()],
            card,
        )
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(
            std::env::var("PROPTEST_CASES").ok().and_then(|v| v.parse().ok()).unwrap_or(2000)
        ))]

        #[test]
        fn it_picks_one_of_the_devices_there_are_and_never_equalizers_own(
            devices in devices(), wanted in wish(), previous in wish(), d0 in wish(), d1 in wish(), card in device_of(),
        ) {
            let defaults = [d0, d1];
            let picked = pick(&devices, &wanted, &previous, &defaults, &card);
            // Something whenever there's something to pick, and nothing otherwise.
            prop_assert_eq!(picked.is_some(), !devices.is_empty());
            if let Some(p) = &picked {
                prop_assert!(devices.iter().any(|(n, _)| n == p), "{p} isn't there");
                prop_assert!(p != OWN);
            }
            // The same wishes and devices always give the same answer.
            prop_assert_eq!(pick(&devices, &wanted, &previous, &defaults, &card), picked);
        }

        #[test]
        fn it_picks_the_chosen_device_whenever_that_is_there(
            devices in devices(), wanted in name(), previous in wish(), d0 in wish(), d1 in wish(), card in device_of(),
        ) {
            if !(devices.iter().any(|(n, _)| *n == wanted)) {
                return Ok(());
            }
            let picked = pick(&devices, &Some(wanted.clone()), &previous, &[d0, d1], &card);
            prop_assert_eq!(picked, Some(wanted));
        }

        #[test]
        fn with_the_chosen_one_gone_it_prefers_another_output_of_the_same_device(
            devices in devices(), wanted in name(), previous in wish(), d0 in wish(), d1 in wish(), card in device_of(),
        ) {
            if !(!devices.iter().any(|(n, _)| *n == wanted)) {
                return Ok(());
            }
            let Some(&id) = card.get(&wanted) else { return Ok(()) };
            let Some(first) = devices.iter().find(|(_, d)| *d == Some(id)).map(|(n, _)| n.clone()) else { return Ok(()) };
            let picked = pick(&devices, &Some(wanted), &previous, &[d0, d1], &card);
            prop_assert_eq!(picked, Some(first));
        }

        #[test]
        fn with_no_wish_it_follows_the_previous_default_then_the_current_ones_then_the_first(
            devices in devices(), previous in name(), d0 in name(), d1 in name(),
        ) {
            if !(!devices.is_empty()) {
                return Ok(());
            }
            let there = |n: &String| devices.iter().any(|(d, _)| d == n);
            let picked = pick(&devices, &None, &Some(previous.clone()), &[Some(d0.clone()), Some(d1.clone())], &HashMap::new()).unwrap();
            let expected = if there(&previous) {
                previous
            } else if there(&d0) {
                d0
            } else if there(&d1) {
                d1
            } else {
                devices[0].0.clone()
            };
            prop_assert_eq!(picked, expected);
        }
    }
}
