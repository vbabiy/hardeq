# topping-peq-linux

Edit the Topping D90 III Discrete's built-in parametric EQ from Linux: a GTK4 window that writes to the DAC
over `/dev/hidraw` as you drag, with no drivers. The protocol was decoded from Topping Tune 1.16 on firmware 0.57;
see [PROTOCOL.md](PROTOCOL.md).

## Install

```sh
sudo cp udev/70-topping.rules /etc/udev/rules.d/ && sudo udevadm control --reload   # then replug the DAC
cd rust && cargo build --release
```

Run `rust/target/release/topping-peq [ParametricEQ.txt]`, or "Topping D90 PEQ" from the app launcher
(`~/.local/share/applications/topping-peq.desktop`). Needs gtk4 and libadwaita.

## Use

- Drag a band's dot: frequency and gain. Scroll: Q. Right-click: band on/off. Double-click: gain to 0 dB.
- Band strip: one column per band with type and FREQ / GAIN / WIDTH Q knobs (drag, scroll, double-click resets).
  Switched-off bands are faded.
- **EQ** switch: A/B with the EQ off; the preamp is kept so the volume stays comparable.
- **Preamp**: Auto keeps the curve's loudest point at 0 dB so boosts can't clip.
- **Compare**: overlay your headphones' measurement and a target; **Auto-fit** sets the bands to follow the target.
  Curves live in `~/.local/share/topping-peq/curves/{headphones,targets}/*.csv` (any `frequency,dB` CSV).
- **Presets** (`~/.config/topping-peq/presets`, plus `tunings/`), **History** with Ctrl+Z / Ctrl+Shift+Z.
- Background: live spectrum of what plays to the DAC (PipeWire monitor via `pw-record`), input meter in the header.

The EQ is kept in `~/.config/topping-peq/eq.txt` in AutoEQ / Equalizer APO format. Only changed values are written,
so a drag costs a few writes. Tests: `cd rust && cargo test`.

## Limits

- Writes are **live only**: saving into one of the DAC's 5 preset slots isn't decoded yet.
- PEQ must be on in the DAC itself, or it accepts writes and ignores them: hold the front power button while
  flipping the rear power switch on. The window's subtitle shows whether it is on.
- PEQ works up to 192 kHz (Topping Tune agrees); the window warns above that. Both channels get the same filters.
