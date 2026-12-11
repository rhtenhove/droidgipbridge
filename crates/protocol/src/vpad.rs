//! The virtual gamepad the helper creates through `/dev/uhid`.
//!
//! Identity: Microsoft Xbox 360 pad (`045e:028e`) on the USB bus. Android then
//! applies its stock `Vendor_045e_Product_028e.kl` layout and marks the device
//! external, which is what Amazon Luna requires before it accepts a pad.
//!
//! The report descriptor and the 15-byte report layout are ported from scrcpy
//! (app/src/hid/hid_gamepad.c, Apache-2.0; see NOTICE). Keeping them identical
//! keeps the button mapping that is known to work on Android.

use crate::gip;

pub const VENDOR: u32 = 0x045E;
pub const PRODUCT: u32 = 0x028E;
pub const NAME: &str = "Microsoft X-Box 360 Pad";
/// `BUS_USB` from linux/input.h.
pub const BUS: u16 = 0x03;

pub const REPORT_SIZE: usize = 15;

#[rustfmt::skip]
pub const REPORT_DESCRIPTOR: &[u8] = &[
    0x05, 0x01,                   // Usage Page (Generic Desktop)
    0x09, 0x05,                   // Usage (Gamepad)
    0xA1, 0x01,                   // Collection (Application)
    0xA1, 0x00,                   //   Collection (Physical)
    0x05, 0x01,                   //     Usage Page (Generic Desktop)
    0x09, 0x30,                   //     Usage (X)   left stick x
    0x09, 0x31,                   //     Usage (Y)   left stick y
    0x09, 0x33,                   //     Usage (Rx)  right stick x
    0x09, 0x34,                   //     Usage (Ry)  right stick y
    0x15, 0x00,                   //     Logical Minimum (0)
    0x27, 0xFF, 0xFF, 0x00, 0x00, //     Logical Maximum (65535)
    0x75, 0x10,                   //     Report Size (16)
    0x95, 0x04,                   //     Report Count (4)
    0x81, 0x02,                   //     Input (Data, Variable, Absolute)
    0x05, 0x01,                   //     Usage Page (Generic Desktop)
    0x09, 0x32,                   //     Usage (Z)   left trigger
    0x09, 0x35,                   //     Usage (Rz)  right trigger
    0x15, 0x00,                   //     Logical Minimum (0)
    0x26, 0xFF, 0x7F,             //     Logical Maximum (32767)
    0x75, 0x10,                   //     Report Size (16)
    0x95, 0x02,                   //     Report Count (2)
    0x81, 0x02,                   //     Input (Data, Variable, Absolute)
    0x05, 0x09,                   //     Usage Page (Buttons)
    0x19, 0x01,                   //     Usage Minimum (1)
    0x29, 0x10,                   //     Usage Maximum (16)
    0x15, 0x00,                   //     Logical Minimum (0)
    0x25, 0x01,                   //     Logical Maximum (1)
    0x95, 0x10,                   //     Report Count (16)
    0x75, 0x01,                   //     Report Size (1)
    0x81, 0x02,                   //     Input (Data, Variable, Absolute)
    0x05, 0x01,                   //     Usage Page (Generic Desktop)
    0x09, 0x39,                   //     Usage (Hat switch)
    0x15, 0x01,                   //     Logical Minimum (1)
    0x25, 0x08,                   //     Logical Maximum (8)
    0x75, 0x04,                   //     Report Size (4)
    0x95, 0x01,                   //     Report Count (1)
    0x81, 0x42,                   //     Input (Data, Variable, Null State)
    0xC0,                         //   End Collection
    0xC0,                         // End Collection
];

// Button bits in report bytes 12-13 (scrcpy's sc_hid_gamepad_get_button_id).
const SOUTH: u16 = 0x0001;
const EAST: u16 = 0x0002;
const WEST: u16 = 0x0008;
const NORTH: u16 = 0x0010;
const LEFT_SHOULDER: u16 = 0x0040;
const RIGHT_SHOULDER: u16 = 0x0080;
const BACK: u16 = 0x0400;
const START: u16 = 0x0800;
const GUIDE: u16 = 0x1000;
const LEFT_STICK: u16 = 0x2000;
const RIGHT_STICK: u16 = 0x4000;

/// Hat switch value: 0 centred, 1 up, then clockwise to 8 up-left.
fn hat(up: bool, down: bool, left: bool, right: bool) -> u8 {
    match (up, down, left, right) {
        (true, _, true, _) => 8,
        (true, _, _, true) => 2,
        (true, _, _, _) => 1,
        (_, true, true, _) => 6,
        (_, true, _, true) => 4,
        (_, true, _, _) => 5,
        (_, _, true, _) => 7,
        (_, _, _, true) => 3,
        _ => 0,
    }
}

/// Signed axis (positive = right/down) to the descriptor's 0..=65535 range.
fn axis(v: i32) -> u16 {
    (v.clamp(-32768, 32767) + 0x8000) as u16
}

/// Build the 15-byte HID report for a GIP input state plus the guide button.
pub fn report(input: &gip::Input, guide: bool) -> [u8; REPORT_SIZE] {
    use gip::Buttons as B;
    let b = input.buttons;
    let map = [
        (B::A, SOUTH),
        (B::B, EAST),
        (B::X, WEST),
        (B::Y, NORTH),
        (B::LB, LEFT_SHOULDER),
        (B::RB, RIGHT_SHOULDER),
        (B::VIEW, BACK),
        (B::MENU, START),
        (B::LEFT_STICK, LEFT_STICK),
        (B::RIGHT_STICK, RIGHT_STICK),
    ];
    let mut buttons = map
        .iter()
        .filter(|(g, _)| b.has(*g))
        .fold(0u16, |acc, (_, h)| acc | h);
    if guide {
        buttons |= GUIDE;
    }
    let trigger = |t: u16| (t as u32 * 32767 / 1023) as u16;

    let mut r = [0u8; REPORT_SIZE];
    // GIP sticks are positive-up; the HID report (like SDL) is positive-down.
    r[0..2].copy_from_slice(&axis(input.left_x as i32).to_le_bytes());
    r[2..4].copy_from_slice(&axis(-(input.left_y as i32)).to_le_bytes());
    r[4..6].copy_from_slice(&axis(input.right_x as i32).to_le_bytes());
    r[6..8].copy_from_slice(&axis(-(input.right_y as i32)).to_le_bytes());
    r[8..10].copy_from_slice(&trigger(input.left_trigger).to_le_bytes());
    r[10..12].copy_from_slice(&trigger(input.right_trigger).to_le_bytes());
    r[12..14].copy_from_slice(&buttons.to_le_bytes());
    r[14] = hat(
        b.has(B::DPAD_UP),
        b.has(B::DPAD_DOWN),
        b.has(B::DPAD_LEFT),
        b.has(B::DPAD_RIGHT),
    );
    r
}

/// The report for a pad at rest (sticks centred, nothing pressed).
pub fn neutral_report() -> [u8; REPORT_SIZE] {
    report(&gip::Input::default(), false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gip::{Buttons, Input};

    #[test]
    fn neutral_is_centred() {
        let r = neutral_report();
        assert_eq!(&r[0..8], &[0x00, 0x80, 0x00, 0x80, 0x00, 0x80, 0x00, 0x80]);
        assert_eq!(&r[8..], &[0; 7]);
    }

    #[test]
    fn maps_buttons_triggers_and_stick_direction() {
        let input = Input {
            buttons: Buttons(Buttons::A | Buttons::MENU | Buttons::DPAD_UP | Buttons::DPAD_RIGHT),
            right_trigger: 1023,
            left_y: 32767, // full up
            ..Default::default()
        };
        let r = report(&input, true);
        assert_eq!(u16::from_le_bytes([r[12], r[13]]), SOUTH | START | GUIDE);
        assert_eq!(r[14], 2); // up-right
        assert_eq!(u16::from_le_bytes([r[10], r[11]]), 32767);
        assert_eq!(u16::from_le_bytes([r[2], r[3]]), 1); // up = near 0
    }

    #[test]
    fn extreme_down_does_not_overflow() {
        let input = Input {
            left_y: i16::MIN,
            ..Default::default()
        };
        assert_eq!(
            u16::from_le_bytes(report(&input, false)[2..4].try_into().unwrap()),
            65535
        );
    }
}
