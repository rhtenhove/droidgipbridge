//! Headset audio to the controller's 3.5 mm jack: isochronous AUDIO_SAMPLES
//! packets, one per millisecond, each a GIP header and 1 ms of 48 kHz stereo
//! S16LE PCM. The GIP bring-up (audio format, power on) happens in the
//! session before a stream starts; this module owns the audio interface while
//! it plays.
//!
//! Like the libusb prototype that proved the sequence, it keeps several URBs
//! in flight on the OUT endpoint and also reads the IN endpoint (the headset
//! microphone), whose data is only counted for now.

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use droidgipbridge_protocol::gip::{self, AUDIO_FRAME_BYTES};
use log::{info, warn};

use crate::usb::{Device, IsoInterface, IsoUrb};

/// Packets per URB (ms of audio per URB) and URBs in flight per direction:
/// 16 ms queued towards the controller.
const PACKETS: usize = 4;
const OUT_URBS: usize = 4;
const IN_URBS: usize = 4;

/// Fills one 1 ms frame (192 bytes); returns false once it has no more
/// audio, which ends the stream.
pub type Source = Box<dyn FnMut(&mut [u8; AUDIO_FRAME_BYTES]) -> bool + Send>;

/// A sine tone at about -14 dBFS on both channels, for `ms` milliseconds.
pub fn tone(freq: f32, ms: u32) -> Source {
    let step = std::f32::consts::TAU * freq / 48_000.0;
    let mut phase = 0.0f32;
    let mut left = ms;
    Box::new(move |frame| {
        if left == 0 {
            return false;
        }
        left -= 1;
        for f in frame.as_chunks_mut::<4>().0 {
            let [lo, hi] = (((0.2 * 32767.0) * phase.sin()) as i16).to_le_bytes();
            *f = [lo, hi, lo, hi];
            phase = (phase + step) % std::f32::consts::TAU;
        }
        true
    })
}

/// Bytes per stereo S16LE sample frame, and per millisecond at 48 kHz.
const FRAME: usize = 4;
const MS: usize = AUDIO_FRAME_BYTES;

/// PCM between the capture (arriving in 10 ms chunks over the helper link)
/// and the controller (taking 1 ms per USB frame). The two run on different
/// clocks, so the reader keeps the fill level near [`Jitter::TARGET`] by now
/// and then taking one sample frame more or less per millisecond, which is
/// inaudible.
#[derive(Default)]
pub struct Jitter {
    buf: Mutex<VecDeque<u8>>,
}

impl Jitter {
    /// Fill level to start at and steer towards.
    pub const TARGET: usize = 30 * MS;
    const LOW: usize = 15 * MS;
    const HIGH: usize = 60 * MS;
    /// Beyond this the reader has stalled: drop back to the target.
    const MAX: usize = 250 * MS;

    pub fn push(&self, pcm: &[u8]) {
        let mut b = self.buf.lock().unwrap();
        b.extend(pcm);
        if b.len() > Self::MAX {
            let excess = b.len() - Self::TARGET;
            b.drain(..excess - excess % FRAME);
        }
    }

    pub fn clear(&self) {
        self.buf.lock().unwrap().clear();
    }
}

/// Plays whatever arrives in `jitter`, with silence while it fills up (at the
/// start and after running dry). Never ends by itself.
pub fn from_jitter(jitter: Arc<Jitter>) -> Source {
    let mut priming = true;
    let mut take = [0u8; MS + FRAME];
    Box::new(move |frame| {
        let mut b = jitter.buf.lock().unwrap();
        let level = b.len();
        if priming && level < Jitter::TARGET {
            frame.fill(0);
            return true;
        }
        priming = false;
        // Frames to consume for this millisecond: 48, one more when the
        // buffer runs full, one fewer when it runs low.
        let n = if level > Jitter::HIGH {
            49
        } else if level < Jitter::LOW {
            47
        } else {
            48
        };
        if level < n * FRAME {
            priming = true; // ran dry: refill before playing on
            frame.fill(0);
            return true;
        }
        for (i, byte) in b.drain(..n * FRAME).enumerate() {
            take[i] = byte;
        }
        drop(b);
        // Map the n input frames onto 48 output frames (nearest neighbour).
        for (o, out) in frame.as_chunks_mut::<FRAME>().0.iter_mut().enumerate() {
            let i = o * n / 48;
            out.copy_from_slice(&take[i * FRAME..(i + 1) * FRAME]);
        }
        true
    })
}

/// A running audio stream. Dropping it stops the stream and hands the audio
/// interface back (alt setting 0, released).
pub struct Stream {
    stop: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Stream {
    pub fn start(fd: i32, client: u8, iso: IsoInterface, source: Source) -> io::Result<Stream> {
        let dev = Device { fd };
        dev.claim_interface(iso.number)?;
        if let Err(e) = dev.set_interface(iso.number, iso.alt) {
            let _ = dev.release_interface(iso.number);
            return Err(e);
        }
        let stop = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let (stop2, done2) = (stop.clone(), done.clone());
        let thread = std::thread::Builder::new()
            .name("droidgipbridge-audio".into())
            .spawn(move || {
                if let Err(e) = pump(&dev, client, iso, source, &stop2) {
                    warn!("audio stream failed: {e}");
                }
                if let Err(e) = dev.set_interface(iso.number, 0) {
                    warn!("audio interface back to alt 0 failed: {e}");
                }
                let _ = dev.release_interface(iso.number);
                done2.store(true, Ordering::Relaxed);
            })?;
        Ok(Stream {
            stop,
            done,
            thread: Some(thread),
        })
    }

    /// The source ran dry or the stream failed.
    pub fn finished(&self) -> bool {
        self.done.load(Ordering::Relaxed)
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct Slot {
    urb: Box<IsoUrb<PACKETS>>,
    // Referenced by the URB; boxed slices never move.
    _buf: Box<[u8]>,
    out: bool,
    submitted: bool,
}

fn pump(
    dev: &Device,
    client: u8,
    iso: IsoInterface,
    mut source: Source,
    stop: &AtomicBool,
) -> io::Result<()> {
    let header_len = gip::audio_samples_header(client, 1).len();
    let stride = header_len + AUDIO_FRAME_BYTES;
    if stride > iso.out_max as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{stride}-byte packets exceed the endpoint's {}",
                iso.out_max
            ),
        ));
    }

    let mut slots: Vec<Slot> = Vec::new();
    for i in 0..OUT_URBS {
        let mut buf = vec![0u8; PACKETS * stride].into_boxed_slice();
        let urb = IsoUrb::new(iso.out_ep, &mut buf, stride, i);
        slots.push(Slot {
            urb,
            _buf: buf,
            out: true,
            submitted: false,
        });
    }
    if let Some(in_ep) = iso.in_ep {
        for i in 0..IN_URBS {
            let n = OUT_URBS + i;
            let max = iso.in_max as usize;
            let mut buf = vec![0u8; PACKETS * max].into_boxed_slice();
            let urb = IsoUrb::new(in_ep, &mut buf, max, n);
            slots.push(Slot {
                urb,
                _buf: buf,
                out: false,
                submitted: false,
            });
        }
    }

    let mut seq = 0u8;
    let mut frame = [0u8; AUDIO_FRAME_BYTES];
    let mut draining = false;
    // Fill one OUT URB from the source; false once the source is done.
    let mut fill = |slot: &mut Slot| -> bool {
        let mut more = true;
        // SAFETY: the buffer belongs to this slot and the URB is not
        // submitted while we write it.
        let buf = unsafe {
            std::slice::from_raw_parts_mut(slot.urb.header.buffer.cast::<u8>(), PACKETS * stride)
        };
        for pkt in buf.chunks_exact_mut(stride) {
            seq = if seq == 255 { 1 } else { seq + 1 };
            if more {
                more = source(&mut frame);
            }
            if !more {
                frame.fill(0);
            }
            pkt[..header_len].copy_from_slice(&gip::audio_samples_header(client, seq));
            pkt[header_len..].copy_from_slice(&frame);
        }
        for p in slot.urb.packets.iter_mut() {
            p.length = stride as u32;
        }
        more
    };

    let mut outstanding = 0usize;
    for slot in slots.iter_mut() {
        if slot.out && !fill(slot) {
            draining = true;
        }
        // SAFETY: slots (URB and buffer) outlive the loop below, which reaps
        // every submitted URB before returning.
        unsafe { dev.submit(&mut slot.urb)? };
        slot.submitted = true;
        outstanding += 1;
    }
    info!(
        "audio: streaming on interface {} alt {}, EP {:#04x} ({stride}-byte packets)",
        iso.number, iso.alt, iso.out_ep
    );

    let (mut out_ok, mut out_err, mut in_pkts, mut in_nonzero) = (0u64, 0u64, 0u64, 0u64);
    let mut last_log = Instant::now();
    let mut result = Ok(());
    while outstanding > 0 {
        let idx = match dev.reap() {
            Ok(i) => i,
            Err(e) => {
                // The device is gone (ENODEV): nothing left to reap.
                result = Err(e);
                break;
            }
        };
        let Some(slot) = slots.get_mut(idx) else {
            continue;
        };
        slot.submitted = false;
        outstanding -= 1;

        if slot.out {
            for p in slot.urb.packets.iter() {
                if p.status == 0 {
                    out_ok += 1;
                } else {
                    out_err += 1;
                }
            }
        } else {
            for (i, p) in slot.urb.packets.iter().enumerate() {
                if p.status == 0 && p.actual_length > 0 {
                    in_pkts += 1;
                    let max = iso.in_max as usize;
                    // SAFETY: the URB is reaped; its buffer holds PACKETS * max bytes.
                    let data = unsafe {
                        std::slice::from_raw_parts(
                            slot.urb.header.buffer.cast::<u8>().add(i * max),
                            p.actual_length as usize,
                        )
                    };
                    if data.iter().any(|&b| b != 0) {
                        in_nonzero += 1;
                    }
                }
            }
        }

        if last_log.elapsed().as_secs() >= 1 {
            last_log = Instant::now();
            info!(
                "audio: out ok {out_ok} err {out_err} | in packets {in_pkts} non-zero {in_nonzero}"
            );
        }

        if !draining && stop.load(Ordering::Relaxed) {
            draining = true;
        }
        if draining {
            // Let the queued audio play out; cancel the microphone reads.
            for s in slots.iter_mut().filter(|s| s.submitted && !s.out) {
                dev.discard(&mut s.urb);
            }
            continue;
        }
        let slot = &mut slots[idx];
        if slot.out && !fill(slot) {
            draining = true;
        }
        // SAFETY: as above.
        match unsafe { dev.submit(&mut slot.urb) } {
            Ok(()) => {
                slot.submitted = true;
                outstanding += 1;
            }
            Err(e) => {
                result = Err(e);
                draining = true;
            }
        }
    }
    info!("audio: stopped (out ok {out_ok} err {out_err}, in packets {in_pkts})");
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(frames: usize, start: u16) -> Vec<u8> {
        (0..frames)
            .flat_map(|i| {
                let v = start.wrapping_add(i as u16).to_le_bytes();
                [v[0], v[1], v[0], v[1]]
            })
            .collect()
    }

    #[test]
    fn jitter_primes_then_plays_in_order() {
        let j = Arc::new(Jitter::default());
        let mut src = from_jitter(j.clone());
        let mut frame = [0xFFu8; AUDIO_FRAME_BYTES];
        assert!(src(&mut frame));
        assert!(frame.iter().all(|&b| b == 0), "silence while priming");

        j.push(&pcm(48 * 30, 0)); // exactly the target
        assert!(src(&mut frame));
        assert_eq!(&frame[..], &pcm(48, 0)[..]);
        assert!(src(&mut frame));
        assert_eq!(&frame[..], &pcm(48, 48)[..]);
    }

    #[test]
    fn jitter_steers_towards_its_target() {
        let j = Arc::new(Jitter::default());
        let mut src = from_jitter(j.clone());
        let mut frame = [0u8; AUDIO_FRAME_BYTES];
        // Too full: 49 frames are taken per millisecond.
        j.push(&pcm(48 * 100, 0));
        assert!(src(&mut frame));
        assert_eq!(j.buf.lock().unwrap().len(), (48 * 100 - 49) * FRAME);
        // Too low (but primed): 47 frames.
        j.clear();
        j.push(&pcm(48 * 10, 0));
        assert!(src(&mut frame));
        assert_eq!(j.buf.lock().unwrap().len(), (48 * 10 - 47) * FRAME);
    }

    #[test]
    fn jitter_drops_backlog_beyond_max() {
        let j = Jitter::default();
        j.push(&pcm(48 * 300, 0));
        assert_eq!(j.buf.lock().unwrap().len(), Jitter::TARGET);
    }

    #[test]
    fn tone_plays_for_its_length_in_stereo() {
        let mut src = tone(1000.0, 2);
        let mut frame = [0u8; AUDIO_FRAME_BYTES];
        assert!(src(&mut frame));
        // Sample 12 of 48 at 1 kHz is a quarter period: the peak.
        let left = i16::from_le_bytes([frame[48], frame[49]]);
        let right = i16::from_le_bytes([frame[50], frame[51]]);
        assert_eq!(left, right);
        assert!((6500..=6554).contains(&left), "{left}");
        assert!(src(&mut frame));
        assert!(!src(&mut frame));
    }
}
