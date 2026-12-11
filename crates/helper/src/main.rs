//! droidgipbridge-helper: owns the virtual gamepad.
//!
//! Android only lets system processes and the shell user (uid 2000, which is in
//! the `uhid` group that owns `/dev/uinput`) create input devices, while only
//! an app may open a USB device. So the app reads the controller and this
//! helper, started once per boot through adb, turns its reports into a virtual
//! pad, and passes the pad's rumble back to the app.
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

mod uinput;

use std::io::{self, Read};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use droidgipbridge_protocol::wire;

use uinput::Pad;

/// The client connection's sending half, shared by the threads that send to
/// it (audio, rumble) so their frames never interleave.
#[derive(Clone)]
struct ToClient(Arc<Mutex<TcpStream>>);

impl ToClient {
    fn send(&self, kind: u8, payload: &[u8]) -> io::Result<()> {
        wire::write_frame(&mut *self.0.lock().unwrap(), kind, payload)
    }
}

fn log(msg: impl AsRef<str>) {
    eprintln!("droidgipbridge-helper: {}", msg.as_ref());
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
    fn start(client: ToClient) -> io::Result<Capture> {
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
                if client.send(wire::AUDIO_PCM, &buf).is_err() {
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

/// Where rumble from the pad goes: the current client, if any.
type RumbleSink = Arc<Mutex<Option<ToClient>>>;

/// The virtual pad lives as long as the helper. A client that goes away, or
/// asks for PAD_DESTROY, only returns it to rest: removing a pad that has
/// rumbled locked up a Shield TV's kernel (see the uinput module).
struct Shared {
    pad: Option<Pad>,
    rumble_to: RumbleSink,
}

impl Shared {
    fn idle(&mut self) {
        if let Some(p) = self.pad.as_mut() {
            let _ = p.input(&droidgipbridge_protocol::vpad::neutral_report());
        }
    }
}

fn serve(mut stream: TcpStream, token: &[u8], shared: &mut Shared) -> io::Result<()> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let (kind, payload) = wire::read_frame(&mut stream)?;
    if kind != wire::HELLO || !wire::token_matches(token, &payload) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "bad token"));
    }
    stream.set_read_timeout(None)?;
    log("client authenticated");

    let to_client = ToClient(Arc::new(Mutex::new(stream.try_clone()?)));
    *shared.rumble_to.lock().unwrap() = Some(to_client.clone());
    let mut capture: Option<Capture> = None;
    let result = serve_frames(&mut stream, &to_client, shared, &mut capture);
    drop(capture);
    *shared.rumble_to.lock().unwrap() = None;
    shared.idle();
    log("client gone, virtual pad at rest");
    result
}

fn serve_frames(
    stream: &mut TcpStream,
    to_client: &ToClient,
    shared: &mut Shared,
    capture: &mut Option<Capture>,
) -> io::Result<()> {
    loop {
        let (kind, payload) = match wire::read_frame(stream) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e),
        };
        match kind {
            wire::PAD_CREATE => {
                if shared.pad.is_some() {
                    shared.idle();
                    log("virtual pad in use again");
                } else {
                    let sink = shared.rumble_to.clone();
                    shared.pad = Some(Pad::create(move |(strong, weak)| {
                        let mut p = [0u8; 4];
                        p[..2].copy_from_slice(&strong.to_le_bytes());
                        p[2..].copy_from_slice(&weak.to_le_bytes());
                        if let Some(c) = sink.lock().unwrap().as_ref() {
                            let _ = c.send(wire::RUMBLE, &p);
                        }
                    })?);
                    log("virtual pad created");
                }
            }
            wire::PAD_REPORT => {
                if let Some(p) = shared.pad.as_mut() {
                    p.input(&payload)?;
                }
            }
            wire::PAD_DESTROY => {
                shared.idle();
                log("virtual pad at rest");
            }
            wire::AUDIO_START => {
                if capture.is_none() {
                    match Capture::start(to_client.clone()) {
                        Ok(c) => *capture = Some(c),
                        Err(e) => log(format!("audio capture failed to start: {e}")),
                    }
                }
            }
            wire::AUDIO_STOP => drop(capture.take()),
            other => log(format!("ignoring frame type {other}")),
        }
    }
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
    let mut shared = Shared {
        pad: None,
        rumble_to: Arc::default(),
    };
    for stream in listener.incoming() {
        match stream {
            Ok(s) => {
                let peer = s.peer_addr().map(|a| a.to_string()).unwrap_or_default();
                if let Err(e) = serve(s, &token, &mut shared) {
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
