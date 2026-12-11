# droidgipbridge

Use an Xbox-protocol (GIP) USB controller or wireless dongle on an Android
device that does not support it, without root, and make it show up as a
standard Microsoft Xbox 360 pad that games and streaming apps accept.

Written for an NVIDIA Shield TV (Android 11) with an 8BitDo Ultimate 3-mode
for Xbox on its 2.4 GHz dongle, playing Amazon Luna. Any device that speaks
GIP over USB (USB interface class 255, subclass 71, protocol 208) should work.

**Status:** controller input works: tested on a Shield TV (Android 11) with
the 8BitDo receiver, in Amazon Luna. Headphone-jack audio is planned (see
[Roadmap](#roadmap)).

## Why

- Older Android kernels (the Shield runs Linux 4.9) only know the Xbox USB IDs
  of their time, so a newer GIP pad is never switched on.
- Even when a pad works, some apps only accept pads they recognise. Amazon
  Luna, for example, ignores controllers whose vendor/product ID is not in its
  table, and ignores pads Android does not mark as external.

## How it works

```
 controller ──2.4G/USB──▶ app (USB host API) ──127.0.0.1──▶ helper ──/dev/uhid──▶ Android input
                           crates/bridge                    crates/helper        "Microsoft X-Box 360 Pad"
                           GIP: power on, read,                                  045e:028e, USB bus,
                           acknowledge                                           external
```

Android splits the two privileges this needs:

- **Opening a USB device** needs an app and the user's permission. The app
  (`android/`, a thin Java shell around `crates/bridge`) finds any GIP device,
  claims its interface and drives the protocol from Rust on the usbfs file
  descriptor Android hands it.
- **Creating an input device** needs `/dev/uhid`, which only system processes
  and the shell user (uid 2000) may open. The helper (`crates/helper`) runs as
  the shell user, started through adb, and turns the app's reports into a
  virtual pad.

The virtual pad copies scrcpy's HID gamepad (identity `045e:028e`, report
descriptor and layout), but on the USB bus instead of the virtual bus, so
Android applies its stock Xbox 360 key layout and treats the pad as external.

Some receivers (8BitDo's, at least) first enumerate in Xbox 360 mode
(`2dc8:2053`) and only switch to GIP (`2dc8:2072`) once the host greets them
the way the Windows and newer Linux Xbox 360 drivers do: a vendor control
request (`0xC1`, request `0x01`, value `0x0100`) and an LED command. Older
Android kernels never send it, so the controller blinks and switches off. The
app sends that greeting to 8BitDo devices in Xbox 360 mode and then bridges
the GIP device that replaces it. Android asks for USB permission for each of
the two identities once.

`crates/protocol` holds the platform-independent parts (GIP framing, the HID
report, the app/helper link) and is unit-tested on any host.

## Build

Needs Rust with the `aarch64-linux-android` target,
[cargo-ndk](https://github.com/bbqsrc/cargo-ndk), an Android SDK with the NDK
(`ANDROID_HOME`, default `~/Android/Sdk`) and a JDK 17+.

```sh
cargo test          # protocol tests, on the host
scripts/build       # helper binary + debug APK
```

## Install and run

```sh
adb connect <device-ip>:5555        # network debugging on the device
scripts/deploy <device-ip>:5555     # install or update, then start the helper
```

Then plug the controller or receiver into the device. Android offers to open
droidgipbridge; tick "always" so the USB permission sticks. The app's screen
and `adb logcat -s droidgipbridge` show the status.

The helper does not survive a reboot of the device: only adb can start it.
Everything it needs stays in `/data/local/tmp/droidgipbridge/`, so after a
reboot one idempotent command brings it back:

```sh
adb -s <device-ip>:5555 shell sh /data/local/tmp/droidgipbridge/droidgipbridge.sh ensure
```

It starts the helper only when it is not running and prints one status line,
`droidgipbridge: <running|started|failed> helper=<pid> pad=<0|1>`, where
`pad=1` means a controller is connected and bridged. That makes it easy to run
from anything with adb access on a timer, such as Home Assistant's Android
Debug Bridge integration (`androidtv.adb_command`), and to track the state.
`restart`, `stop` and `status` do what they say.

## Security notes

- The helper listens on 127.0.0.1 only. Every connection must open with a
  random token, new at every helper start, because any app on the device can
  reach a localhost port.
- The token reaches the app through its service, which is exported but guarded
  by `android.permission.DUMP`: the shell user holds it, ordinary apps cannot.
- The app's `INTERNET` permission exists only for that localhost connection.

## Roadmap

1. Controller input over USB (this release).
2. Audio to the controller's 3.5 mm jack: GIP audio bring-up and isochronous
   streaming. The sequence is proven on Linux with libusb (48 kHz stereo,
   `AUDIO_CONTROL` format then `POWER ON`, one framed packet per millisecond).
3. The device's audio output captured by the helper (as scrcpy does) and sent
   to the jack.
4. Rumble (uhid OUTPUT events to GIP command 0x09) and the extra buttons.

## Credits

- [scrcpy](https://github.com/Genymobile/scrcpy): the HID gamepad descriptor
  and report layout (Apache-2.0, see [NOTICE](NOTICE)), and the shell-user
  helper approach.
- The Linux `xpad` and [xone](https://github.com/medusalix/xone) drivers, and
  Microsoft's MS-GIPUSB specification: GIP protocol details.
- [wolverine-linux](https://github.com/salaroli/wolverine-linux): notes on the
  GIP headset audio bring-up.
- [GhostPad](https://github.com/Foxnet-Lab/GhostPad): the idea of a rootless
  uhid pad fed by an app.

## License

MIT or Apache-2.0, at your option.
