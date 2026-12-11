//! One controller session: switch the pad on, read its reports, acknowledge
//! what it asks us to, and forward input to the helper as virtual-pad reports.

use std::io;
use std::net::{Ipv4Addr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use droidgipbridge_protocol::gip::{self, Sequence};
use droidgipbridge_protocol::{vpad, wire};
use log::{info, warn};

use crate::usb::{Read, Usb};

pub struct Config {
    pub port: u16,
    pub token: String,
}

/// Connection to the helper, with its virtual pad created.
struct Link {
    stream: TcpStream,
}

impl Link {
    fn open(cfg: &Config) -> io::Result<Link> {
        let mut stream = TcpStream::connect_timeout(
            &(Ipv4Addr::LOCALHOST, cfg.port).into(),
            Duration::from_secs(1),
        )?;
        stream.set_nodelay(true)?;
        wire::write_frame(&mut stream, wire::HELLO, cfg.token.as_bytes())?;
        wire::write_frame(&mut stream, wire::PAD_CREATE, &[])?;
        Ok(Link { stream })
    }

    fn report(&mut self, r: &[u8]) -> io::Result<()> {
        wire::write_frame(&mut self.stream, wire::PAD_REPORT, r)
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        let _ = wire::write_frame(&mut self.stream, wire::PAD_DESTROY, &[]);
    }
}

pub fn run(usb: Usb, cfg: Config, stop: Arc<AtomicBool>) {
    info!(
        "session start: fd {} ep in {:#04x} out {:#04x}",
        usb.fd, usb.ep_in, usb.ep_out
    );
    let mut seq = Sequence::default();
    let mut client = 0u8;
    if let Err(e) = usb.write(&gip::power_on(client, seq.advance())) {
        warn!("power-on failed: {e}");
    }

    let mut link: Option<Link> = None;
    let mut last_attempt: Option<Instant> = None;
    let mut input = gip::Input::default();
    let mut guide = false;
    let mut sent: Option<[u8; vpad::REPORT_SIZE]> = None;
    let mut buf = [0u8; 64];

    while !stop.load(Ordering::Relaxed) {
        if link.is_none() && last_attempt.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
            last_attempt = Some(Instant::now());
            match Link::open(&cfg) {
                Ok(l) => {
                    info!("connected to helper on port {}", cfg.port);
                    link = Some(l);
                    sent = None;
                }
                Err(e) => warn!("helper not reachable on 127.0.0.1:{}: {e}", cfg.port),
            }
        }

        match usb.read(&mut buf, 100) {
            Ok(Read::Timeout) => {}
            Ok(Read::Data(n)) => {
                let Some(msg) = gip::parse(&buf[..n]) else {
                    continue;
                };
                client = msg.client();
                if msg.wants_ack() {
                    if let Err(e) = usb.write(&gip::ack(client, &msg)) {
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
                    gip::CMD_ANNOUNCE => {
                        info!("pad announced itself, switching it on");
                        if let Err(e) = usb.write(&gip::power_on(client, seq.advance())) {
                            warn!("power-on failed: {e}");
                        }
                    }
                    _ => {}
                }
            }
            Err(e) => {
                warn!("USB read failed, ending session: {e}");
                break;
            }
        }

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
    info!("session end");
}
