//! The link between the app (which owns the USB device) and the helper (which
//! may create input devices), over TCP on 127.0.0.1.
//!
//! Any app on the device can connect to a localhost port, so the first frame
//! must carry the token the helper was started with; the device script hands
//! the same token to the app. Frames: `type: u8, length: u16 LE, payload`.
//!
//! The app sends HELLO, the PAD_* frames and AUDIO_START / AUDIO_STOP; the
//! helper sends AUDIO_PCM (the device's sound, 48 kHz S16LE stereo) while a
//! capture runs, and RUMBLE when the system vibrates the pad.

use std::io::{self, Read, Write};

pub const DEFAULT_PORT: u16 = 27183;
pub const MAX_PAYLOAD: usize = 4096;

/// Frame types.
pub const HELLO: u8 = 1;
pub const PAD_CREATE: u8 = 2;
pub const PAD_REPORT: u8 = 3;
pub const PAD_DESTROY: u8 = 4;
/// Start capturing the device's audio output (which silences its speakers).
pub const AUDIO_START: u8 = 5;
/// Stop capturing; the device's own output plays again.
pub const AUDIO_STOP: u8 = 6;
/// Captured PCM, helper to app.
pub const AUDIO_PCM: u8 = 7;
/// Rumble request from the system, helper to app: strong and weak magnitude
/// (u16 LE each, 0-65535; both 0 stops).
pub const RUMBLE: u8 = 8;

pub fn write_frame(w: &mut impl Write, kind: u8, payload: &[u8]) -> io::Result<()> {
    if payload.len() > MAX_PAYLOAD {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "frame too large",
        ));
    }
    let mut buf = Vec::with_capacity(3 + payload.len());
    buf.push(kind);
    buf.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    buf.extend_from_slice(payload);
    w.write_all(&buf)
}

pub fn read_frame(r: &mut impl Read) -> io::Result<(u8, Vec<u8>)> {
    let mut head = [0u8; 3];
    r.read_exact(&mut head)?;
    let len = u16::from_le_bytes([head[1], head[2]]) as usize;
    if len > MAX_PAYLOAD {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;
    Ok((head[0], payload))
}

/// Constant-time comparison, so the token check leaks nothing through timing.
pub fn token_matches(expected: &[u8], got: &[u8]) -> bool {
    expected.len() == got.len()
        && expected
            .iter()
            .zip(got)
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_round_trip() {
        let mut buf = Vec::new();
        write_frame(&mut buf, PAD_REPORT, &[1, 2, 3]).unwrap();
        assert_eq!(buf, [PAD_REPORT, 3, 0, 1, 2, 3]);
        assert_eq!(
            read_frame(&mut &buf[..]).unwrap(),
            (PAD_REPORT, vec![1, 2, 3])
        );
    }

    #[test]
    fn token_comparison() {
        assert!(token_matches(b"abc", b"abc"));
        assert!(!token_matches(b"abc", b"abd"));
        assert!(!token_matches(b"abc", b"ab"));
    }
}
