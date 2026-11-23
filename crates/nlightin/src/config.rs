//! settings.json (the same file and keys as the Python app) and the headless
//! `--apply` run of the startup task.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use serde_json::{Map, Value, json};

use scope_common::palette::{self, py_round, valid_hex};
use scope_common::settings as cfg;

use crate::rgb::{self, Backend, Device, HwState};

/// apply.log keeps this many lines.
pub const LOG_LINES: usize = 500;
pub const DEFAULT_COLOR: &str = "#89CFF0";

/// {"r"|"g"|"b": correction %} (rgb::calibrate).
pub type Cal = BTreeMap<String, f64>;

/// One zone of a device split into zones.
#[derive(Clone, Debug, PartialEq)]
pub struct ZoneSt {
    pub color: String,
    pub brightness: f64,
    /// The user's name for the zone ("Cooler"); None = the header name.
    pub label: Option<String>,
}

/// The last state applied to a device.
#[derive(Clone, Debug, PartialEq)]
pub struct DevSt {
    pub mode: String,
    pub color: String,
    pub speed: f64,
    pub brightness: f64,
    pub direction: Option<i64>,
    /// Each zone has its own colour (per-LED mode).
    pub split: bool,
    pub zones: BTreeMap<String, ZoneSt>,
}

/// The "All devices" effect.
#[derive(Clone, Debug, PartialEq)]
pub struct SyncSt {
    pub effect: String,
    pub color: String,
    pub speed: f64,
    pub brightness: f64,
}

impl Default for SyncSt {
    fn default() -> Self {
        SyncSt { effect: "static".into(), color: DEFAULT_COLOR.into(), speed: 50.0, brightness: 100.0 }
    }
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Profile {
    /// Merged into the sync state when the profile is applied (may be partial).
    pub sync: Map<String, Value>,
    pub devices: BTreeMap<String, DevSt>,
}

/// The lighting settings of the real devices: kept aside (never overwritten) in demo mode.
#[derive(Clone, Debug, PartialEq)]
pub struct Lighting {
    /// "all" or a device key (+ ZONE_SEP + zone name).
    pub selected: String,
    pub sync: SyncSt,
    pub devices: BTreeMap<String, DevSt>,
    /// device key -> {ARGB zone name: LED count}
    pub zones: BTreeMap<String, BTreeMap<String, i64>>,
    pub calibration: BTreeMap<String, Cal>,
    pub profiles: BTreeMap<String, Profile>,
}

impl Default for Lighting {
    fn default() -> Self {
        Lighting {
            selected: "all".into(),
            sync: SyncSt::default(),
            devices: BTreeMap::new(),
            zones: BTreeMap::new(),
            calibration: BTreeMap::new(),
            profiles: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    /// light | dark | system
    pub mode: String,
    /// auto | ru | uk | es | zh | en
    pub language: String,
    /// color (blue / own colour) | mono (black / white)
    pub accent: String,
    /// "" (blue #4CC2FF) | "#RRGGBB" | "windows"
    pub accent_color: String,
    /// List mice, headsets... (keyboards never).
    pub peripherals: bool,
    /// OpenRGB.exe chosen by the user.
    pub openrgb: String,
    /// Demo mode: made-up devices, the hardware isn't touched.
    pub demo: bool,
    pub light: Lighting,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            mode: "dark".into(),
            language: "auto".into(),
            accent: "color".into(),
            accent_color: String::new(),
            peripherals: false,
            openrgb: String::new(),
            demo: false,
            light: Lighting::default(),
        }
    }
}

// ---------------------------------------------------------------------------
//  JSON
// ---------------------------------------------------------------------------
fn num(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64)
}

fn text(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).map(String::from)
}

fn int(x: f64) -> Value {
    json!(py_round(x) as i64)
}

impl ZoneSt {
    fn from_json(v: &Value) -> Option<ZoneSt> {
        let o = v.as_object()?;
        Some(ZoneSt {
            color: text(o.get("color")).unwrap_or_default(),
            brightness: num(o.get("brightness")).unwrap_or(100.0),
            label: text(o.get("label")).filter(|s| !s.is_empty()),
        })
    }

    fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("color".into(), json!(self.color));
        m.insert("brightness".into(), int(self.brightness));
        if let Some(l) = &self.label {
            m.insert("label".into(), json!(l));
        }
        Value::Object(m)
    }
}

impl DevSt {
    pub fn from_json(v: &Value) -> Option<DevSt> {
        let o = v.as_object()?;
        Some(DevSt {
            mode: text(o.get("mode")).unwrap_or_default(),
            color: text(o.get("color")).and_then(|c| valid_hex(&c)).unwrap_or_else(|| DEFAULT_COLOR.into()),
            speed: num(o.get("speed")).unwrap_or(50.0),
            brightness: num(o.get("brightness")).unwrap_or(100.0),
            direction: o.get("direction").and_then(Value::as_i64),
            split: o.get("split").and_then(Value::as_bool).unwrap_or(false),
            zones: o
                .get("zones")
                .and_then(Value::as_object)
                .map(|z| z.iter().filter_map(|(k, v)| ZoneSt::from_json(v).map(|s| (k.clone(), s))).collect())
                .unwrap_or_default(),
        })
    }

    pub fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("mode".into(), json!(self.mode));
        m.insert("color".into(), json!(self.color));
        m.insert("speed".into(), int(self.speed));
        m.insert("brightness".into(), int(self.brightness));
        m.insert("direction".into(), self.direction.map(|d| json!(d)).unwrap_or(Value::Null));
        if self.split {
            m.insert("split".into(), json!(true));
        }
        if !self.zones.is_empty() {
            m.insert("zones".into(), Value::Object(self.zones.iter().map(|(k, z)| (k.clone(), z.to_json())).collect()));
        }
        Value::Object(m)
    }
}

impl SyncSt {
    /// Take what `m` has (a saved sync, or a profile's).
    pub fn merge(&mut self, m: &Map<String, Value>) {
        if let Some(e) = text(m.get("effect")) {
            self.effect = e;
        }
        if let Some(c) = text(m.get("color")).and_then(|c| valid_hex(&c)) {
            self.color = c;
        }
        if let Some(s) = num(m.get("speed")) {
            self.speed = s;
        }
        if let Some(b) = num(m.get("brightness")) {
            self.brightness = b;
        }
    }

    pub fn to_map(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("effect".into(), json!(self.effect));
        m.insert("color".into(), json!(self.color));
        m.insert("speed".into(), int(self.speed));
        m.insert("brightness".into(), int(self.brightness));
        m
    }
}

/// Old keys carried the RAM address list ("…, addresses [0x5A,0x5B]"): drop it,
/// keeping the entry that was saved with the most sticks.
pub fn rekey<T>(items: Vec<(String, T)>) -> BTreeMap<String, T> {
    let mut out = BTreeMap::new();
    let mut sticks: HashMap<String, usize> = HashMap::new();
    for (key, value) in items {
        let new = rgb::strip_addresses(&key);
        let n = rgb::addresses(&key).map(|a| a.split(',').count()).unwrap_or(0);
        if !out.contains_key(&new) || n > sticks[&new] {
            sticks.insert(new.clone(), n);
            out.insert(new, value);
        }
    }
    out
}

fn devices_from(v: Option<&Value>) -> BTreeMap<String, DevSt> {
    let items = v
        .and_then(Value::as_object)
        .map(|o| o.iter().filter_map(|(k, v)| DevSt::from_json(v).map(|d| (k.clone(), d))).collect())
        .unwrap_or_default();
    rekey(items)
}

fn devices_json(d: &BTreeMap<String, DevSt>) -> Value {
    Value::Object(d.iter().map(|(k, s)| (k.clone(), s.to_json())).collect())
}

pub fn from_map(m: &Map<String, Value>) -> Settings {
    let d = Settings::default();
    let mut sync = SyncSt::default();
    if let Some(o) = m.get("sync").and_then(Value::as_object) {
        sync.merge(o);
    }
    let zones = rekey(
        m.get("zones")
            .and_then(Value::as_object)
            .map(|o| {
                o.iter()
                    .filter_map(|(k, v)| v.as_object().map(|z| (k.clone(), z.iter().filter_map(|(n, c)| c.as_i64().map(|c| (n.clone(), c))).collect())))
                    .collect()
            })
            .unwrap_or_default(),
    );
    let calibration = rekey(
        m.get("calibration")
            .and_then(Value::as_object)
            .map(|o| {
                o.iter()
                    .filter_map(|(k, v)| v.as_object().map(|c| (k.clone(), c.iter().filter_map(|(ch, p)| p.as_f64().map(|p| (ch.clone(), p))).collect())))
                    .collect()
            })
            .unwrap_or_default(),
    );
    let profiles = m
        .get("profiles")
        .and_then(Value::as_object)
        .map(|o| {
            o.iter()
                .filter_map(|(name, p)| {
                    let p = p.as_object()?;
                    Some((name.clone(), Profile { sync: p.get("sync").and_then(Value::as_object).cloned().unwrap_or_default(), devices: devices_from(p.get("devices")) }))
                })
                .collect()
        })
        .unwrap_or_default();
    let mut selected = text(m.get("selected")).unwrap_or_else(|| "all".into());
    if selected != "all" {
        selected = rgb::strip_addresses(&selected);
    }
    Settings {
        mode: text(m.get("mode")).unwrap_or(d.mode),
        language: text(m.get("language")).unwrap_or(d.language),
        accent: text(m.get("accent")).unwrap_or(d.accent),
        accent_color: text(m.get("accent_color")).unwrap_or(d.accent_color),
        peripherals: m.get("peripherals").and_then(Value::as_bool).unwrap_or(false),
        openrgb: text(m.get("openrgb")).unwrap_or_default(),
        demo: m.get("demo").and_then(Value::as_bool).unwrap_or(false),
        light: Lighting { selected, sync, devices: devices_from(m.get("devices")), zones, calibration, profiles },
    }
}

/// Settings as JSON, with `light` as the lighting part (demo mode passes the real one).
pub fn to_json(s: &Settings, light: &Lighting) -> Value {
    let mut m = Map::new();
    m.insert("mode".into(), json!(s.mode));
    m.insert("language".into(), json!(s.language));
    m.insert("accent".into(), json!(s.accent));
    m.insert("accent_color".into(), json!(s.accent_color));
    m.insert("selected".into(), json!(light.selected));
    m.insert("peripherals".into(), json!(s.peripherals));
    m.insert("openrgb".into(), json!(s.openrgb));
    m.insert("sync".into(), Value::Object(light.sync.to_map()));
    m.insert("devices".into(), devices_json(&light.devices));
    m.insert("zones".into(), json!(light.zones));
    m.insert("calibration".into(), json!(light.calibration));
    let profiles: Map<String, Value> = light
        .profiles
        .iter()
        .map(|(n, p)| (n.clone(), json!({"sync": Value::Object(p.sync.clone()), "devices": devices_json(&p.devices)})))
        .collect();
    m.insert("profiles".into(), Value::Object(profiles));
    m.insert("demo".into(), json!(s.demo));
    Value::Object(m)
}

pub fn load(path: &Path, readonly: bool) -> (Settings, Option<cfg::Issue>) {
    let (m, issue) = cfg::read(path, readonly);
    (from_map(&m), issue)
}

// ---------------------------------------------------------------------------
//  What goes to the hardware
// ---------------------------------------------------------------------------
/// The default state of a device: its active mode, the NLightin blue.
pub fn default_state(dev: &Device) -> DevSt {
    let active = dev.mode(&dev.active).or(dev.modes.first());
    DevSt {
        mode: active.map(|m| m.name.clone()).unwrap_or_else(|| "Off".into()),
        color: DEFAULT_COLOR.into(),
        speed: 50.0,
        brightness: 100.0,
        direction: active.and_then(|m| m.directions.first().copied()),
        split: false,
        zones: BTreeMap::new(),
    }
}

/// The state as sent to the device: its colour corrected by the device's calibration.
/// Split into zones: every zone's colour dimmed by its own brightness, the device at 100 %.
pub fn for_hardware(light: &Lighting, key: &str, st: &DevSt) -> HwState {
    let cal = light.calibration.get(key);
    let mut out = HwState {
        mode: st.mode.clone(),
        color: rgb::calibrate(&st.color, cal),
        speed: st.speed,
        brightness: st.brightness,
        direction: st.direction,
        zone_colors: BTreeMap::new(),
    };
    if st.split {
        out.brightness = 100.0;
        out.zone_colors = st
            .zones
            .iter()
            .filter(|(_, z)| valid_hex(&z.color).is_some())
            .map(|(name, z)| (name.clone(), rgb::calibrate(&palette::scale(&z.color, z.brightness / 100.0), cal)))
            .collect();
    }
    out
}

/// Give ARGB headers their saved LED counts (OpenRGB starts them at 0).
pub fn restore_sizes(backend: &mut dyn Backend, zones: &BTreeMap<String, BTreeMap<String, i64>>) {
    for dev in backend.devices() {
        let Some(saved) = zones.get(&dev.key) else { continue };
        for z in &dev.zones {
            if let Some(&n) = saved.get(&z.name)
                && z.resizable()
                && n != z.leds
                && let Err(e) = backend.resize(&dev.key, &z.name, n)
            {
                eprintln!("resize {} {}: {e}", dev.name, z.name);
            }
        }
    }
}

/// Put every device back to its saved state. Returns (log lines, did any fail).
pub fn apply_all(backend: &mut dyn Backend, s: &Settings) -> (Vec<String>, bool) {
    let (mut lines, mut failed) = (Vec::new(), false);
    for dev in backend.devices() {
        if !rgb::visible(&dev, s.peripherals) {
            continue;
        }
        let Some(st) = s.light.devices.get(&dev.key).filter(|st| dev.mode(&st.mode).is_some()) else {
            lines.push(format!("skip  {}: no saved state for it", dev.name));
            continue;
        };
        match backend.apply(&dev.key, &for_hardware(&s.light, &dev.key, st), false) {
            Ok(()) => lines.push(format!("ok    {}: {} {}", dev.name, st.mode, st.color)),
            Err(e) => {
                lines.push(format!("fail  {}: {e}", dev.name));
                failed = true;
            }
        }
    }
    (lines, failed)
}

/// `--apply`: start OpenRGB, put every known device back to its saved state, exit.
/// Never writes to the user's folder (SYSTEM); logs to <app>\system\apply.log.
pub fn apply_saved(settings_path: &Path) -> i32 {
    let (s, _) = load(settings_path, true);
    let base = rgb::system_dir();
    let mut backend = rgb::make_backend(&base, "", false, true);
    let mut lines = vec![chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()];
    let (mut failed, mut missing) = (true, Vec::new());
    match backend.start(&|_, _| {}) {
        Ok(()) => {
            restore_sizes(backend.as_mut(), &s.light.zones);
            let (applied, f) = apply_all(backend.as_mut(), &s);
            lines.extend(applied);
            failed = f;
            let found: Vec<String> = backend.devices().into_iter().map(|d| d.key).collect();
            missing = s.light.devices.keys().filter(|k| !found.contains(k)).map(|k| k.split('|').next().unwrap_or("").to_string()).collect();
        }
        Err(e) => lines.push(format!("fail  {e}")),
    }
    backend.close();
    lines.extend(missing.iter().map(|name| format!("miss  {name}: OpenRGB didn't find it")));
    let code = if failed || !missing.is_empty() { 1 } else { 0 };
    let _ = std::fs::create_dir_all(&base);
    let log = base.join("apply.log");
    let mut all: Vec<String> = std::fs::read_to_string(&log).map(|t| t.lines().map(String::from).collect()).unwrap_or_default();
    all.extend(lines);
    let start = all.len().saturating_sub(LOG_LINES);
    let _ = std::fs::write(&log, all[start..].join("\n") + "\n"); // kept: each run must not hide the last
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_settings_load_and_round_trip() {
        let raw = json!({
            "mode": "light", "language": "ru", "accent": "color", "accent_color": "#7A3CFF",
            "selected": "Fury|I2C: x, addresses [0x5A]", "peripherals": false, "openrgb": "",
            "sync": {"effect": "breathing", "color": "#FF2D2D", "speed": 50, "brightness": 60},
            "devices": {
                "Fury|I2C: x, addresses [0x5A]": {"mode": "Static", "color": "#111111", "speed": 50, "brightness": 100, "direction": null},
                "Fury|I2C: x, addresses [0x5A,0x5B]": {"mode": "Static", "color": "#FFFFFF", "speed": 50, "brightness": 100, "direction": null},
                "mb|HID": {"mode": "Direct", "color": "#89CFF0", "speed": 50.0, "brightness": 100, "direction": 1,
                           "split": true, "zones": {"JRAINBOW1": {"color": "#FF0000", "brightness": 50, "label": "Cooler"}}}
            },
            "zones": {"mb|HID": {"JRAINBOW1": 36}},
            "calibration": {"mb|HID": {"g": 50}},
            "profiles": {"Night": {"sync": {"effect": "off"}, "devices": {}}},
            "demo": false
        });
        let s = from_map(raw.as_object().unwrap());
        assert_eq!(s.mode, "light");
        assert_eq!(s.light.selected, "Fury|I2C: x");
        assert_eq!(s.light.devices["Fury|I2C: x"].color, "#FFFFFF"); // the one with most sticks
        assert_eq!(s.light.devices["mb|HID"].zones["JRAINBOW1"].label.as_deref(), Some("Cooler"));
        assert_eq!(s.light.zones["mb|HID"]["JRAINBOW1"], 36);
        assert_eq!(s.light.sync.effect, "breathing");
        let back = from_map(to_json(&s, &s.light).as_object().unwrap());
        assert_eq!(back, s);
    }

    #[test]
    fn split_zones_go_out_dimmed_and_calibrated() {
        let mut light = Lighting::default();
        let mut st = DevSt { mode: "Direct".into(), color: "#FFFFFF".into(), speed: 50.0, brightness: 40.0, direction: None, split: true, zones: BTreeMap::new() };
        st.zones.insert("Z".into(), ZoneSt { color: "#FF2D2D".into(), brightness: 50.0, label: None });
        let hw = for_hardware(&light, "k", &st);
        assert_eq!(hw.brightness, 100.0);
        assert_eq!(hw.zone_colors["Z"], "#801616");
        light.calibration.insert("k".into(), [("g".to_string(), 100.0)].into());
        st.split = false;
        assert_eq!(for_hardware(&light, "k", &st).color, "#FF66FF");
    }

    #[test]
    fn apply_all_skips_keyboards_and_unknown_devices() {
        let mut demo = rgb::Demo::default();
        let mut s = Settings::default();
        for d in demo.devices() {
            s.light.devices.insert(d.key.clone(), default_state(&d));
        }
        s.light.devices.remove("gpu|I2C: NVIDIA");
        let (lines, failed) = apply_all(&mut demo, &s);
        assert!(!failed);
        assert!(lines.iter().any(|l| l.starts_with("skip  Palit")));
        let applied = demo.applied().unwrap();
        assert_eq!(applied.len(), 2);
        assert!(!applied.iter().any(|(k, _, _)| k.starts_with("kb|") || k.starts_with("mouse|")));
    }
}
