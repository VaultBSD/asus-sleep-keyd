# asus-sleep-keyd

Suspend on the ASUS N-KEY sleep key (Fn+F11) on FreeBSD.

The `acpi_asus_kbd_hid` driver (`acpi-asus-wmi.ko`) maps N-KEY report `0x6c`
to `KEY_SLEEP` on the "N-KEY Device Keyboard" evdev device, but nothing
consumes it on FreeBSD. This daemon watches the evdev input devices and runs
`/usr/local/libexec/asus-s0ix-sleep` on a `KEY_SLEEP` press, which suspends
the machine through the `asus_s0ix` kernel module (s2idle).

A press that can also arrive as a wake event (queued USB HID report after
resume) is discarded for 3 seconds after the helper returns, so the wake
press cannot immediately re-suspend the machine.

## Build

```sh
cargo build --release
cargo test
```

## Install

```sh
install -m 755 target/release/asus-sleep-keyd /usr/local/sbin/
install -m 555 rc.d/asus_sleep_keyd /usr/local/etc/rc.d/
sysrc asus_sleep_keyd_enable=YES
service asus_sleep_keyd start
```

The companion helper `/usr/local/libexec/asus-s0ix-sleep` (see
`examples/asus-s0ix-sleep`) must be installed for the key to suspend.
Override it with `ASUS_SLEEP_KEYD_HELPER=/path/to/helper`.

## Debug

```sh
sudo asus-sleep-keyd --debug
```

Logs every key event and does not trigger the helper.
