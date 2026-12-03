//! NLightin — RGB lighting control for the PC itself, no keyboards (nlightin.py).
//!
//! Top bar (logo, OpenRGB status, rescan, all off, settings), device list on the left
//! ("All devices" sync + every motherboard / RAM / GPU / cooler / strip OpenRGB finds;
//! keyboards are never listed), the selected device on the right: live LED preview,
//! effect chips, colour (hue / saturation strips + presets + hex), brightness, speed,
//! direction. Profiles under the device list.
//!
//! * Changes go to the hardware at once (sliders when released).
//! * OpenRGB does the hardware work: rgb.rs starts it headless and talks to its SDK
//!   server. PawnIO driver + administrator are needed for RAM and some boards.
//! * "Turn on at startup" registers a SYSTEM task that runs `NLightin --apply` at boot
//!   (before sign-in), at sign-in and after waking from sleep. The installer turns it on.
//!
//! All state lives here; ui/app.slint only draws it (through the `Ui` global) and
//! reports gestures back. Hardware calls run on worker threads.
//!
//! `NLightin.exe --apply [--data <dir>]`: headless, apply the saved lighting and exit.
//! Developer switches: NLIGHTIN_DEMO=1 (made-up devices; =missing: "OpenRGB not found"),
//! NLIGHTIN_SETTINGS=path, NLIGHTIN_SELFTEST=1, NLIGHTIN_SELFTEST_EXIT=1,
//! NLIGHTIN_SELFTEST_SELECT=<part of a device key>, NLIGHTIN_SCREENSHOT=path.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(windows)]
mod autostart;
#[cfg(not(windows))]
#[path = "autostart_linux.rs"]
mod autostart;
mod config;
mod openrgb;
mod rgb;

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use slint::{Color, ComponentHandle, Model, ModelRc, SharedString, VecModel};

use scope_common::palette::{self, Neutrals, valid_hex};
use scope_common::{i18n, settings as cfg, tr, win};

use config::{DevSt, Lighting, Profile, Settings, ZoneSt};
use rgb::{Backend, Device, HwState, Mode};

slint::include_modules!();

const APP_NAME: &str = "NLightin";
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
const THEMES: [&str; 3] = ["system", "light", "dark"];
const ACCENTS: [&str; 2] = ["color", "mono"];
const LANGS: [&str; 6] = ["auto", "ru", "uk", "es", "zh", "en"];
const PRESETS: [&str; 12] = ["#FFFFFF", "#FF2D2D", "#FF7A00", "#FFC400", "#7CFF3A", "#00E08A", "#00E5FF", "#89CFF0", "#2F6BFF", "#7A3CFF", "#E040FB", "#FF4FA3"];
/// LED dots per zone in the preview.
const PREVIEW_MAX: i64 = 48;
/// List key of a zone: device key + ZONE_SEP + zone name.
const ZONE_SEP: char = '\u{1f}';
/// LED counts offered for an ARGB header.
const HEADER_CHIPS: [i64; 5] = [8, 12, 24, 36, 48];
const CAL_LABELS: [(&str, &str); 3] = [("Towards red", "#E5534B"), ("Towards green", "#3FB950"), ("Towards blue", "#2F6BFF")];

fn kind_icon(kind: &str) -> &'static str {
    match kind {
        "motherboard" => "developer_board",
        "dram" => "memory",
        "gpu" => "video_settings",
        "cooler" => "ac_unit",
        "ledstrip" => "linear_scale",
        "light" => "lightbulb_outline",
        "storage" => "storage",
        "case" => "computer",
        "mouse" => "mouse",
        "mousemat" => "crop_landscape",
        "headset" => "headset",
        "headset_stand" => "headset_mic",
        "gamepad" => "sports_esports",
        "speaker" => "speaker",
        "microphone" => "mic",
        _ => "devices_other",
    }
}

fn kind_name(kind: &str) -> &'static str {
    match kind {
        "motherboard" => "Motherboard",
        "dram" => "Memory",
        "gpu" => "Graphics card",
        "cooler" => "Cooler",
        "ledstrip" => "LED strip",
        "light" => "Lamp",
        "storage" => "Storage",
        "case" => "Case",
        "mouse" => "Mouse",
        "mousemat" => "Mouse mat",
        "headset" => "Headset",
        "headset_stand" => "Headset stand",
        "gamepad" => "Gamepad",
        "speaker" => "Speaker",
        "microphone" => "Microphone",
        "accessory" => "Accessory",
        _ => "Device",
    }
}

fn effect_icon(eid: &str) -> &'static str {
    match eid {
        "static" => "circle",
        "breathing" => "air",
        "flashing" => "flash_on",
        "spectrum" => "palette",
        "rainbow" => "waves",
        "off" => "power_settings_new",
        _ => "",
    }
}

/// ARGB header (fans, cooler, strips) or the device's own LEDs.
fn zone_icon(z: &rgb::Zone) -> &'static str {
    if z.resizable() { "wind_power" } else { "lightbulb_outline" }
}

fn effect_label(eid: &str) -> &'static str {
    rgb::EFFECTS.iter().find(|e| e.0 == eid).map(|e| e.1).unwrap_or("Static")
}

/// Colours of n preview LEDs at time t (seconds) for an effect; None = dark.
fn preview_colors(effect: &str, color: &str, n: usize, t: f64, brightness: f64) -> Vec<Option<String>> {
    let k = (brightness / 100.0).clamp(0.0, 1.0);
    match effect {
        "off" => vec![None; n],
        "breathing" => vec![Some(palette::scale(color, k * (0.15 + 0.85 * (0.5 - 0.5 * (t * 2.4).cos())))); n],
        "flashing" => vec![if (t * 2.0) % 1.0 < 0.5 { Some(palette::scale(color, k)) } else { None }; n],
        "spectrum" => vec![Some(palette::hsv_to_hex((t * 60.0) % 360.0, 1.0, k)); n],
        "rainbow" => (0..n).map(|i| Some(palette::hsv_to_hex((t * 90.0 + i as f64 * 360.0 / n.max(12) as f64) % 360.0, 1.0, k))).collect(),
        _ => vec![Some(palette::scale(color, k)); n],
    }
}

/// Linux has no admin / PawnIO split: SMBus access through i2c-dev is what counts.
const LINUX: bool = cfg!(not(windows));

/// Windows: running as administrator. Linux: root or SMBus access (i2c-dev + udev rules).
fn detect_admin() -> bool {
    win::is_admin() || (LINUX && rgb::pawnio_installed())
}

/// PawnIO's page on Windows, OpenRGB's SMBus / udev notes on Linux.
fn smbus_url() -> &'static str {
    if LINUX { rgb::SMBUS_URL } else { rgb::PAWNIO_URL }
}

// ---------------------------------------------------------------------------
//  State
// ---------------------------------------------------------------------------
type Shared = Arc<Mutex<Box<dyn Backend>>>;

fn lock(be: &Shared) -> MutexGuard<'_, Box<dyn Backend>> {
    be.lock().unwrap_or_else(|e| e.into_inner())
}

/// One device write: key, name (for messages), what to send.
type Job = (String, String, HwState);

#[derive(Clone, PartialEq)]
enum ListAct {
    None,
    Select(String),
    Profile(String),
    Add,
}

#[derive(Clone, Copy)]
enum MsgAct {
    Retry,
    Download,
    Choose,
    Rescan,
    PawnIo,
}

/// What a preview row shows; the dots model is repainted by the animation timer.
struct PreviewSpec {
    effect: String,
    color: String,
    brightness: f64,
    dots: Rc<VecModel<Dot>>,
}

struct CalState {
    key: String,
    name: String,
    mode: String,
    values: config::Cal,
}

/// What the controls of the right pane edit.
#[derive(Clone)]
enum Cur {
    All,
    Dev(Device),
    Zone(Device, String),
}

struct State {
    settings: Settings,
    settings_path: PathBuf,
    data_dir: PathBuf,
    system_lang: String,
    admin: bool,
    /// Demo mode works on a blank copy of the lighting settings; the real ones stay here
    /// and are what goes to the file (and to the boot task).
    real_lighting: Option<Lighting>,
    backend: Shared,
    // ---- connection
    /// connecting | error | ready
    phase: &'static str,
    error: String,
    detail: String,
    progress: Arc<Mutex<(String, usize)>>,
    connecting: bool,
    exe_text: String,
    devices: Vec<Device>,
    sel: String,
    applying: bool,
    pending: Option<Vec<Job>>,
    resizing: HashSet<(String, String, i64)>,
    autostart: bool,
    status: String,
    // ---- view bookkeeping
    list_acts: Vec<ListAct>,
    msg_acts: Vec<MsgAct>,
    banner_keys: Vec<String>,
    zone_keys: Vec<String>,
    chip_values: Vec<String>,
    dir_values: Vec<i64>,
    headers: Vec<String>,
    preview: Vec<PreviewSpec>,
    /// Hue (degrees) and saturation of the colour being dragged.
    pick: (f64, f64),
    cal: Option<CalState>,
    started: Instant,
    // ---- popups
    toast_gen: u64,
    picker: scope_common::picker::Shared,
    picker_show: Option<scope_common::picker::Show>,
    system_dark: bool,
}

impl State {
    fn light(&mut self) -> &mut Lighting {
        &mut self.settings.light
    }

    fn visible(&self) -> Vec<Device> {
        self.devices.iter().filter(|d| rgb::visible(d, self.settings.peripherals)).cloned().collect()
    }

    fn device(&self, key: &str) -> Option<Device> {
        self.devices.iter().find(|d| d.key == key).cloned()
    }

    fn dev_state(&mut self, dev: &Device) -> &mut DevSt {
        let ok = self.settings.light.devices.get(&dev.key).map(|st| dev.mode(&st.mode).is_some()).unwrap_or(false);
        if !ok {
            self.settings.light.devices.insert(dev.key.clone(), config::default_state(dev));
        }
        self.settings.light.devices.get_mut(&dev.key).unwrap()
    }

    fn zone_state(&mut self, dev: &Device, name: &str) -> &mut ZoneSt {
        let st = self.dev_state(dev);
        let (color, brightness) = (st.color.clone(), st.brightness);
        let ok = st.zones.get(name).map(|z| valid_hex(&z.color).is_some()).unwrap_or(false);
        if !ok {
            st.zones.insert(name.into(), ZoneSt { color, brightness, label: None });
        }
        st.zones.get_mut(name).unwrap()
    }

    fn zone_title(&mut self, dev: &Device, z: &str) -> String {
        self.zone_state(dev, z).label.clone().unwrap_or_else(|| z.to_string())
    }

    fn selected_zone(&self) -> Option<String> {
        self.sel.split_once(ZONE_SEP).map(|(_, z)| z.to_string()).filter(|z| !z.is_empty())
    }

    fn sel_valid(&mut self) -> bool {
        if self.sel == "all" {
            return true;
        }
        let (key, zone) = self.sel.split_once(ZONE_SEP).map(|(k, z)| (k.to_string(), Some(z.to_string()))).unwrap_or((self.sel.clone(), None));
        let Some(dev) = self.visible().into_iter().find(|d| d.key == key) else { return false };
        match zone {
            None => true,
            Some(z) => self.dev_state(&dev).split && dev.zone(&z).is_some(),
        }
    }

    fn current(&self) -> Cur {
        if self.sel == "all" {
            return Cur::All;
        }
        let key = self.sel.split(ZONE_SEP).next().unwrap_or("");
        match (self.device(key), self.selected_zone()) {
            (Some(d), Some(z)) => Cur::Zone(d, z),
            (Some(d), None) => Cur::Dev(d),
            _ => Cur::All,
        }
    }

    /// (colour, brightness, speed, direction) of what the controls edit.
    fn values(&mut self) -> (String, f64, f64, Option<i64>) {
        match self.current() {
            Cur::All => {
                let s = &self.settings.light.sync;
                (s.color.clone(), s.brightness, s.speed, None)
            }
            Cur::Dev(d) => {
                let st = self.dev_state(&d);
                (st.color.clone(), st.brightness, st.speed, st.direction)
            }
            Cur::Zone(d, z) => {
                let zs = self.zone_state(&d, &z);
                (zs.color.clone(), zs.brightness, 50.0, None)
            }
        }
    }

    fn mode_now(&mut self) -> Option<Mode> {
        match self.current() {
            Cur::Zone(..) => Some(Mode::new("zone", false, true, &[], "per_led")),
            Cur::All => {
                let eid = self.settings.light.sync.effect.clone();
                let uses = rgb::COLOURED_EFFECTS.contains(&eid.as_str());
                let speed = self.visible().iter().filter_map(|d| rgb::resolve_effect(d, &eid).and_then(|(m, _)| d.mode(&m).cloned())).any(|m| m.speed);
                Some(Mode { name: eid.clone(), speed: speed && eid != "static", brightness: eid != "off", directions: Vec::new(), colors: if uses { "mode" } else { "none" } })
            }
            Cur::Dev(d) => {
                let mode = self.dev_state(&d).mode.clone();
                d.mode(&mode).cloned()
            }
        }
    }

    fn job(&mut self, dev: &Device) -> Job {
        let st = self.dev_state(dev).clone();
        (dev.key.clone(), dev.name.clone(), config::for_hardware(&self.settings.light, &dev.key, &st))
    }

    /// [(device, [zone names])] of addressable headers still at 0 LEDs.
    fn dark_headers(&self) -> Vec<(Device, Vec<String>)> {
        self.visible()
            .into_iter()
            .filter_map(|d| {
                let zs: Vec<String> = d.zones.iter().filter(|z| z.resizable() && z.leds == 0).map(|z| z.name.clone()).collect();
                (!zs.is_empty()).then_some((d, zs))
            })
            .collect()
    }
}

/// The device's plain-colour mode used to show the white test, or None.
fn calibration_mode(dev: &Device) -> Option<String> {
    let (name, _) = rgb::resolve_effect(dev, "static")?;
    dev.mode(&name).filter(|m| m.uses_color()).map(|m| m.name.clone())
}

#[derive(Clone)]
struct Ctx {
    st: Rc<RefCell<State>>,
    app: slint::Weak<AppWindow>,
}

thread_local! {
    static CTX: RefCell<Option<Ctx>> = const { RefCell::new(None) };
}

fn with_ctx(f: impl FnOnce(&Ctx)) {
    let ctx = CTX.with(|c| c.borrow().clone());
    if let Some(ctx) = ctx {
        f(&ctx);
    }
}

/// `job` on a worker thread, then `done(ctx, result)` on the UI thread.
fn work<T: Send + 'static>(job: impl FnOnce() -> T + Send + 'static, done: impl FnOnce(&Ctx, T) + Send + 'static) {
    scope_common::spawn(job, move |r| with_ctx(|c| done(c, r)));
}

fn ss(s: impl AsRef<str>) -> SharedString {
    SharedString::from(s.as_ref())
}

fn model<T: Clone + 'static>(v: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(v))
}

fn col(hex: &str) -> Color {
    palette::color(hex)
}

fn marker(eid: &str, color: &str) -> Marker {
    match eid {
        "off" => Marker { kind: ss("off"), tint: Color::default() },
        "spectrum" | "rainbow" => Marker { kind: ss("rainbow"), tint: Color::default() },
        _ => Marker { kind: ss("color"), tint: col(color) },
    }
}

impl Ctx {
    fn app(&self) -> AppWindow {
        self.app.upgrade().expect("window is gone")
    }

    fn save(&self) {
        let st = self.st.borrow();
        let light = st.real_lighting.as_ref().unwrap_or(&st.settings.light); // demo: never store made-up devices
        cfg::save(&st.settings_path, &config::to_json(&st.settings, light));
    }

    fn backend(&self) -> Shared {
        self.st.borrow().backend.clone()
    }

    // ---- theme ----------------------------------------------------------------
    fn apply_theme(&self) {
        let (accent, accent_color, mode) = {
            let st = self.st.borrow();
            (st.settings.accent.clone(), st.settings.accent_color.clone(), st.settings.mode.clone())
        };
        let pal = palette::palette_for(&accent, &accent_color, Neutrals::Scope);
        self.st.borrow_mut().system_dark = palette::system_dark();
        let colors = palette::theme_colors(&pal, Neutrals::Scope, palette::mode_is_dark(&mode));
        let app = self.app();
        scope_common::apply_theme_colors!(app.global::<Theme>(), &colors);
    }

    fn set_mode(&self, mode: &str) {
        self.st.borrow_mut().settings.mode = mode.into();
        self.save();
        self.apply_theme();
        self.render_all();
    }

    fn set_accent(&self, accent: &str) {
        self.st.borrow_mut().settings.accent = accent.into();
        self.save();
        self.apply_theme();
        self.render_all();
    }

    /// value: "" (the scheme's blue) | "#RRGGBB" | "windows".
    fn set_accent_color(&self, value: &str) {
        self.st.borrow_mut().settings.accent_color = value.into();
        self.set_accent("color");
    }

    fn set_language(&self, code: &str) {
        self.st.borrow_mut().settings.language = code.into();
        self.save();
        let lang = i18n::set_language(code, &self.st.borrow().system_lang);
        self.app().global::<T>().set_lang(ss(lang));
        self.render_all();
    }

    // ---- toast ------------------------------------------------------------------
    fn toast(&self, msg: &str, ok: bool) {
        let generation = {
            let mut st = self.st.borrow_mut();
            st.toast_gen += 1;
            st.toast_gen
        };
        let app = self.app();
        let ui = app.global::<Ui>();
        ui.set_toast_text(ss(msg));
        ui.set_toast_ok(ok);
        ui.set_toast_shown(true);
        let me = self.clone();
        scope_common::after(if ok { 4000 } else { 7000 }, move || {
            if me.st.borrow().toast_gen == generation {
                me.app().global::<Ui>().set_toast_shown(false);
            }
        });
    }

    fn set_status(&self, text: &str) {
        self.st.borrow_mut().status = text.into();
        let shown = if text.is_empty() { tr!("Ready") } else { text.to_string() };
        self.app().global::<Ui>().set_status_left(ss(shown));
    }

    // ---- hardware -----------------------------------------------------------------
    /// Apply jobs in a worker thread; newer requests replace queued ones.
    fn push(&self, jobs: Vec<Job>) {
        {
            let mut st = self.st.borrow_mut();
            if st.applying {
                st.pending = Some(jobs);
                return;
            }
            st.applying = true;
        }
        self.run_jobs(jobs, true);
    }

    fn run_jobs(&self, jobs: Vec<Job>, may_retry: bool) {
        let be = self.backend();
        work(
            move || {
                let mut errors = Vec::new();
                {
                    let mut b = lock(&be);
                    for (key, name, hs) in &jobs {
                        if let Err(e) = b.apply(key, hs, false) {
                            errors.push(format!("{name}: {e}"));
                        }
                    }
                }
                let lost = !errors.is_empty() && !lock(&be).alive();
                (jobs, errors, lost)
            },
            move |c, (jobs, errors, lost)| {
                if lost && may_retry {
                    // OpenRGB is gone: it crashed, or it was the startup task's and left
                    // with it. Start one of our own and try this batch once more.
                    c.connect(Some(jobs));
                    return;
                }
                if let Some(first) = errors.first() {
                    eprintln!("{}", errors.join("\n"));
                    c.toast(&tr!("Couldn't apply: {err}", err = first), false);
                }
                c.next_jobs();
            },
        );
    }

    fn next_jobs(&self) {
        let next = self.st.borrow_mut().pending.take();
        match next {
            Some(jobs) => self.run_jobs(jobs, true),
            None => {
                self.st.borrow_mut().applying = false;
                self.set_status(&tr!("Applied"));
            }
        }
    }

    fn apply_current(&self) {
        let cur = self.st.borrow().current();
        match cur {
            Cur::Dev(d) | Cur::Zone(d, _) => {
                self.save();
                let job = self.st.borrow_mut().job(&d);
                self.push(vec![job]);
            }
            Cur::All => {
                let (jobs, missing) = {
                    let mut st = self.st.borrow_mut();
                    let sync = st.settings.light.sync.clone();
                    let (mut jobs, mut missing) = (Vec::new(), Vec::new());
                    for d in st.visible() {
                        let Some((mode_name, over)) = rgb::resolve_effect(&d, &sync.effect) else {
                            missing.push(d.name.clone());
                            continue;
                        };
                        let dir = d.mode(&mode_name).and_then(|m| m.directions.first().copied());
                        let old_zones = st.settings.light.devices.get(&d.key).map(|o| o.zones.clone()).unwrap_or_default();
                        // sync ends the split, the zone colours stay
                        let ds = DevSt {
                            mode: mode_name,
                            color: over.unwrap_or(sync.color.clone()),
                            speed: sync.speed,
                            brightness: sync.brightness,
                            direction: dir,
                            split: false,
                            zones: old_zones,
                        };
                        st.light().devices.insert(d.key.clone(), ds);
                        jobs.push(st.job(&d));
                    }
                    (jobs, missing)
                };
                self.save();
                if !missing.is_empty() {
                    self.toast(&tr!("Not supported by: {names}", names = missing.join(", ")), true);
                }
                self.push(jobs);
            }
        }
    }

    fn all_off(&self) {
        let jobs = {
            let mut st = self.st.borrow_mut();
            let mut jobs = Vec::new();
            for d in st.visible() {
                if let Some((mode, over)) = rgb::resolve_effect(&d, "off") {
                    let ds = st.dev_state(&d);
                    ds.mode = mode;
                    ds.split = false;
                    if let Some(c) = over {
                        ds.color = c;
                    }
                    jobs.push(st.job(&d));
                }
            }
            st.light().sync.effect = "off".into();
            jobs
        };
        self.save();
        self.render_all();
        self.push(jobs);
    }

    fn save_to_device(&self) {
        let Cur::Dev(dev) = self.st.borrow().current() else { return };
        let (key, name, hs) = self.st.borrow_mut().job(&dev);
        let be = self.backend();
        work(
            move || lock(&be).apply(&key, &hs, true),
            move |c, r| match r {
                Ok(()) => c.toast(&tr!("Saved to {name}", name = name), true),
                Err(e) => c.toast(&tr!("Couldn't save: {err}", err = e), false),
            },
        );
    }

    // ---- connect --------------------------------------------------------------------
    /// (Re)start OpenRGB and read the devices; `retry` is a batch to send once ready.
    fn connect(&self, retry: Option<Vec<Job>>) {
        {
            let mut st = self.st.borrow_mut();
            if st.connecting {
                // F5 / "Try again" while connecting
                if retry.is_some() {
                    st.applying = false;
                    st.pending = None;
                }
                return;
            }
            st.connecting = true;
            st.phase = "connecting";
            st.error.clear();
            st.detail.clear();
            *st.progress.lock().unwrap_or_else(|e| e.into_inner()) = ("starting".into(), 0);
        }
        self.render_all();
        let (be, prog, zones) = {
            let st = self.st.borrow();
            (st.backend.clone(), st.progress.clone(), st.settings.light.zones.clone())
        };
        work(
            move || {
                let mut b = lock(&be);
                // drop the old connection and the OpenRGB we started: a retry after an
                // error or a newly chosen OpenRGB.exe must not reuse them
                b.close();
                let progress = |stage: &str, n: usize| *prog.lock().unwrap_or_else(|e| e.into_inner()) = (stage.to_string(), n);
                let result = b.start(&progress).map(|()| {
                    config::restore_sizes(b.as_mut(), &zones);
                    b.devices()
                });
                let exe = if b.external() { String::new() } else { b.exe() };
                drop(b);
                (result, exe, autostart::enabled())
            },
            move |c, (result, exe, auto)| c.connected(result, exe, auto, retry),
        );
    }

    fn connected(&self, result: Result<Vec<Device>, rgb::BackendError>, exe: String, auto: bool, retry: Option<Vec<Job>>) {
        let (ready, admin, data_dir) = {
            let mut st = self.st.borrow_mut();
            st.connecting = false;
            st.exe_text = exe;
            match result {
                Ok(devs) => {
                    st.devices = devs;
                    st.phase = "ready";
                }
                Err(e) => {
                    eprintln!("OpenRGB: {e}");
                    st.phase = "error";
                    st.error = e.code().into();
                    st.detail = e.detail();
                }
            }
            if !st.sel_valid() {
                st.sel = "all".into();
            }
            st.autostart = auto;
            (st.phase == "ready", st.admin, st.data_dir.clone())
        };
        if auto && admin {
            // an old sign-in task or a moved EXE: point the task at this copy
            std::thread::spawn(move || {
                if let Err(e) = autostart::enable(&data_dir, None) {
                    eprintln!("startup task: {e}");
                }
            });
        }
        let n = self.st.borrow().visible().len();
        self.set_status(&if ready { tr!("{n} devices", n = n) } else { String::new() });
        self.render_all();
        if ready {
            self.check_ram();
        }
        if let Some(jobs) = retry {
            if ready {
                self.run_jobs(jobs, false);
            } else {
                let mut st = self.st.borrow_mut();
                st.applying = false;
                st.pending = None;
            }
        }
    }

    /// A stick whose RGB chip stopped answering drops out of OpenRGB and runs its own
    /// default effect: say so instead of leaving it a mystery.
    fn check_ram(&self) {
        let found: usize = self.st.borrow().devices.iter().filter(|d| d.kind == "dram").map(|d| d.modules()).sum();
        if found == 0 {
            return; // no RGB RAM at all
        }
        let be = self.backend();
        work(
            move || lock(&be).dimms(),
            move |c, total| {
                if total > found {
                    c.toast(&tr!("RAM lighting found on {found} of {total} sticks. Shut down, unplug the PC for 30 s, then rescan.", found = found, total = total), false);
                }
            },
        );
    }

    fn rescan(&self) {
        if self.st.borrow().phase != "ready" {
            self.connect(None);
            return;
        }
        self.set_status(&tr!("Detecting devices…"));
        let be = self.backend();
        work(
            move || {
                let mut b = lock(&be);
                let r = b.rescan().map(|()| b.devices());
                let alive = r.is_ok() || b.alive();
                (r, alive)
            },
            |c, (r, alive)| {
                match r {
                    Ok(devs) => c.st.borrow_mut().devices = devs,
                    Err(_) if !alive => {
                        c.connect(None);
                        return;
                    }
                    Err(e) => c.toast(&tr!("Couldn't rescan: {err}", err = e), false),
                }
                let n = {
                    let mut st = c.st.borrow_mut();
                    if !st.sel_valid() {
                        st.sel = "all".into();
                    }
                    st.visible().len()
                };
                c.set_status(&tr!("{n} devices", n = n));
                c.render_all();
                c.check_ram();
            },
        );
    }

    /// A new backend (demo switch, another OpenRGB.exe); the old one is closed off the UI thread.
    fn replace_backend(&self, demo: bool) {
        let (data_dir, exe) = {
            let st = self.st.borrow();
            (st.data_dir.clone(), st.settings.openrgb.clone())
        };
        let new: Shared = Arc::new(Mutex::new(rgb::make_backend(&data_dir, &exe, demo, false)));
        let old = std::mem::replace(&mut self.st.borrow_mut().backend, new);
        std::thread::spawn(move || lock(&old).close()); // stops the OpenRGB we started
    }

    fn choose_openrgb(&self) {
        let dialog = if LINUX {
            rfd::FileDialog::new().set_title(tr!("Choose OpenRGB"))
        } else {
            rfd::FileDialog::new().set_title(tr!("Choose OpenRGB.exe")).add_filter("OpenRGB", &["exe"])
        };
        let Some(path) = dialog.pick_file() else { return };
        self.st.borrow_mut().settings.openrgb = path.display().to_string();
        self.save();
        let demo = self.st.borrow().real_lighting.is_some();
        self.replace_backend(demo);
        self.connect(None);
    }

    /// Swap the backend: made-up devices <-> OpenRGB. The real lighting settings are set
    /// aside while the demo runs and come back untouched afterwards.
    fn set_demo(&self, on: bool) {
        {
            let mut st = self.st.borrow_mut();
            if on == st.real_lighting.is_some() {
                return;
            }
            if on {
                st.real_lighting = Some(std::mem::take(&mut st.settings.light));
            } else if let Some(real) = st.real_lighting.take() {
                st.settings.light = real;
            }
            st.settings.demo = on;
            st.devices.clear();
            st.sel = st.settings.light.selected.clone();
        }
        self.save();
        self.replace_backend(on);
        self.connect(None);
    }

    // ---- selection / editing ----------------------------------------------------------
    fn select(&self, key: &str) {
        {
            let mut st = self.st.borrow_mut();
            st.sel = key.into();
            st.light().selected = key.into();
        }
        self.save();
        self.render_list();
        self.render_detail();
    }

    /// After a state change: update every device's state first (the "All" view rewrites
    /// them), then repaint list markers + preview, then send to the hardware.
    fn changed(&self) {
        self.apply_current();
        self.render_list();
        self.render_detail();
    }

    fn set_value(&self, name: &str, color: Option<String>, value: f64) {
        {
            let mut st = self.st.borrow_mut();
            let v = palette::py_round(value);
            match st.current() {
                Cur::All => {
                    let s = &mut st.light().sync;
                    match name {
                        "color" => s.color = color.unwrap_or_default(),
                        "brightness" => s.brightness = v,
                        "speed" => s.speed = v,
                        _ => {}
                    }
                }
                Cur::Dev(d) => {
                    let s = st.dev_state(&d);
                    match name {
                        "color" => s.color = color.unwrap_or_default(),
                        "brightness" => s.brightness = v,
                        "speed" => s.speed = v,
                        "direction" => s.direction = Some(value as i64),
                        _ => {}
                    }
                }
                Cur::Zone(d, z) => {
                    let s = st.zone_state(&d, &z);
                    match name {
                        "color" => s.color = color.unwrap_or_default(),
                        "brightness" => s.brightness = v,
                        _ => {}
                    }
                }
            }
        }
        self.changed();
    }

    fn set_color(&self, hex: &str) {
        self.set_value("color", Some(hex.to_string()), 0.0);
    }

    fn pick_effect(&self, eid: &str) {
        self.st.borrow_mut().light().sync.effect = eid.into();
        self.changed();
    }

    fn pick_mode(&self, name: &str) {
        {
            let mut st = self.st.borrow_mut();
            let Cur::Dev(d) = st.current() else { return };
            let m = d.mode(name).cloned();
            let s = st.dev_state(&d);
            s.mode = name.into();
            if s.split && !m.as_ref().map(|m| m.colors == "per_led").unwrap_or(false) {
                s.split = false; // an effect for the whole device again
            }
            if let Some(m) = m
                && !m.directions.is_empty()
                && !s.direction.map(|d| m.directions.contains(&d)).unwrap_or(false)
            {
                s.direction = Some(m.directions[0]);
            }
        }
        self.changed();
    }

    fn chip(&self, i: usize) {
        let (value, all) = {
            let st = self.st.borrow();
            (st.chip_values.get(i).cloned(), matches!(st.current(), Cur::All))
        };
        let Some(v) = value else { return };
        if all { self.pick_effect(&v) } else { self.pick_mode(&v) }
    }

    fn set_split(&self, on: bool) {
        {
            let mut st = self.st.borrow_mut();
            let Cur::Dev(d) = st.current() else { return };
            let per_led = rgb::per_led_mode(&d).map(|m| m.name.clone());
            let zones: Vec<String> = rgb::split_zones(&d).iter().map(|z| z.name.clone()).collect();
            let s = st.dev_state(&d);
            s.split = on;
            if on && let Some(m) = per_led {
                s.mode = m;
            }
            if on {
                for z in zones {
                    st.zone_state(&d, &z);
                }
            }
        }
        self.changed();
    }

    fn commit_zone_name(&self, text: &str) {
        {
            let mut st = self.st.borrow_mut();
            let Cur::Zone(d, z) = st.current() else { return };
            let zs = st.zone_state(&d, &z);
            let name = text.trim();
            if name == zs.label.as_deref().unwrap_or("") {
                return;
            }
            zs.label = (!name.is_empty()).then(|| name.to_string());
        }
        self.save();
        self.render_list();
        self.render_detail();
    }

    fn color_moved(&self, h01: f64, s: f64, final_: bool) {
        let hue = h01 * 360.0;
        self.st.borrow_mut().pick = (hue, s);
        let color = palette::hsv_to_hex(hue, s, 1.0);
        if final_ {
            self.set_color(&color);
            return;
        }
        let app = self.app();
        let ui = app.global::<Ui>();
        ui.set_color(col(&color));
        ui.set_color_hex(ss(&color));
        ui.set_hue(h01 as f32);
        ui.set_sat(s as f32);
        ui.set_hue_thumb(col(&palette::hsv_to_hex(hue, 1.0, 1.0)));
        ui.set_sat_full(col(&palette::hsv_to_hex(hue, 1.0, 1.0)));
    }

    fn hex_accepted(&self, text: &str) {
        let current = self.st.borrow_mut().values().0;
        match valid_hex(text) {
            None => self.toast(&tr!("Use a colour like #89CFF0"), false),
            Some(c) if c != current.to_uppercase() => self.set_color(&c),
            _ => {}
        }
    }

    fn set_zone_size(&self, key: String, zone: String, n: i64) {
        let tag = (key.clone(), zone.clone(), n);
        if !self.st.borrow_mut().resizing.insert(tag.clone()) {
            return; // the same request is on its way (Enter, then focus lost)
        }
        let be = self.backend();
        work(
            move || {
                let mut b = lock(&be);
                b.resize(&key, &zone, n).map(|got| (key, zone, got, b.devices()))
            },
            move |c, r| {
                c.st.borrow_mut().resizing.remove(&tag);
                let (key, zone, n, devs) = match r {
                    Ok(v) => v,
                    Err(e) => {
                        c.toast(&tr!("Couldn't change {zone}: {err}", zone = tag.1, err = e), false);
                        return;
                    }
                };
                let job = {
                    let mut st = c.st.borrow_mut();
                    st.light().zones.entry(key.clone()).or_default().insert(zone.clone(), n);
                    st.devices = devs;
                    st.device(&key).map(|d| st.job(&d))
                };
                c.save();
                c.render_list();
                c.render_detail();
                c.toast(&tr!("{zone}: {n} LEDs", zone = zone, n = n), true);
                if let Some(job) = job {
                    c.push(vec![job]); // light the new LEDs
                }
            },
        );
    }

    fn header_commit(&self, i: usize, text: &str) {
        let Ok(n) = text.trim().parse::<i64>() else { return };
        let (key, zone, leds) = {
            let st = self.st.borrow();
            let Cur::Dev(d) = st.current() else { return };
            let Some(zone) = st.headers.get(i).cloned() else { return };
            let leds = d.zone(&zone).map(|z| z.leds).unwrap_or(-1);
            (d.key.clone(), zone, leds)
        };
        if n != leds {
            self.set_zone_size(key, zone, n);
        }
    }

    fn header_chip(&self, i: usize, j: usize) {
        let (key, zone, hi) = {
            let st = self.st.borrow();
            let Cur::Dev(d) = st.current() else { return };
            let Some(zone) = st.headers.get(i).cloned() else { return };
            let hi = d.zone(&zone).map(|z| z.hi).unwrap_or(0);
            (d.key.clone(), zone, hi)
        };
        if let Some(&n) = HEADER_CHIPS.iter().filter(|&&n| n <= hi).nth(j) {
            self.set_zone_size(key, zone, n);
        }
    }

    // ---- profiles -----------------------------------------------------------------------
    fn open_save_profile(&self) {
        let app = self.app();
        let ui = app.global::<Ui>();
        ui.set_profile_name(SharedString::new());
        ui.set_dialog(ss("profile"));
    }

    fn save_profile(&self, name: &str) {
        let name = name.trim().to_string();
        if name.is_empty() {
            return;
        }
        {
            let mut st = self.st.borrow_mut();
            let p = Profile { sync: st.settings.light.sync.to_map(), devices: st.settings.light.devices.clone() };
            st.light().profiles.insert(name.clone(), p);
        }
        self.save();
        self.close_dialog();
        self.render_list();
        self.toast(&tr!("Profile \"{name}\" saved", name = name), true);
    }

    fn load_profile(&self, name: &str) {
        let jobs = {
            let mut st = self.st.borrow_mut();
            let Some(p) = st.settings.light.profiles.get(name).cloned() else { return };
            st.light().sync.merge(&p.sync);
            st.light().devices.extend(p.devices);
            st.visible().iter().map(|d| st.job(d)).collect::<Vec<_>>()
        };
        self.save();
        self.render_all();
        self.toast(&tr!("Profile \"{name}\" applied", name = name), true);
        self.push(jobs);
    }

    fn delete_profile(&self, name: &str) {
        self.st.borrow_mut().light().profiles.remove(name);
        self.save();
        self.render_list();
    }

    fn list_clicked(&self, i: usize) {
        let act = self.st.borrow().list_acts.get(i).cloned().unwrap_or(ListAct::None);
        match act {
            ListAct::Select(k) => self.select(&k),
            ListAct::Profile(n) => self.load_profile(&n),
            ListAct::Add => self.open_save_profile(),
            ListAct::None => {}
        }
    }

    fn profile_delete(&self, i: usize) {
        let act = self.st.borrow().list_acts.get(i).cloned();
        if let Some(ListAct::Profile(n)) = act {
            self.delete_profile(&n);
        }
    }

    // ---- colour calibration -----------------------------------------------------------
    /// White test: the device lights white, the user marks which way it leans and how
    /// much; rgb::calibrate dims those channels in every colour sent to this device.
    fn open_calibration(&self) {
        let Cur::Dev(dev) = self.st.borrow().current() else { return };
        let Some(mode) = calibration_mode(&dev) else { return };
        let values = self.st.borrow().settings.light.calibration.get(&dev.key).cloned().unwrap_or_default();
        self.st.borrow_mut().cal = Some(CalState { key: dev.key.clone(), name: dev.name.clone(), mode, values });
        self.render_cal();
        self.app().global::<Ui>().set_dialog(ss("cal"));
        self.show_white();
    }

    fn render_cal(&self) {
        let st = self.st.borrow();
        let Some(cal) = &st.cal else { return };
        let app = self.app();
        let ui = app.global::<Ui>();
        ui.set_cal_body(ss(tr!("{name} is lit white now. Mark the tint you see and move the slider until it looks white.", name = cal.name)));
        let rows: Vec<CalCh> = rgb::CAL_CHANNELS
            .iter()
            .zip(CAL_LABELS)
            .map(|(c, (text, tint))| CalCh { text: ss(tr!(text)), tint: col(tint), on: cal.values.contains_key(*c), pct: cal.values.get(*c).copied().unwrap_or(0.0) as f32 })
            .collect();
        ui.set_cal(model(rows));
    }

    fn show_white(&self) {
        let (key, hs) = {
            let st = self.st.borrow();
            let Some(cal) = &st.cal else { return };
            let hs = HwState { mode: cal.mode.clone(), color: rgb::calibrate("#FFFFFF", Some(&cal.values)), speed: 50.0, brightness: 100.0, ..Default::default() };
            (cal.key.clone(), hs)
        };
        let be = self.backend();
        work(
            move || lock(&be).apply(&key, &hs, false),
            |c, r| {
                if let Err(e) = r {
                    c.toast(&tr!("Couldn't apply: {err}", err = e), false);
                }
            },
        );
    }

    fn cal_toggle(&self, i: usize) {
        {
            let mut st = self.st.borrow_mut();
            let Some(cal) = st.cal.as_mut() else { return };
            let c = rgb::CAL_CHANNELS[i.min(2)].to_string();
            if cal.values.remove(&c).is_none() {
                cal.values.insert(c, 50.0);
            }
        }
        self.render_cal();
        self.show_white();
    }

    fn cal_moved(&self, i: usize, v: f32) {
        let app = self.app();
        let rows = app.global::<Ui>().get_cal();
        if let Some(mut row) = rows.row_data(i) {
            row.pct = v.round();
            rows.set_row_data(i, row);
        }
    }

    fn cal_released(&self, i: usize, v: f32) {
        if let Some(cal) = self.st.borrow_mut().cal.as_mut() {
            cal.values.insert(rgb::CAL_CHANNELS[i.min(2)].into(), v.round() as f64);
        }
        self.show_white();
    }

    fn cal_again(&self) {
        if let Some(cal) = self.st.borrow_mut().cal.as_mut() {
            cal.values.clear();
        }
        self.render_cal();
        self.show_white();
    }

    fn cal_finish(&self, keep: bool) {
        let Some(cal) = self.st.borrow_mut().cal.take() else { return };
        if keep {
            {
                let mut st = self.st.borrow_mut();
                if cal.values.is_empty() {
                    st.light().calibration.remove(&cal.key);
                } else {
                    st.light().calibration.insert(cal.key.clone(), cal.values.clone());
                }
            }
            self.save();
            self.toast(&tr!("Calibration saved for {name}", name = cal.name), true);
        }
        self.close_dialog();
        let job = {
            let mut st = self.st.borrow_mut();
            st.device(&cal.key).map(|d| st.job(&d))
        };
        if let Some(job) = job {
            self.push(vec![job]); // back to its lighting
        }
    }

    // ---- settings -------------------------------------------------------------------------
    fn open_settings(&self) {
        self.render_settings();
        self.app().global::<Ui>().set_dialog(ss("settings"));
    }

    fn close_dialog(&self) {
        self.app().global::<Ui>().set_dialog(SharedString::new());
        self.app().invoke_focus_keys();
    }

    fn render_settings(&self) {
        let st = self.st.borrow();
        let s = &st.settings;
        let app = self.app();
        let ui = app.global::<Ui>();
        ui.set_set_mode(THEMES.iter().position(|m| *m == s.mode).unwrap_or(0) as i32);
        ui.set_set_accent(ACCENTS.iter().position(|a| *a == s.accent).unwrap_or(0) as i32);
        ui.set_set_color(s.accent == "color");
        let swatch = palette::accent_source(&s.accent_color).unwrap_or_else(|| palette::BLUE.to_string());
        ui.set_set_swatch(col(&swatch));
        ui.set_set_can_reset(!s.accent_color.is_empty());
        ui.set_set_lang(LANGS.iter().position(|l| *l == s.language).unwrap_or(0) as i32);
        ui.set_set_autostart(st.autostart);
        ui.set_set_peripherals(s.peripherals);
        ui.set_set_demo(st.real_lighting.is_some());
        let exe = if !st.exe_text.is_empty() {
            st.exe_text.clone()
        } else if st.phase == "ready" {
            tr!("external OpenRGB server")
        } else {
            "—".into()
        };
        ui.set_set_openrgb(ss(tr!("OpenRGB: {path}", path = exe)));
        let pawn = rgb::pawnio_installed();
        ui.set_set_pawn_ok(pawn);
        if LINUX {
            ui.set_set_pawn(ss(if pawn { tr!("SMBus access (i2c-dev): yes") } else { tr!("SMBus access (i2c-dev): no — needed for RAM and some boards") }));
            ui.set_set_admin(ss(tr!("Administrator rights are not needed: OpenRGB's udev rules give access to the devices.")));
        } else {
            ui.set_set_pawn(ss(if pawn { tr!("PawnIO driver: installed") } else { tr!("PawnIO driver: not installed (needed for RAM and some boards)") }));
            ui.set_set_admin(ss(if st.admin { tr!("Administrator: yes") } else { tr!("Administrator: no — RAM and some boards won't show up") }));
        }
        ui.set_set_about(ss(format!(
            "{APP_NAME} {APP_VERSION} · by bpsx444 · Rust · Slint 1.19 · {}",
            tr!("Settings: {path}", path = st.settings_path.display())
        )));
    }

    fn toggle_autostart(&self, want: bool) {
        let data_dir = self.st.borrow().data_dir.clone();
        work(
            move || if want { autostart::enable(&data_dir, None) } else { autostart::disable() },
            move |c, r| {
                match r {
                    Ok(()) => {
                        c.st.borrow_mut().autostart = want;
                        c.toast(&if want { tr!("Lighting will be turned on at startup") } else { tr!("Startup task removed") }, true);
                    }
                    Err(autostart::Error::NotInstalled(_)) => c.toast(&tr!("Install NLightin first: the startup task only runs the installed copy."), false),
                    Err(e) if LINUX => c.toast(&tr!("Couldn't change autostart: {err}", err = e), false),
                    Err(e) => c.toast(&tr!("Couldn't change the startup task (run as administrator): {err}", err = e), false),
                }
                c.render_settings();
            },
        );
    }

    fn toggle_peripherals(&self, on: bool) {
        {
            let mut st = self.st.borrow_mut();
            st.settings.peripherals = on;
            if !st.sel_valid() {
                st.sel = "all".into();
            }
        }
        self.save();
        self.render_all();
    }

    fn open_color_picker(&self) {
        let current = {
            let st = self.st.borrow();
            if st.settings.accent_color.is_empty() { palette::BLUE.to_string() } else { st.settings.accent_color.clone() }
        };
        let picker = scope_common::picker::Picker::new(&current);
        let show = self.st.borrow().picker_show.clone();
        if let Some(show) = show {
            show(&picker);
        }
        *self.st.borrow().picker.borrow_mut() = Some(picker);
        self.app().global::<Ui>().set_picker_open(true);
    }

    fn picker_close(&self, apply: bool) {
        let value = self.st.borrow().picker.borrow_mut().take().map(|p| p.value());
        self.app().global::<Ui>().set_picker_open(false);
        if let (true, Some(v)) = (apply, value) {
            self.set_accent_color(&v);
        }
    }

    // ---- message screens -------------------------------------------------------------------
    fn msg_button(&self, i: usize) {
        let act = self.st.borrow().msg_acts.get(i).copied();
        match act {
            Some(MsgAct::Retry) => self.connect(None),
            Some(MsgAct::Download) => {
                win::shell_open(rgb::OPENRGB_URL);
            }
            Some(MsgAct::Choose) => self.choose_openrgb(),
            Some(MsgAct::Rescan) => self.rescan(),
            Some(MsgAct::PawnIo) => {
                win::shell_open(smbus_url());
            }
            None => {}
        }
    }

    fn show_message(&self, icon: &str, title: &str, body: &str, extra: &str, buttons: Vec<(String, bool, &str, MsgAct)>) {
        let app = self.app();
        let ui = app.global::<Ui>();
        ui.set_view(ss("message"));
        ui.set_msg_icon(ss(icon));
        ui.set_msg_title(ss(title));
        ui.set_msg_body(ss(body));
        ui.set_msg_extra(ss(extra));
        ui.set_msg_buttons(model(buttons.iter().map(|(t, p, i, _)| MsgBtn { text: ss(t), primary: *p, icon: ss(i) }).collect()));
        self.st.borrow_mut().msg_acts = buttons.into_iter().map(|b| b.3).collect();
    }

    fn error_view(&self) {
        let (code, detail) = {
            let st = self.st.borrow();
            (st.error.clone(), st.detail.clone())
        };
        let retry = (tr!("Try again"), true, "", MsgAct::Retry);
        let choose = (if LINUX { tr!("Choose OpenRGB…") } else { tr!("Choose OpenRGB.exe…") }, false, "", MsgAct::Choose);
        if code == "not_found" {
            self.show_message(
                "search_off",
                &tr!("OpenRGB not found"),
                &if LINUX {
                    tr!("NLightin uses OpenRGB to talk to the lighting hardware. Install OpenRGB (for example: sudo pacman -S openrgb), put an OpenRGB AppImage next to NLightin, or point to the openrgb binary.")
                } else {
                    tr!("NLightin uses OpenRGB to talk to the lighting hardware. Reinstall NLightin (the installer brings OpenRGB along), install OpenRGB yourself, or point to OpenRGB.exe.")
                },
                "",
                vec![(tr!("Download OpenRGB"), false, "open_in_new", MsgAct::Download), choose, retry],
            );
        } else {
            self.show_message(
                "error_outline",
                &tr!("OpenRGB didn't start"),
                &tr!("Close other RGB software (MSI Center / Mystic Light, Armoury Crate, iCUE, SignalRGB) — they hold the same controllers — and try again."),
                &detail,
                vec![choose, retry],
            );
        }
    }

    fn empty_view(&self) {
        let (admin, hidden) = {
            let st = self.st.borrow();
            (st.admin, st.devices.len() - st.visible().len())
        };
        let pawn = rgb::pawnio_installed();
        let mut hints = vec![tr!("Close MSI Center / Mystic Light and other RGB apps, then rescan.")];
        if LINUX {
            if !pawn {
                hints.push(tr!("For RAM and some boards: load i2c-dev (sudo modprobe i2c-dev) and install OpenRGB's udev rules."));
            }
        } else {
            if !admin {
                hints.push(tr!("Run NLightin as administrator — RAM and some boards need it."));
            }
            if !pawn {
                hints.push(tr!("Install the PawnIO driver for RAM and older motherboards."));
            }
        }
        if hidden > 0 {
            hints.push(tr!("{n} keyboards / peripherals are hidden on purpose.", n = hidden));
        }
        let mut buttons = vec![(tr!("Rescan"), true, "", MsgAct::Rescan)];
        if !pawn {
            buttons.insert(0, (if LINUX { tr!("SMBus setup") } else { tr!("Get PawnIO") }, false, "open_in_new", MsgAct::PawnIo));
        }
        let body = hints.iter().map(|h| format!("• {h}")).collect::<Vec<_>>().join("\n");
        self.show_message("lightbulb_outline", &tr!("No lighting devices found"), &body, "", buttons);
    }

    // ---- render -------------------------------------------------------------------------------
    fn render_topbar(&self) {
        let st = self.st.borrow();
        let app = self.app();
        let ui = app.global::<Ui>();
        let theme = app.global::<Theme>();
        let n = st.visible().len();
        let ready = st.phase == "ready";
        let (dot, text) = if ready && st.real_lighting.is_some() {
            (theme.get_accent(), tr!("Demo · {n} devices", n = n))
        } else if ready {
            (theme.get_green(), tr!("OpenRGB · {n} devices", n = n))
        } else if st.phase == "connecting" {
            (theme.get_orange(), tr!("Connecting…"))
        } else {
            (theme.get_red(), tr!("OpenRGB isn't running"))
        };
        ui.set_status_dot(dot);
        ui.set_status_text(ss(text));
        ui.set_ready(ready);
        ui.set_admin(st.admin);
        ui.set_linux(LINUX);
        ui.set_status_left(ss(if st.status.is_empty() { tr!("Ready") } else { st.status.clone() }));
        ui.set_status_admin(ss(match (LINUX, st.admin) {
            (true, true) => tr!("Full access"),
            (true, false) => tr!("Limited mode — no SMBus access for RAM and some boards"),
            (false, true) => tr!("Administrator"),
            (false, false) => tr!("Limited mode — run as administrator for RAM and some boards"),
        }));
    }

    fn render_list(&self) {
        let mut items: Vec<ListItem> = Vec::new();
        let mut acts: Vec<ListAct> = Vec::new();
        {
            let mut st = self.st.borrow_mut();
            if st.phase == "ready" {
                if !st.sel_valid() {
                    st.sel = "all".into(); // e.g. a zone row after the split ended
                }
                if !rgb::EFFECTS.iter().any(|e| e.0 == st.settings.light.sync.effect) {
                    st.light().sync.effect = "static".into();
                }
                let sync = st.settings.light.sync.clone();
                let sel = st.sel.clone();
                let mut push = |item: ListItem, act: ListAct| {
                    items.push(item);
                    acts.push(act);
                };
                let label = |t: String| ListItem { kind: ss("label"), title: ss(t), ..Default::default() };
                let row = |key: &str, icon: &str, title: &str, sub: String, m: Marker, indent: bool| ListItem {
                    kind: ss("row"),
                    icon: ss(icon),
                    title: ss(title),
                    sub: ss(sub),
                    marker: m,
                    indent,
                    selected: sel == key,
                };
                push(label(tr!("Lighting")), ListAct::None);
                push(
                    row("all", "auto_awesome", &tr!("All devices"), tr!("Sync · {effect}", effect = tr!(effect_label(&sync.effect))), marker(&sync.effect, &sync.color), false),
                    ListAct::Select("all".into()),
                );
                push(label(tr!("Devices")), ListAct::None);
                let devs = st.visible();
                for d in &devs {
                    let kind = tr!(kind_name(&d.kind));
                    let zones: Vec<String> = rgb::split_zones(d).iter().map(|z| z.name.clone()).collect();
                    let ds = st.dev_state(d).clone();
                    if ds.split && !zones.is_empty() {
                        let first = st.zone_state(d, &zones[0]).color.clone();
                        push(row(&d.key, kind_icon(&d.kind), &d.name, format!("{kind} · {}", tr!("By zone")), marker("static", &first), false), ListAct::Select(d.key.clone()));
                        for zname in &zones {
                            let z = d.zone(zname).unwrap();
                            let zs = st.zone_state(d, zname).clone();
                            let key = format!("{}{ZONE_SEP}{zname}", d.key);
                            let title = zs.label.clone().unwrap_or_else(|| zname.clone());
                            let sub = if zs.label.is_some() { zname.clone() } else { tr!("Zone") };
                            push(row(&key, zone_icon(z), &title, sub, marker("static", &zs.color), true), ListAct::Select(key.clone()));
                        }
                        continue;
                    }
                    push(
                        row(&d.key, kind_icon(&d.kind), &d.name, format!("{kind} · {}", i18n::tr_ci(&ds.mode)), marker(rgb::effect_of(&ds.mode), &ds.color), false),
                        ListAct::Select(d.key.clone()),
                    );
                }
                if devs.is_empty() {
                    push(ListItem { kind: ss("none"), title: ss(tr!("No devices")), ..Default::default() }, ListAct::None);
                }
                push(label(tr!("Profiles")), ListAct::None);
                let mut names: Vec<String> = st.settings.light.profiles.keys().cloned().collect();
                names.sort_by_key(|n| n.to_lowercase());
                for n in names {
                    push(ListItem { kind: ss("profile"), title: ss(&n), ..Default::default() }, ListAct::Profile(n));
                }
                push(ListItem { kind: ss("add"), title: ss(tr!("Save as profile…")), ..Default::default() }, ListAct::Add);
            }
            st.list_acts = acts;
        }
        self.app().global::<Ui>().set_list(model(items));
    }

    fn render_detail(&self) {
        let phase = self.st.borrow().phase;
        let app = self.app();
        let ui = app.global::<Ui>();
        self.st.borrow_mut().preview.clear();
        match phase {
            "connecting" => {
                ui.set_view(ss("connecting"));
                self.paint_progress();
                return;
            }
            "error" => {
                self.error_view();
                return;
            }
            _ => {}
        }
        if self.st.borrow().visible().is_empty() {
            self.empty_view();
            return;
        }

        let mut st = self.st.borrow_mut();
        let cur = st.current();
        let mode = st.mode_now();
        let (color, bright, speed, direction) = st.values();
        let split = matches!(&cur, Cur::Dev(d) if st.dev_state(d).split);

        // ---- header
        let (title, sub, icon) = match &cur {
            Cur::All => (tr!("All devices"), tr!("One effect on every device at once"), "auto_awesome".to_string()),
            Cur::Zone(d, z) => {
                let zone = d.zone(z).cloned().unwrap_or(rgb::Zone::new(z, 0, 0, 0));
                (st.zone_title(d, z), format!("{z} · {}", d.name), zone_icon(&zone).to_string())
            }
            Cur::Dev(d) => {
                let kind = tr!(kind_name(&d.kind));
                let sub = [kind.as_str(), d.vendor.as_str(), d.location.as_str()].iter().filter(|x| !x.is_empty()).copied().collect::<Vec<_>>().join(" · ");
                (d.name.clone(), sub, kind_icon(&d.kind).to_string())
            }
        };
        ui.set_view(ss(if matches!(cur, Cur::Zone(..)) { "zone" } else { "device" }));
        ui.set_hd_title(ss(title));
        ui.set_hd_sub(ss(sub));
        ui.set_hd_icon(ss(icon));
        let is_dev = matches!(cur, Cur::Dev(_));
        ui.set_hd_cal(matches!(&cur, Cur::Dev(d) if calibration_mode(d).is_some()));
        ui.set_hd_save(is_dev && !split); // per-LED colours can't be stored in the controller

        // ---- banners (All)
        let (banners, banner_keys): (Vec<SharedString>, Vec<String>) = if matches!(cur, Cur::All) {
            st.dark_headers()
                .into_iter()
                .map(|(d, zs)| (ss(tr!("{zones} on {device}: LED count not set — fans and strips there stay dark.", zones = zs.join(", "), device = d.name)), d.key))
                .unzip()
        } else {
            (Vec::new(), Vec::new())
        };
        ui.set_banners(model(banners));
        st.banner_keys = banner_keys;

        // ---- zone name
        if let Cur::Zone(d, z) = &cur {
            let label = st.zone_state(d, z).label.clone().unwrap_or_default();
            ui.set_zone_name(ss(label));
            ui.set_zone_hint(ss(z));
        }

        // ---- colour + brightness
        let zone_view = matches!(cur, Cur::Zone(..));
        let uses_color = mode.as_ref().map(|m| m.uses_color()).unwrap_or(false);
        let has_bright = mode.as_ref().map(|m| m.brightness || m.uses_color()).unwrap_or(false);
        ui.set_show_color(zone_view || (uses_color && !split));
        ui.set_show_bright(zone_view || (has_bright && !split));
        let (h, s, _) = palette::hex_to_hsv(&color);
        st.pick = (h, s);
        ui.set_color(col(&color));
        ui.set_color_hex(ss(&color));
        ui.set_hue((h / 360.0) as f32);
        ui.set_sat(s as f32);
        ui.set_hue_thumb(col(&palette::hsv_to_hex(h, 1.0, 1.0)));
        ui.set_sat_full(col(&palette::hsv_to_hex(h, 1.0, 1.0)));
        ui.set_presets(model(PRESETS.iter().map(|p| Preset { tint: col(p), hex: ss(p), on: p.eq_ignore_ascii_case(&color) }).collect()));
        ui.set_bright(bright as f32);

        // ---- zones apart
        let mut zone_rows = Vec::new();
        let mut zone_keys = Vec::new();
        let show_zones = matches!(&cur, Cur::Dev(d) if rgb::can_split(d));
        if let Cur::Dev(d) = &cur
            && show_zones
        {
            let per_led = rgb::per_led_mode(d).map(|m| i18n::tr_ci(&m.name)).unwrap_or_default();
            ui.set_split_sub(ss(tr!(
                "E.g. the tower cooler and the case fans apart from the board. Static colours only; the device switches to {mode}.",
                mode = per_led
            )));
            if split {
                for z in rgb::split_zones(d) {
                    let zs = st.zone_state(d, &z.name).clone();
                    zone_rows.push(ZoneRow {
                        tint: col(&palette::scale(&zs.color, zs.brightness / 100.0)),
                        title: ss(zs.label.clone().unwrap_or_else(|| z.name.clone())),
                        sub: ss(if zs.label.is_some() { z.name.as_str() } else { "" }),
                    });
                    zone_keys.push(format!("{}{ZONE_SEP}{}", d.key, z.name));
                }
            }
        }
        ui.set_show_zones(show_zones);
        ui.set_split(split);
        ui.set_zone_rows(model(zone_rows));
        st.zone_keys = zone_keys;

        // ---- effects
        let (chips, values): (Vec<ChipItem>, Vec<String>) = match &cur {
            Cur::All => {
                let effect = st.settings.light.sync.effect.clone();
                rgb::EFFECTS.iter().map(|(id, label, _)| (ChipItem { text: ss(tr!(label)), icon: ss(effect_icon(id)), on: *id == effect }, id.to_string())).unzip()
            }
            Cur::Dev(d) => {
                let current = st.dev_state(d).mode.clone();
                d.modes
                    .iter()
                    .map(|m| (ChipItem { text: ss(i18n::tr_ci(&m.name)), icon: ss(effect_icon(rgb::effect_of(&m.name))), on: m.name == current }, m.name.clone()))
                    .unzip()
            }
            Cur::Zone(..) => (Vec::new(), Vec::new()),
        };
        ui.set_show_effects(!zone_view);
        ui.set_chips(model(chips));
        st.chip_values = values;

        // ---- speed + direction
        ui.set_show_speed(!zone_view && mode.as_ref().map(|m| m.speed).unwrap_or(false));
        ui.set_speed(speed as f32);
        let dirs = if is_dev { mode.as_ref().map(|m| m.directions.clone()).unwrap_or_default() } else { Vec::new() };
        let cur_dir = direction.filter(|d| dirs.contains(d)).or(dirs.first().copied());
        ui.set_dir_options(model(dirs.iter().map(|&d| ss(tr!(rgb::DIRECTIONS[d.clamp(0, 5) as usize]))).collect()));
        ui.set_dir_current(cur_dir.and_then(|c| dirs.iter().position(|&d| d == c)).unwrap_or(0) as i32);
        st.dir_values = dirs;

        // ---- ARGB headers (set once: at the end)
        let mut headers = Vec::new();
        let mut header_names = Vec::new();
        if let Cur::Dev(d) = &cur {
            for z in d.zones.iter().filter(|z| z.resizable()) {
                headers.push(HeaderRow {
                    name: ss(&z.name),
                    leds: ss(z.leds.to_string()),
                    zero: z.leds == 0,
                    hint: ss(tr!("LEDs (0–{hi})", hi = z.hi)),
                    chips: model(HEADER_CHIPS.iter().filter(|&&n| n <= z.hi).map(|n| ChipItem { text: ss(n.to_string()), icon: SharedString::new(), on: z.leds == *n }).collect()),
                });
                header_names.push(z.name.clone());
            }
        }
        ui.set_headers(model(headers));
        ui.set_headers_help(ss(tr!(
            "The board can't tell how many LEDs are plugged into an ARGB header, so enter it: the sum for all fans on that header (e.g. 3 fans × 12 = 36, see the fan box). Not sure? Pick a larger number — extra LEDs are ignored."
        )));
        st.headers = header_names;
        ui.set_footnote(ss(if matches!(cur, Cur::All) { tr!("Keyboards are never changed. Effects a device doesn't have are skipped.") } else { String::new() }));
        drop(st);
        self.render_preview(&cur);
    }

    /// [(title, n LEDs, effect, colour, brightness)] rows of the preview.
    fn preview_spec(&self, cur: &Cur) -> Vec<(String, i64, String, String, f64)> {
        let mut st = self.st.borrow_mut();
        let zone_rows = |st: &mut State, d: &Device, zones: Vec<rgb::Zone>, prefix: &str| -> Vec<(String, i64, String, String, f64)> {
            zones
                .iter()
                .map(|z| {
                    let zs = st.zone_state(d, &z.name).clone();
                    let title = format!("{prefix}{}", zs.label.clone().unwrap_or_else(|| z.name.clone()));
                    (title, z.leds.min(PREVIEW_MAX), "static".to_string(), zs.color, zs.brightness)
                })
                .collect()
        };
        match cur {
            Cur::All => {
                let mut rows = Vec::new();
                for d in st.visible() {
                    let ds = st.dev_state(&d).clone();
                    if ds.split {
                        let zones: Vec<rgb::Zone> = rgb::split_zones(&d).into_iter().cloned().collect();
                        rows.extend(zone_rows(&mut st, &d, zones, &format!("{} · ", d.name)));
                        continue;
                    }
                    let n: i64 = d.zones.iter().map(|z| z.leds).sum::<i64>().max(1);
                    rows.push((d.name.clone(), n.min(PREVIEW_MAX), rgb::effect_of(&ds.mode).to_string(), ds.color, ds.brightness));
                }
                rows
            }
            Cur::Zone(d, z) => {
                let zone = d.zone(z).cloned().into_iter().collect();
                zone_rows(&mut st, d, zone, "")
            }
            Cur::Dev(d) => {
                let ds = st.dev_state(d).clone();
                if ds.split {
                    let zones: Vec<rgb::Zone> = rgb::split_zones(d).into_iter().cloned().collect();
                    return zone_rows(&mut st, d, zones, "");
                }
                let eid = rgb::effect_of(&ds.mode).to_string();
                let mut zones: Vec<rgb::Zone> = rgb::split_zones(d).into_iter().cloned().collect();
                if zones.is_empty() {
                    zones.push(rgb::Zone::new(&d.name, 1, 0, 0));
                }
                zones.iter().map(|z| (z.name.clone(), z.leds.min(PREVIEW_MAX), eid.clone(), ds.color.clone(), ds.brightness)).collect()
            }
        }
    }

    fn render_preview(&self, cur: &Cur) {
        let spec = self.preview_spec(cur);
        let t = self.st.borrow().started.elapsed().as_secs_f64();
        let mut rows = Vec::new();
        let mut specs = Vec::new();
        for (title, n, effect, color, brightness) in spec {
            let n = n.max(0) as usize;
            let dots: Vec<Dot> = preview_colors(&effect, &color, n, t, brightness).into_iter().map(dot).collect();
            let m = Rc::new(VecModel::from(dots));
            rows.push(PreviewRow { title: ss(title), dots: ModelRc::from(m.clone()), count: n as i32 });
            specs.push(PreviewSpec { effect, color, brightness, dots: m });
        }
        self.app().global::<Ui>().set_preview(model(rows));
        self.st.borrow_mut().preview = specs;
    }

    /// Animation tick of the LED preview (not when Windows animations are off).
    fn paint_preview(&self) {
        let st = self.st.borrow();
        if st.preview.iter().all(|p| p.effect == "static" || p.effect == "off") {
            return;
        }
        let t = st.started.elapsed().as_secs_f64();
        for p in &st.preview {
            if p.effect == "static" || p.effect == "off" {
                continue;
            }
            let n = p.dots.row_count();
            for (i, c) in preview_colors(&p.effect, &p.color, n, t, p.brightness).into_iter().enumerate() {
                p.dots.set_row_data(i, dot(c));
            }
        }
    }

    fn paint_progress(&self) {
        let (stage, n) = self.st.borrow().progress.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let text = if stage == "starting" {
            tr!("Starting OpenRGB…")
        } else if n > 0 {
            tr!("Detecting devices: {n}", n = n)
        } else {
            tr!("Detecting devices…")
        };
        self.app().global::<Ui>().set_progress(ss(text));
    }

    fn render_all(&self) {
        self.render_topbar();
        self.render_list();
        self.render_detail();
        if self.app().global::<Ui>().get_dialog() == "settings" {
            self.render_settings();
        }
        if self.st.borrow().cal.is_some() {
            self.render_cal();
        }
    }

    // ---- keys -----------------------------------------------------------------------------------
    fn on_key(&self, text: &str) -> bool {
        use slint::platform::Key;
        let is = |k: Key| text == SharedString::from(k).as_str();
        let app = self.app();
        let ui = app.global::<Ui>();
        if is(Key::Escape) {
            if ui.get_picker_open() {
                self.picker_close(false);
            } else if ui.get_dialog() == "cal" {
                self.cal_finish(false);
            } else if !ui.get_dialog().is_empty() {
                self.close_dialog();
            } else {
                return false;
            }
            return true;
        }
        if is(Key::F5) && ui.get_dialog().is_empty() && !ui.get_picker_open() {
            self.rescan();
            return true;
        }
        false
    }

    // ---- wiring -----------------------------------------------------------------------------------
    fn wire(&self) {
        let app = self.app();
        let ui = app.global::<Ui>();
        macro_rules! on {
            ($setter:ident, |$c:ident $(, $arg:ident)*| $body:expr) => {{
                let me = self.clone();
                ui.$setter(move |$($arg),*| {
                    let $c = &me;
                    $body
                });
            }};
        }
        on!(on_rescan, |c| c.rescan());
        on!(on_all_off, |c| c.all_off());
        on!(on_open_settings, |c| c.open_settings());
        on!(on_list_clicked, |c, i| c.list_clicked(i as usize));
        on!(on_profile_delete, |c, i| c.profile_delete(i as usize));
        on!(on_msg_button, |c, i| c.msg_button(i as usize));
        on!(on_cal_open, |c| c.open_calibration());
        on!(on_save_device, |c| c.save_to_device());
        on!(on_banner_setup, |c, i| {
            let key = c.st.borrow().banner_keys.get(i as usize).cloned();
            if let Some(k) = key {
                c.select(&k);
            }
        });
        on!(on_zone_name_commit, |c, t| c.commit_zone_name(&t));
        on!(on_color_moved, |c, h, s| c.color_moved(h as f64, s as f64, false));
        on!(on_color_released, |c, h, s| c.color_moved(h as f64, s as f64, true));
        on!(on_hex_accepted, |c, t| c.hex_accepted(&t));
        on!(on_preset, |c, i| {
            if let Some(p) = PRESETS.get(i as usize) {
                c.set_color(p);
            }
        });
        on!(on_bright_released, |c, v| c.set_value("brightness", None, v as f64));
        on!(on_split_toggled, |c, v| c.set_split(v));
        on!(on_zone_open, |c, i| {
            let key = c.st.borrow().zone_keys.get(i as usize).cloned();
            if let Some(k) = key {
                c.select(&k);
            }
        });
        on!(on_chip, |c, i| c.chip(i as usize));
        on!(on_speed_released, |c, v| c.set_value("speed", None, v as f64));
        on!(on_dir_picked, |c, i| {
            let d = c.st.borrow().dir_values.get(i as usize).copied();
            if let Some(d) = d {
                c.set_value("direction", None, d as f64);
            }
        });
        on!(on_header_commit, |c, i, t| c.header_commit(i as usize, &t));
        on!(on_header_chip, |c, i, j| c.header_chip(i as usize, j as usize));
        on!(on_dialog_close, |c| c.close_dialog());
        on!(on_set_mode_picked, |c, i| c.set_mode(THEMES[(i as usize).min(2)]));
        on!(on_set_accent_picked, |c, i| c.set_accent(ACCENTS[(i as usize).min(1)]));
        on!(on_set_lang_picked, |c, i| c.set_language(LANGS[(i as usize).min(5)]));
        on!(on_set_change, |c| c.open_color_picker());
        on!(on_set_reset, |c| c.set_accent_color(""));
        on!(on_set_autostart_toggled, |c, v| c.toggle_autostart(v));
        on!(on_set_peripherals_toggled, |c, v| c.toggle_peripherals(v));
        on!(on_set_demo_toggled, |c, v| {
            c.set_demo(v);
            c.render_settings();
        });
        on!(on_get_pawnio, |_c| {
            win::shell_open(smbus_url());
        });
        on!(on_profile_save, |c, n| c.save_profile(&n));
        on!(on_cal_toggle, |c, i| c.cal_toggle(i as usize));
        on!(on_cal_moved, |c, i, v| c.cal_moved(i as usize, v));
        on!(on_cal_released, |c, i, v| c.cal_released(i as usize, v));
        on!(on_cal_ok, |c| c.cal_finish(true));
        on!(on_cal_again, |c| c.cal_again());
        on!(on_cal_close, |c| c.cal_finish(false));
        on!(on_picker_apply, |c| c.picker_close(true));
        on!(on_picker_cancel, |c| c.picker_close(false));
        on!(on_key, |c, e| c.on_key(&e.text));
    }
}

fn dot(c: Option<String>) -> Dot {
    match c {
        Some(h) => Dot { tint: col(&h), on: true },
        None => Dot { tint: Color::default(), on: false },
    }
}

// ---------------------------------------------------------------------------
//  Self-test (NLIGHTIN_SELFTEST=1, use with NLIGHTIN_DEMO=1)
// ---------------------------------------------------------------------------
type TestStep = (String, Box<dyn Fn(&Ctx)>, u64);

fn selftest_steps(c: &Ctx) -> Vec<TestStep> {
    let mut steps: Vec<TestStep> = Vec::new();
    let mut add = |name: &str, f: Box<dyn Fn(&Ctx)>, wait: u64| steps.push((name.to_string(), f, wait));
    let (phase, visible) = {
        let st = c.st.borrow();
        (st.phase, st.visible())
    };
    println!("[selftest] phase {phase}");
    if phase != "ready" {
        add("error view", Box::new(|c| c.render_all()), 300);
    } else {
        println!("[selftest] visible: {:?}", visible.iter().map(|d| &d.name).collect::<Vec<_>>());
        assert!(!visible.iter().any(|d| d.kind == "keyboard"));
        let demo = c.st.borrow().backend.lock().map(|b| b.exe() == "(demo)").unwrap_or(false);
        if demo {
            add("OpenRGB lost: rescan reconnects", Box::new(|c| {
                lock(&c.backend()).lose();
                c.rescan();
            }), 3500);
            add("  reconnected", Box::new(|c| assert!(c.st.borrow().phase == "ready" && lock(&c.backend()).alive())), 100);
            add("OpenRGB lost: apply reconnects and retries", Box::new(|c| {
                lock(&c.backend()).lose();
                let d = c.st.borrow().visible()[0].clone();
                let job = c.st.borrow_mut().job(&d);
                c.push(vec![job]);
            }), 3500);
            add("  reconnected", Box::new(|c| assert!(c.st.borrow().phase == "ready" && lock(&c.backend()).alive())), 100);
        }
        for (eid, _, _) in rgb::EFFECTS {
            add(&format!("sync {eid}"), Box::new(move |c| c.pick_effect(eid)), 300);
        }
        add("sync static", Box::new(|c| c.pick_effect("static")), 300);
        add("sync colour", Box::new(|c| c.set_color("#FF2D2D")), 300);
        add("  every device red", Box::new(|c| {
            // one click must be enough: every device state (= list marker) already red
            let mut st = c.st.borrow_mut();
            for d in st.visible() {
                if rgb::resolve_effect(&d, "static").map(|r| r.1.is_none()).unwrap_or(false) {
                    assert_eq!(st.dev_state(&d).color, "#FF2D2D", "{}", d.name);
                }
            }
        }), 100);
        add("sync brightness", Box::new(|c| c.set_value("brightness", None, 60.0)), 300);
        for d in &visible {
            let key = d.key.clone();
            add(&format!("select {}", d.name), Box::new(move |c| c.select(&key)), 300);
            for m in &d.modes {
                let name = m.name.clone();
                add(&format!("  mode {name}"), Box::new(move |c| c.pick_mode(&name)), 150);
            }
            add("  colour", Box::new(|c| c.set_color("#00E5FF")), 150);
            add("  speed", Box::new(|c| c.set_value("speed", None, 80.0)), 150);
        }
        if let Some(argb) = visible.iter().find(|d| d.zones.iter().any(|z| z.resizable())).cloned() {
            let zname = argb.zones.iter().find(|z| z.resizable()).unwrap().name.clone();
            let (k, z) = (argb.key.clone(), zname.clone());
            add("select all (banner)", Box::new(|c| c.select("all")), 300);
            add(&format!("zone {zname} = 36"), Box::new(move |c| c.set_zone_size(k.clone(), z.clone(), 36)), 600);
            let (k, z) = (argb.key.clone(), zname.clone());
            add("  36 LEDs saved", Box::new(move |c| {
                let st = c.st.borrow();
                assert_eq!(st.device(&k).unwrap().zone(&z).unwrap().leds, 36);
                assert_eq!(st.settings.light.zones[&k][&z], 36);
            }), 100);
            let k = argb.key.clone();
            add("argb device view", Box::new(move |c| c.select(&k)), 300);
            add("calibration open", Box::new(|c| c.open_calibration()), 400);
            add("calibration toggle", Box::new(|c| c.cal_toggle(1)), 300);
            add("calibration close", Box::new(|c| c.cal_finish(false)), 300);
            let k = argb.key.clone();
            add("calibrated apply", Box::new(move |c| {
                c.st.borrow_mut().light().calibration.insert(k.clone(), [("g".to_string(), 100.0)].into());
                c.set_color("#FFFFFF");
            }), 400);
            let k = argb.key.clone();
            add("  sent #FF66FF", Box::new(move |c| {
                let sent = lock(&c.backend()).applied().and_then(|a| a.last().map(|x| x.1.color.clone()));
                assert!(matches!(sent.as_deref(), None | Some("#FF66FF")), "{sent:?}");
                c.st.borrow_mut().light().calibration.remove(&k);
            }), 100);
            add("split on", Box::new(|c| c.set_split(true)), 300);
            let zkey = format!("{}{ZONE_SEP}{zname}", argb.key);
            add("select zone", Box::new(move |c| c.select(&zkey)), 300);
            add("zone name", Box::new(|c| c.commit_zone_name("Cooler")), 300);
            add("zone colour", Box::new(|c| c.set_color("#FF2D2D")), 300);
            add("zone brightness", Box::new(|c| c.set_value("brightness", None, 50.0)), 300);
            let (k, z) = (argb.key.clone(), zname.clone());
            add("  zone sent dimmed", Box::new(move |c| {
                let mut st = c.st.borrow_mut();
                let d = st.device(&k).unwrap();
                let ds = st.dev_state(&d).clone();
                let sent = config::for_hardware(&st.settings.light, &k, &ds);
                assert_eq!(sent.zone_colors[&z], "#801616");
                assert_eq!(ds.mode, rgb::per_led_mode(&d).unwrap().name);
            }), 100);
            add("sync ends split", Box::new(|c| {
                c.select("all");
                c.pick_effect("static");
            }), 400);
            let k = argb.key.clone();
            add("  split off", Box::new(move |c| {
                let mut st = c.st.borrow_mut();
                let d = st.device(&k).unwrap();
                assert!(!st.dev_state(&d).split && st.sel == "all");
            }), 100);
            let k = argb.key.clone();
            add("save to device", Box::new(move |c| {
                c.select(&k);
                c.save_to_device();
            }), 400);
        }
        add("save profile", Box::new(|c| c.save_profile("selftest")), 300);
        add("load profile", Box::new(|c| c.load_profile("selftest")), 600);
        add("delete profile", Box::new(|c| c.delete_profile("selftest")), 300);
        add("all off", Box::new(|c| c.all_off()), 400);
        add("rescan", Box::new(|c| c.rescan()), 800);
        add("select all", Box::new(|c| c.select("all")), 300);
        add("  keyboard never touched", Box::new(|c| {
            if let Some(applied) = lock(&c.backend()).applied() {
                println!("[selftest]      {} apply calls, keyboard touched: {}", applied.len(), applied.iter().any(|a| a.0.starts_with("kb|")));
                assert!(!applied.iter().any(|a| a.0.starts_with("kb|")));
            }
        }), 100);
    }
    add("settings", Box::new(|c| c.open_settings()), 300);
    add("close settings", Box::new(|c| c.close_dialog()), 300);
    add("custom accent", Box::new(|c| c.set_accent_color("#7A3CFF")), 400);
    add("windows accent", Box::new(|c| c.set_accent_color(palette::WINDOWS)), 400);
    add("colour picker", Box::new(|c| c.open_color_picker()), 600);
    add("close picker", Box::new(|c| c.picker_close(false)), 300);
    add("reset accent", Box::new(|c| c.set_accent_color("")), 400);
    add("light", Box::new(|c| c.set_mode("light")), 500);
    add("dark", Box::new(|c| c.set_mode("dark")), 500);
    for code in ["en", "ru", "uk", "es", "zh"] {
        add(&format!("language {code}"), Box::new(move |c| c.set_language(code)), 300);
    }
    add("language auto", Box::new(|c| c.set_language("auto")), 300);
    if let Ok(target) = std::env::var("NLIGHTIN_SELFTEST_SELECT") {
        add(&format!("stay on {target}"), Box::new(move |c| {
            let key = c.st.borrow().visible().into_iter().find(|d| d.key.contains(&target)).map(|d| d.key).unwrap_or_else(|| "all".into());
            c.select(&key);
        }), 1000);
    }
    steps
}

fn run_selftest(steps: Rc<Vec<TestStep>>, i: usize) {
    let Some((name, step, wait)) = steps.get(i) else {
        println!("[selftest] done");
        with_ctx(|c| {
            if let Ok(path) = std::env::var("NLIGHTIN_SCREENSHOT") {
                let _ = scope_common::snapshot(c.app().window(), &path);
            }
            if std::env::var_os("NLIGHTIN_SELFTEST_EXIT").is_some() {
                let _ = c.app().hide();
                let _ = slint::quit_event_loop();
            }
        });
        return;
    };
    with_ctx(|c| match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| step(c))) {
        Ok(()) => println!("[selftest] ok   {name}"),
        Err(e) => {
            let msg = e.downcast_ref::<String>().cloned().or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default();
            println!("[selftest] FAIL {name}: {msg}");
        }
    });
    let wait = *wait;
    scope_common::after(wait, move || run_selftest(steps, i + 1));
}

/// Wait for the first connect, then run the steps.
fn start_selftest() {
    let connecting = CTX.with(|c| c.borrow().as_ref().map(|c| c.st.borrow().phase == "connecting").unwrap_or(false));
    if connecting {
        scope_common::after(200, start_selftest);
        return;
    }
    with_ctx(|c| {
        let steps = Rc::new(selftest_steps(c));
        scope_common::after(300, move || run_selftest(steps, 0));
    });
}

// ---------------------------------------------------------------------------
//  Main
// ---------------------------------------------------------------------------
/// Value after `name` on the command line.
fn arg(name: &str) -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1).cloned())
}

fn main() {
    // --data: the boot task runs as SYSTEM, whose LOCALAPPDATA isn't the user's
    let data_dir = arg("--data").map(PathBuf::from).unwrap_or_else(|| cfg::data_dir(APP_NAME));
    let settings_path = cfg::settings_path("NLIGHTIN_SETTINGS", &data_dir);
    if std::env::args().any(|a| a == "--apply") {
        std::process::exit(config::apply_saved(&settings_path));
    }

    let tables = [
        ("ru", include_str!("../lang/ru.json")),
        ("uk", include_str!("../lang/uk.json")),
        ("es", include_str!("../lang/es.json")),
        ("zh", include_str!("../lang/zh.json")),
    ];
    i18n::init(&tables);
    let (mut settings, issue) = config::load(&settings_path, false);
    let system_lang = win::ui_language();
    let lang = i18n::set_language(&settings.language, &system_lang);

    let app = AppWindow::new().expect("cannot create the window");
    app.global::<T>().on_lookup(|text, lang| ss(i18n::lookup(&text, &lang)));
    app.global::<T>().set_lang(ss(&lang));
    app.global::<Theme>().set_reduced(scope_common::reduced_motion());

    let demo = settings.demo || std::env::var_os("NLIGHTIN_DEMO").is_some();
    let backend: Shared = Arc::new(Mutex::new(rgb::make_backend(&data_dir, &settings.openrgb, demo, false)));
    let mut real_lighting = None;
    if demo {
        real_lighting = Some(std::mem::take(&mut settings.light));
    }
    let sel = settings.light.selected.clone();
    let state = State {
        settings,
        settings_path: settings_path.clone(),
        data_dir,
        system_lang,
        admin: detect_admin(),
        real_lighting,
        backend,
        phase: "connecting",
        error: String::new(),
        detail: String::new(),
        progress: Arc::new(Mutex::new(("starting".into(), 0))),
        connecting: false,
        exe_text: String::new(),
        devices: Vec::new(),
        sel,
        applying: false,
        pending: None,
        resizing: HashSet::new(),
        autostart: false,
        status: String::new(),
        list_acts: Vec::new(),
        msg_acts: Vec::new(),
        banner_keys: Vec::new(),
        zone_keys: Vec::new(),
        chip_values: Vec::new(),
        dir_values: Vec::new(),
        headers: Vec::new(),
        preview: Vec::new(),
        pick: (0.0, 0.0),
        cal: None,
        started: Instant::now(),
        toast_gen: 0,
        picker: Rc::new(RefCell::new(None)),
        picker_show: None,
        system_dark: false,
    };
    let ctx = Ctx { st: Rc::new(RefCell::new(state)), app: app.as_weak() };
    CTX.with(|c| *c.borrow_mut() = Some(ctx.clone()));

    let picker_state = ctx.st.borrow().picker.clone();
    let show = scope_common::wire_picker!(app, PickerBridge, PickerView, picker_state);
    ctx.st.borrow_mut().picker_show = Some(show);

    ctx.wire();
    ctx.apply_theme();
    ctx.connect(None);
    if let Some(issue) = issue {
        let path = issue.bad.unwrap_or_else(|| settings_path.clone()).display().to_string();
        let msg = if issue.restored {
            tr!("The settings file was damaged. The last good copy is restored; the damaged file is kept: {path}", path = path)
        } else {
            tr!("The settings file was damaged, so defaults are in use. The damaged file is kept: {path}", path = path)
        };
        ctx.toast(&msg, false);
    }

    // Progress text while connecting, the LED preview animation, and the "system"
    // theme following Windows.
    let fast = slint::Timer::default();
    fast.start(slint::TimerMode::Repeated, Duration::from_millis(100), || {
        with_ctx(|c| {
            if c.st.borrow().phase == "connecting" {
                c.paint_progress();
            } else if !c.app().global::<Theme>().get_reduced() {
                c.paint_preview();
            }
        })
    });
    let theme_timer = slint::Timer::default();
    theme_timer.start(slint::TimerMode::Repeated, Duration::from_secs(2), || {
        with_ctx(|c| {
            let changed = {
                let st = c.st.borrow();
                st.settings.mode == "system" && st.system_dark != palette::system_dark()
            };
            if changed {
                c.apply_theme();
            }
        })
    });

    if std::env::var_os("NLIGHTIN_SELFTEST").is_some() {
        scope_common::after(500, start_selftest);
    } else if let Ok(path) = std::env::var("NLIGHTIN_SCREENSHOT") {
        scope_common::after(4000, move || {
            with_ctx(|c| {
                let _ = scope_common::snapshot(c.app().window(), &path);
            })
        });
    }

    app.run().expect("event loop failed");
    // stop the OpenRGB we started (after the last write has settled)
    let be = ctx.backend();
    lock(&be).close();
    CTX.with(|c| *c.borrow_mut() = None);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn preview_effects() {
        assert_eq!(preview_colors("off", "#FF0000", 3, 0.0, 100.0), vec![None, None, None]);
        assert_eq!(preview_colors("static", "#FF0000", 2, 5.0, 50.0), vec![Some("#800000".to_string()); 2]);
        let r = preview_colors("rainbow", "#FF0000", 12, 0.0, 100.0);
        assert_eq!(r[0].as_deref(), Some("#FF0000"));
        assert_ne!(r[0], r[6]);
        assert_eq!(preview_colors("flashing", "#FFFFFF", 1, 0.3, 100.0), vec![None]);
    }

    #[test]
    fn every_table_has_the_ui_phrases() {
        for (code, json) in [("ru", include_str!("../lang/ru.json")), ("uk", include_str!("../lang/uk.json"))] {
            let m: BTreeMap<String, String> = serde_json::from_str(json).unwrap();
            for p in ["Close", "Accent colour", "All devices", "Couldn't apply: {err}", "{n} devices"] {
                assert!(m.contains_key(p), "{code}: {p}");
            }
        }
    }
}
