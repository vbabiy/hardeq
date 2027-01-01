<p align="center"><img src="data/icons/hicolor/scalable/apps/io.github.vbabiy.HardEQ.svg" width="128" alt="HardEQ logo"></p>
<h1 align="center">HardEQ</h1>
<p align="center"><b>The EQ in your hardware.</b></p>

Edit the **Topping D90 III Discrete**'s built-in parametric EQ from Linux. It's a GTK4 / libadwaita window that
writes to the DAC over `/dev/hidraw` as you drag, with no extra drivers. The EQ runs inside the DAC, so it
applies to everything you play, at any volume, with no software DSP in the audio path.

![Dragging bands, hover-previewing presets and auto-fit](docs/demo.gif)

The protocol was decoded from Topping Tune 1.16 on firmware 0.57; see [PROTOCOL.md](PROTOCOL.md).
Not affiliated with Topping.

## Features

- **10 bands you can drag**: drag a dot for frequency and gain, scroll for Q, right-click for on/off,
  double-click to reset the gain. Each band also has a strip with a type menu and FREQ / GAIN / Q knobs.
- **Live**: each change reaches the DAC in a few milliseconds, and only the values that changed are sent.
- **Auto preamp** keeps the curve's loudest point at 0 dB, so boosts can't clip.
- **Compare and auto-fit**: overlay your headphones' measurement and a target curve. **Auto-fit** sets the
  bands to follow the target; hold the button to preview the result, click to apply.
  Headphone measurements download from [AutoEq](https://github.com/jaakkopasanen/AutoEq) (the **+** next to
  the headphones menu, searchable). The target menu shows only targets for the headphones' type (in-ear or
  over-ear), each with a line on what it sounds like and which measuring rig it's for.
- **Presets** per headphones: hover over one to hear it, click to keep it. Full **history** with
  Ctrl+Z / Ctrl+Shift+Z. Presets use the AutoEq / Equalizer APO `ParametricEQ.txt` format.
- **Live spectrum** of what's playing to the DAC (through PipeWire) behind the curve, and an input meter.
- **Warnings**: when sound isn't going to the DAC, with a button to switch to it, and when the sample rate is
  above 192 kHz, where the DAC's PEQ turns off.

## Install

Needs Rust, gtk4 and libadwaita (1.6+), plus PipeWire with `pw-record` and `pactl` for the spectrum and warnings.

```sh
# let your user open the DAC's HID interface, then unplug and replug the DAC
sudo cp udev/70-topping.rules /etc/udev/rules.d/ && sudo udevadm control --reload

cd rust && cargo build --release
./target/release/hardeq                 # or: hardeq path/to/ParametricEQ.txt
```

For an app-launcher entry, write `~/.local/share/applications/hardeq.desktop`:

```ini
[Desktop Entry]
Type=Application
Name=HardEQ
Exec=/path/to/hardeq/rust/target/release/hardeq
Icon=/path/to/hardeq/data/icons/hicolor/scalable/apps/io.github.vbabiy.HardEQ.svg
Categories=AudioVideo;Audio;
StartupWMClass=io.github.vbabiy.HardEQ
```

Tests: `cd rust && cargo test`.

## Clicks while changing the EQ? You need the driver fix

On stock Linux kernels, every EQ change makes the D90 III click. After each HID write the DAC sends a few bogus
clock-feedback values, and Linux's `snd-usb-audio` follows them; Windows and macOS ignore them. The fix is
[on its way upstream](https://lore.kernel.org/all/20270101-d90-feedback-v2-0-72a424a36c8a@gmail.com/); until it
lands, [snd-usb-d90-fix](https://github.com/vbabiy/snd-usb-d90-fix) has a DKMS package for 7.4 kernels, along with
the captures and analysis.

## Files

| What | Where |
|---|---|
| Current EQ | `~/.config/hardeq/eq.txt` |
| Presets | `~/.config/hardeq/presets/` (the repo's `tunings/` are copied in on first run) |
| Curves | `~/.local/share/hardeq/curves/{headphones,targets}/{in-ear,over-ear,any}/*.csv`, any `frequency,dB` CSV |
| HID log | `~/.local/state/hardeq/hid.log` |

## Limits

- Writes are **live only**: saving into one of the DAC's 5 preset slots isn't decoded yet. The DAC keeps the
  last EQ it was sent until it powers off; the app sends yours again when it starts.
- PEQ must be enabled on the DAC itself, or it accepts writes and ignores them: hold the front power button
  while switching the rear power switch on. The window's status line shows whether it's on.
- The PEQ works up to 192 kHz (Topping Tune says the same). Both channels get the same filters.
- Only the D90 III Discrete on firmware 0.57 has been tested. Other Topping DACs that use the same protocol are
  planned; if you have one, open an issue.

## License

MIT, see [LICENSE](LICENSE).
