//! droidgipbridge-helper: owns the virtual gamepad.
//!
//! Android only lets system processes and the shell user (uid 2000, which is in
//! the `uhid` group) create input devices, while only an app may open a USB
//! device. So the app reads the controller and this helper, started once per
//! boot through adb, turns its reports into a virtual pad.
//!
//! It listens on 127.0.0.1 and serves one client at a time. The first frame
//! must be HELLO with the token from `--token-file`; any app could otherwise
//! connect to the port and type on the pad.
//!
//! On request it also captures the device's audio output for the controller's
//! headset jack: recording that needs CAPTURE_AUDIO_OUTPUT, which the shell
//! user holds and apps cannot get. The recorder is Java (`Capture` in the
//! app's APK, run with `app_process`); this process forwards its PCM.
//!
//! Usage: droidgipbridge-helper --token-file <path> [--port N]

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::unix::fs::OpenOptionsExt;
use std::process::{Child, Command, Stdio};
use std::thread::JoinHandle;
use std::time::Duration;

use droidgipbridge_protocol::{vpad, wire};

const UHID_DESTROY: u32 = 1;
const UHID_CREATE2: u32 = 11;
const UHID_INPUT2: u32 = 12;
/// sizeof(struct uhid_event): u32 type + the largest union member
/// (struct uhid_create2_req, 4372 bytes).
const UHID_EVENT_SIZE: usize = 4 + 4372;

fn log(msg: impl AsRef<str>) {
    eprintln!("droidgipbridge-helper: {}", msg.as_ref());
}

/// One virtual pad on /dev/uhid; destroyed on drop.
struct Pad {
    uhid: File,
}

impl Pad {
    fn create() -> io::Result<Pad> {
        let uhid = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open("/dev/uhid")?;
        let mut pad = Pad { uhid };

        // struct uhid_create2_req: name[128] phys[64] uniq[64] rd_size u16
        // bus u16 vendor u32 product u32 version u32 country u32 rd_data[4096]
        let mut ev = vec![0u8; UHID_EVENT_SIZE];
        ev[0..4].copy_from_slice(&UHID_CREATE2.to_le_bytes());
        let req = &mut ev[4..];
        req[..vpad::NAME.len()].copy_from_slice(vpad::NAME.as_bytes());
        let phys = b"droidgipbridge";
        req[128..128 + phys.len()].copy_from_slice(phys);
        let o = 128 + 64 + 64;
        req[o..o + 2].copy_from_slice(&(vpad::REPORT_DESCRIPTOR.len() as u16).to_le_bytes());
        req[o + 2..o + 4].copy_from_slice(&vpad::BUS.to_le_bytes());
        req[o + 4..o + 8].copy_from_slice(&vpad::VENDOR.to_le_bytes());
        req[o + 8..o + 12].copy_from_slice(&vpad::PRODUCT.to_le_bytes());
        // version and country stay 0
        let rd = o + 20;
        req[rd..rd + vpad::REPORT_DESCRIPTOR.len()].copy_from_slice(vpad::REPORT_DESCRIPTOR);
        pad.uhid.write_all(&ev)?;
        pad.input(&vpad::neutral_report())?;
        Ok(pad)
    }

    fn input(&mut self, report: &[u8]) -> io::Result<()> {
        if report.len() != vpad::REPORT_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "bad report size",
            ));
        }
        let mut ev = vec![0u8; UHID_EVENT_SIZE];
        ev[0..4].copy_from_slice(&UHID_INPUT2.to_le_bytes());
        ev[4..6].copy_from_slice(&(report.len() as u16).to_le_bytes());
        ev[6..6 + report.len()].copy_from_slice(report);
        self.uhid.write_all(&ev)?;
        self.drain();
        Ok(())
    }

    /// The kernel queues START/OPEN/CLOSE/OUTPUT events for us; nothing here
    /// needs them yet (rumble would), but the queue must not fill up.
    fn drain(&mut self) {
        let mut buf = vec![0u8; UHID_EVENT_SIZE];
        while let Ok(n) = self.uhid.read(&mut buf) {
            if n == 0 {
                break;
            }
        }
    }
}

impl Drop for Pad {
    fn drop(&mut self) {
        let mut ev = vec![0u8; UHID_EVENT_SIZE];
        ev[0..4].copy_from_slice(&UHID_DESTROY.to_le_bytes());
        let _ = self.uhid.write_all(&ev);
    }
}

const APP_PACKAGE: &str = "nl.rhtenhove.droidgipbridge";
const CAPTURE_CLASS: &str = "nl.rhtenhove.droidgipbridge.Capture";
/// PCM per AUDIO_PCM frame: 10 ms of 48 kHz S16LE stereo.
const PCM_CHUNK: usize = 1920;

/// The app's APK, which carries the capture class.
fn apk_path() -> io::Result<String> {
    let out = Command::new("pm")
        .args(["path", APP_PACKAGE])
        .stderr(Stdio::null())
        .output()?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("package:"))
        .map(|p| p.trim().to_string())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("{APP_PACKAGE} not installed"),
            )
        })
}

/// A running audio capture whose PCM goes to the client. Stopped on drop,
/// after which the device plays its own sound again.
struct Capture {
    child: Child,
    forward: Option<JoinHandle<()>>,
}

impl Capture {
    fn start(mut client: TcpStream) -> io::Result<Capture> {
        let apk = apk_path()?;
        let mut child = Command::new("app_process")
            .env("CLASSPATH", apk)
            .args(["/", CAPTURE_CLASS, "--foreground"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit()) // into the helper's log
            .spawn()?;
        let mut pcm = child.stdout.take().expect("stdout is piped");
        let forward = std::thread::spawn(move || {
            let mut buf = [0u8; PCM_CHUNK];
            loop {
                if let Err(e) = pcm.read_exact(&mut buf) {
                    if e.kind() != io::ErrorKind::UnexpectedEof {
                        log(format!("capture: {e}"));
                    }
                    break;
                }
                if wire::write_frame(&mut client, wire::AUDIO_PCM, &buf).is_err() {
                    break; // client gone; the capture is stopped on drop
                }
            }
        });
        log("audio capture started");
        Ok(Capture {
            child,
            forward: Some(forward),
        })
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(t) = self.forward.take() {
            let _ = t.join();
        }
        // On Android 11 the capture briefly opens a shell activity while it
        // starts; if it was killed in that moment, close the activity too.
        let _ = Command::new("am")
            .args(["force-stop", "com.android.shell"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        log("audio capture stopped");
    }
}

fn serve(mut stream: TcpStream, token: &[u8]) -> io::Result<()> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let (kind, payload) = wire::read_frame(&mut stream)?;
    if kind != wire::HELLO || !wire::token_matches(token, &payload) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "bad token"));
    }
    stream.set_read_timeout(None)?;
    log("client authenticated");

    let mut pad: Option<Pad> = None;
    let mut capture: Option<Capture> = None;
    loop {
        let (kind, payload) = match wire::read_frame(&mut stream) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e),
        };
        match kind {
            wire::PAD_CREATE => {
                drop(pad.take()); // destroy any previous pad first
                pad = Some(Pad::create()?);
                log("virtual pad created");
            }
            wire::PAD_REPORT => {
                if let Some(p) = pad.as_mut() {
                    p.input(&payload)?;
                }
            }
            wire::PAD_DESTROY => {
                if pad.take().is_some() {
                    log("virtual pad destroyed");
                }
            }
            wire::AUDIO_START => {
                if capture.is_none() {
                    match Capture::start(stream.try_clone()?) {
                        Ok(c) => capture = Some(c),
                        Err(e) => log(format!("audio capture failed to start: {e}")),
                    }
                }
            }
            wire::AUDIO_STOP => drop(capture.take()),
            other => log(format!("ignoring frame type {other}")),
        }
    }
    drop(capture);
    if pad.is_some() {
        log("client gone, virtual pad destroyed");
    }
    Ok(())
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mut port = wire::DEFAULT_PORT;
    let mut token_file = None;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--port" => {
                port = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or_else(|| usage())
            }
            "--token-file" => token_file = args.next(),
            _ => usage(),
        }
    }
    let token_file = token_file.unwrap_or_else(|| usage());
    let token = match std::fs::read_to_string(&token_file) {
        Ok(t) if !t.trim().is_empty() => t.trim().as_bytes().to_vec(),
        Ok(_) => fatal(format!("{token_file} is empty")),
        Err(e) => fatal(format!("reading {token_file}: {e}")),
    };

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .unwrap_or_else(|e| fatal(format!("listening on 127.0.0.1:{port}: {e}")));
    log(format!("listening on 127.0.0.1:{port}"));
    for stream in listener.incoming() {
        match stream {
            Ok(s) => {
                let peer = s.peer_addr().map(|a| a.to_string()).unwrap_or_default();
                if let Err(e) = serve(s, &token) {
                    log(format!("client {peer}: {e}"));
                }
            }
            Err(e) => log(format!("accept: {e}")),
        }
    }
}

fn usage() -> ! {
    fatal("usage: droidgipbridge-helper --token-file <path> [--port N]")
}

fn fatal(msg: impl AsRef<str>) -> ! {
    log(msg);
    std::process::exit(1)
}
