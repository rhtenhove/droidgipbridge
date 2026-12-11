//! GIP (Gaming Input Protocol) framing and the messages droidgipbridge uses.
//!
//! Wire header: `command, options, sequence, length (LEB128 varint)`, padded to
//! an even length by setting the continuation bit on the last length byte and
//! appending `0x00` (as xone does). Options: bits 0-3 client id, `0x10` ACK
//! requested, `0x20` internal (system) message, `0x40` chunk start, `0x80`
//! chunk.
//!
//! References: the Linux `xpad` driver, the xone driver, Microsoft's
//! MS-GIPUSB specification, and captures of the 8BitDo Ultimate 3 for Xbox.

use std::sync::atomic::{AtomicU8, Ordering};

pub const CMD_ACKNOWLEDGE: u8 = 0x01;
pub const CMD_ANNOUNCE: u8 = 0x02;
pub const CMD_STATUS: u8 = 0x03;
pub const CMD_IDENTIFY: u8 = 0x04;
pub const CMD_POWER: u8 = 0x05;
pub const CMD_GUIDE_BUTTON: u8 = 0x07;
pub const CMD_AUDIO_CONTROL: u8 = 0x08;
pub const CMD_RUMBLE: u8 = 0x09;
pub const CMD_INPUT: u8 = 0x20;
pub const CMD_AUDIO_SAMPLES: u8 = 0x60;

pub const OPT_ACK: u8 = 0x10;
pub const OPT_INTERNAL: u8 = 0x20;
pub const OPT_CHUNK_START: u8 = 0x40;
pub const OPT_CHUNK: u8 = 0x80;

pub const POWER_ON: u8 = 0x00;

/// AUDIO_CONTROL sub-command that sets the sample format of both directions.
pub const AUDIO_CONTROL_FORMAT: u8 = 0x02;
/// Format code for 48 kHz, 16-bit, stereo.
pub const AUDIO_FORMAT_48K_STEREO: u8 = 0x10;
/// AUDIO_CONTROL sub-command for the headset volume: reported by the pad (on
/// a plug change and when its audio path powers on) and set by the host.
pub const AUDIO_CONTROL_VOLUME: u8 = 0x03;
/// Volume "mute" byte: the jack is live (unmuted). The pad reports it only
/// while headphones are plugged in.
pub const AUDIO_UNMUTED: u8 = 0x04;
/// One AUDIO_SAMPLES frame carries 1 ms: 48 frames x 2 channels x 2 bytes.
pub const AUDIO_FRAME_BYTES: usize = 192;

/// A parsed GIP message. `payload` borrows from the received buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Message<'a> {
    pub command: u8,
    pub options: u8,
    pub sequence: u8,
    pub payload: &'a [u8],
}

impl Message<'_> {
    pub fn client(&self) -> u8 {
        self.options & 0x0F
    }

    pub fn wants_ack(&self) -> bool {
        self.options & OPT_ACK != 0
    }
}

fn varint(mut n: usize, out: &mut Vec<u8>) {
    while n > 0x7F {
        out.push((n as u8 & 0x7F) | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

/// Encode a header for a payload of `length` bytes.
pub fn header(command: u8, options: u8, sequence: u8, length: usize) -> Vec<u8> {
    let mut out = vec![command, options, sequence];
    varint(length, &mut out);
    if out.len() % 2 == 1 {
        *out.last_mut().unwrap() |= 0x80;
        out.push(0x00);
    }
    out
}

/// Encode a complete, unchunked message.
pub fn encode(command: u8, options: u8, sequence: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = header(command, options, sequence, payload.len());
    out.extend_from_slice(payload);
    out
}

/// Parse one message from a USB transfer. Chunked messages are returned with
/// their raw remainder as payload; droidgipbridge does not reassemble them.
pub fn parse(buf: &[u8]) -> Option<Message<'_>> {
    if buf.len() < 4 {
        return None;
    }
    let (command, options, sequence) = (buf[0], buf[1], buf[2]);
    let mut pos = 3;
    let mut length = 0usize;
    let mut shift = 0;
    loop {
        let b = *buf.get(pos)?;
        pos += 1;
        length |= ((b & 0x7F) as usize) << shift;
        shift += 7;
        if b & 0x80 == 0 {
            break;
        }
        if shift > 21 {
            return None;
        }
    }
    let end = (pos + length).min(buf.len());
    Some(Message {
        command,
        options,
        sequence,
        payload: &buf[pos..end],
    })
}

/// Sequence counter for messages we send: 1..=255, never 0. Shared by the
/// threads that send to the pad.
#[derive(Debug, Default)]
pub struct Sequence(AtomicU8);

impl Sequence {
    pub fn advance(&self) -> u8 {
        let next = |s: u8| if s == 255 { 1 } else { s + 1 };
        let prev = self
            .0
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |s| Some(next(s)))
            .expect("the update always succeeds");
        next(prev)
    }
}

/// `09 00 seq 09 00 0f 00 00 <strong> <weak> ff 00 ff`: run the two main
/// motors (0-127 each; both 0 stops them) until told otherwise, as xpad does.
/// The trigger motors stay off.
pub fn rumble(client: u8, seq: u8, strong: u8, weak: u8) -> Vec<u8> {
    encode(
        CMD_RUMBLE,
        client,
        seq,
        &[0x00, 0x0f, 0x00, 0x00, strong, weak, 0xff, 0x00, 0xff],
    )
}

/// GIP power modes (as named in xone).
pub const POWER_SLEEP: u8 = 0x01;
pub const POWER_OFF: u8 = 0x04;
pub const POWER_RESET: u8 = 0x07;

/// `05 20 seq 01 <mode>`: set the pad's power mode.
pub fn power(client: u8, seq: u8, mode: u8) -> Vec<u8> {
    encode(CMD_POWER, client | OPT_INTERNAL, seq, &[mode])
}

/// The host's acknowledgement of `msg` (which had [`OPT_ACK`] set).
pub fn ack(client: u8, msg: &Message) -> Vec<u8> {
    let len = msg.payload.len() as u16;
    let mut body = vec![0x00, msg.command, client | OPT_INTERNAL];
    body.extend_from_slice(&len.to_le_bytes());
    body.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);
    encode(CMD_ACKNOWLEDGE, client | OPT_INTERNAL, msg.sequence, &body)
}

/// `05 20 <seq> 01 00`: switches the pad on so it starts sending input.
pub fn power_on(client: u8, seq: u8) -> Vec<u8> {
    encode(CMD_POWER, client | OPT_INTERNAL, seq, &[POWER_ON])
}

/// `08 20 <seq> 03 02 10 10`: headset audio as 48 kHz stereo in both
/// directions. Sent before [`power_on`], which then wakes the audio path.
pub fn audio_format(client: u8, seq: u8) -> Vec<u8> {
    encode(
        CMD_AUDIO_CONTROL,
        client | OPT_INTERNAL,
        seq,
        &[
            AUDIO_CONTROL_FORMAT,
            AUDIO_FORMAT_48K_STEREO,
            AUDIO_FORMAT_48K_STEREO,
        ],
    )
}

/// Header of one isochronous AUDIO_SAMPLES packet (`60 20 <seq> c0 81 00`),
/// followed on the wire by [`AUDIO_FRAME_BYTES`] of S16LE PCM. The audio
/// stream counts its own sequence numbers.
pub fn audio_samples_header(client: u8, seq: u8) -> Vec<u8> {
    header(
        CMD_AUDIO_SAMPLES,
        client | OPT_INTERNAL,
        seq,
        AUDIO_FRAME_BYTES,
    )
}

/// A headset volume report: `03 <mute> <out> <chat> <in> ..`, levels 0-100
/// (the pad sets bit 7 on each byte it reports).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeadsetVolume {
    /// Headphones are plugged in (the jack is unmuted).
    pub plugged: bool,
    pub out: u8,
    pub chat: u8,
    pub input: u8,
}

/// The headset volume report in an AUDIO_CONTROL payload, if it is one.
/// 8BitDo Ultimate 3: `03 84 c6 b2 e4 80 00 00` is plugged in, output 70,
/// chat 50, microphone 100; `03 80 ..` is unplugged.
pub fn parse_headset(payload: &[u8]) -> Option<HeadsetVolume> {
    match payload {
        [AUDIO_CONTROL_VOLUME, mute, out, chat, input, ..] => Some(HeadsetVolume {
            plugged: mute & AUDIO_UNMUTED != 0,
            out: out & 0x7f,
            chat: chat & 0x7f,
            input: input & 0x7f,
        }),
        _ => None,
    }
}

/// `08 2<c> <seq> 08 03 04 <out> <chat> <in> 00 00 00`: set the headset
/// levels (0-100), jack unmuted. Addressed to the headset's client, which is
/// not the pad's own (the 8BitDo's headset is client 1).
pub fn audio_volume(client: u8, seq: u8, out: u8, chat: u8, input: u8) -> Vec<u8> {
    encode(
        CMD_AUDIO_CONTROL,
        client | OPT_INTERNAL,
        seq,
        &[
            AUDIO_CONTROL_VOLUME,
            AUDIO_UNMUTED,
            out,
            chat,
            input,
            0,
            0,
            0,
        ],
    )
}

/// Decoded state of a standard GIP input report (command 0x20).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Input {
    pub buttons: Buttons,
    /// 0..=1023
    pub left_trigger: u16,
    /// 0..=1023
    pub right_trigger: u16,
    /// Stick axes as sent: positive X is right, positive Y is up.
    pub left_x: i16,
    pub left_y: i16,
    pub right_x: i16,
    pub right_y: i16,
}

/// Button bits, laid out as in the first two bytes of the GIP input report.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Buttons(pub u16);

impl Buttons {
    pub const MENU: u16 = 1 << 2;
    pub const VIEW: u16 = 1 << 3;
    pub const A: u16 = 1 << 4;
    pub const B: u16 = 1 << 5;
    pub const X: u16 = 1 << 6;
    pub const Y: u16 = 1 << 7;
    pub const DPAD_UP: u16 = 1 << 8;
    pub const DPAD_DOWN: u16 = 1 << 9;
    pub const DPAD_LEFT: u16 = 1 << 10;
    pub const DPAD_RIGHT: u16 = 1 << 11;
    pub const LB: u16 = 1 << 12;
    pub const RB: u16 = 1 << 13;
    pub const LEFT_STICK: u16 = 1 << 14;
    pub const RIGHT_STICK: u16 = 1 << 15;

    pub fn has(self, bit: u16) -> bool {
        self.0 & bit != 0
    }
}

/// Decode the payload of a command 0x20 input report.
pub fn parse_input(payload: &[u8]) -> Option<Input> {
    if payload.len() < 14 {
        return None;
    }
    let u16_at = |i: usize| u16::from_le_bytes([payload[i], payload[i + 1]]);
    let i16_at = |i: usize| i16::from_le_bytes([payload[i], payload[i + 1]]);
    Some(Input {
        buttons: Buttons(u16_at(0)),
        left_trigger: u16_at(2).min(1023),
        right_trigger: u16_at(4).min(1023),
        left_x: i16_at(6),
        left_y: i16_at(8),
        right_x: i16_at(10),
        right_y: i16_at(12),
    })
}

/// Whether a guide-button message (command 0x07) reports the button down.
pub fn parse_guide(payload: &[u8]) -> Option<bool> {
    payload.first().map(|b| b & 0x01 != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        s.split_whitespace()
            .map(|b| u8::from_str_radix(b, 16).unwrap())
            .collect()
    }

    #[test]
    fn headers_match_known_wire_bytes() {
        // 8BitDo Ultimate 3 on Windows (capture app-test-mode.pcap) and the
        // audio bring-up proven with gip-tone.
        assert_eq!(power_on(0, 5)[..4], hex("05 20 05 01")[..]);
        assert_eq!(audio_format(0, 1), hex("08 20 01 03 02 10 10"));
        assert_eq!(audio_samples_header(0, 7), hex("60 20 07 c0 81 00"));
    }

    #[test]
    fn headset_volume_from_capture() {
        let v = parse_headset(&hex("03 84 c6 b2 e4 80 00 00")).unwrap();
        assert_eq!((v.plugged, v.out, v.chat, v.input), (true, 70, 50, 100));
        assert!(
            !parse_headset(&hex("03 80 c6 b2 e4 80 00 00"))
                .unwrap()
                .plugged
        );
        // The echo of our FORMAT request is not a volume report.
        assert_eq!(parse_headset(&hex("02 10 10")), None);
    }

    #[test]
    fn rumble_and_power_off_bytes() {
        assert_eq!(
            rumble(0, 7, 96, 32),
            hex("09 00 07 09 00 0f 00 00 60 20 ff 00 ff")
        );
        assert_eq!(power(0, 8, POWER_OFF), hex("05 20 08 01 04"));
    }

    #[test]
    fn volume_command_bytes() {
        assert_eq!(
            audio_volume(1, 5, 100, 50, 100),
            hex("08 21 05 08 03 04 64 32 64 00 00 00")
        );
    }

    #[test]
    fn parse_round_trips_padded_header() {
        let mut pkt = header(CMD_AUDIO_SAMPLES, 0x20, 9, 192);
        pkt.extend(std::iter::repeat_n(0xAB, 192));
        let m = parse(&pkt).unwrap();
        assert_eq!(
            (m.command, m.sequence, m.payload.len()),
            (CMD_AUDIO_SAMPLES, 9, 192)
        );
    }

    #[test]
    fn parses_status_from_capture() {
        let pkt = hex("03 20 03 04 8b 00 00 00");
        let m = parse(&pkt).unwrap();
        assert_eq!(
            (m.command, m.client(), m.payload),
            (CMD_STATUS, 0, &hex("8b 00 00 00")[..])
        );
    }

    #[test]
    fn ack_for_guide_matches_xpad() {
        // xpad's hard-coded guide ACK: 01 20 <seq> 09 00 07 20 02 00 00 00 00 00
        let pkt = hex("07 30 0b 02 01 5b");
        let m = parse(&pkt).unwrap();
        assert!(m.wants_ack());
        assert_eq!(ack(0, &m), hex("01 20 0b 09 00 07 20 02 00 00 00 00 00"));
        assert_eq!(parse_guide(m.payload), Some(true));
    }

    #[test]
    fn decodes_input_report() {
        // A pressed, LB, left trigger full, left stick full up.
        let mut payload = vec![0u8; 32];
        payload[0] = 0x10;
        payload[1] = 0x10;
        payload[2..4].copy_from_slice(&1023u16.to_le_bytes());
        payload[8..10].copy_from_slice(&32767i16.to_le_bytes());
        let pkt = encode(CMD_INPUT, 0x00, 3, &payload);
        let input = parse_input(parse(&pkt).unwrap().payload).unwrap();
        assert!(input.buttons.has(Buttons::A) && input.buttons.has(Buttons::LB));
        assert!(!input.buttons.has(Buttons::B));
        assert_eq!((input.left_trigger, input.left_y), (1023, 32767));
    }

    #[test]
    fn sequence_skips_zero() {
        let s = Sequence(AtomicU8::new(254));
        assert_eq!([s.advance(), s.advance(), s.advance()], [255, 1, 2]);
    }
}
