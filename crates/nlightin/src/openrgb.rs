//! OpenRGB SDK client: the network protocol of OpenRGB's server (`--server`), protocol
//! versions 0..=4 — what openrgb-python did for the Python app.
//!
//! Every packet is a 16-byte header ("ORGB", device index, packet id, body size, all
//! little-endian) and a body. Strings are a u16 length (with the trailing NUL) and the
//! bytes; colours are 4 bytes (r, g, b, 0). The server may push DEVICE_LIST_UPDATED at
//! any time: replies are read until the packet asked for arrives.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

/// The newest protocol this client speaks; the server's own is used when it is older.
pub const PROTOCOL: u32 = 4;

const MAGIC: &[u8; 4] = b"ORGB";
const REQUEST_CONTROLLER_COUNT: u32 = 0;
const REQUEST_CONTROLLER_DATA: u32 = 1;
const REQUEST_PROTOCOL_VERSION: u32 = 40;
const SET_CLIENT_NAME: u32 = 50;
const RESIZE_ZONE: u32 = 1000;
const UPDATE_LEDS: u32 = 1050;
const UPDATE_MODE: u32 = 1101;
const SAVE_MODE: u32 = 1102;

/// Mode flags (ModeFlags in OpenRGB).
pub mod flags {
    pub const HAS_SPEED: u32 = 1 << 0;
    pub const HAS_DIRECTION_LR: u32 = 1 << 1;
    pub const HAS_DIRECTION_UD: u32 = 1 << 2;
    pub const HAS_DIRECTION_HV: u32 = 1 << 3;
    pub const HAS_BRIGHTNESS: u32 = 1 << 4;
    pub const HAS_PER_LED_COLOR: u32 = 1 << 5;
    pub const HAS_MODE_SPECIFIC_COLOR: u32 = 1 << 6;
    pub const HAS_RANDOM_COLOR: u32 = 1 << 7;
    pub const HAS_ANY_DIRECTION: u32 = HAS_DIRECTION_LR | HAS_DIRECTION_UD | HAS_DIRECTION_HV;
}

/// Mode colour modes (ModeColors).
pub mod color_mode {
    pub const PER_LED: u32 = 1;
    pub const MODE_SPECIFIC: u32 = 2;
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct RawMode {
    pub name: String,
    pub value: i32,
    pub flags: u32,
    pub speed_min: u32,
    pub speed_max: u32,
    pub brightness_min: u32,
    pub brightness_max: u32,
    pub colors_min: u32,
    pub colors_max: u32,
    pub speed: u32,
    pub brightness: u32,
    pub direction: u32,
    pub color_mode: u32,
    pub colors: Vec<[u8; 3]>,
}

impl RawMode {
    pub fn has(&self, flag: u32) -> bool {
        self.flags & flag != 0
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct RawZone {
    pub name: String,
    pub kind: i32,
    pub leds_min: u32,
    pub leds_max: u32,
    pub leds_count: u32,
}

/// One device as the server describes it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Controller {
    pub kind: i32,
    pub name: String,
    pub vendor: String,
    pub description: String,
    pub version: String,
    pub serial: String,
    pub location: String,
    pub active_mode: i32,
    pub modes: Vec<RawMode>,
    pub zones: Vec<RawZone>,
    pub leds: usize,
}

// ---------------------------------------------------------------------------
//  Encoding
// ---------------------------------------------------------------------------
struct Reader<'a> {
    b: &'a [u8],
    p: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        if self.p + n > self.b.len() {
            return Err(format!("controller data ends early (at {} of {})", self.p, self.b.len()));
        }
        let s = &self.b[self.p..self.p + n];
        self.p += n;
        Ok(s)
    }
    fn u16(&mut self) -> Result<u16, String> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn i32(&mut self) -> Result<i32, String> {
        Ok(i32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn string(&mut self) -> Result<String, String> {
        let n = self.u16()? as usize;
        let raw = self.take(n)?;
        let raw = raw.split(|&c| c == 0).next().unwrap_or(&[]);
        Ok(String::from_utf8_lossy(raw).into_owned())
    }
    fn color(&mut self) -> Result<[u8; 3], String> {
        let c = self.take(4)?;
        Ok([c[0], c[1], c[2]])
    }
}

fn put_string(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&((s.len() + 1) as u16).to_le_bytes());
    out.extend_from_slice(s.as_bytes());
    out.push(0);
}

fn put_color(out: &mut Vec<u8>, c: [u8; 3]) {
    out.extend_from_slice(&[c[0], c[1], c[2], 0]);
}

/// Parse a REQUEST_CONTROLLER_DATA reply in protocol `ver`.
pub fn parse_controller(body: &[u8], ver: u32) -> Result<Controller, String> {
    let mut r = Reader { b: body, p: 0 };
    let _size = r.u32()?;
    let mut c = Controller { kind: r.i32()?, name: r.string()?, ..Default::default() };
    if ver >= 1 {
        c.vendor = r.string()?;
    }
    c.description = r.string()?;
    c.version = r.string()?;
    c.serial = r.string()?;
    c.location = r.string()?;
    let modes = r.u16()?;
    c.active_mode = r.i32()?;
    for _ in 0..modes {
        let mut m = RawMode { name: r.string()?, value: r.i32()?, flags: r.u32()?, speed_min: r.u32()?, speed_max: r.u32()?, ..Default::default() };
        if ver >= 3 {
            m.brightness_min = r.u32()?;
            m.brightness_max = r.u32()?;
        }
        m.colors_min = r.u32()?;
        m.colors_max = r.u32()?;
        m.speed = r.u32()?;
        if ver >= 3 {
            m.brightness = r.u32()?;
        }
        m.direction = r.u32()?;
        m.color_mode = r.u32()?;
        let n = r.u16()?;
        for _ in 0..n {
            m.colors.push(r.color()?);
        }
        c.modes.push(m);
    }
    let zones = r.u16()?;
    for _ in 0..zones {
        let z = RawZone { name: r.string()?, kind: r.i32()?, leds_min: r.u32()?, leds_max: r.u32()?, leds_count: r.u32()? };
        let matrix = r.u16()? as usize; // height + width + map, in bytes
        r.take(matrix)?;
        if ver >= 4 {
            let segments = r.u16()?;
            for _ in 0..segments {
                r.string()?;
                r.i32()?;
                r.u32()?;
                r.u32()?;
            }
        }
        c.zones.push(z);
    }
    let leds = r.u16()?;
    for _ in 0..leds {
        r.string()?;
        r.u32()?;
    }
    c.leds = leds as usize;
    Ok(c)
}

/// The body of UPDATE_MODE / SAVE_MODE in protocol `ver`.
pub fn encode_mode(index: i32, m: &RawMode, ver: u32) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(&0u32.to_le_bytes()); // size, filled in below
    b.extend_from_slice(&index.to_le_bytes());
    put_string(&mut b, &m.name);
    b.extend_from_slice(&m.value.to_le_bytes());
    for v in [m.flags, m.speed_min, m.speed_max] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    if ver >= 3 {
        b.extend_from_slice(&m.brightness_min.to_le_bytes());
        b.extend_from_slice(&m.brightness_max.to_le_bytes());
    }
    for v in [m.colors_min, m.colors_max, m.speed] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    if ver >= 3 {
        b.extend_from_slice(&m.brightness.to_le_bytes());
    }
    b.extend_from_slice(&m.direction.to_le_bytes());
    b.extend_from_slice(&m.color_mode.to_le_bytes());
    b.extend_from_slice(&(m.colors.len() as u16).to_le_bytes());
    for c in &m.colors {
        put_color(&mut b, *c);
    }
    let size = b.len() as u32;
    b[..4].copy_from_slice(&size.to_le_bytes());
    b
}

/// The body of UPDATE_LEDS.
pub fn encode_leds(colors: &[[u8; 3]]) -> Vec<u8> {
    let mut b = Vec::with_capacity(6 + colors.len() * 4);
    b.extend_from_slice(&((6 + colors.len() * 4) as u32).to_le_bytes());
    b.extend_from_slice(&(colors.len() as u16).to_le_bytes());
    for c in colors {
        put_color(&mut b, *c);
    }
    b
}

// ---------------------------------------------------------------------------
//  Client
// ---------------------------------------------------------------------------
pub struct Client {
    sock: TcpStream,
    /// The protocol both sides speak.
    pub version: u32,
}

impl Client {
    pub fn connect(addr: SocketAddr, name: &str) -> Result<Client, String> {
        let sock = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).map_err(|e| e.to_string())?;
        let _ = sock.set_nodelay(true);
        let _ = sock.set_write_timeout(Some(Duration::from_secs(5)));
        let mut c = Client { sock, version: 0 };
        c.send(0, REQUEST_PROTOCOL_VERSION, &PROTOCOL.to_le_bytes())?;
        // Servers before protocol 1 don't answer: they speak 0.
        let _ = c.sock.set_read_timeout(Some(Duration::from_secs(1)));
        c.version = match c.recv(REQUEST_PROTOCOL_VERSION) {
            Ok(body) if body.len() >= 4 => u32::from_le_bytes(body[..4].try_into().unwrap()).min(PROTOCOL),
            _ => 0,
        };
        let _ = c.sock.set_read_timeout(Some(Duration::from_secs(10)));
        let mut n = name.as_bytes().to_vec();
        n.push(0);
        c.send(0, SET_CLIENT_NAME, &n)?;
        Ok(c)
    }

    fn send(&mut self, device: u32, id: u32, body: &[u8]) -> Result<(), String> {
        let mut p = Vec::with_capacity(16 + body.len());
        p.extend_from_slice(MAGIC);
        p.extend_from_slice(&device.to_le_bytes());
        p.extend_from_slice(&id.to_le_bytes());
        p.extend_from_slice(&(body.len() as u32).to_le_bytes());
        p.extend_from_slice(body);
        self.sock.write_all(&p).map_err(|e| e.to_string())
    }

    /// The next packet with this id (others, like DEVICE_LIST_UPDATED, are skipped).
    fn recv(&mut self, id: u32) -> Result<Vec<u8>, String> {
        loop {
            let mut head = [0u8; 16];
            self.sock.read_exact(&mut head).map_err(|e| e.to_string())?;
            if &head[..4] != MAGIC {
                return Err("not an OpenRGB server".into());
            }
            let got = u32::from_le_bytes(head[8..12].try_into().unwrap());
            let size = u32::from_le_bytes(head[12..16].try_into().unwrap()) as usize;
            let mut body = vec![0u8; size];
            self.sock.read_exact(&mut body).map_err(|e| e.to_string())?;
            if got == id {
                return Ok(body);
            }
        }
    }

    /// Every device the server knows now.
    pub fn controllers(&mut self) -> Result<Vec<Controller>, String> {
        self.send(0, REQUEST_CONTROLLER_COUNT, &[])?;
        let body = self.recv(REQUEST_CONTROLLER_COUNT)?;
        let n = body.get(..4).map(|b| u32::from_le_bytes(b.try_into().unwrap())).ok_or("bad controller count")?;
        let mut out = Vec::with_capacity(n as usize);
        for i in 0..n {
            let ver = self.version;
            let req = if ver > 0 { ver.to_le_bytes().to_vec() } else { Vec::new() };
            self.send(i, REQUEST_CONTROLLER_DATA, &req)?;
            let body = self.recv(REQUEST_CONTROLLER_DATA)?;
            out.push(parse_controller(&body, ver)?);
        }
        Ok(out)
    }

    /// Switch device `dev` to mode `index` with these settings; `save` also stores it
    /// in the controller.
    pub fn set_mode(&mut self, dev: u32, index: i32, mode: &RawMode, save: bool) -> Result<(), String> {
        let body = encode_mode(index, mode, self.version);
        self.send(dev, UPDATE_MODE, &body)?;
        if save {
            self.send(dev, SAVE_MODE, &body)?;
        }
        Ok(())
    }

    pub fn update_leds(&mut self, dev: u32, colors: &[[u8; 3]]) -> Result<(), String> {
        self.send(dev, UPDATE_LEDS, &encode_leds(colors))
    }

    pub fn resize_zone(&mut self, dev: u32, zone: u32, leds: u32) -> Result<(), String> {
        let mut b = Vec::with_capacity(8);
        b.extend_from_slice(&(zone as i32).to_le_bytes());
        b.extend_from_slice(&(leds as i32).to_le_bytes());
        self.send(dev, RESIZE_ZONE, &b)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A controller as OpenRGB's GetDeviceDescription writes it.
    fn describe(c: &Controller, ver: u32) -> Vec<u8> {
        let mut b = vec![0, 0, 0, 0];
        b.extend_from_slice(&c.kind.to_le_bytes());
        put_string(&mut b, &c.name);
        if ver >= 1 {
            put_string(&mut b, &c.vendor);
        }
        for s in [&c.description, &c.version, &c.serial, &c.location] {
            put_string(&mut b, s);
        }
        b.extend_from_slice(&(c.modes.len() as u16).to_le_bytes());
        b.extend_from_slice(&c.active_mode.to_le_bytes());
        for m in &c.modes {
            let enc = encode_mode(0, m, ver);
            b.extend_from_slice(&enc[8..]); // a mode description is the same without size + index
        }
        b.extend_from_slice(&(c.zones.len() as u16).to_le_bytes());
        for z in &c.zones {
            put_string(&mut b, &z.name);
            b.extend_from_slice(&z.kind.to_le_bytes());
            for v in [z.leds_min, z.leds_max, z.leds_count] {
                b.extend_from_slice(&v.to_le_bytes());
            }
            // a 2 x 1 matrix
            b.extend_from_slice(&16u16.to_le_bytes());
            for v in [1u32, 2, 0, 1] {
                b.extend_from_slice(&v.to_le_bytes());
            }
            if ver >= 4 {
                b.extend_from_slice(&1u16.to_le_bytes());
                put_string(&mut b, "seg");
                b.extend_from_slice(&0i32.to_le_bytes());
                b.extend_from_slice(&0u32.to_le_bytes());
                b.extend_from_slice(&1u32.to_le_bytes());
            }
        }
        b.extend_from_slice(&(c.leds as u16).to_le_bytes());
        for i in 0..c.leds {
            put_string(&mut b, &format!("LED {i}"));
            b.extend_from_slice(&(i as u32).to_le_bytes());
        }
        b.extend_from_slice(&(c.leds as u16).to_le_bytes());
        for _ in 0..c.leds {
            put_color(&mut b, [1, 2, 3]);
        }
        let n = b.len() as u32;
        b[..4].copy_from_slice(&n.to_le_bytes());
        b
    }

    fn sample(ver: u32) -> Controller {
        let mut m = RawMode {
            name: "Breathing".into(),
            value: 3,
            flags: flags::HAS_SPEED | flags::HAS_MODE_SPECIFIC_COLOR | flags::HAS_DIRECTION_LR,
            speed_min: 0,
            speed_max: 4,
            colors_min: 1,
            colors_max: 2,
            speed: 2,
            direction: 1,
            color_mode: 2,
            colors: vec![[255, 0, 0]],
            ..Default::default()
        };
        if ver >= 3 {
            m.flags |= flags::HAS_BRIGHTNESS;
            m.brightness_min = 0;
            m.brightness_max = 100;
            m.brightness = 80;
        }
        Controller {
            kind: 0,
            name: "MSI board".into(),
            vendor: if ver >= 1 { "MSI".into() } else { String::new() },
            description: "d".into(),
            version: "v".into(),
            serial: "s".into(),
            location: "HID: x".into(),
            active_mode: 1,
            modes: vec![RawMode { name: "Direct".into(), flags: flags::HAS_PER_LED_COLOR, color_mode: 1, ..Default::default() }, m],
            zones: vec![RawZone { name: "JRAINBOW1".into(), kind: 1, leds_min: 0, leds_max: 200, leds_count: 2 }],
            leds: 2,
        }
    }

    #[test]
    fn controller_round_trip_every_version() {
        for ver in 0..=PROTOCOL {
            let c = sample(ver);
            assert_eq!(parse_controller(&describe(&c, ver), ver).unwrap(), c, "protocol {ver}");
        }
    }

    #[test]
    fn short_data_is_an_error() {
        let full = describe(&sample(4), 4);
        assert!(parse_controller(&full[..full.len() / 2], 4).is_err());
    }

    /// Read-only check against a running server:
    /// `NLIGHTIN_PROBE_PORT=6743 cargo test -p nlightin live_server -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_server() {
        let port: u16 = std::env::var("NLIGHTIN_PROBE_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(6742);
        let mut c = Client::connect(SocketAddr::from(([127, 0, 0, 1], port)), "NLightin probe").unwrap();
        println!("protocol {}", c.version);
        for d in c.controllers().unwrap() {
            println!("{} | {} | type {} | {} modes, active {} | {} LEDs", d.name, d.location, d.kind, d.modes.len(), d.active_mode, d.leds);
            for m in &d.modes {
                println!("    mode {:?} flags {:#x} speed {}..{} bright {}..{} colors {}..{} cm {}", m.name, m.flags, m.speed_min, m.speed_max, m.brightness_min, m.brightness_max, m.colors_min, m.colors_max, m.color_mode);
            }
            for z in &d.zones {
                println!("    zone {:?} {} ({}..{})", z.name, z.leds_count, z.leds_min, z.leds_max);
            }
        }
    }

    #[test]
    fn mode_and_leds_sizes() {
        let m = &sample(4).modes[1];
        let b = encode_mode(1, m, 4);
        assert_eq!(u32::from_le_bytes(b[..4].try_into().unwrap()) as usize, b.len());
        assert_eq!(i32::from_le_bytes(b[4..8].try_into().unwrap()), 1);
        let l = encode_leds(&[[1, 2, 3], [4, 5, 6]]);
        assert_eq!(l.len(), 14);
        assert_eq!(&l[..4], &14u32.to_le_bytes());
        assert_eq!(&l[6..10], &[1, 2, 3, 0]);
    }
}
