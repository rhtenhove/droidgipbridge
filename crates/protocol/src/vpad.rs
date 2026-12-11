//! The virtual gamepad the helper creates through `/dev/uinput`.
//!
//! Identity: Microsoft Xbox 360 pad (`045e:028e`) on the USB bus, with the
//! event codes and ranges of Linux's xpad driver. Android then applies its
//! stock `Vendor_045e_Product_028e.kl` layout (written for xpad) and marks the
//! device external, which is what Amazon Luna requires before it accepts a
//! pad. A uinput device (unlike a uhid one under hid-generic) can also offer
//! `FF_RUMBLE`, which is how Android vibrates a gamepad.
//!
//! The app sends the pad state as a [`REPORT_SIZE`]-byte report (see
//! [`report`]); the helper decodes it and writes the evdev events.

use crate::gip;

pub const VENDOR: u16 = 0x045E;
pub const PRODUCT: u16 = 0x028E;
pub const NAME: &str = "Microsoft X-Box 360 Pad";
/// `BUS_USB` from linux/input.h.
pub const BUS: u16 = 0x03;
/// Shown by Android as the device's location; the device script looks for it.
pub const PHYS: &str = "droidgipbridge";

/// linux/input-event-codes.h
pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;
pub const EV_ABS: u16 = 0x03;
pub const EV_FF: u16 = 0x15;
pub const SYN_REPORT: u16 = 0;
pub const FF_RUMBLE: u16 = 0x50;

pub const BTN_A: u16 = 0x130;
pub const BTN_B: u16 = 0x131;
pub const BTN_X: u16 = 0x133;
pub const BTN_Y: u16 = 0x134;
pub const BTN_TL: u16 = 0x136;
pub const BTN_TR: u16 = 0x137;
pub const BTN_SELECT: u16 = 0x13a;
pub const BTN_START: u16 = 0x13b;
pub const BTN_MODE: u16 = 0x13c;
pub const BTN_THUMBL: u16 = 0x13d;
pub const BTN_THUMBR: u16 = 0x13e;

pub const ABS_X: u16 = 0x00;
pub const ABS_Y: u16 = 0x01;
pub const ABS_Z: u16 = 0x02;
pub const ABS_RX: u16 = 0x03;
pub const ABS_RY: u16 = 0x04;
pub const ABS_RZ: u16 = 0x05;
pub const ABS_HAT0X: u16 = 0x10;
pub const ABS_HAT0Y: u16 = 0x11;

/// The pad's keys; bit `i` of the report's button word is `KEYS[i]`.
pub const KEYS: [u16; 11] = [
    BTN_A, BTN_B, BTN_X, BTN_Y, BTN_TL, BTN_TR, BTN_SELECT, BTN_START, BTN_MODE, BTN_THUMBL,
    BTN_THUMBR,
];

/// An absolute axis: code, minimum, maximum, fuzz, flat (as xpad sets them,
/// with the Xbox One trigger range).
pub struct Axis {
    pub code: u16,
    pub min: i32,
    pub max: i32,
    pub fuzz: i32,
    pub flat: i32,
}

const fn stick(code: u16) -> Axis {
    Axis {
        code,
        min: -32768,
        max: 32767,
        fuzz: 16,
        flat: 128,
    }
}
const fn trigger(code: u16) -> Axis {
    Axis {
        code,
        min: 0,
        max: 1023,
        fuzz: 0,
        flat: 0,
    }
}
const fn hat(code: u16) -> Axis {
    Axis {
        code,
        min: -1,
        max: 1,
        fuzz: 0,
        flat: 0,
    }
}

/// The pad's axes, in report order.
pub const AXES: [Axis; 8] = [
    stick(ABS_X),
    stick(ABS_Y),
    stick(ABS_RX),
    stick(ABS_RY),
    trigger(ABS_Z),
    trigger(ABS_RZ),
    hat(ABS_HAT0X),
    hat(ABS_HAT0Y),
];

/// Report: button word (u16 LE) then the 8 axes as i16 LE, in [`AXES`] order.
pub const REPORT_SIZE: usize = 2 + 2 * AXES.len();

/// The pad state as the helper writes it: key states and axis values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct State {
    pub buttons: u16,
    pub axes: [i32; AXES.len()],
}

/// Build the report for a GIP input state plus the guide button.
pub fn report(input: &gip::Input, guide: bool) -> [u8; REPORT_SIZE] {
    use gip::Buttons as B;
    let b = input.buttons;
    let map = [
        (B::A, BTN_A),
        (B::B, BTN_B),
        (B::X, BTN_X),
        (B::Y, BTN_Y),
        (B::LB, BTN_TL),
        (B::RB, BTN_TR),
        (B::VIEW, BTN_SELECT),
        (B::MENU, BTN_START),
        (B::LEFT_STICK, BTN_THUMBL),
        (B::RIGHT_STICK, BTN_THUMBR),
    ];
    let bit = |key: u16| 1u16 << KEYS.iter().position(|&k| k == key).unwrap();
    let mut buttons = map
        .iter()
        .filter(|(g, _)| b.has(*g))
        .fold(0u16, |acc, (_, k)| acc | bit(*k));
    if guide {
        buttons |= bit(BTN_MODE);
    }
    let dir = |neg: bool, pos: bool| pos as i16 - neg as i16;
    // GIP sticks are positive-up; evdev (like xpad) is positive-down.
    let axes: [i16; AXES.len()] = [
        input.left_x,
        flip(input.left_y),
        input.right_x,
        flip(input.right_y),
        input.left_trigger.min(1023) as i16,
        input.right_trigger.min(1023) as i16,
        dir(b.has(B::DPAD_LEFT), b.has(B::DPAD_RIGHT)),
        dir(b.has(B::DPAD_UP), b.has(B::DPAD_DOWN)),
    ];
    let mut r = [0u8; REPORT_SIZE];
    r[0..2].copy_from_slice(&buttons.to_le_bytes());
    for (i, a) in axes.iter().enumerate() {
        r[2 + 2 * i..4 + 2 * i].copy_from_slice(&a.to_le_bytes());
    }
    r
}

/// Invert a stick axis: up (positive in GIP) becomes negative. `i16::MIN`
/// (full down) maps to the maximum.
fn flip(v: i16) -> i16 {
    v.checked_neg().unwrap_or(i16::MAX)
}

/// Decode a report; `None` if it has the wrong size.
pub fn decode(r: &[u8]) -> Option<State> {
    if r.len() != REPORT_SIZE {
        return None;
    }
    let mut s = State {
        buttons: u16::from_le_bytes([r[0], r[1]]),
        ..Default::default()
    };
    for (i, (v, a)) in s.axes.iter_mut().zip(AXES.iter()).enumerate() {
        let raw = i16::from_le_bytes([r[2 + 2 * i], r[3 + 2 * i]]) as i32;
        *v = raw.clamp(a.min, a.max);
    }
    Some(s)
}

/// The report for a pad at rest (sticks centred, nothing pressed).
pub fn neutral_report() -> [u8; REPORT_SIZE] {
    report(&gip::Input::default(), false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gip::{Buttons, Input};

    fn key(s: &State, k: u16) -> bool {
        s.buttons & (1 << KEYS.iter().position(|&x| x == k).unwrap()) != 0
    }

    #[test]
    fn neutral_is_centred() {
        assert_eq!(decode(&neutral_report()), Some(State::default()));
    }

    #[test]
    fn maps_buttons_triggers_and_stick_direction() {
        let input = Input {
            buttons: Buttons(Buttons::A | Buttons::MENU | Buttons::DPAD_UP | Buttons::DPAD_RIGHT),
            right_trigger: 1023,
            left_y: 32767, // full up
            ..Default::default()
        };
        let s = decode(&report(&input, true)).unwrap();
        assert!(key(&s, BTN_A) && key(&s, BTN_START) && key(&s, BTN_MODE));
        assert!(!key(&s, BTN_B) && !key(&s, BTN_SELECT));
        assert_eq!(s.axes[1], -32767); // up is negative
        assert_eq!(s.axes[5], 1023);
        assert_eq!((s.axes[6], s.axes[7]), (1, -1)); // right, up
    }

    #[test]
    fn extreme_down_does_not_overflow() {
        let input = Input {
            left_y: i16::MIN,
            ..Default::default()
        };
        assert_eq!(decode(&report(&input, false)).unwrap().axes[1], 32767);
    }

    #[test]
    fn wrong_size_is_rejected() {
        assert_eq!(decode(&[0; 3]), None);
    }
}
