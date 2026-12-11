//! The virtual pad on `/dev/uinput`, with rumble.
//!
//! Android vibrates a gamepad through the kernel's force feedback: it uploads
//! an `FF_RUMBLE` effect to the input device and plays it. For a uinput device
//! both arrive here: uploads and erases as requests we must answer (the
//! uploading thread in Android's input reader waits for us), plays and stops
//! as `EV_FF` events. A thread handles them and reports each change of the
//! motors to `on_rumble`.
//!
//! Removing a pad that has rumbled is not safe on every kernel: on a Shield TV
//! (Linux 4.9.141-tegra) it locked the whole device up (watchdog hard lockup)
//! three times, both through `UI_DEV_DESTROY` and by closing the file. Android
//! keeps its uploaded effect until it closes the input device, and the erase
//! that removal triggers is the likely culprit (compare Linux 4.13's "Input:
//! uinput - avoid FF flush when destroying device"). So the helper creates the
//! pad once and keeps it until it exits; the pad is never removed while the
//! system is running normally. When it does go (the helper exits), it goes by
//! closing the file.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::mem::size_of;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

use droidgipbridge_protocol::vpad::{self, EV_ABS, EV_FF, EV_KEY, EV_SYN, FF_RUMBLE, SYN_REPORT};

const EV_UINPUT: u16 = 0x0101;
const UI_FF_UPLOAD: u16 = 1;
const UI_FF_ERASE: u16 = 2;
/// Offer rumble (`FF_RUMBLE`). Safe only because the helper never removes the
/// pad while running (see the module docs).
const RUMBLE: bool = true;

/// Effects Android may keep uploaded at once (it uses one).
const FF_EFFECTS_MAX: u32 = 16;

/// struct input_event on a 64-bit kernel: timeval (16 bytes), type, code, value.
const INPUT_EVENT_SIZE: usize = 24;

#[repr(C)]
struct UinputSetup {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
    name: [u8; 80],
    ff_effects_max: u32,
}

#[repr(C)]
struct AbsSetup {
    code: u16,
    /// struct input_absinfo: value, minimum, maximum, fuzz, flat, resolution
    info: [i32; 6],
}

/// struct ff_effect; the union (32 bytes, pointer-aligned) is kept raw. For
/// FF_RUMBLE it starts with strong_magnitude, weak_magnitude (u16 each).
#[repr(C)]
#[derive(Clone, Copy)]
struct FfEffect {
    kind: u16,
    id: i16,
    direction: u16,
    trigger: [u16; 2],
    replay: [u16; 2],
    u: [u64; 4],
}

#[repr(C)]
struct FfUpload {
    request_id: u32,
    retval: i32,
    effect: FfEffect,
    old: FfEffect,
}

#[repr(C)]
struct FfErase {
    request_id: u32,
    retval: i32,
    effect_id: u32,
}

/// asm-generic ioctl number: dir (2 bits) | size (14) | type (8) | nr (8).
const fn ioc(dir: u64, nr: u64, size: usize) -> u64 {
    (dir << 30) | ((size as u64) << 16) | ((b'U' as u64) << 8) | nr
}
const W: u64 = 1;
const RW: u64 = 3;
const UI_DEV_CREATE: u64 = ioc(0, 1, 0);
const UI_DEV_SETUP: u64 = ioc(W, 3, size_of::<UinputSetup>());
const UI_ABS_SETUP: u64 = ioc(W, 4, size_of::<AbsSetup>());
const UI_SET_EVBIT: u64 = ioc(W, 100, size_of::<i32>());
const UI_SET_KEYBIT: u64 = ioc(W, 101, size_of::<i32>());
const UI_SET_ABSBIT: u64 = ioc(W, 103, size_of::<i32>());
const UI_SET_FFBIT: u64 = ioc(W, 107, size_of::<i32>());
const UI_SET_PHYS: u64 = ioc(W, 108, size_of::<*const u8>());
const UI_BEGIN_FF_UPLOAD: u64 = ioc(RW, 200, size_of::<FfUpload>());
const UI_END_FF_UPLOAD: u64 = ioc(W, 201, size_of::<FfUpload>());
const UI_BEGIN_FF_ERASE: u64 = ioc(RW, 202, size_of::<FfErase>());
const UI_END_FF_ERASE: u64 = ioc(W, 203, size_of::<FfErase>());

fn ioctl(fd: &File, req: u64, arg: libc::c_ulong) -> io::Result<()> {
    // SAFETY: each caller passes an argument of the type `req` encodes.
    let r = unsafe { libc::ioctl(fd.as_raw_fd(), req as _, arg) };
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn ioctl_ptr<T>(fd: &File, req: u64, arg: &mut T) -> io::Result<()> {
    ioctl(fd, req, arg as *mut T as libc::c_ulong)
}

/// Motor levels, 0-65535 each; both 0 is off.
pub type Rumble = (u16, u16);

/// One virtual pad; destroyed on drop.
pub struct Pad {
    dev: File,
    stop: Arc<AtomicBool>,
    ff: Option<JoinHandle<()>>,
}

impl Pad {
    pub fn create(on_rumble: impl FnMut(Rumble) + Send + 'static) -> io::Result<Pad> {
        let dev = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open("/dev/uinput")?;
        for ev in [EV_KEY, EV_ABS] {
            ioctl(&dev, UI_SET_EVBIT, ev.into())?;
        }
        for key in vpad::KEYS {
            ioctl(&dev, UI_SET_KEYBIT, key.into())?;
        }
        for a in &vpad::AXES {
            ioctl(&dev, UI_SET_ABSBIT, a.code.into())?;
            let mut s = AbsSetup {
                code: a.code,
                info: [0, a.min, a.max, a.fuzz, a.flat, 0],
            };
            ioctl_ptr(&dev, UI_ABS_SETUP, &mut s)?;
        }
        if RUMBLE {
            ioctl(&dev, UI_SET_EVBIT, EV_FF.into())?;
            ioctl(&dev, UI_SET_FFBIT, FF_RUMBLE.into())?;
        }
        let phys = std::ffi::CString::new(vpad::PHYS).expect("no NUL in PHYS");
        ioctl(&dev, UI_SET_PHYS, phys.as_ptr() as libc::c_ulong)?;
        let mut setup = UinputSetup {
            bustype: vpad::BUS,
            vendor: vpad::VENDOR,
            product: vpad::PRODUCT,
            version: 0,
            name: [0; 80],
            ff_effects_max: FF_EFFECTS_MAX,
        };
        setup.name[..vpad::NAME.len()].copy_from_slice(vpad::NAME.as_bytes());
        ioctl_ptr(&dev, UI_DEV_SETUP, &mut setup)?;
        ioctl(&dev, UI_DEV_CREATE, 0)?;

        let stop = Arc::new(AtomicBool::new(false));
        let ff = {
            let (dev, stop) = (dev.try_clone()?, stop.clone());
            std::thread::Builder::new()
                .name("droidgipbridge-ff".into())
                .spawn(move || force_feedback(dev, stop, on_rumble))?
        };
        let mut pad = Pad {
            dev,
            stop,
            ff: Some(ff),
        };
        pad.input(&vpad::neutral_report())?;
        Ok(pad)
    }

    /// Write a report from the app as key and axis events.
    pub fn input(&mut self, report: &[u8]) -> io::Result<()> {
        let s = vpad::decode(report)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad report size"))?;
        let mut buf =
            Vec::with_capacity((vpad::KEYS.len() + vpad::AXES.len() + 1) * INPUT_EVENT_SIZE);
        for (i, key) in vpad::KEYS.iter().enumerate() {
            push_event(&mut buf, EV_KEY, *key, ((s.buttons >> i) & 1) as i32);
        }
        for (a, v) in vpad::AXES.iter().zip(s.axes) {
            push_event(&mut buf, EV_ABS, a.code, v);
        }
        push_event(&mut buf, EV_SYN, SYN_REPORT, 0);
        // The kernel drops unchanged values itself.
        self.dev.write_all(&buf)
    }
}

impl Drop for Pad {
    fn drop(&mut self) {
        // Stop the thread first: it holds a duplicate of the file, and the
        // device goes away when the last one is closed (see the module docs
        // for why it must not be UI_DEV_DESTROY).
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.ff.take() {
            let _ = t.join();
        }
        // `self.dev` is closed after this, which removes the device.
    }
}

fn push_event(buf: &mut Vec<u8>, kind: u16, code: u16, value: i32) {
    buf.extend_from_slice(&[0; 16]); // time: the kernel stamps it
    buf.extend_from_slice(&kind.to_le_bytes());
    buf.extend_from_slice(&code.to_le_bytes());
    buf.extend_from_slice(&value.to_le_bytes());
}

/// Answer effect uploads and erases, and report plays and stops.
fn force_feedback(mut dev: File, stop: Arc<AtomicBool>, mut on_rumble: impl FnMut(Rumble)) {
    let mut effects = [(0u16, 0u16); FF_EFFECTS_MAX as usize];
    let mut playing: Option<usize> = None;
    let mut ev = [0u8; INPUT_EVENT_SIZE];
    while !stop.load(Ordering::Relaxed) {
        let mut pfd = libc::pollfd {
            fd: dev.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd.
        if unsafe { libc::poll(&mut pfd, 1, 200) } <= 0 {
            continue;
        }
        match dev.read(&mut ev) {
            Ok(INPUT_EVENT_SIZE) => {}
            Ok(_) => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
            Err(e) => {
                eprintln!("droidgipbridge-helper: force feedback: {e}");
                return;
            }
        }
        let kind = u16::from_le_bytes([ev[16], ev[17]]);
        let code = u16::from_le_bytes([ev[18], ev[19]]);
        let value = i32::from_le_bytes([ev[20], ev[21], ev[22], ev[23]]);
        match (kind, code) {
            (EV_UINPUT, UI_FF_UPLOAD) => {
                // SAFETY: plain-data struct, all-zero is valid.
                let mut up: FfUpload = unsafe { std::mem::zeroed() };
                up.request_id = value as u32;
                if ioctl_ptr(&dev, UI_BEGIN_FF_UPLOAD, &mut up).is_err() {
                    continue;
                }
                let id = up.effect.id as usize;
                up.retval = if up.effect.kind == FF_RUMBLE && id < effects.len() {
                    let u = up.effect.u[0];
                    effects[id] = (u as u16, (u >> 16) as u16);
                    if playing == Some(id) {
                        on_rumble(effects[id]); // updated while playing
                    }
                    0
                } else {
                    -libc::EINVAL
                };
                let _ = ioctl_ptr(&dev, UI_END_FF_UPLOAD, &mut up);
            }
            (EV_UINPUT, UI_FF_ERASE) => {
                let mut er = FfErase {
                    request_id: value as u32,
                    retval: 0,
                    effect_id: 0,
                };
                if ioctl_ptr(&dev, UI_BEGIN_FF_ERASE, &mut er).is_err() {
                    continue;
                }
                let id = er.effect_id as usize;
                if playing == Some(id) {
                    playing = None;
                    on_rumble((0, 0));
                }
                if let Some(e) = effects.get_mut(id) {
                    *e = (0, 0);
                }
                let _ = ioctl_ptr(&dev, UI_END_FF_ERASE, &mut er);
            }
            (EV_FF, id) if (id as usize) < effects.len() => {
                let id = id as usize;
                if value > 0 {
                    playing = Some(id);
                    on_rumble(effects[id]);
                } else if playing == Some(id) {
                    playing = None;
                    on_rumble((0, 0));
                }
            }
            _ => {}
        }
    }
    if playing.is_some() {
        on_rumble((0, 0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn struct_sizes_match_the_kernel() {
        assert_eq!(size_of::<UinputSetup>(), 92);
        assert_eq!(size_of::<AbsSetup>(), 28);
        assert_eq!(size_of::<FfEffect>(), 48);
        assert_eq!(size_of::<FfUpload>(), 104);
        assert_eq!(size_of::<FfErase>(), 12);
    }

    #[test]
    fn ioctl_numbers_match_linux() {
        assert_eq!(UI_DEV_CREATE, 0x5501);
        assert_eq!(UI_DEV_SETUP, 0x405c5503);
        assert_eq!(UI_ABS_SETUP, 0x401c5504);
        assert_eq!(UI_SET_EVBIT, 0x40045564);
        assert_eq!(UI_SET_FFBIT, 0x4004556b);
        assert_eq!(UI_SET_PHYS, 0x4008556c);
        assert_eq!(UI_BEGIN_FF_UPLOAD, 0xc06855c8);
        assert_eq!(UI_END_FF_UPLOAD, 0x406855c9);
        assert_eq!(UI_BEGIN_FF_ERASE, 0xc00c55ca);
        assert_eq!(UI_END_FF_ERASE, 0x400c55cb);
    }

    #[test]
    fn events_are_input_event_sized() {
        let mut b = Vec::new();
        push_event(&mut b, EV_KEY, vpad::BTN_A, 1);
        assert_eq!(b.len(), INPUT_EVENT_SIZE);
        assert_eq!(&b[16..], &[0x01, 0x00, 0x30, 0x01, 1, 0, 0, 0]);
    }
}
