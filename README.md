# droidgipbridge

Use an Xbox-protocol (GIP) USB controller or wireless dongle on an Android
device that does not support it, without root, and make it show up as a
standard Microsoft Xbox 360 pad that games and streaming apps accept.

Written for an NVIDIA Shield TV (Android 11) with an 8BitDo Ultimate 3-mode
for Xbox on its 2.4 GHz dongle, playing Amazon Luna. Any device that speaks
GIP over USB (USB interface class 255, subclass 71, protocol 208) should work.

**Status:** works on a Shield TV (Android 11) with the 8BitDo receiver, in
Amazon Luna: controller input, rumble, the device's sound in headphones
plugged into the controller's 3.5 mm jack, and the controller switching off
when the device goes to sleep.

## Why

- Older Android kernels (the Shield runs Linux 4.9) only know the Xbox USB IDs
  of their time, so a newer GIP pad is never switched on.
- Even when a pad works, some apps only accept pads they recognise. Amazon
  Luna, for example, ignores controllers whose vendor/product ID is not in its
  table, and ignores pads Android does not mark as external.

## How it works

```
 controller ◀─2.4G/USB─▶ app (USB host API) ◀─127.0.0.1─▶ helper ◀─/dev/uinput─▶ Android input
                           crates/bridge                    crates/helper          "Microsoft X-Box 360 Pad"
                           GIP: power, input,                                      045e:028e, USB bus,
                           rumble, audio                                           external, rumble
```

Android splits the two privileges this needs:

- **Opening a USB device** needs an app and the user's permission. The app
  (`android/`, a thin Java shell around `crates/bridge`) finds any GIP device,
  claims its interface and drives the protocol from Rust on the usbfs file
  descriptor Android hands it.
- **Creating an input device** needs `/dev/uinput` (or `/dev/uhid`), which
  only system processes and the shell user (uid 2000, group `uhid`) may open.
  The helper (`crates/helper`) runs as the shell user, started through adb,
  and turns the app's reports into a virtual pad.

The virtual pad is a uinput device that looks like Linux's xpad driver
handling a wired Xbox 360 pad: identity `045e:028e` on the USB bus, xpad's
key and axis codes. Android then applies its stock Xbox 360 key layout (which
was written for xpad) and treats the pad as external.

The pad also offers `FF_RUMBLE`, which is how Android vibrates a gamepad
(`InputDevice.getVibrator()`; Amazon Luna uses it). Android uploads and plays
the effect on the input device; uinput hands both to the helper, which tells
the app, which sends GIP rumble (command `0x09`) to the controller. A uhid pad
under the kernel's generic HID driver cannot offer force feedback, which is
why this is uinput. On Android 11 rumble is on or off for a duration at a fixed
strength; variable strength arrived in Android 12.

The helper creates the pad once and keeps it until it exits; when the
controller goes away the pad only returns to rest. On a Shield TV (Linux
4.9.141-tegra), removing a pad that had rumbled locked the whole device up
(watchdog hard lockup) every time, whether through `UI_DEV_DESTROY` or by
closing the uinput file. Android keeps its uploaded effect until it closes the
input device, and the erase that removal triggers runs into an old uinput bug
(compare Linux 4.13's "Input: uinput - avoid FF flush when destroying
device"). So `scripts/deploy` never stops a running helper: a new helper binary
runs from the next reboot.

When the device goes to sleep (screen off), the app sets the controller's GIP
power mode to sleep (`0x01`), and the controller switches off as it would
with a console. The 8BitDo restarts and reconnects on power mode "off"
(`0x04`), so that one is not used.

Some receivers (8BitDo's, at least) first enumerate in Xbox 360 mode
(`2dc8:2053`) and only switch to GIP (`2dc8:2072`) once the host greets them
the way the Windows and newer Linux Xbox 360 drivers do: a vendor control
request (`0xC1`, request `0x01`, value `0x0100`) and an LED command. Older
Android kernels never send it, so the controller blinks and switches off. The
app sends that greeting to 8BitDo devices in Xbox 360 mode and then bridges
the GIP device that replaces it. Android asks for USB permission for each of
the two identities once.

### Headphones on the controller

Plug headphones into the controller's jack and the device's sound moves there;
unplug them and it plays on the device again, as on an Xbox. The pad reports
the plug in its headset volume report (GIP `AUDIO_CONTROL` `03 84 ..` in,
`03 80 ..` out, then the output, chat and microphone levels). The 8BitDo
starts its jack at 70 % and has no volume buttons, so on plug-in the app sets
the output to 100 % (as Linux's xone driver does); the device's own volume
control applies on top. While
headphones are in, the helper records the device's output with
`REMOTE_SUBMIX`, which needs `CAPTURE_AUDIO_OUTPUT`: the shell user holds it,
apps cannot get it. The recorder is a small Java class in the APK
(`Capture.java`) that the helper runs as the shell user with `app_process`, as
scrcpy does; recording this source also silences the device's own speakers.
The app buffers the PCM briefly (about 30 ms, steering out the drift between
the two clocks a sample at a time) and streams it to the jack as isochronous
`AUDIO_SAMPLES` packets, one per millisecond, through usbfs ioctls (Android's
Java USB API has no isochronous transfers).

On Android 11 recording may only start while the recording uid has an
activity on screen, so the capture briefly opens the Shell app's heap-dump
activity and closes it again once recording runs: a dialog flashes for about
a quarter of a second when you plug the headphones in. Android 12 and later
don't need this.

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
scripts/deploy <device-ip>:5555     # install or update; starts the helper if not running
```

Then plug the controller or receiver into the device. Android offers to open
droidgipbridge; tick "always" so the USB permission sticks. Android applies
that choice only when a device is plugged in, so after a reboot with the
receiver already in place the device script grants the app access itself (the
shell user holds `MANAGE_USB`; `UsbGrant.java`). The app's screen and
`adb logcat -s droidgipbridge` show the status.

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
`status` only reports. `restart` and `stop` remove the virtual pad, which can
lock up the kernel if it has rumbled (see above): reboot the device instead.

## Security notes

- The helper listens on 127.0.0.1 only. Every connection must open with a
  random token, new at every helper start, because any app on the device can
  reach a localhost port.
- The token reaches the app through its service, which is exported but guarded
  by `android.permission.DUMP`: the shell user holds it, ordinary apps cannot.
- The app's `INTERNET` permission exists only for that localhost connection.

## Roadmap

Done: controller input; rumble; the device's sound in the controller's
headphone jack; switching the controller off when the device sleeps.

Test commands, all sent to the service
(`adb shell am start-foreground-service -n nl.rhtenhove.droidgipbridge/.BridgeService <extras>`):

- `--ei tone 3000 [--ei freq 440]`: a sine tone in the headphone jack.
- `--ei rumble 1000`: vibrate the virtual pad through Android's input device
  vibrator, as a game would.
- `--ei power <mode>`: set the controller's GIP power mode.
- `--ez stop true`: end the session cleanly (`scripts/deploy` does this before
  an update).

Next:

- The trigger rumble motors and the extra buttons.
- The headset microphone (the pad's isochronous IN endpoint already delivers
  data).
- The headphone state is only known once the pad reports it: when it powers
  its audio path (on connect) or the plug changes. After an app restart with
  the controller still on, re-plug once.

## Credits

- [scrcpy](https://github.com/Genymobile/scrcpy): the runtime set-up and
  Android 11 workaround for recording as the shell user (Apache-2.0, see
  [NOTICE](NOTICE)); also the shell-user helper approach.
- The Linux `xpad` and [xone](https://github.com/medusalix/xone) drivers, and
  Microsoft's MS-GIPUSB specification: GIP protocol details.
- [wolverine-linux](https://github.com/salaroli/wolverine-linux): notes on the
  GIP headset audio bring-up.
- [GhostPad](https://github.com/Foxnet-Lab/GhostPad): the idea of a rootless
  virtual pad fed by an app.

## License

MIT or Apache-2.0, at your option.
