//! `vnc-proxy` (internal): the main process of a `tab show` viewer unit.
//!
//! It runs wayvnc for one tab output on an inner Unix socket and relays
//! each viewer connection to it, so that a client's resize request
//! (RFB `SetDesktopSize`, TigerVNC's RemoteResize) resizes only that tab's
//! output, within bounds, and the output gets its size and scale back when
//! the viewer ends.
//!
//! Why not wayvnc's own resizing: wayvnc applies a client's size through
//! wlr-output-management and also sets the output's position to 0,0. On
//! the agent display that is HEADLESS-1's place: the tab output would
//! overlap the shared output, and the human's pointer (and other agents'
//! `click --at`) could land on another agent's window. So wayvnc keeps
//! `--disable-resizing`; it answers a resize request with "prohibited"
//! (which TigerVNC needs: it sends no further request until one is
//! answered), and this process applies the size itself with
//! `output HEADLESS-N mode --custom WxH scale S`, which leaves the position
//! alone (each tab output has its own slot, `tab::tab_output_x`). wayvnc then
//! tells every client the new size (a server-initiated desktop size
//! change).
//!
//! Pixel size is not legibility: a viewer on a HiDPI monitor (5K at scale 2
//! under Hyprland, where X11 viewers see physical pixels) shows remote
//! pixels 1:1, so a page at scale 1 is half the size of the user's own
//! apps. RFB carries no DPI. `--scale auto` (the default) picks scale 2 once
//! a client asks for at least AUTO_HIDPI_MIN (a large window on a HiDPI
//! monitor) and keeps it for the rest of the view (shrinking the window
//! later doesn't halve the page's size); `--scale N` fixes it.
//!
//! TigerVNC only asks once it knows the server takes SetDesktopSize, which
//! wayvnc tells it in its first update, after TigerVNC's one check of a
//! window that was already tiled or maximised: so before the client's first
//! update request goes through, a resizing view announces the desktop size
//! itself (`announce`). See docs/tab-show-size.md.
//!
//! The relay parses the client-to-server stream (message lengths of
//! RFB 3.3/3.7/3.8 with security type None, which is all wayvnc offers
//! with an empty config), and the server's up to its first update.
//! Anything it doesn't know makes it relay the rest of that connection
//! blindly: resizing then stops working for that connection (wayvnc refuses
//! the requests), nothing else changes.

use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::ctx::{Ctx, Disp, OUTPUT};
use crate::sway;
use crate::tab::valid_tab_output;
use crate::util::{Error, Result, exit, fmt_g, is_socket, unlink_missing_ok};

/// Smallest output a client can ask for (pixels). Smaller viewer windows
/// scroll.
pub const MIN_SIZE: (u32, u32) = (640, 480);
/// Largest (8K). wlroots allocates a few buffers of this size per output.
pub const MAX_SIZE: (u32, u32) = (7680, 4320);
/// `--scale auto` switches to 2 from this client size up.
pub const AUTO_HIDPI_MIN: (u32, u32) = (2880, 1620);
pub const MAX_SCALE: f64 = 4.0;
/// How long wayvnc gets to create its socket.
const START_TIMEOUT: f64 = 10.0;

// ------------------------------------------------------------ policy

/// Output scale while the tab is shown.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Scale {
    /// 1, or 2 once a client asks for a HiDPI-sized output (sticky).
    Auto,
    Fixed(f64),
}

impl Scale {
    pub fn arg(&self) -> String {
        match self {
            Scale::Auto => "auto".into(),
            Scale::Fixed(s) => fmt_g(*s),
        }
    }
}

/// `WIDTHxHEIGHT` within MIN_SIZE..=MAX_SIZE.
pub fn parse_size(s: &str) -> std::result::Result<(u32, u32), String> {
    let bad = || format!("--size must be WIDTHxHEIGHT, e.g. 2560x1440 (got {s:?})");
    let (w, h) = s.split_once(['x', 'X']).ok_or_else(bad)?;
    let num = |t: &str| (!t.is_empty() && t.bytes().all(|b| b.is_ascii_digit())).then(|| t.parse::<u32>().ok()).flatten();
    let (w, h) = (num(w).ok_or_else(bad)?, num(h).ok_or_else(bad)?);
    let ((wmin, hmin), (wmax, hmax)) = (MIN_SIZE, MAX_SIZE);
    if !(wmin..=wmax).contains(&w) || !(hmin..=hmax).contains(&h) {
        return Err(format!("--size {w}x{h} is outside {wmin}x{hmin} .. {wmax}x{hmax}"));
    }
    Ok((w, h))
}

/// `auto`, or a number from 1 to MAX_SCALE in steps of 0.25 (sway and
/// Chromium handle fractional scales; quarter steps keep it sane).
pub fn parse_scale(s: &str) -> std::result::Result<Scale, String> {
    if s == "auto" {
        return Ok(Scale::Auto);
    }
    let v: f64 = s.parse().map_err(|_| format!("--scale must be auto or a number from 1 to 4 (got {s:?})"))?;
    if !(1.0..=MAX_SCALE).contains(&v) || (v * 4.0).fract() != 0.0 {
        return Err(format!("--scale must be auto or 1 to 4 in steps of 0.25 (got {s})"));
    }
    Ok(Scale::Fixed(v))
}

/// The scale `--scale auto` picks for a client asking for `size`.
pub fn auto_scale(size: (u32, u32)) -> f64 {
    if size.0 >= AUTO_HIDPI_MIN.0 && size.1 >= AUTO_HIDPI_MIN.1 { 2.0 } else { 1.0 }
}

/// What a request for `want` pixels becomes: clamped to the bounds, the
/// scale (`auto_floor`: the highest auto scale so far in this view), and
/// for an integer scale a size divisible by it (a whole logical size, so
/// the page isn't resampled).
pub fn plan(want: (u32, u32), scale: Scale, auto_floor: f64) -> (u32, u32, f64) {
    let w = want.0.clamp(MIN_SIZE.0, MAX_SIZE.0);
    let h = want.1.clamp(MIN_SIZE.1, MAX_SIZE.1);
    let s = match scale {
        Scale::Fixed(s) => s,
        Scale::Auto => auto_floor.max(auto_scale((w, h))),
    };
    if s.fract() == 0.0 {
        let k = s as u32;
        (w - w % k, h - h % k, s)
    } else {
        (w, h, s)
    }
}

// ------------------------------------------------------------ RFB parsing

/// The next unit of the client-to-server stream.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Step {
    /// Not enough bytes yet to tell.
    Need,
    /// A message (or handshake part) this long: forward it.
    Forward(usize),
    /// The client's ProtocolVersion (12 bytes): RFB 3.`minor`.
    Version { minor: u32 },
    /// The security type the client picked (1 byte). Anything but None
    /// (1) makes the rest of the stream opaque.
    Security { kind: u8 },
    /// SetEncodings this long; whether it lists ExtendedDesktopSize.
    Encodings { len: usize, ext_desktop_size: bool },
    /// A FramebufferUpdateRequest (10 bytes).
    UpdateRequest,
    /// A SetDesktopSize message this long, asking for this size.
    Resize { len: usize, width: u16, height: u16 },
    /// Unknown: relay the rest of the stream as it is.
    Opaque,
}

impl Step {
    /// Bytes this unit spans (0 for Need/Opaque).
    pub fn span(&self) -> usize {
        match *self {
            Step::Need | Step::Opaque => 0,
            Step::Forward(n) | Step::Encodings { len: n, .. } | Step::Resize { len: n, .. } => n,
            Step::Version { .. } => 12,
            Step::Security { .. } => 1,
            Step::UpdateRequest => 10,
        }
    }
}

/// ExtendedDesktopSize pseudo-encoding.
pub const EXT_DESKTOP_SIZE: i32 = -308;
/// Longest SetEncodings list looked into (TigerVNC sends ~20).
const MAX_ENCODINGS: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Stage {
    Version,
    Security,
    ClientInit,
    Messages,
    Opaque,
}

/// Splits what a VNC client sends into handshake parts and messages.
#[derive(Debug)]
pub struct ClientParser {
    stage: Stage,
}

impl Default for ClientParser {
    fn default() -> Self {
        ClientParser { stage: Stage::Version }
    }
}

fn be16(b: &[u8], i: usize) -> usize {
    u16::from_be_bytes([b[i], b[i + 1]]) as usize
}

fn be32(b: &[u8], i: usize) -> u32 {
    u32::from_be_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

/// "RFB 003.00N\n" -> N.
fn rfb_minor(v: &[u8]) -> Option<u32> {
    if &v[..8] != b"RFB 003." || v[11] != b'\n' || !v[8..11].iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(&v[8..11]).ok()?.parse().ok()
}

impl ClientParser {
    pub fn opaque(&self) -> bool {
        self.stage == Stage::Opaque
    }

    /// Look at the front of `buf`; on a unit with a length the caller
    /// forwards that many bytes (they may not all be in `buf` yet, except
    /// for Encodings, which is only returned complete).
    pub fn next(&mut self, buf: &[u8]) -> Step {
        let step = self.step(buf);
        if step == Step::Opaque {
            self.stage = Stage::Opaque;
        }
        step
    }

    fn step(&mut self, b: &[u8]) -> Step {
        let need = |n: usize| b.len() < n;
        match self.stage {
            Stage::Opaque => Step::Opaque,
            Stage::Version => {
                if need(12) {
                    return Step::Need;
                }
                let Some(minor) = rfb_minor(&b[..12]) else { return Step::Opaque };
                // 3.3: the server picks the security type (None is the only
                // one this relay can follow); later: the client picks it.
                self.stage = if minor >= 7 { Stage::Security } else { Stage::ClientInit };
                Step::Version { minor }
            }
            Stage::Security => {
                if need(1) {
                    return Step::Need;
                }
                // Not None: can't follow it; relay the rest as it is.
                self.stage = if b[0] == 1 { Stage::ClientInit } else { Stage::Opaque };
                Step::Security { kind: b[0] }
            }
            Stage::ClientInit => {
                if need(1) {
                    return Step::Need;
                }
                self.stage = Stage::Messages;
                Step::Forward(1)
            }
            Stage::Messages => {
                if need(1) {
                    return Step::Need;
                }
                let fixed = |n: usize| Step::Forward(n);
                match b[0] {
                    0 => fixed(20),                                     // SetPixelFormat
                    2 if need(4) => Step::Need,                         // SetEncodings
                    2 if be16(b, 2) > MAX_ENCODINGS => Step::Opaque,
                    2 if need(4 + 4 * be16(b, 2)) => Step::Need,
                    2 => {
                        let n = be16(b, 2);
                        let ext = (0..n).any(|i| be32(b, 4 + 4 * i) as i32 == EXT_DESKTOP_SIZE);
                        Step::Encodings { len: 4 + 4 * n, ext_desktop_size: ext }
                    }
                    3 => Step::UpdateRequest,                           // FramebufferUpdateRequest
                    4 => fixed(8),                                      // KeyEvent
                    5 => fixed(6),                                      // PointerEvent
                    6 if need(8) => Step::Need,                         // ClientCutText
                    6 => {
                        // Negative: extended clipboard, |len| bytes follow.
                        fixed(8 + (be32(b, 4) as i32).unsigned_abs() as usize)
                    }
                    150 => fixed(10),                                   // EnableContinuousUpdates
                    248 if need(9) => Step::Need,                       // ClientFence
                    248 => fixed(9 + b[8] as usize),
                    250 => fixed(4),                                    // xvp
                    251 if need(8) => Step::Need,                       // SetDesktopSize
                    251 => Step::Resize {
                        len: 8 + 16 * b[6] as usize,
                        width: be16(b, 2) as u16,
                        height: be16(b, 4) as u16,
                    },
                    252 if need(4) => Step::Need,                       // gii
                    252 => {
                        let len = if b[1] & 0x80 != 0 {
                            u16::from_be_bytes([b[2], b[3]])
                        } else {
                            u16::from_le_bytes([b[2], b[3]])
                        };
                        fixed(4 + len as usize)
                    }
                    255 if need(2) => Step::Need,                       // QEMU
                    255 => match b[1] {
                        0 => fixed(12),                                 // extended key event
                        1 if need(4) => Step::Need,                     // audio
                        1 => match be16(b, 2) {
                            0 | 1 => fixed(4),
                            2 => fixed(10),
                            _ => Step::Opaque,
                        },
                        _ => Step::Opaque,
                    },
                    _ => Step::Opaque,
                }
            }
        }
    }
}

/// The next unit of the server-to-client stream, up to the first
/// FramebufferUpdate (after that the stream is relayed as it is).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DStep {
    Need,
    /// A handshake part or message this long.
    Msg(usize),
    /// ServerInit this long, with the desktop's size.
    Init { len: usize, width: u16, height: u16 },
    /// The first FramebufferUpdate, or something unknown: relay the rest
    /// as it is.
    Blind,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum DStage {
    Version,
    SecTypes,
    SecResult,
    Init,
    PreUpdate,
    Blind,
}

/// Follows the server's handshake and its messages before the first
/// update. Needs the client's version and security type (`client_minor`,
/// `security`; 0 while unknown), which the server only answers once sent.
#[derive(Debug)]
pub struct ServerParser {
    stage: DStage,
}

impl Default for ServerParser {
    fn default() -> Self {
        ServerParser { stage: DStage::Version }
    }
}

impl ServerParser {
    pub fn blind(&self) -> bool {
        self.stage == DStage::Blind
    }

    /// Msg and Init only once the whole unit is in `b` (up to
    /// MAX_PRE_UPDATE_MSG; a longer one makes the stream blind).
    pub fn next(&mut self, b: &[u8], client_minor: u32, security: u8) -> DStep {
        let before = self.stage;
        let step = self.step(b, client_minor, security);
        let len = match step {
            DStep::Msg(n) | DStep::Init { len: n, .. } => n,
            _ => 0,
        };
        if step == DStep::Blind || len > MAX_PRE_UPDATE_MSG {
            self.stage = DStage::Blind;
            return DStep::Blind;
        }
        if len > b.len() {
            self.stage = before; // parsed again once complete
            return DStep::Need;
        }
        step
    }

    fn step(&mut self, b: &[u8], minor: u32, security: u8) -> DStep {
        let need = |n: usize| b.len() < n;
        match self.stage {
            DStage::Blind => DStep::Blind,
            DStage::Version => {
                if need(12) {
                    return DStep::Need;
                }
                if rfb_minor(&b[..12]).is_none() {
                    return DStep::Blind;
                }
                self.stage = DStage::SecTypes;
                DStep::Msg(12)
            }
            DStage::SecTypes => {
                if need(1) {
                    return DStep::Need;
                }
                match minor {
                    0 => DStep::Blind, // the server didn't wait for the client
                    3..=6 => {
                        if need(4) {
                            return DStep::Need;
                        }
                        if be32(b, 0) != 1 {
                            return DStep::Blind; // not None
                        }
                        self.stage = DStage::Init;
                        DStep::Msg(4)
                    }
                    _ => {
                        if b[0] == 0 {
                            return DStep::Blind; // a failure reason follows
                        }
                        if need(1 + b[0] as usize) {
                            return DStep::Need;
                        }
                        self.stage = DStage::SecResult;
                        DStep::Msg(1 + b[0] as usize)
                    }
                }
            }
            DStage::SecResult => {
                if security != 1 {
                    // Not None (or not known yet while the server talks):
                    // can't follow it.
                    return if need(1) && security == 0 { DStep::Need } else { DStep::Blind };
                }
                if minor < 8 {
                    // 3.7 sends no SecurityResult for None.
                    self.stage = DStage::Init;
                    return self.step(b, minor, security);
                }
                if need(4) {
                    return DStep::Need;
                }
                if be32(b, 0) != 0 {
                    return DStep::Blind; // failed: a reason follows
                }
                self.stage = DStage::Init;
                DStep::Msg(4)
            }
            DStage::Init => {
                if need(24) {
                    return DStep::Need;
                }
                self.stage = DStage::PreUpdate;
                DStep::Init { len: 24 + be32(b, 20) as usize, width: be16(b, 0) as u16, height: be16(b, 2) as u16 }
            }
            DStage::PreUpdate => {
                if need(1) {
                    return DStep::Need;
                }
                match b[0] {
                    1 if need(6) => DStep::Need,                        // SetColourMapEntries
                    1 => DStep::Msg(6 + 6 * be16(b, 4)),
                    2 | 150 => DStep::Msg(1),                           // Bell, EndOfContinuousUpdates
                    3 if need(8) => DStep::Need,                        // ServerCutText
                    3 => DStep::Msg(8 + (be32(b, 4) as i32).unsigned_abs() as usize),
                    248 if need(9) => DStep::Need,                      // ServerFence
                    248 => DStep::Msg(9 + b[8] as usize),
                    _ => DStep::Blind,                                  // 0: the first update
                }
            }
        }
    }
}

/// An empty FramebufferUpdate carrying only an ExtendedDesktopSize rect
/// (server-initiated, success): the desktop is `width`x`height`, one
/// screen. Tells a client the server takes SetDesktopSize.
pub fn desktop_size_update(width: u16, height: u16) -> Vec<u8> {
    let mut m = vec![0, 0, 0, 1]; // FramebufferUpdate, 1 rect
    m.extend_from_slice(&[0, 0, 0, 0]); // x: reason server, y: status ok
    m.extend_from_slice(&width.to_be_bytes());
    m.extend_from_slice(&height.to_be_bytes());
    m.extend_from_slice(&EXT_DESKTOP_SIZE.to_be_bytes());
    m.extend_from_slice(&[1, 0, 0, 0]); // one screen
    m.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0]); // id 0 at 0,0
    m.extend_from_slice(&width.to_be_bytes());
    m.extend_from_slice(&height.to_be_bytes());
    m.extend_from_slice(&[0, 0, 0, 0]); // flags
    m
}

// ------------------------------------------------------------ the output

/// The output's mode and scale: (width, height, scale).
pub type OutputState = (u32, u32, f64);

/// Mode and scale of `name` in a get_outputs reply.
pub fn output_state(outputs: &Value, name: &str) -> Option<OutputState> {
    let o = outputs.as_array()?.iter().find(|o| o["name"].as_str() == Some(name))?;
    let m = o.get("current_mode").filter(|m| m.is_object()).unwrap_or(&o["rect"]);
    let n = |k: &str| m[k].as_f64().map(|v| v as u32);
    Some((n("width")?, n("height")?, o["scale"].as_f64().unwrap_or(1.0)))
}

/// The sway command that gives `output` this state.
pub fn output_command(output: &str, st: OutputState) -> String {
    format!("output {output} mode --custom {}x{} scale {}", st.0, st.1, fmt_g(st.2))
}

/// Resizes one tab output on clients' requests (shared by connections).
pub struct Resizer {
    swaysock: String,
    output: String,
    resize: bool,
    scale: Scale,
    /// Highest auto scale so far (sticky).
    auto_floor: f64,
}

impl Resizer {
    fn disp(&self) -> Disp {
        Disp { runtime: String::new(), wayland: String::new(), swaysock: self.swaysock.clone(), bus: String::new() }
    }

    fn current(&self) -> Result<Option<OutputState>> {
        Ok(output_state(&sway::sway_json(&self.disp(), "get_outputs")?, &self.output))
    }

    /// Give the output `want` if it still exists and differs. Never touches
    /// another output, and never sets a position.
    fn set(&self, want: OutputState) -> Result<Option<OutputState>> {
        let Some(cur) = self.current()? else { return Ok(None) };
        if cur != want {
            sway::sway_cmd(&self.disp(), &output_command(&self.output, want))?;
        }
        Ok(Some(want))
    }

    /// A client asked for `width`x`height`.
    pub fn request(&mut self, width: u16, height: u16) {
        if !self.resize {
            return;
        }
        let (w, h, s) = plan((width as u32, height as u32), self.scale, self.auto_floor);
        if self.scale == Scale::Auto {
            self.auto_floor = s;
        }
        match self.set((w, h, s)) {
            Ok(Some(_)) => log(&format!("client asked for {width}x{height}: {} is {w}x{h} scale {}", self.output, fmt_g(s))),
            Ok(None) => log(&format!("client asked for {width}x{height}: {} is gone", self.output)),
            Err(e) => log(&format!("client asked for {width}x{height}: {}", e.msg)),
        }
    }
}

fn log(msg: &str) {
    eprintln!("agent-display vnc-proxy: {msg}");
}

// ------------------------------------------------------------ relay

/// What the two directions of one connection share.
#[derive(Default)]
pub struct Handshake {
    /// The client's RFB minor version and security type (0: not yet).
    pub minor: AtomicU32,
    pub security: AtomicU8,
}

/// The client side of a connection, written by both directions: the
/// server's bytes, and once the desktop size announcement.
pub struct Down<W> {
    pub w: W,
    /// From ServerInit.
    pub size: Option<(u16, u16)>,
    /// The server stream is past its first update (or unknown): nothing may
    /// be put into it any more.
    pub blind: bool,
    pub announced: bool,
}

/// How long the first update request waits for ServerInit (see announce).
const ANNOUNCE_WAIT: Duration = Duration::from_secs(2);
/// Longest server message buffered whole before the first update.
const MAX_PRE_UPDATE_MSG: usize = 16 << 20;

/// Server to client. Until the first FramebufferUpdate every message is
/// written whole with `down` locked, so the client side's announcement
/// (`announce`) always lands between two messages.
pub fn relay_down<W: Write>(from: &mut impl Read, down: &Mutex<Down<W>>, hs: &Handshake) -> std::io::Result<()> {
    let mut parser = ServerParser::default();
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    let lock = || down.lock().map_err(|_| std::io::Error::other("poisoned"));
    loop {
        loop {
            if parser.blind() {
                if !buf.is_empty() {
                    let mut d = lock()?;
                    d.blind = true;
                    d.w.write_all(&buf)?;
                    buf.clear();
                }
                break;
            }
            let (len, size) = match parser.next(&buf, hs.minor.load(Ordering::SeqCst), hs.security.load(Ordering::SeqCst)) {
                DStep::Need => break,
                DStep::Blind => continue,
                DStep::Msg(n) => (n, None),
                DStep::Init { len, width, height } => (len, Some((width, height))),
            };
            let mut d = lock()?;
            if size.is_some() {
                d.size = size;
            }
            d.w.write_all(&buf[..len])?;
            d.w.flush()?;
            buf.drain(..len);
        }
        let n = from.read(&mut chunk)?;
        if n == 0 {
            return Ok(());
        }
        if parser.blind() && buf.is_empty() {
            lock()?.w.write_all(&chunk[..n])?;
        } else {
            buf.extend_from_slice(&chunk[..n]);
        }
    }
}

/// Before the client's first FramebufferUpdateRequest goes to the server
/// (so no update can be under way): if the client takes
/// ExtendedDesktopSize, tell it the desktop's size that way. TigerVNC
/// compares its window with the desktop once, at the end of the first
/// update, and only if the server has said it takes SetDesktopSize, which
/// wayvnc does in its first real update: too late for a viewer whose
/// window was already sized (tiled, maximised) when it connected.
///
/// A client may send the request before the server's ServerInit got
/// through (it can't be answered before): wait up to ANNOUNCE_WAIT for it.
pub fn announce<W: Write>(down: &Mutex<Down<W>>) -> std::io::Result<bool> {
    let deadline = Instant::now() + ANNOUNCE_WAIT;
    let mut d = loop {
        let Ok(d) = down.lock() else { return Ok(false) };
        if d.blind || d.announced {
            return Ok(false);
        }
        if d.size.is_some() {
            break d;
        }
        drop(d);
        if Instant::now() > deadline {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(2));
    };
    let Some((w, h)) = d.size else { return Ok(false) };
    d.announced = true;
    d.w.write_all(&desktop_size_update(w, h))?;
    d.w.flush()?;
    Ok(true)
}

/// What the client-to-server relay reports.
pub trait UpHooks {
    fn version(&mut self, _minor: u32) {}
    fn security(&mut self, _kind: u8) {}
    fn encodings(&mut self, _ext_desktop_size: bool) {}
    /// Before a FramebufferUpdateRequest is forwarded.
    fn update_request(&mut self) -> std::io::Result<()> {
        Ok(())
    }
    /// After a SetDesktopSize was forwarded.
    fn resize(&mut self, _width: u16, _height: u16) {}
}

/// Client to server: forward everything unchanged, reporting to `hooks`
/// (version and security type before they are forwarded, resizes after).
pub fn relay_up(from: &mut impl Read, to: &mut impl Write, hooks: &mut dyn UpHooks) -> std::io::Result<()> {
    let mut parser = ClientParser::default();
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    // Bytes of the current unit still to forward, and its resize request.
    let mut left = 0usize;
    let mut pending: Option<(u16, u16)> = None;
    loop {
        loop {
            if left > 0 {
                let n = left.min(buf.len());
                if n == 0 {
                    break;
                }
                to.write_all(&buf[..n])?;
                buf.drain(..n);
                left -= n;
                if left == 0 {
                    to.flush()?;
                    if let Some((w, h)) = pending.take() {
                        hooks.resize(w, h);
                    }
                }
                continue;
            }
            if parser.opaque() {
                if !buf.is_empty() {
                    to.write_all(&buf)?;
                    buf.clear();
                }
                break;
            }
            let step = parser.next(&buf);
            match step {
                Step::Need => break,
                Step::Opaque => {
                    log("unknown client message: relaying the rest of this connection as is (no resizing)");
                    continue;
                }
                Step::Version { minor } => hooks.version(minor),
                Step::Security { kind } => hooks.security(kind),
                Step::Encodings { ext_desktop_size, .. } => hooks.encodings(ext_desktop_size),
                Step::UpdateRequest => hooks.update_request()?,
                Step::Resize { width, height, .. } => pending = Some((width, height)),
                Step::Forward(_) => {}
            }
            left = step.span();
        }
        let n = from.read(&mut chunk)?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

/// The hooks of one viewer connection.
struct Conn {
    hs: Arc<Handshake>,
    down: Arc<Mutex<Down<UnixStream>>>,
    resizer: Arc<Mutex<Resizer>>,
    /// Announce the desktop size (resizing views only).
    announce: bool,
    ext_desktop_size: bool,
}

impl UpHooks for Conn {
    fn version(&mut self, minor: u32) {
        self.hs.minor.store(minor, Ordering::SeqCst);
    }
    fn security(&mut self, kind: u8) {
        self.hs.security.store(kind, Ordering::SeqCst);
    }
    fn encodings(&mut self, ext: bool) {
        self.ext_desktop_size = ext;
    }
    fn update_request(&mut self) -> std::io::Result<()> {
        if self.announce && self.ext_desktop_size {
            announce(&self.down)?;
        }
        // Only before the first one.
        self.announce = false;
        Ok(())
    }
    fn resize(&mut self, width: u16, height: u16) {
        if let Ok(mut r) = self.resizer.lock() {
            r.request(width, height);
        }
    }
}

/// Relay one viewer connection to wayvnc; resize requests go to `resizer`
/// once forwarded (so wayvnc's "prohibited" answer, which TigerVNC waits
/// for, isn't held up by the mode change).
fn relay(client: UnixStream, upstream: &Path, resizer: Arc<Mutex<Resizer>>) {
    let server = match UnixStream::connect(upstream) {
        Ok(s) => s,
        Err(e) => {
            log(&format!("can't reach wayvnc: {e}"));
            return;
        }
    };
    let (Ok(mut c_read), Ok(mut s_write), Ok(mut s_read), Ok(c_write)) =
        (client.try_clone(), server.try_clone(), server.try_clone(), client.try_clone())
    else {
        return;
    };
    let resize = resizer.lock().map(|r| r.resize).unwrap_or(false);
    let hs = Arc::new(Handshake::default());
    let down = Arc::new(Mutex::new(Down { w: c_write, size: None, blind: false, announced: false }));
    let (hs2, down2) = (hs.clone(), down.clone());
    let down_thread = std::thread::spawn(move || {
        let _ = relay_down(&mut s_read, &down2, &hs2);
        if let Ok(d) = down2.lock() {
            let _ = d.w.shutdown(std::net::Shutdown::Both);
        }
    });
    let mut conn = Conn { hs, down, resizer, announce: resize, ext_desktop_size: false };
    let _ = relay_up(&mut c_read, &mut s_write, &mut conn);
    let _ = s_write.shutdown(std::net::Shutdown::Write);
    let _ = down_thread.join();
    let _ = client.shutdown(std::net::Shutdown::Both);
    let _ = server.shutdown(std::net::Shutdown::Both);
}

// ------------------------------------------------------------ main

#[derive(Debug, Clone, PartialEq)]
pub struct ProxyArgs {
    pub output: String,
    pub listen: PathBuf,
    pub upstream: PathBuf,
    pub resize: bool,
    pub size: Option<(u32, u32)>,
    pub scale: Scale,
    pub wayvnc: Vec<String>,
}

pub fn parse_args(argv: &[String]) -> std::result::Result<ProxyArgs, String> {
    let mut a = ProxyArgs {
        output: String::new(),
        listen: PathBuf::new(),
        upstream: PathBuf::new(),
        resize: false,
        size: None,
        scale: Scale::Auto,
        wayvnc: vec![],
    };
    let mut it = argv.iter();
    while let Some(arg) = it.next() {
        let mut val = || it.next().cloned().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--output" => a.output = val()?,
            "--unix-socket" => a.listen = val()?.into(),
            "--upstream" => a.upstream = val()?.into(),
            "--resize" => a.resize = true,
            "--size" => a.size = Some(parse_size(&val()?)?),
            "--scale" => a.scale = parse_scale(&val()?)?,
            "--" => {
                a.wayvnc = it.cloned().collect();
                break;
            }
            other => return Err(format!("unknown option {other}")),
        }
    }
    if !valid_tab_output(&a.output) || a.output == OUTPUT {
        return Err(format!("--output must be a tab output, not {:?}", a.output));
    }
    if a.listen.as_os_str().is_empty() || a.upstream.as_os_str().is_empty() || a.wayvnc.is_empty() {
        return Err("usage: vnc-proxy --output HEADLESS-N --unix-socket PATH --upstream PATH [--resize] [--size WxH] [--scale S] -- WAYVNC...".into());
    }
    Ok(a)
}

/// TERM/INT/HUP (stop) and CHLD (wayvnc exited: wake at once).
fn signal_set() -> libc::sigset_t {
    // SAFETY: sigset manipulation on a local.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGCHLD] {
            libc::sigaddset(&mut set, s);
        }
        set
    }
}

fn spawn_wayvnc(argv: &[String]) -> std::io::Result<Child> {
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]).stdin(Stdio::null());
    // SAFETY: async-signal-safe calls only, between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            let set = signal_set();
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
            // Dies with this process (even on SIGKILL).
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    cmd.spawn()
}

/// Wait up to `secs` for a blocked signal; true if it was TERM/INT/HUP
/// (CHLD only wakes the caller, which checks on wayvnc).
fn wait_signal(secs: f64) -> bool {
    let set = signal_set();
    let ts = libc::timespec { tv_sec: secs as libc::time_t, tv_nsec: ((secs.fract()) * 1e9) as libc::c_long };
    // SAFETY: sigtimedwait on a local set, no siginfo wanted.
    let sig = unsafe { libc::sigtimedwait(&set, std::ptr::null_mut(), &ts) };
    sig > 0 && sig != libc::SIGCHLD
}

fn stop_child(child: &mut Child) -> i32 {
    // SAFETY: plain kill on our own child's pid.
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(Some(st)) = child.try_wait() {
            return crate::util::exit_code(st);
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            return child.wait().map(crate::util::exit_code).unwrap_or(1);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub fn cmd_vnc_proxy(ctx: &Ctx, argv: &[String]) -> Result<i32> {
    let a = parse_args(argv).map_err(|e| Error::new(e).with_code(exit::USAGE))?;
    // Only inside a viewer unit of the agent display.
    let rt = PathBuf::from(ctx.env.get("XDG_RUNTIME_DIR").unwrap_or(""));
    let sock = ctx.env.get("SWAYSOCK").unwrap_or("");
    if rt.file_name().is_none_or(|n| n != "agent-display") || Path::new(sock).parent() != Some(rt.as_path()) {
        return Err(Error::new("vnc-proxy only runs inside the agent display (a `tab show` viewer unit)"));
    }
    let mut resizer = Resizer { swaysock: sock.to_string(), output: a.output.clone(), resize: a.resize, scale: a.scale, auto_floor: 1.0 };
    let Some(original) = resizer.current()? else {
        return Err(Error::new(format!("{} is not an output of the agent display", a.output)));
    };
    // TERM/INT/HUP are taken with sigtimedwait (blocked here, so in every
    // thread spawned later; unblocked again in wayvnc).
    let set = signal_set();
    // SAFETY: blocking signals in this thread.
    unsafe {
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
    }
    // A fixed size (and its scale) for the whole view.
    let initial = match (a.size, a.scale) {
        (Some(size), scale) => Some(plan(size, scale, 1.0)),
        (None, Scale::Fixed(s)) => Some((original.0, original.1, s)),
        (None, Scale::Auto) => None,
    };
    if let Some(st) = initial {
        if let Scale::Auto = a.scale {
            resizer.auto_floor = st.2;
        }
        resizer.set(st)?;
        log(&format!("{} is {}x{} scale {} for this view", a.output, st.0, st.1, fmt_g(st.2)));
    }
    let restore = |r: &Resizer| match r.set(original) {
        Ok(Some(_)) => {}
        Ok(None) => log(&format!("{} is gone; nothing to restore", r.output)),
        Err(e) => log(&format!("could not restore {}: {}", r.output, e.msg)),
    };
    for p in [&a.listen, &a.upstream] {
        unlink_missing_ok(p);
    }
    let mut child = match spawn_wayvnc(&a.wayvnc) {
        Ok(c) => c,
        Err(e) => {
            restore(&resizer);
            return Err(Error::new(format!("can't start {}: {e}", a.wayvnc[0])));
        }
    };
    let deadline = Instant::now() + Duration::from_secs_f64(START_TIMEOUT);
    while !is_socket(&a.upstream) {
        if let Ok(Some(st)) = child.try_wait() {
            restore(&resizer);
            return Ok(crate::util::exit_code(st));
        }
        if Instant::now() > deadline || wait_signal(0.02) {
            let code = stop_child(&mut child);
            restore(&resizer);
            return Ok(if Instant::now() > deadline { 1 } else { code });
        }
    }
    let listener = {
        let _mask = crate::util::Umask::set(0o077);
        UnixListener::bind(&a.listen)
    };
    let listener = match listener {
        Ok(l) => l,
        Err(e) => {
            stop_child(&mut child);
            restore(&resizer);
            return Err(Error::new(format!("can't listen on {}: {e}", a.listen.display())));
        }
    };
    let resizer = Arc::new(Mutex::new(resizer));
    let (r2, upstream, public) = (resizer.clone(), a.upstream.clone(), a.listen.clone());
    // Connections open. When the last one closes, wayvnc exits
    // (--exit-on-disconnect): the socket goes at once, so no `show` hands
    // out a viewer that is ending (it waits for the unit to stop instead).
    let open = Arc::new(Mutex::new(0usize));
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let (r, up, open, public) = (r2.clone(), upstream.clone(), open.clone(), public.clone());
            if let Ok(mut n) = open.lock() {
                *n += 1;
            }
            std::thread::spawn(move || {
                relay(conn, &up, r);
                if let Ok(mut n) = open.lock() {
                    *n -= 1;
                    if *n == 0 {
                        unlink_missing_ok(&public);
                    }
                }
            });
        }
    });
    // Until wayvnc exits (its last client left, --exit-on-disconnect) or
    // we are told to stop (timeout, systemctl stop).
    let code = loop {
        if let Ok(Some(st)) = child.try_wait() {
            break crate::util::exit_code(st);
        }
        if wait_signal(0.2) {
            break stop_child(&mut child);
        }
    };
    // The view is over: no new viewer may connect, then the output's size.
    unlink_missing_ok(&a.listen);
    if let Ok(r) = resizer.lock() {
        restore(&r);
    }
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn handshake(minor: u8) -> Vec<u8> {
        let mut v = format!("RFB 003.00{minor}\n").into_bytes();
        if minor >= 7 {
            v.push(1); // security None
        }
        v.push(1); // ClientInit: shared
        v
    }

    fn set_desktop_size(w: u16, h: u16, screens: u8) -> Vec<u8> {
        let mut m = vec![251, 0];
        m.extend_from_slice(&w.to_be_bytes());
        m.extend_from_slice(&h.to_be_bytes());
        m.extend_from_slice(&[screens, 0]);
        for i in 0..screens {
            m.extend_from_slice(&(i as u32).to_be_bytes());
            m.extend_from_slice(&[0, 0, 0, 0]);
            m.extend_from_slice(&w.to_be_bytes());
            m.extend_from_slice(&h.to_be_bytes());
            m.extend_from_slice(&[0, 0, 0, 0]);
        }
        m
    }

    /// A TigerVNC-like session: every message type it sends. Also returns
    /// where each SetDesktopSize ends.
    fn session() -> (Vec<u8>, Vec<usize>) {
        let mut s = handshake(8);
        let mut ends = vec![];
        s.extend_from_slice(&[0; 20]); // SetPixelFormat
        s.extend_from_slice(&[2, 0, 0, 3]);
        for e in [7i32, -308, -223] {
            s.extend_from_slice(&e.to_be_bytes());
        }
        s.extend_from_slice(&[3, 0, 0, 0, 0, 0, 7, 128, 4, 56]); // FBUpdateRequest
        s.extend_from_slice(&[150, 1, 0, 0, 0, 0, 7, 128, 4, 56]); // EnableContinuousUpdates
        s.extend_from_slice(&[248, 0, 0, 0, 0, 0, 0, 3, 2, 0xaa, 0xbb]); // Fence + 2 bytes
        s.extend_from_slice(&[4, 1, 0, 0, 0, 0, 0, 0x61]); // KeyEvent
        s.extend_from_slice(&[5, 1, 0, 10, 0, 20]); // PointerEvent
        s.extend_from_slice(&[255, 0, 0, 1, 0, 0, 0, 0x61, 0, 0, 0, 30]); // QEMU ext key
        s.extend_from_slice(&[6, 0, 0, 0, 0xff, 0xff, 0xff, 0xfc, 1, 2, 3, 4]); // ext clipboard, 4 bytes
        s.extend_from_slice(&set_desktop_size(5120, 2800, 1));
        ends.push(s.len());
        s.extend_from_slice(&[6, 0, 0, 0, 0, 0, 0, 2, b'h', b'i']); // cut text "hi"
        s.extend_from_slice(&[252, 0x80, 0, 3, 9, 9, 9]); // gii, big endian, 3 bytes
        s.extend_from_slice(&set_desktop_size(2400, 1300, 2));
        ends.push(s.len());
        s.extend_from_slice(&[5, 0, 0, 1, 0, 2]);
        (s, ends)
    }

    struct Chunked {
        data: Vec<u8>,
        pos: usize,
        step: usize,
    }
    impl Read for Chunked {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            let n = self.step.min(out.len()).min(self.data.len() - self.pos);
            out[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    /// Records what the relay reports, and the sink's length at a resize.
    struct Rec {
        sink: Sink,
        events: Vec<String>,
    }
    impl UpHooks for Rec {
        fn version(&mut self, minor: u32) {
            self.events.push(format!("version 3.{minor}"));
        }
        fn security(&mut self, kind: u8) {
            self.events.push(format!("security {kind}"));
        }
        fn encodings(&mut self, ext: bool) {
            self.events.push(format!("encodings ext={ext}"));
        }
        fn update_request(&mut self) -> std::io::Result<()> {
            self.events.push(format!("update request at {}", self.sink.0.borrow().len()));
            Ok(())
        }
        fn resize(&mut self, w: u16, h: u16) {
            self.events.push(format!("resize {w}x{h} at {}", self.sink.0.borrow().len()));
        }
    }

    fn run_up(data: &[u8], step: usize) -> (Vec<u8>, Vec<String>) {
        let sink = Sink::default();
        let mut rec = Rec { sink: sink.clone(), events: vec![] };
        relay_up(&mut Chunked { data: data.to_vec(), pos: 0, step }, &mut sink.clone(), &mut rec).unwrap();
        let out = sink.0.borrow().clone();
        (out, rec.events)
    }

    /// A sink whose length the resize callback can read.
    #[derive(Clone, Default)]
    struct Sink(std::rc::Rc<std::cell::RefCell<Vec<u8>>>);
    impl Write for Sink {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn relays_every_byte_and_sees_each_resize_once_forwarded() {
        let (data, ends) = session();
        // The update request: 14 + 20 + 16 bytes in, before it is forwarded.
        for step in [1, 3, 7, 64 * 1024] {
            let (out, events) = run_up(&data, step);
            assert_eq!(out, data, "step {step}: relayed unchanged");
            assert_eq!(
                events,
                vec![
                    "version 3.8".to_string(),
                    "security 1".into(),
                    "encodings ext=true".into(),
                    "update request at 50".into(),
                    format!("resize 5120x2800 at {}", ends[0]),
                    format!("resize 2400x1300 at {}", ends[1]),
                ],
                "step {step}"
            );
        }
    }

    #[test]
    fn rfb_33_and_37_handshakes() {
        for minor in [3, 7] {
            let mut data = handshake(minor);
            data.extend_from_slice(&set_desktop_size(800, 600, 1));
            let (out, events) = run_up(&data, 5);
            assert_eq!(out, data);
            assert!(events.contains(&format!("version 3.{minor}")), "{events:?}");
            assert!(events.last().unwrap().starts_with("resize 800x600"), "{events:?}");
        }
    }

    #[test]
    fn unknown_messages_and_security_types_relay_the_rest_blindly() {
        // An unknown message type: the resize after it is not acted on.
        let mut data = handshake(8);
        data.extend_from_slice(&[77, 1, 2, 3]);
        data.extend_from_slice(&set_desktop_size(800, 600, 1));
        // VNC auth (2) instead of None: can't follow.
        let mut auth = b"RFB 003.008\n".to_vec();
        auth.push(2);
        auth.extend_from_slice(&[0; 16]);
        auth.extend_from_slice(&set_desktop_size(800, 600, 1));
        // Not RFB at all.
        let junk = b"GET / HTTP/1.1\r\n\r\n".to_vec();
        for d in [data, auth, junk] {
            let (out, events) = run_up(&d, 4);
            assert_eq!(out, d);
            assert!(!events.iter().any(|e| e.starts_with("resize")), "{events:?}");
        }
    }

    /// What wayvnc/neatvnc sends up to its first update: version, security
    /// types, result, ServerInit, the extended clipboard caps (a negative
    /// ServerCutText) and a fence.
    fn server_hello(w: u16, h: u16) -> Vec<u8> {
        let mut s = b"RFB 003.008\n".to_vec();
        s.extend_from_slice(&[1, 1]); // one type: None
        s.extend_from_slice(&[0, 0, 0, 0]); // SecurityResult ok
        s.extend_from_slice(&w.to_be_bytes());
        s.extend_from_slice(&h.to_be_bytes());
        s.extend_from_slice(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0]);
        let name = b"agent-display HEADLESS-2";
        s.extend_from_slice(&(name.len() as u32).to_be_bytes());
        s.extend_from_slice(name);
        s
    }

    fn server_pre_update() -> Vec<u8> {
        let mut s = vec![3, 0, 0, 0, 0xff, 0xff, 0xff, 0xf0]; // ServerCutText, -16
        s.extend_from_slice(&[7; 16]);
        s.extend_from_slice(&[248, 0, 0, 0, 0, 0, 0, 1, 1, 9]); // Fence, 1 byte
        s
    }

    /// A first update: one Raw 1x1 rect.
    fn first_update() -> Vec<u8> {
        let mut s = vec![0, 0, 0, 1, 0, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0, 0];
        s.extend_from_slice(&[1, 2, 3, 4]);
        s
    }

    #[test]
    fn server_parser_follows_the_handshake_to_the_first_update() {
        let mut data = server_hello(1920, 1080);
        let init_at = data.len() - 24 - 24;
        data.extend_from_slice(&server_pre_update());
        data.extend_from_slice(&first_update());
        let mut p = ServerParser::default();
        let (mut pos, mut steps) = (0, vec![]);
        // Byte by byte: nothing is returned before it is complete.
        let mut have = 0;
        while !p.blind() && have <= data.len() {
            match p.next(&data[pos..have], 8, 1) {
                DStep::Need => have += 1,
                DStep::Blind => {}
                s @ (DStep::Msg(n) | DStep::Init { len: n, .. }) => {
                    steps.push((pos, s));
                    pos += n;
                }
            }
        }
        assert_eq!(
            steps,
            vec![
                (0, DStep::Msg(12)),
                (12, DStep::Msg(2)),
                (14, DStep::Msg(4)),
                (init_at, DStep::Init { len: 48, width: 1920, height: 1080 }),
                (66, DStep::Msg(24)),
                (90, DStep::Msg(10)),
            ]
        );
        assert_eq!(pos, data.len() - first_update().len(), "blind at the first update");
        // Other security types, or a 3.3 server choosing VNC auth: blind.
        let mut p = ServerParser::default();
        assert_eq!(p.next(b"RFB 003.008\n", 8, 0), DStep::Msg(12));
        assert_eq!(p.next(&[2, 1, 2], 8, 0), DStep::Msg(3));
        assert_eq!(p.next(&[0, 0, 0, 0], 8, 2), DStep::Blind);
        let mut p = ServerParser::default();
        p.next(b"RFB 003.003\n", 3, 0);
        assert_eq!(p.next(&[0, 0, 0, 2], 3, 0), DStep::Blind);
        let mut p = ServerParser::default();
        p.next(b"RFB 003.003\n", 3, 0);
        assert_eq!(p.next(&[0, 0, 0, 1], 3, 0), DStep::Msg(4));
        assert!(matches!(p.next(&server_hello(800, 600)[18..], 3, 0), DStep::Init { width: 800, height: 600, .. }));
    }

    /// The whole relay over socketpairs: a fake wayvnc sends its clipboard
    /// caps right after SetEncodings (racing the announcement) and its
    /// first update after the request. The client must get every server
    /// byte in order, plus the announcement once, between two messages and
    /// before the first update.
    #[test]
    fn announces_the_desktop_size_before_the_first_update_only_if_asked() {
        for (ext, resize) in [(true, true), (false, true), (true, false)] {
            let (client, proxy_side) = UnixStream::pair().unwrap();
            let (server, proxy_up) = UnixStream::pair().unwrap();
            let hs = Arc::new(Handshake::default());
            let down = Arc::new(Mutex::new(Down { w: proxy_side.try_clone().unwrap(), size: None, blind: false, announced: false }));
            let (hs2, down2) = (hs.clone(), down.clone());
            let mut up_read = proxy_side.try_clone().unwrap();
            let mut s_read = proxy_up.try_clone().unwrap();
            let t_down = std::thread::spawn(move || relay_down(&mut s_read, &down2, &hs2));
            let resizer = Arc::new(Mutex::new(Resizer {
                swaysock: String::new(),
                output: "HEADLESS-2".into(),
                resize,
                scale: Scale::Auto,
                auto_floor: 1.0,
            }));
            let mut conn = Conn { hs, down, resizer, announce: resize, ext_desktop_size: false };
            let mut up_write = proxy_up.try_clone().unwrap();
            let t_up = std::thread::spawn(move || relay_up(&mut up_read, &mut up_write, &mut conn));
            // Fake wayvnc.
            let mut srv = server.try_clone().unwrap();
            let t_srv = std::thread::spawn(move || {
                let hello = server_hello(1920, 1080);
                srv.write_all(&hello[..12]).unwrap();
                let mut b = [0u8; 12];
                srv.read_exact(&mut b).unwrap(); // version
                srv.write_all(&hello[12..14]).unwrap();
                srv.read_exact(&mut b[..1]).unwrap(); // security
                srv.write_all(&hello[14..18]).unwrap();
                srv.read_exact(&mut b[..1]).unwrap(); // ClientInit
                srv.write_all(&hello[18..]).unwrap();
                let mut enc = [0u8; 4 + 8];
                srv.read_exact(&mut enc).unwrap(); // SetEncodings, 2
                srv.write_all(&server_pre_update()).unwrap();
                let mut req = [0u8; 10];
                srv.read_exact(&mut req).unwrap();
                assert_eq!(req[0], 3);
                srv.write_all(&first_update()).unwrap();
            });
            let mut c = client.try_clone().unwrap();
            c.write_all(b"RFB 003.008\n").unwrap();
            c.write_all(&[1, 1]).unwrap();
            let mut encs = vec![2, 0, 0, 2, 0, 0, 0, 0];
            encs.extend_from_slice(&(if ext { EXT_DESKTOP_SIZE } else { -223 }).to_be_bytes());
            c.write_all(&encs).unwrap();
            c.write_all(&[3, 0, 0, 0, 0, 0, 7, 128, 4, 56]).unwrap();
            let mut want = server_hello(1920, 1080);
            want.extend_from_slice(&server_pre_update());
            let ann = desktop_size_update(1920, 1080);
            let total = want.len() + first_update().len() + if ext && resize { ann.len() } else { 0 };
            let mut got = vec![0u8; total];
            c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut n = 0;
            while n < total {
                match c.read(&mut got[n..]) {
                    Ok(0) | Err(_) => panic!("ext={ext} resize={resize}: got {n} of {total} bytes: {:?}", &got[..n]),
                    Ok(k) => n += k,
                }
            }
            t_srv.join().unwrap();
            drop(server);
            let _ = c.shutdown(std::net::Shutdown::Both);
            let _ = proxy_side.shutdown(std::net::Shutdown::Both);
            let _ = t_down.join();
            let _ = t_up.join();
            // Take the announcement out where it is (at a message boundary).
            let hello_len = server_hello(1920, 1080).len();
            let mut rest = got.clone();
            if ext && resize {
                let at = rest.windows(ann.len()).position(|w| w == ann.as_slice()).expect("announced");
                assert!([hello_len, hello_len + 24, hello_len + 34].contains(&at), "at {at}");
                rest.drain(at..at + ann.len());
            }
            want.extend_from_slice(&first_update());
            assert_eq!(rest, want, "ext={ext} resize={resize}: server bytes unchanged and in order");
        }
    }

    #[test]
    fn announcement_is_an_ext_desktop_size_update() {
        let m = desktop_size_update(1920, 1080);
        assert_eq!(m.len(), 4 + 12 + 4 + 16);
        assert_eq!(&m[..4], &[0, 0, 0, 1]);
        assert_eq!(&m[8..12], &[7, 128, 4, 56]);
        assert_eq!(i32::from_be_bytes(m[12..16].try_into().unwrap()), -308);
        assert_eq!(m[16], 1);
    }

    #[test]
    fn plan_clamps_aligns_and_keeps_auto_hidpi() {
        // 5K viewer maximised under Hyprland: HiDPI, logical 2560x1400.
        assert_eq!(plan((5120, 2800), Scale::Auto, 1.0), (5120, 2800, 2.0));
        // Odd sizes are rounded down to whole logical pixels at scale 2.
        assert_eq!(plan((5119, 2801), Scale::Auto, 1.0), (5118, 2800, 2.0));
        // A smaller window afterwards keeps scale 2 (sticky)...
        assert_eq!(plan((1600, 1000), Scale::Auto, 2.0), (1600, 1000, 2.0));
        // ...but on its own is scale 1, as are ultrawide 1440p and 1440p.
        assert_eq!(plan((1600, 1000), Scale::Auto, 1.0), (1600, 1000, 1.0));
        assert_eq!(plan((5120, 1440), Scale::Auto, 1.0), (5120, 1440, 1.0));
        assert_eq!(plan((2560, 1440), Scale::Auto, 1.0), (2560, 1440, 1.0));
        // 4K maximised: 2.
        assert_eq!(plan((3840, 2100), Scale::Auto, 1.0), (3840, 2100, 2.0));
        // Bounds.
        assert_eq!(plan((100, 50), Scale::Auto, 1.0), (640, 480, 1.0));
        assert_eq!(plan((16000, 9000), Scale::Fixed(1.0), 1.0), (7680, 4320, 1.0));
        // Fixed scales win; fractional ones don't align.
        assert_eq!(plan((5120, 2800), Scale::Fixed(1.0), 2.0), (5120, 2800, 1.0));
        assert_eq!(plan((2561, 1441), Scale::Fixed(1.5), 1.0), (2561, 1441, 1.5));
        assert_eq!(plan((2561, 1441), Scale::Fixed(3.0), 1.0), (2559, 1440, 3.0));
    }

    #[test]
    fn size_and_scale_arguments() {
        assert_eq!(parse_size("2560x1440"), Ok((2560, 1440)));
        assert_eq!(parse_size("5120X2880"), Ok((5120, 2880)));
        for bad in ["", "2560", "2560x", "x1440", "-1x5", "2560x1440x2", "+2560x1440", "2560 x1440"] {
            assert!(parse_size(bad).unwrap_err().contains("WIDTHxHEIGHT"), "{bad}");
        }
        assert!(parse_size("320x200").unwrap_err().contains("outside 640x480 .. 7680x4320"));
        assert!(parse_size("8000x4000").is_err());
        assert_eq!(parse_scale("auto"), Ok(Scale::Auto));
        assert_eq!(parse_scale("2"), Ok(Scale::Fixed(2.0)));
        assert_eq!(parse_scale("1.25"), Ok(Scale::Fixed(1.25)));
        for bad in ["0.5", "0", "1.1", "5", "nan", "inf", "two", ""] {
            assert!(parse_scale(bad).is_err(), "{bad}");
        }
        assert_eq!(Scale::Fixed(1.5).arg(), "1.5");
        assert_eq!(Scale::Fixed(2.0).arg(), "2");
    }

    #[test]
    fn proxy_args_refuse_the_shared_output() {
        let base = |o: &str| -> Vec<String> {
            ["--output", o, "--unix-socket", "/r/vnc/H.sock", "--upstream", "/r/vnc/H.inner", "--resize", "--", "/usr/bin/wayvnc"]
                .iter()
                .map(|s| s.to_string())
                .collect()
        };
        let a = parse_args(&base("HEADLESS-7")).unwrap();
        assert!(a.resize && a.scale == Scale::Auto && a.size.is_none());
        assert_eq!(a.wayvnc, vec!["/usr/bin/wayvnc".to_string()]);
        assert!(parse_args(&base("HEADLESS-1")).is_err());
        assert!(parse_args(&base("HDMI-A-1")).is_err());
        assert!(parse_args(&base("HEADLESS-7")[..6]).is_err());
    }

    #[test]
    fn output_state_reads_mode_and_scale() {
        let outs = serde_json::json!([
            {"name": "HEADLESS-1", "rect": {"width": 1920, "height": 1080}, "current_mode": {"width": 1920, "height": 1080}, "scale": 1.0},
            {"name": "HEADLESS-4", "rect": {"width": 2560, "height": 1400}, "current_mode": {"width": 5120, "height": 2800}, "scale": 2.0}
        ]);
        assert_eq!(output_state(&outs, "HEADLESS-4"), Some((5120, 2800, 2.0)));
        assert_eq!(output_state(&outs, "HEADLESS-9"), None);
        assert_eq!(output_command("HEADLESS-4", (5120, 2800, 2.0)), "output HEADLESS-4 mode --custom 5120x2800 scale 2");
    }
}
