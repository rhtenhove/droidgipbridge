//! Shared, platform-independent pieces of droidgipbridge.
//!
//! - [`gip`]: the Gaming Input Protocol spoken by Xbox One / Series pads and
//!   their third-party clones (8BitDo, PowerA, PDP) over USB.
//! - [`vpad`]: the virtual gamepad the helper creates through `/dev/uinput`.
//! - [`wire`]: the small framed protocol between the app and the helper.
//!
//! Everything here is pure data handling, so it is unit-tested on the host.

pub mod gip;
pub mod vpad;
pub mod wire;
