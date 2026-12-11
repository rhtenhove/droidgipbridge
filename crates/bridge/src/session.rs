//! One controller session: switch the pad on, read its reports, acknowledge
//! what it asks us to, and forward input to the helper as virtual-pad reports.
//!
//! It also drives the headset jack. The pad reports whether headphones are
//! plugged in; while they are (and the helper is connected), the helper
//! captures the device's sound, which silences the device's own output, and
//! the session streams it to the jack. Unplugging stops the capture, and the
//! device plays its own sound again. A test tone can be played on request.
//!
//! Rumble requests from the system arrive from the helper and go straight to
//! the pad from the link's reader thread, so they don't wait for a USB read.

use std::io;
use std::net::{Ipv4Addr, Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use droidgipbridge_protocol::gip::{self, Sequence};
use droidgipbridge_protocol::{vpad, wire};
use log::{debug, info, warn};

use crate::audio::{self, Jitter};
use crate::usb::{find_iso_interface, Device, IsoInterface, Read, Usb};

/// Requests from the app, handled between USB reads.
pub enum Command {
    /// Play a sine tone into the headset jack.
    Tone { freq: f32, ms: u32 },
    /// Set the pad's GIP power mode (to switch it off when the device sleeps).
    Power(u8),
}

/// Sends rumble to the pad from outside the session loop.
struct Rumbler {
    usb: Usb,
    seq: Arc<Sequence>,
    client: Arc<AtomicU8>,
    on: bool,
}

impl Rumbler {
    /// Set both motors from system magnitudes (0-65535, scaled as xpad does).
    fn set(&mut self, strong: u16, weak: u16) {
        let on = strong != 0 || weak != 0;
        if !on && !self.on {
            return;
        }
        let pkt = gip::rumble(
            self.client.load(Ordering::Relaxed),
            self.seq.advance(),
            (strong / 512) as u8,
            (weak / 512) as u8,
        );
        match self.usb.write(&pkt) {
            Ok(()) => self.on = on,
            Err(e) => warn!("rumble failed: {e}"),
        }
    }
}

pub struct Config {
    pub port: u16,
    pub token: String,
}

/// What the jack is (being set up to) play.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    /// Power the audio path on only to learn the headset state.
    Probe,
    Tone {
        freq: f32,
        ms: u32,
    },
    /// The device's sound, captured by the helper.
    Live,
}

/// Headset audio: the GIP bring-up steps, then a running stream.
enum Audio {
    Idle,
    /// AUDIO_CONTROL format sent; next: power on.
    FormatSent(Instant, Kind),
    /// Power on sent; next: start streaming.
    PowerSent(Instant, Kind),
    Playing(audio::Stream, Kind),
}

impl Audio {
    fn kind(&self) -> Option<Kind> {
        match self {
            Audio::Idle => None,
            Audio::FormatSent(_, k) | Audio::PowerSent(_, k) | Audio::Playing(_, k) => Some(*k),
        }
    }
}

/// How long a bring-up step waits for the pad's AUDIO_CONTROL answer before
/// going on anyway. The format is echoed within milliseconds; the power-on
/// gets no answer while the audio path is already on.
const AUDIO_STEP: Duration = Duration::from_millis(250);
/// Headset levels the session sets when headphones are plugged in: full
/// output, as the jack has no volume control of its own (the device's volume
/// still applies to what is captured); chat and microphone as xone sets them.
const HEADSET_OUT: u8 = 100;
const HEADSET_CHAT: u8 = 50;
const HEADSET_IN: u8 = 100;

/// Pause before trying live audio again after it failed.
const LIVE_RETRY: Duration = Duration::from_secs(10);

/// Connection to the helper, with its virtual pad created. A reader thread
/// takes the captured PCM the helper sends while audio is on.
struct Link {
    stream: TcpStream,
    alive: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
    capturing: bool,
}

impl Link {
    fn open(cfg: &Config, jitter: Arc<Jitter>, mut rumble: Rumbler) -> io::Result<Link> {
        let mut stream = TcpStream::connect_timeout(
            &(Ipv4Addr::LOCALHOST, cfg.port).into(),
            Duration::from_secs(1),
        )?;
        stream.set_nodelay(true)?;
        wire::write_frame(&mut stream, wire::HELLO, cfg.token.as_bytes())?;
        wire::write_frame(&mut stream, wire::PAD_CREATE, &[])?;
        let alive = Arc::new(AtomicBool::new(true));
        let (mut rx, alive2) = (stream.try_clone()?, alive.clone());
        let reader = std::thread::Builder::new()
            .name("droidgipbridge-link".into())
            .spawn(move || {
                while let Ok((kind, payload)) = wire::read_frame(&mut rx) {
                    match (kind, payload.as_slice()) {
                        (wire::AUDIO_PCM, pcm) => jitter.push(pcm),
                        (wire::RUMBLE, &[s0, s1, w0, w1]) => {
                            rumble.set(u16::from_le_bytes([s0, s1]), u16::from_le_bytes([w0, w1]))
                        }
                        _ => {}
                    }
                }
                // Without the helper nobody will stop it.
                rumble.set(0, 0);
                alive2.store(false, Ordering::Relaxed);
            })?;
        Ok(Link {
            stream,
            alive,
            reader: Some(reader),
            capturing: false,
        })
    }

    fn alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    fn report(&mut self, r: &[u8]) -> io::Result<()> {
        wire::write_frame(&mut self.stream, wire::PAD_REPORT, r)
    }

    /// Ask the helper to start or stop capturing the device's sound.
    fn capture(&mut self, on: bool) -> io::Result<()> {
        if on != self.capturing {
            let kind = if on {
                wire::AUDIO_START
            } else {
                wire::AUDIO_STOP
            };
            wire::write_frame(&mut self.stream, kind, &[])?;
            self.capturing = on;
            info!(
                "audio: capture {}",
                if on { "requested" } else { "stopped" }
            );
        }
        Ok(())
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        let _ = self.capture(false);
        let _ = wire::write_frame(&mut self.stream, wire::PAD_DESTROY, &[]);
        let _ = self.stream.shutdown(Shutdown::Both);
        if let Some(t) = self.reader.take() {
            let _ = t.join();
        }
    }
}

struct Session {
    usb: Usb,
    seq: Arc<Sequence>,
    /// The pad's own GIP client id (its headset speaks as another one).
    client: Arc<AtomicU8>,
    iso: Option<IsoInterface>,
    audio: Audio,
    jitter: Arc<Jitter>,
    headset: Option<bool>,
    live_failed: Option<Instant>,
}

impl Session {
    fn send(&mut self, what: &str, msg: impl FnOnce(u8, u8) -> Vec<u8>) -> bool {
        let pkt = msg(self.client.load(Ordering::Relaxed), self.seq.advance());
        match self.usb.write(&pkt) {
            Ok(()) => true,
            Err(e) => {
                warn!("{what} failed: {e}");
                false
            }
        }
    }

    /// Start the bring-up for `kind`: audio format first.
    fn begin(&mut self, kind: Kind) {
        if self.send("audio format", gip::audio_format) {
            self.audio = Audio::FormatSent(Instant::now(), kind);
        }
    }

    /// Advance the bring-up: each step goes on when the pad answers with
    /// AUDIO_CONTROL, or after [`AUDIO_STEP`].
    fn step(&mut self, reply: bool, link: &mut Option<Link>) {
        let audio = std::mem::replace(&mut self.audio, Audio::Idle);
        self.audio = match audio {
            Audio::FormatSent(at, kind) if reply || at.elapsed() >= AUDIO_STEP => {
                if self.send("audio power-on", gip::power_on) {
                    Audio::PowerSent(Instant::now(), kind)
                } else {
                    Audio::Idle
                }
            }
            Audio::PowerSent(at, kind) if reply || at.elapsed() >= AUDIO_STEP => {
                let source = match kind {
                    Kind::Probe => return,
                    Kind::Tone { freq, ms } => audio::tone(freq, ms),
                    Kind::Live => audio::from_jitter(self.jitter.clone()),
                };
                let Some(iso) = self.iso else {
                    return;
                };
                match audio::Stream::start(
                    self.usb.fd,
                    self.client.load(Ordering::Relaxed),
                    iso,
                    source,
                ) {
                    Ok(s) => Audio::Playing(s, kind),
                    Err(e) => {
                        warn!("starting the audio stream failed: {e}");
                        self.live_stopped(kind, link, true);
                        Audio::Idle
                    }
                }
            }
            Audio::Playing(s, kind) if s.finished() => {
                // A tone ends by itself; live audio only ends on failure.
                self.live_stopped(kind, link, true);
                Audio::Idle
            }
            other => other,
        };
    }

    /// Bookkeeping when audio of `kind` stops: live audio stops the capture.
    fn live_stopped(&mut self, kind: Kind, link: &mut Option<Link>, failed: bool) {
        if kind != Kind::Live {
            return;
        }
        if let Some(l) = link.as_mut() {
            let _ = l.capture(false);
        }
        if failed {
            warn!("audio: live audio stopped unexpectedly; retrying in {LIVE_RETRY:?}");
            self.live_failed = Some(Instant::now());
        }
    }

    /// Start or stop live audio to match the headset and the helper link.
    fn follow_headset(&mut self, link: &mut Option<Link>) {
        let want = self.iso.is_some()
            && self.headset == Some(true)
            && link.is_some()
            && self.live_failed.is_none_or(|t| t.elapsed() >= LIVE_RETRY);
        match (self.audio.kind(), want) {
            (None, true) => {
                let Some(l) = link.as_mut() else { return };
                if let Err(e) = l.capture(true) {
                    warn!("audio: asking the helper to capture failed: {e}");
                    return;
                }
                self.jitter.clear();
                info!("audio: headphones in; sending the device's sound to the jack");
                self.live_failed = None;
                self.begin(Kind::Live);
            }
            (Some(Kind::Live), false) => {
                info!("audio: stopping live audio");
                self.audio = Audio::Idle; // drops the stream
                self.live_stopped(Kind::Live, link, false);
            }
            _ => {}
        }
    }
}

pub fn run(usb: Usb, cfg: Config, stop: Arc<AtomicBool>, commands: Receiver<Command>) {
    info!(
        "session start: fd {} ep in {:#04x} out {:#04x}",
        usb.fd, usb.ep_in, usb.ep_out
    );
    let iso: Option<IsoInterface> = match (Device { fd: usb.fd }).descriptors() {
        Ok(d) => find_iso_interface(&d),
        Err(e) => {
            warn!("reading descriptors failed: {e}");
            None
        }
    };
    match iso {
        Some(i) => info!("headset audio: {i:?}"),
        None => info!("no isochronous audio interface"),
    }
    let mut s = Session {
        usb,
        seq: Arc::default(),
        client: Arc::default(),
        iso,
        audio: Audio::Idle,
        jitter: Arc::new(Jitter::default()),
        headset: None,
        live_failed: None,
    };
    s.send("power-on", gip::power_on);
    if s.iso.is_some() {
        // Powering the audio path makes the pad report its headset state.
        s.begin(Kind::Probe);
    }

    let mut link: Option<Link> = None;
    let mut last_attempt: Option<Instant> = None;
    let mut input = gip::Input::default();
    let mut guide = false;
    let mut sent: Option<[u8; vpad::REPORT_SIZE]> = None;
    let mut buf = [0u8; 64];

    while !stop.load(Ordering::Relaxed) {
        if link.as_ref().is_some_and(|l| !l.alive()) {
            warn!("lost the helper");
            link = None;
        }
        if link.is_none() && last_attempt.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
            last_attempt = Some(Instant::now());
            let rumble = Rumbler {
                usb: s.usb,
                seq: s.seq.clone(),
                client: s.client.clone(),
                on: false,
            };
            match Link::open(&cfg, s.jitter.clone(), rumble) {
                Ok(l) => {
                    info!("connected to helper on port {}", cfg.port);
                    link = Some(l);
                    sent = None;
                }
                Err(e) => warn!("helper not reachable on 127.0.0.1:{}: {e}", cfg.port),
            }
        }

        while let Ok(cmd) = commands.try_recv() {
            match cmd {
                Command::Tone { freq, ms } => {
                    if s.iso.is_none() {
                        warn!("tone requested, but this device has no audio interface");
                    } else if s.audio.kind().is_some() {
                        warn!("tone requested while audio is busy");
                    } else {
                        info!("audio: {freq} Hz tone for {ms} ms");
                        s.begin(Kind::Tone { freq, ms });
                    }
                }
                Command::Power(mode) => {
                    info!("setting the pad's power mode to {mode:#04x}");
                    if s.audio.kind() == Some(Kind::Live) {
                        s.audio = Audio::Idle;
                        s.live_stopped(Kind::Live, &mut link, false);
                    }
                    s.send("power mode", |c, q| gip::power(c, q, mode));
                }
            }
        }

        let mut audio_reply = false;
        match s.usb.read(&mut buf, 100) {
            Ok(Read::Timeout) => {}
            Ok(Read::Data(n)) => {
                let Some(msg) = gip::parse(&buf[..n]) else {
                    continue;
                };
                if msg.command != gip::CMD_INPUT {
                    debug!(
                        "pad message {:#04x} opts {:#04x} seq {}: {:02x?}",
                        msg.command, msg.options, msg.sequence, msg.payload
                    );
                }
                if matches!(
                    msg.command,
                    gip::CMD_INPUT | gip::CMD_STATUS | gip::CMD_ANNOUNCE
                ) {
                    s.client.store(msg.client(), Ordering::Relaxed);
                }
                if msg.wants_ack() {
                    if let Err(e) = s.usb.write(&gip::ack(msg.client(), &msg)) {
                        warn!("ack for {:#04x} failed: {e}", msg.command);
                    }
                }
                match msg.command {
                    gip::CMD_INPUT => {
                        if let Some(i) = gip::parse_input(msg.payload) {
                            input = i;
                        }
                    }
                    gip::CMD_GUIDE_BUTTON => guide = gip::parse_guide(msg.payload).unwrap_or(false),
                    gip::CMD_AUDIO_CONTROL => {
                        info!("audio control from the pad: {:02x?}", msg.payload);
                        audio_reply = true;
                        if let Some(v) = gip::parse_headset(msg.payload) {
                            if s.headset != Some(v.plugged) {
                                info!(
                                    "headphones {} (output {}, chat {}, mic {})",
                                    if v.plugged { "plugged in" } else { "unplugged" },
                                    v.out,
                                    v.chat,
                                    v.input
                                );
                            }
                            s.headset = Some(v.plugged);
                            if v.plugged && v.out != HEADSET_OUT {
                                info!("headphones: output level {} -> {HEADSET_OUT}", v.out);
                                let pkt = gip::audio_volume(
                                    msg.client(),
                                    s.seq.advance(),
                                    HEADSET_OUT,
                                    HEADSET_CHAT,
                                    HEADSET_IN,
                                );
                                if let Err(e) = s.usb.write(&pkt) {
                                    warn!("setting the headset volume failed: {e}");
                                }
                            }
                        }
                    }
                    gip::CMD_ANNOUNCE => {
                        info!("pad announced itself, switching it on");
                        s.send("power-on", gip::power_on);
                    }
                    _ => {}
                }
            }
            Err(e) => {
                warn!("USB read failed, ending session: {e}");
                break;
            }
        }

        s.step(audio_reply, &mut link);
        s.follow_headset(&mut link);

        let r = vpad::report(&input, guide);
        if sent != Some(r) {
            if let Some(l) = link.as_mut() {
                match l.report(&r) {
                    Ok(()) => sent = Some(r),
                    Err(e) => {
                        warn!("lost the helper: {e}");
                        link = None;
                    }
                }
            }
        }
    }
    // Stop the stream before the link, so the jack goes quiet first.
    s.audio = Audio::Idle;
    drop(link);
    info!("session end");
}
