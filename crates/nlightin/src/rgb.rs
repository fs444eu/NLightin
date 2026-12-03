//! Lighting backend (rgb.py).
//!
//! NLightin never touches the hardware itself: OpenRGB detects the devices and drives
//! them. This module finds OpenRGB, starts it headless as an SDK server (on Windows inside
//! a job object, so it exits together with NLightin), connects with [`openrgb::Client`]
//! and turns NLightin's per-device state ([`HwState`]) into OpenRGB modes. Speed and
//! brightness are 0..100 % of the device's range; when a mode has no hardware
//! brightness, the colour itself is dimmed. In a per-LED mode, `zone_colors` gives
//! zones their own colour (cooler and fans on the board's headers apart from the board).
//!
//! Keyboards (and keypads / virtual devices) are never shown or touched.
//! Demo mode (Settings, or NLIGHTIN_DEMO=1) swaps in [`Demo`]: made-up devices, no
//! hardware, no OpenRGB.

use std::collections::BTreeMap;
use std::net::{SocketAddr, TcpStream};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use scope_common::palette::{self, hex_to_rgb, py_round};
#[cfg(windows)]
use scope_common::win;

use crate::openrgb::{self, Client, Controller, color_mode, flags};

pub const HOST: [u8; 4] = [127, 0, 0, 1];
pub const PORT: u16 = 6742;
pub const OPENRGB_URL: &str = "https://openrgb.org/releases.html";
pub const PAWNIO_URL: &str = "https://pawnio.eu/";
/// OpenRGB's Linux notes: i2c-dev, udev rules, SMBus access.
pub const SMBUS_URL: &str = "https://openrgb.org/udev.html";
/// Folder with OpenRGB.exe next to NLightin.exe.
pub const OPENRGB_DIR: &str = "OpenRGB";
/// OpenRGB lives on this long after the last write (it writes from its own thread).
pub const SETTLE: Duration = Duration::from_millis(1500);

/// OpenRGB device types -> NLightin kinds.
pub const KINDS: [&str; 20] = [
    "motherboard", "dram", "gpu", "cooler", "ledstrip", "keyboard", "mouse", "mousemat", "headset", "headset_stand", "gamepad", "light",
    "speaker", "virtual", "storage", "case", "microphone", "accessory", "keypad", "unknown",
];
const NEVER: [&str; 3] = ["keyboard", "keypad", "virtual"];
const PERIPHERALS: [&str; 7] = ["mouse", "mousemat", "headset", "headset_stand", "gamepad", "speaker", "microphone"];

/// Effects of the "All devices" view: id, label, OpenRGB mode names (first match wins).
pub const EFFECTS: [(&str, &str, &[&str]); 6] = [
    ("static", "Static", &["Static", "Direct", "Custom"]),
    ("breathing", "Breathing", &["Breathing", "Breath", "Pulse"]),
    ("flashing", "Flashing", &["Flashing", "Blinking", "Flash", "Strobe"]),
    ("spectrum", "Colour cycle", &["Spectrum Cycle", "Color Cycle", "Colour Cycle", "Color Shift", "Cycle", "Spectrum"]),
    ("rainbow", "Rainbow", &["Rainbow Wave", "Rainbow", "Color Wave", "Wave"]),
    ("off", "Off", &["Off"]),
];
pub const COLOURED_EFFECTS: [&str; 3] = ["static", "breathing", "flashing"];
pub const DIRECTIONS: [&str; 6] = ["Left", "Right", "Up", "Down", "Horizontal", "Vertical"];

#[derive(Clone, Debug, PartialEq)]
pub enum BackendError {
    NotFound,
    Exited(String),
    NoServer,
    Connect(String),
}

impl BackendError {
    /// not_found | exited | no_server | connect (the UI's error screens).
    pub fn code(&self) -> &'static str {
        match self {
            BackendError::NotFound => "not_found",
            BackendError::Exited(_) => "exited",
            BackendError::NoServer => "no_server",
            BackendError::Connect(_) => "connect",
        }
    }
    pub fn detail(&self) -> String {
        match self {
            BackendError::Exited(d) | BackendError::Connect(d) => d.clone(),
            _ => String::new(),
        }
    }
}

impl std::fmt::Display for BackendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let d = self.detail();
        if d.is_empty() { write!(f, "{}", self.code()) } else { write!(f, "{}: {d}", self.code()) }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Mode {
    pub name: String,
    pub speed: bool,
    pub brightness: bool,
    /// Indexes into DIRECTIONS.
    pub directions: Vec<i64>,
    /// none | per_led | mode | random
    pub colors: &'static str,
}

impl Mode {
    pub fn new(name: &str, speed: bool, brightness: bool, directions: &[i64], colors: &'static str) -> Mode {
        Mode { name: name.into(), speed, brightness, directions: directions.to_vec(), colors }
    }
    pub fn uses_color(&self) -> bool {
        self.colors == "per_led" || self.colors == "mode"
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Zone {
    pub name: String,
    pub leds: i64,
    /// Allowed LED count; lo < hi = resizable.
    pub lo: i64,
    pub hi: i64,
}

impl Zone {
    pub fn new(name: &str, leds: i64, lo: i64, hi: i64) -> Zone {
        Zone { name: name.into(), leds, lo, hi }
    }
    /// Addressable header (JRAINBOW / ARGB): the board can't tell how many LEDs hang
    /// on it, so the user sets the count. 0 means fans there stay dark.
    pub fn resizable(&self) -> bool {
        self.hi > self.lo
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    /// device_key(): stable between runs.
    pub key: String,
    pub name: String,
    pub vendor: String,
    pub kind: String,
    pub location: String,
    pub modes: Vec<Mode>,
    pub active: String,
    pub zones: Vec<Zone>,
}

impl Device {
    /// RAM: how many sticks answered (the SMBus addresses in the location), else 0.
    pub fn modules(&self) -> usize {
        addresses(&self.location).map(|a| a.split(',').filter(|s| !s.trim().is_empty()).count()).unwrap_or(0)
    }
    pub fn mode(&self, name: &str) -> Option<&Mode> {
        self.modes.iter().find(|m| m.name == name)
    }
    pub fn zone(&self, name: &str) -> Option<&Zone> {
        self.zones.iter().find(|z| z.name == name)
    }
}

/// The address list of ", addresses [0x5A,0x5B]" in a location, if there is one.
pub fn addresses(location: &str) -> Option<&str> {
    let start = location.find("addresses [")? + "addresses [".len();
    let end = location[start..].find(']')? + start;
    Some(&location[start..end])
}

/// The location without ",? *addresses [...]" (every occurrence).
pub fn strip_addresses(location: &str) -> String {
    let mut s = location.to_string();
    while let Some(i) = s.find("addresses [") {
        let Some(close) = s[i..].find(']') else { break };
        let mut from = i;
        while from > 0 && s.as_bytes()[from - 1].is_ascii_whitespace() {
            from -= 1;
        }
        if from > 0 && s.as_bytes()[from - 1] == b',' {
            from -= 1;
        }
        s.replace_range(from..i + close + 1, "");
    }
    s
}

/// name|location without the RAM address list: OpenRGB drops a stick's address when
/// its RGB chip doesn't answer, and the saved state must still match.
pub fn device_key(name: &str, location: &str) -> String {
    format!("{name}|{}", strip_addresses(location))
}

pub fn visible(dev: &Device, peripherals: bool) -> bool {
    !NEVER.contains(&dev.kind.as_str()) && (peripherals || !PERIPHERALS.contains(&dev.kind.as_str()))
}

/// Which of EFFECTS a device mode looks like (for icons and the preview).
pub fn effect_of(mode_name: &str) -> &'static str {
    let low = mode_name.to_lowercase();
    for (id, _, names) in EFFECTS {
        if names.iter().any(|n| n.to_lowercase() == low) {
            return id;
        }
    }
    for (id, _, names) in EFFECTS {
        if names.iter().any(|n| low.contains(&n.to_lowercase())) {
            return id;
        }
    }
    "static"
}

/// (mode name, colour override) that shows `effect` on this device, or None when the
/// device has nothing like it. "Off" falls back to black.
pub fn resolve_effect(dev: &Device, effect: &str) -> Option<(String, Option<String>)> {
    let names = EFFECTS.iter().find(|e| e.0 == effect).map(|e| e.2)?;
    let find = |n: &str| dev.modes.iter().find(|m| m.name.to_lowercase() == n.to_lowercase()).map(|m| m.name.clone());
    for n in names {
        if let Some(m) = find(n) {
            return Some((m, None));
        }
    }
    if effect == "off" {
        for n in ["Static", "Direct", "Custom"] {
            if let Some(m) = find(n) {
                return Some((m, Some("#000000".into())));
            }
        }
    }
    None
}

/// The mode that takes a colour per LED ("Direct" when there is one), or None.
pub fn per_led_mode(dev: &Device) -> Option<&Mode> {
    let modes: Vec<&Mode> = dev.modes.iter().filter(|m| m.colors == "per_led").collect();
    modes.iter().find(|m| m.name.to_lowercase() == "direct").or(modes.first()).copied()
}

/// Zones that can get a colour of their own: lit ones and ARGB headers.
pub fn split_zones(dev: &Device) -> Vec<&Zone> {
    dev.zones.iter().filter(|z| z.leds > 0 || z.resizable()).collect()
}

/// Per-zone colours need a per-LED mode and at least two zones (board + cooler...).
pub fn can_split(dev: &Device) -> bool {
    per_led_mode(dev).is_some() && split_zones(dev).len() > 1
}

// ---------------------------------------------------------------------------
//  Colour helpers (also used by the UI)
// ---------------------------------------------------------------------------
pub const CAL_CHANNELS: [&str; 3] = ["r", "g", "b"];
/// 100 % correction keeps 40 % of the channel.
pub const CAL_MAX_CUT: f64 = 0.6;

/// Colour correction for LEDs whose white has a tint. cal = {"r"|"g"|"b": percent}:
/// the white leans towards those channels, so each is dimmed by percent of CAL_MAX_CUT.
pub fn calibrate(h: &str, cal: Option<&BTreeMap<String, f64>>) -> String {
    let Some(cal) = cal.filter(|c| !c.is_empty()) else { return h.to_string() };
    let gain = |c: &str| 1.0 - CAL_MAX_CUT * cal.get(c).copied().unwrap_or(0.0).clamp(0.0, 100.0) / 100.0;
    let (r, g, b) = hex_to_rgb(h);
    palette::rgb_to_hex(r as f64 * gain("r"), g as f64 * gain("g"), b as f64 * gain("b"))
}

// ---------------------------------------------------------------------------
//  Environment
// ---------------------------------------------------------------------------
pub fn app_folder() -> PathBuf {
    std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)).unwrap_or_else(|| PathBuf::from("."))
}

/// OpenRGB.exe: the user's choice, the copy installed with NLightin, the build folder,
/// then a regular OpenRGB install.
#[cfg(windows)]
pub fn find_openrgb(custom: &str) -> Option<PathBuf> {
    let here = app_folder();
    let mut candidates = vec![PathBuf::from(custom), here.join(OPENRGB_DIR).join("OpenRGB.exe"), here.join("NLightin Installer").join(OPENRGB_DIR).join("OpenRGB.exe")];
    for env in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
        if let Some(base) = std::env::var_os(env) {
            let base = PathBuf::from(base);
            candidates.push(base.join("OpenRGB").join("OpenRGB.exe"));
            candidates.push(base.join("Programs").join("OpenRGB").join("OpenRGB.exe"));
        }
    }
    // the installed NLightin's copy (running a build that sits elsewhere)
    if let Some(base) = std::env::var_os("ProgramFiles") {
        candidates.push(PathBuf::from(base).join("NLightin").join(OPENRGB_DIR).join("OpenRGB.exe"));
    }
    candidates.into_iter().find(|c| !c.as_os_str().is_empty() && c.is_file())
}

/// OpenRGB.exe for the SYSTEM task. Never the path from settings.json: the user's
/// programs can write that file, so whatever it names would run as SYSTEM.
#[cfg(windows)]
pub fn trusted_openrgb() -> Option<PathBuf> {
    let mut candidates = vec![app_folder().join(OPENRGB_DIR).join("OpenRGB.exe")];
    if let Some(base) = std::env::var_os("ProgramFiles") {
        candidates.push(PathBuf::from(base).join("OpenRGB").join("OpenRGB.exe"));
    }
    candidates.into_iter().find(|c| c.is_file())
}

/// OpenRGB config and log of the SYSTEM task: inside the app folder (Program Files,
/// where only administrators write). OpenRGB can load plugins from its config folder,
/// and a log in the user's folder could be a link to a system file.
#[cfg(windows)]
pub fn system_dir() -> PathBuf {
    app_folder().join("system")
}

/// PawnIO is the kernel driver OpenRGB uses for SMBus (RAM, some boards).
#[cfg(windows)]
pub fn pawnio_installed() -> bool {
    use winreg::enums::HKEY_LOCAL_MACHINE;
    winreg::RegKey::predef(HKEY_LOCAL_MACHINE).open_subkey(r"SYSTEM\CurrentControlSet\Services\PawnIO").is_ok()
}

/// Memory sticks Windows sees (SPD), or 0 when it can't tell.
#[cfg(windows)]
pub fn installed_dimms() -> usize {
    win::powershell("(Get-CimInstance Win32_PhysicalMemory | Measure-Object).Count", Duration::from_secs(15)).trim().parse().unwrap_or(0)
}

// ---- Linux -------------------------------------------------------------------------------
/// `openrgb`: the user's choice, a copy next to NLightin (binary or AppImage), then PATH.
#[cfg(not(windows))]
pub fn find_openrgb(custom: &str) -> Option<PathBuf> {
    let here = app_folder();
    let mut candidates = vec![PathBuf::from(custom), here.join("openrgb"), here.join(OPENRGB_DIR).join("openrgb")];
    if let Ok(dir) = std::fs::read_dir(&here) {
        let mut images: Vec<PathBuf> = dir
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase()).is_some_and(|n| n.starts_with("openrgb") && n.ends_with(".appimage")))
            .collect();
        images.sort();
        candidates.extend(images.into_iter().rev()); // newest version first
    }
    if let Some(path) = std::env::var_os("PATH") {
        candidates.extend(std::env::split_paths(&path).map(|d| d.join("openrgb")));
    }
    candidates.extend(["/usr/bin/openrgb", "/usr/local/bin/openrgb"].map(PathBuf::from));
    candidates.into_iter().find(|c| !c.as_os_str().is_empty() && is_executable(c))
}

#[cfg(not(windows))]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
}

/// `--apply` runs as the user on Linux (XDG autostart): no SYSTEM to guard against,
/// the same search as the window.
#[cfg(not(windows))]
pub fn trusted_openrgb() -> Option<PathBuf> {
    find_openrgb("")
}

/// OpenRGB config and log of `--apply`: ~/.config/nlightin/system.
#[cfg(not(windows))]
pub fn system_dir() -> PathBuf {
    scope_common::settings::data_dir("NLightin").join("system")
}

/// The Linux counterpart of PawnIO: SMBus through i2c-dev. True when some /dev/i2c-*
/// opens for read + write (module i2c-dev loaded, OpenRGB's udev rules or root).
#[cfg(not(windows))]
pub fn pawnio_installed() -> bool {
    let Ok(dir) = std::fs::read_dir("/dev") else { return false };
    dir.flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("i2c-"))
        .any(|e| std::fs::OpenOptions::new().read(true).write(true).open(e.path()).is_ok())
}

/// Memory sticks from systemd-udev's DMI properties (MEMORY_DEVICE_<n>_SIZE, readable
/// without root), or 0 when it can't tell.
#[cfg(not(windows))]
pub fn installed_dimms() -> usize {
    let out = scope_common::win::output("udevadm", &["info", "-q", "property", "-p", "/sys/devices/virtual/dmi/id"]);
    dimms_from_udev(&out)
}

#[cfg(not(windows))]
fn dimms_from_udev(props: &str) -> usize {
    props
        .lines()
        .filter_map(|l| l.strip_prefix("MEMORY_DEVICE_")?.split_once("_SIZE="))
        .filter(|(n, size)| n.chars().all(|c| c.is_ascii_digit()) && size.trim().parse::<u64>().unwrap_or(0) > 0)
        .count()
}

fn addr() -> SocketAddr {
    SocketAddr::from((HOST, PORT))
}

pub fn port_open() -> bool {
    TcpStream::connect_timeout(&addr(), Duration::from_millis(300)).is_ok()
}

/// A job object that Windows kills `child` with when this process exits.
#[cfg(windows)]
struct Job(isize);

#[cfg(windows)]
impl Job {
    fn kill_with_us(child: &Child) -> Option<Job> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JobObjectExtendedLimitInformation, SetInformationJobObject,
        };
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return None;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            AssignProcessToJobObject(job, child.as_raw_handle() as _);
            Some(Job(job as isize))
        }
    }
}

#[cfg(windows)]
impl Drop for Job {
    fn drop(&mut self) {
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0 as _) };
    }
}

/// Linux: nothing like a job object. A parent-death signal won't do either: it fires
/// when the spawning *thread* ends, and OpenRGB is started from a worker thread. On a
/// normal exit main() closes the backend (which stops OpenRGB); after a crash the next
/// start finds the server still up and connects to it as an external one.
#[cfg(not(windows))]
struct Job;

#[cfg(not(windows))]
impl Job {
    fn kill_with_us(_child: &Child) -> Option<Job> {
        None
    }
}

/// Windows: no console window for OpenRGB.
#[cfg(windows)]
fn no_console(cmd: &mut Command) -> &mut Command {
    cmd.creation_flags(win::NO_WINDOW)
}

#[cfg(not(windows))]
fn no_console(cmd: &mut Command) -> &mut Command {
    cmd
}

// ---------------------------------------------------------------------------
//  The state a device is set to
// ---------------------------------------------------------------------------
/// What goes to one device (see `for_hardware` in main.rs).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HwState {
    pub mode: String,
    pub color: String,
    /// 0..100
    pub speed: f64,
    /// 0..100
    pub brightness: f64,
    pub direction: Option<i64>,
    /// zone name -> final colour, when each zone has its own colour (per-LED mode).
    pub zone_colors: BTreeMap<String, String>,
}

/// pct (0..100) of a device range; OpenRGB ranges may run backwards (min > max).
fn span(lo: u32, hi: u32, pct: f64) -> u32 {
    let (lo, hi) = (lo as f64, hi as f64);
    py_round(lo + (hi - lo) * pct.clamp(0.0, 100.0) / 100.0).max(0.0) as u32
}

fn rgb3(h: &str) -> [u8; 3] {
    let (r, g, b) = hex_to_rgb(h);
    [r, g, b]
}

/// A mode to send: its index, the mode and, for a per-LED mode, the LED colours.
pub type BuiltMode = (i32, openrgb::RawMode, Option<Vec<[u8; 3]>>);

/// The OpenRGB mode (and LED colours, for a per-LED mode) that shows `state`.
pub fn build_mode(c: &Controller, state: &HwState, ver: u32) -> Result<BuiltMode, String> {
    let index = c.modes.iter().position(|m| m.name == state.mode).ok_or_else(|| format!("no mode {}", state.mode))?;
    let mut mode = c.modes[index].clone();
    if mode.has(flags::HAS_SPEED) {
        mode.speed = span(mode.speed_min, mode.speed_max, state.speed);
    }
    let mut colour = if state.color.is_empty() { "#FFFFFF".to_string() } else { state.color.clone() };
    if mode.has(flags::HAS_BRIGHTNESS) && ver >= 3 {
        mode.brightness = span(mode.brightness_min, mode.brightness_max, state.brightness);
    } else {
        colour = palette::scale(&colour, state.brightness / 100.0);
    }
    if mode.flags & flags::HAS_ANY_DIRECTION != 0
        && let Some(d) = state.direction
    {
        mode.direction = d.clamp(0, 5) as u32;
    }
    let rgb = rgb3(&colour);
    // Our colour wins over a random-colour default (same choice as devices()).
    if mode.has(flags::HAS_PER_LED_COLOR) {
        mode.color_mode = color_mode::PER_LED;
    } else if mode.has(flags::HAS_MODE_SPECIFIC_COLOR) {
        mode.color_mode = color_mode::MODE_SPECIFIC;
        let mut n = mode.colors_min.max(1);
        if mode.colors_max > 0 {
            n = n.min(mode.colors_max);
        }
        mode.colors = vec![rgb; n as usize];
    }
    let mut leds = None;
    if mode.color_mode == color_mode::PER_LED && c.leds > 0 {
        let mut out = Vec::with_capacity(c.leds);
        for z in &c.zones {
            let col = state.zone_colors.get(&z.name).map(|h| rgb3(h)).unwrap_or(rgb);
            out.extend(std::iter::repeat_n(col, z.leds_count as usize));
        }
        if out.len() != c.leds {
            out = vec![rgb; c.leds];
        }
        leds = Some(out);
    }
    Ok((index as i32, mode, leds))
}

/// An OpenRGB controller as NLightin sees it.
pub fn to_device(d: &Controller) -> Device {
    let modes = d
        .modes
        .iter()
        .map(|m| {
            let mut dirs = Vec::new();
            if m.has(flags::HAS_DIRECTION_LR) {
                dirs.extend([0, 1]);
            }
            if m.has(flags::HAS_DIRECTION_UD) {
                dirs.extend([2, 3]);
            }
            if m.has(flags::HAS_DIRECTION_HV) {
                dirs.extend([4, 5]);
            }
            let colors = if m.has(flags::HAS_PER_LED_COLOR) {
                "per_led"
            } else if m.has(flags::HAS_MODE_SPECIFIC_COLOR) {
                "mode"
            } else if m.has(flags::HAS_RANDOM_COLOR) {
                "random"
            } else {
                "none"
            };
            Mode { name: m.name.clone(), speed: m.has(flags::HAS_SPEED), brightness: m.has(flags::HAS_BRIGHTNESS), directions: dirs, colors }
        })
        .collect();
    let kind = usize::try_from(d.kind).ok().and_then(|k| KINDS.get(k)).copied().unwrap_or("unknown");
    let active = usize::try_from(d.active_mode).ok().and_then(|i| d.modes.get(i)).map(|m| m.name.clone()).unwrap_or_default();
    Device {
        key: device_key(&d.name, &d.location),
        name: d.name.clone(),
        vendor: d.vendor.clone(),
        kind: kind.into(),
        location: d.location.clone(),
        modes,
        active,
        zones: d.zones.iter().map(|z| Zone::new(&z.name, z.leds_count as i64, z.leds_min as i64, z.leds_max as i64)).collect(),
    }
}

// ---------------------------------------------------------------------------
//  Backends
// ---------------------------------------------------------------------------
/// starting | detecting (with the number found so far)
pub type Progress<'a> = &'a dyn Fn(&str, usize);

pub trait Backend: Send {
    fn start(&mut self, progress: Progress) -> Result<(), BackendError>;
    fn close(&mut self);
    /// False once OpenRGB has gone away under a connected client.
    fn alive(&mut self) -> bool;
    fn rescan(&mut self) -> Result<(), String>;
    fn devices(&self) -> Vec<Device>;
    /// Set the LED count of an addressable zone; returns the count it got.
    fn resize(&mut self, key: &str, zone: &str, leds: i64) -> Result<i64, String>;
    /// Set one device to `state`; `save` also stores it in the controller.
    fn apply(&mut self, key: &str, state: &HwState, save: bool) -> Result<(), String>;
    fn dimms(&self) -> usize;
    /// "C:\...\OpenRGB.exe" / "/usr/bin/openrgb", "(demo)", or "" when connected to someone else's server.
    fn exe(&self) -> String;
    fn external(&self) -> bool {
        false
    }
    /// Demo only: the apply calls so far (self-test).
    fn applied(&self) -> Option<Vec<(String, HwState, bool)>> {
        None
    }
    /// Demo only: pretend OpenRGB went away (self-test).
    fn lose(&mut self) {}
}

pub struct OpenRgb {
    data_dir: PathBuf,
    pub custom_exe: String,
    /// SYSTEM task: see trusted_openrgb().
    trusted: bool,
    exe: Option<PathBuf>,
    proc: Option<Child>,
    job: Option<Job>,
    client: Option<Client>,
    controllers: Vec<Controller>,
    /// Connected to an OpenRGB someone else started.
    external: bool,
    written: Option<Instant>,
}

impl OpenRgb {
    pub fn new(data_dir: PathBuf, custom_exe: String, trusted: bool) -> OpenRgb {
        OpenRgb { data_dir, custom_exe, trusted, exe: None, proc: None, job: None, client: None, controllers: Vec::new(), external: false, written: None }
    }

    fn launch(&mut self, exe: &Path, progress: Progress) -> Result<(), BackendError> {
        progress("starting", 0);
        let config = self.data_dir.join("openrgb");
        let _ = std::fs::create_dir_all(&config);
        let child = no_console(&mut Command::new(exe))
            .args(["--server", "--server-host", "127.0.0.1", "--server-port", &PORT.to_string(), "--noautoconnect", "--config"])
            .arg(&config)
            .current_dir(exe.parent().unwrap_or(Path::new(".")))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| BackendError::Exited(e.to_string()))?;
        self.job = Job::kill_with_us(&child);
        self.proc = Some(child);
        let deadline = Instant::now() + Duration::from_secs(40);
        while Instant::now() < deadline {
            if let Some(status) = self.proc.as_mut().and_then(|p| p.try_wait().ok().flatten()) {
                return Err(BackendError::Exited(format!("exit code {}", status.code().unwrap_or(-1))));
            }
            if port_open() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        Err(BackendError::NoServer)
    }

    fn connect(&mut self, progress: Progress) -> Result<(), BackendError> {
        progress("detecting", 0);
        let mut last = String::new();
        for _ in 0..20 {
            match Client::connect(addr(), "NLightin") {
                Ok(c) => {
                    self.client = Some(c);
                    break;
                }
                Err(e) => {
                    last = e; // server still coming up
                    std::thread::sleep(Duration::from_millis(500));
                }
            }
        }
        if self.client.is_none() {
            return Err(BackendError::Connect(last));
        }
        // OpenRGB keeps detecting after the server is up: wait until the list settles.
        let (mut stable, mut count) = (0, usize::MAX);
        let deadline = Instant::now() + Duration::from_secs(25);
        while Instant::now() < deadline && stable < 4 {
            std::thread::sleep(Duration::from_millis(750));
            if self.rescan().is_err() {
                continue;
            }
            let n = self.controllers.len();
            stable = if n == count && n > 0 { stable + 1 } else { 0 };
            count = n;
            progress("detecting", n);
        }
        Ok(())
    }

    fn index(&self, key: &str) -> Result<usize, String> {
        self.controllers.iter().position(|c| device_key(&c.name, &c.location) == key).ok_or_else(|| format!("no device {key}"))
    }

    fn client(&mut self) -> Result<&mut Client, String> {
        self.client.as_mut().ok_or_else(|| "not connected".to_string())
    }
}

impl Backend for OpenRgb {
    fn start(&mut self, progress: Progress) -> Result<(), BackendError> {
        self.external = port_open(); // reset on every (re)start
        if !self.external {
            let exe = if self.trusted { trusted_openrgb() } else { find_openrgb(&self.custom_exe) };
            let exe = exe.ok_or(BackendError::NotFound)?;
            self.exe = Some(exe.clone());
            self.launch(&exe, progress)?;
        }
        self.connect(progress)
    }

    fn close(&mut self) {
        let ours = self.proc.as_mut().map(|p| matches!(p.try_wait(), Ok(None))).unwrap_or(false);
        // OpenRGB writes to the hardware from its own thread, after the SDK call has
        // returned: stopped at once, the colours are lost.
        if ours && let Some(t) = self.written {
            let left = SETTLE.saturating_sub(t.elapsed());
            std::thread::sleep(left);
        }
        self.client = None;
        if let Some(mut p) = self.proc.take()
            && matches!(p.try_wait(), Ok(None)) {
                let _ = p.kill();
                let _ = p.wait();
            }
        self.job = None;
        self.controllers.clear();
    }

    fn alive(&mut self) -> bool {
        self.client.is_some() && port_open()
    }

    fn rescan(&mut self) -> Result<(), String> {
        let list = self.client()?.controllers()?;
        self.controllers = list;
        Ok(())
    }

    fn devices(&self) -> Vec<Device> {
        self.controllers.iter().map(to_device).collect()
    }

    fn resize(&mut self, key: &str, zone: &str, leds: i64) -> Result<i64, String> {
        let i = self.index(key)?;
        let c = &self.controllers[i];
        let zi = c.zones.iter().position(|z| z.name == zone).ok_or_else(|| format!("no zone {zone}"))?;
        let z = &c.zones[zi];
        let n = leds.clamp(z.leds_min as i64, z.leds_max as i64);
        if z.leds_count as i64 != n {
            self.client()?.resize_zone(i as u32, zi as u32, n as u32)?;
            self.rescan()?;
        }
        Ok(n)
    }

    fn apply(&mut self, key: &str, state: &HwState, save: bool) -> Result<(), String> {
        let i = self.index(key)?;
        let ver = self.client()?.version;
        let (index, mode, leds) = build_mode(&self.controllers[i], state, ver)?;
        let client = self.client()?;
        client.set_mode(i as u32, index, &mode, save)?;
        if let Some(leds) = leds {
            client.update_leds(i as u32, &leds)?;
        }
        self.controllers[i].active_mode = index;
        self.written = Some(Instant::now());
        Ok(())
    }

    fn dimms(&self) -> usize {
        installed_dimms()
    }

    fn exe(&self) -> String {
        if self.external { String::new() } else { self.exe.as_ref().map(|p| p.display().to_string()).unwrap_or_default() }
    }

    fn external(&self) -> bool {
        self.external
    }
}

impl Drop for OpenRgb {
    fn drop(&mut self) {
        self.close();
    }
}

/// Demo mode / NLIGHTIN_DEMO=1 (no hardware; also the self-test).
#[derive(Default)]
pub struct Demo {
    applied: Vec<(String, HwState, bool)>,
    sizes: BTreeMap<(String, String), i64>,
    /// Self-test: OpenRGB went away.
    lost: bool,
}

impl Backend for Demo {
    fn start(&mut self, progress: Progress) -> Result<(), BackendError> {
        progress("starting", 0);
        std::thread::sleep(Duration::from_millis(600));
        for n in [1, 3, 5] {
            progress("detecting", n);
            std::thread::sleep(Duration::from_millis(300));
        }
        if std::env::var("NLIGHTIN_DEMO").as_deref() == Ok("missing") {
            return Err(BackendError::NotFound);
        }
        self.lost = false;
        Ok(())
    }

    fn close(&mut self) {}

    fn alive(&mut self) -> bool {
        !self.lost
    }

    fn rescan(&mut self) -> Result<(), String> {
        if self.lost {
            return Err("OpenRGB is gone".into());
        }
        std::thread::sleep(Duration::from_millis(400));
        Ok(())
    }

    fn devices(&self) -> Vec<Device> {
        let argb = vec![
            Mode::new("Direct", false, false, &[], "per_led"),
            Mode::new("Static", false, true, &[], "mode"),
            Mode::new("Breathing", true, true, &[], "mode"),
            Mode::new("Flashing", true, true, &[], "mode"),
            Mode::new("Spectrum Cycle", true, true, &[], "none"),
            Mode::new("Rainbow Wave", true, true, &[0, 1], "none"),
            Mode::new("Off", false, false, &[], "none"),
        ];
        let ram = vec![
            Mode::new("Direct", false, false, &[], "per_led"),
            Mode::new("Static", false, false, &[], "mode"),
            Mode::new("Breathing", true, false, &[], "mode"),
            Mode::new("Rainbow", true, false, &[0, 1], "none"),
            Mode::new("Spectrum Cycle", true, false, &[], "none"),
            Mode::new("Off", false, false, &[], "none"),
        ];
        let gpu = vec![
            Mode::new("Direct", false, false, &[], "per_led"),
            Mode::new("Breathing", true, false, &[], "mode"),
            Mode::new("Color Cycle", true, false, &[], "none"),
            Mode::new("Off", false, false, &[], "none"),
        ];
        let mb = "mb|HID: demo";
        let size = |z: &str| self.sizes.get(&(mb.to_string(), z.to_string())).copied().unwrap_or(0);
        let dev = |key: &str, name: &str, vendor: &str, kind: &str, location: &str, modes: &Vec<Mode>, active: &str, zones: Vec<Zone>| Device {
            key: key.into(),
            name: name.into(),
            vendor: vendor.into(),
            kind: kind.into(),
            location: location.into(),
            modes: modes.clone(),
            active: active.into(),
            zones,
        };
        vec![
            dev(
                mb,
                "MSI MAG B550 TOMAHAWK MAX WIFI (MS-7C91)",
                "MSI",
                "motherboard",
                r"HID: \\?\HID#VID_1462&PID_7C91",
                &argb,
                "Static",
                vec![
                    Zone::new("JRGB1", 1, 1, 1),
                    Zone::new("JRGB2", 1, 1, 1),
                    Zone::new("JRAINBOW1", size("JRAINBOW1"), 0, 200),
                    Zone::new("JRAINBOW2", size("JRAINBOW2"), 0, 240),
                    Zone::new("ONBOARD", 6, 6, 6),
                ],
            ),
            dev(
                "ram|I2C: 0x5A",
                "Kingston Fury DDR4 DRAM",
                "Kingston",
                "dram",
                "I2C: PawnIO SMBus PIIX4 0, addresses [0x5A,0x5B]",
                &ram,
                "Static",
                vec![Zone::new("Fury Slot 1", 10, 10, 10), Zone::new("Fury Slot 2", 10, 10, 10)],
            ),
            dev("gpu|I2C: NVIDIA", "Palit GeForce RTX 4070 Dual", "Palit", "gpu", "I2C: NVIDIA GPU", &gpu, "Breathing", vec![Zone::new("GPU", 8, 8, 8)]),
            dev("kb|USB", "Some RGB Keyboard", "Vendor", "keyboard", "USB", &argb, "Static", vec![Zone::new("Keyboard", 104, 104, 104)]),
            dev("mouse|USB", "Some RGB Mouse", "Vendor", "mouse", "USB", &gpu, "Static", vec![Zone::new("Logo", 1, 1, 1)]),
        ]
    }

    fn resize(&mut self, key: &str, zone: &str, leds: i64) -> Result<i64, String> {
        std::thread::sleep(Duration::from_millis(50));
        self.sizes.insert((key.into(), zone.into()), leds);
        Ok(leds)
    }

    fn apply(&mut self, key: &str, state: &HwState, save: bool) -> Result<(), String> {
        if self.lost {
            return Err("OpenRGB is gone".into());
        }
        std::thread::sleep(Duration::from_millis(50));
        self.applied.push((key.into(), state.clone(), save));
        Ok(())
    }

    fn dimms(&self) -> usize {
        std::env::var("NLIGHTIN_DEMO_DIMMS").ok().and_then(|v| v.parse().ok()).unwrap_or(2)
    }

    fn exe(&self) -> String {
        "(demo)".into()
    }

    fn applied(&self) -> Option<Vec<(String, HwState, bool)>> {
        Some(self.applied.clone())
    }

    fn lose(&mut self) {
        self.lost = true;
    }
}

pub fn make_backend(data_dir: &Path, custom_exe: &str, demo: bool, trusted: bool) -> Box<dyn Backend> {
    if demo || std::env::var_os("NLIGHTIN_DEMO").is_some() {
        Box::new(Demo::default())
    } else {
        Box::new(OpenRgb::new(data_dir.to_path_buf(), custom_exe.into(), trusted))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(windows))]
    #[test]
    fn dimms_counted_from_udev_properties() {
        let props = "MEMORY_ARRAY_NUM_DEVICES=4\nMEMORY_DEVICE_0_SIZE=0\nMEMORY_DEVICE_1_SIZE=17179869184\n\
                     MEMORY_DEVICE_1_SPEED_MTS=3200\nMEMORY_DEVICE_3_SIZE=17179869184\nMEMORY_DEVICE_X_SIZE=1\n";
        assert_eq!(dimms_from_udev(props), 2);
        assert_eq!(dimms_from_udev(""), 0);
    }

    #[test]
    fn keys_drop_the_ram_addresses() {
        assert_eq!(device_key("Fury", "I2C: PawnIO SMBus PIIX4 0, addresses [0x5A,0x5B]"), "Fury|I2C: PawnIO SMBus PIIX4 0");
        assert_eq!(device_key("Fury", "I2C: x, addresses [0x5A]"), device_key("Fury", "I2C: x, addresses [0x5A,0x5B]"));
        assert_eq!(device_key("MSI", "HID: y"), "MSI|HID: y");
    }

    #[test]
    fn modules_count_the_sticks() {
        let mut d = Demo::default().devices().remove(1);
        assert_eq!(d.modules(), 2);
        d.location = "I2C: x".into();
        assert_eq!(d.modules(), 0);
    }

    #[test]
    fn effects_resolve_by_name() {
        let devs = Demo::default().devices();
        assert_eq!(resolve_effect(&devs[0], "rainbow"), Some(("Rainbow Wave".into(), None)));
        assert_eq!(resolve_effect(&devs[2], "static"), Some(("Direct".into(), None)));
        assert_eq!(resolve_effect(&devs[2], "flashing"), None);
        let mut no_off = devs[1].clone();
        no_off.modes.retain(|m| m.name != "Off");
        assert_eq!(resolve_effect(&no_off, "off"), Some(("Static".into(), Some("#000000".into()))));
        assert_eq!(effect_of("Rainbow Wave"), "rainbow");
        assert_eq!(effect_of("Color wave"), "rainbow");
        assert_eq!(effect_of("Something"), "static");
    }

    #[test]
    fn keyboards_are_never_visible() {
        let devs = Demo::default().devices();
        assert!(!visible(&devs[3], true));
        assert!(!visible(&devs[4], false));
        assert!(visible(&devs[4], true));
    }

    #[test]
    fn calibration_dims_the_marked_channels() {
        let cal: BTreeMap<String, f64> = [("g".to_string(), 50.0), ("b".to_string(), 100.0)].into();
        assert_eq!(calibrate("#FFFFFF", Some(&cal)), "#FFB266");
        assert_eq!(calibrate("#FFFFFF", None), "#FFFFFF");
    }

    #[test]
    fn split_needs_per_led_and_two_zones() {
        let devs = Demo::default().devices();
        assert!(can_split(&devs[0]));
        assert!(!can_split(&devs[2]));
    }

    fn ctrl() -> Controller {
        use openrgb::{RawMode, RawZone};
        Controller {
            name: "B".into(),
            location: "HID".into(),
            modes: vec![
                RawMode { name: "Direct".into(), flags: flags::HAS_PER_LED_COLOR, ..Default::default() },
                RawMode {
                    name: "Breathing".into(),
                    flags: flags::HAS_SPEED | flags::HAS_MODE_SPECIFIC_COLOR | flags::HAS_DIRECTION_LR,
                    speed_min: 10,
                    speed_max: 0,
                    colors_min: 0,
                    colors_max: 2,
                    color_mode: 3,
                    ..Default::default()
                },
            ],
            zones: vec![RawZone { name: "A".into(), leds_count: 2, ..Default::default() }, RawZone { name: "Z".into(), leds_count: 1, ..Default::default() }],
            leds: 3,
            ..Default::default()
        }
    }

    #[test]
    fn modes_are_built_like_openrgb_python() {
        let c = ctrl();
        let st = HwState { mode: "Breathing".into(), color: "#FF0000".into(), speed: 30.0, brightness: 50.0, direction: Some(1), ..Default::default() };
        let (i, m, leds) = build_mode(&c, &st, 4).unwrap();
        assert_eq!(i, 1);
        assert_eq!(m.speed, 7); // backwards range
        assert_eq!(m.direction, 1);
        assert_eq!(m.color_mode, color_mode::MODE_SPECIFIC);
        assert_eq!(m.colors, vec![[128, 0, 0]]); // no hardware brightness: dimmed colour
        assert!(leds.is_none());

        let mut st = HwState { mode: "Direct".into(), color: "#00FF00".into(), brightness: 100.0, ..Default::default() };
        st.zone_colors.insert("Z".into(), "#0000FF".into());
        let (_, m, leds) = build_mode(&c, &st, 4).unwrap();
        assert_eq!(m.color_mode, color_mode::PER_LED);
        assert_eq!(leds.unwrap(), vec![[0, 255, 0], [0, 255, 0], [0, 0, 255]]);
        assert!(build_mode(&c, &HwState { mode: "Nope".into(), ..Default::default() }, 4).is_err());
    }
}
