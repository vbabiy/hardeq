# Topping D90 III Discrete PEQ protocol (fw 0.57, from Topping Tune 1.16 captures, 2026-12-22)

Transport: HID interface 3 (Linux `/dev/hidrawN`), interrupt OUT ep 0x02 / IN ep 0x83, 16-byte reports.
Capture: `captures/topping-session-085915.pcapng` (device address 40 before the flash, 43 after), marks in `captures/topping-marks.txt`,
decode with `./topping_decode.py <pcap> <start-mark> <end-mark>`.

## Frame

```
22 33 | b2 | total | index | cmd | sub | d0 d1 d2 d3 | c0 c1 | 66 77 00
```
- b2: `20` normally (`21`/`2f` seen in some DAC replies)
- total/index: frame count and position for multi-frame transfers (`01 01` = single frame)
- d0..d3: one 32-bit big-endian value (signed where noted)
- c0 c1: `00 00` from the host, non-zero from the DAC: probably a CRC-16, not decoded yet (the DAC accepts zeros from the host)
- The DAC echoes every host write with c0 c1 filled in. The app sends each write twice.

## Live filter writes (applied at once; DeviceEQ does not need to be ON for writes to be accepted)

`cmd = 0x91 + band` (band 0..10, i.e. 0x91..0x9b; the app shows "EQ Max NUM: 10"). The 11th slot (0x9b) is accepted and echoed but has no audible effect on the D90 (A/B listening test against band 2, 2026-12-23); Topping Tune has handlers for it but never shows it on the D90.

| sub | left | right | value |
|---|---|---|---|
| type | 01 | 06 | 1 peaking, 2 low-pass, 3 high-pass, 4 low-shelf, 5 high-shelf |
| freq | 02 | 07 | integer Hz (20..20000; the app rejects fractional values) |
| gain | 03 |08 | signed int32, 0.5 dB steps (3.5 dB = 7, -12 dB = -24; 3.3 is sent as 6) |
| Q    | 04 | 09 | Q x 10000 (0.707 = 7070, 10 = 100000) |
| enable | 05 | 0a | 1/0 |

Preamp: `cmd 0x9c`, sub 01 = left gain, 02 = left enable, 03 = right gain, 04 = right enable.
Gain is linear Q25: `round(10**(dB/20) * 2**25)` (0 dB = 0x02000000, -3 dB = 0x016a77c4, -6 dB = 0x01009b95).

Batch: `9e 01 = 1` ... writes ... `9e 01 = 0` wraps a whole-channel upload (preset switch, mode change).
The D90 mutes its output while `9e 01 = 1` (tested 2026-12-23: ~2.2 s of silence per preset upload); that is how Topping Tune avoids clicks on preset switches. Not used by our app: hover previews must stay audible.
In L+R mode both left and right subs are written with the same values.

## Device / preset commands

- `11 0e = slot`: select a preset (seen 5 Bass 1, 6 Bass 2, 7 Airy, 8 Warm, 9 Dynamic), followed by a `9e` batch upload of its filters.
  Sent alone, the DAC echoes it and adds `11 02 = 19`; its display reads "PEQ Config <slot+1>" (slot 6 -> "Config 7").
- `11 0f = previous slot` + `11 10`: 74 frames, all-zero data, sent when leaving a slot. Purpose unknown (read request or save trigger?).
- On connect: `11 01`, `11 20`, version reads `12 01` = hw (`01 06` = 1.06), `12 02` = fw (`0x57`), `12 03`/`12 04`;
  then `11 13`: 199 frames from the DAC dumping all stored presets (names packed 4 chars per word, byte-reversed: "Bass1").
  Layout (read 2026-12-23): 5 presets x 39 words, then 4 trailing words. Per preset: 4 name words, 1 word (=1), preamp
  (Q25 linear, e.g. 23754725 = -3 dB), then 11 bands x 3 words: `gain_steps<<16 | type<<8 | on` (signed byte, 0.5 dB
  steps), Fc in Hz, Q x 10000. Factory contents: Bass 1 = LS 150 Hz +3 dB Q 0.71, pre -3; Bass 2 = LS 150 +6, pre -6;
  Airy = HS 4 kHz +2 Q 0.5, pre -2; Warm = HS 4 kHz -2, pre 0; Dynamic = LS 150 +3 and HS 4 kHz +2, pre -3.
  Live edits (91..9c) do not change these stored presets.
- Status poll: the app keeps reading `91 0x` and `9c 0x`, so the current state can be read back.

## Open questions

- Saving a custom preset into one of the DAC's 5 slots: the built-in presets are read-only in the app;
  try "User Config +" / Import next and capture what it sends (likely a `11 13`-style bulk write).
- Turning DeviceEQ on/off from the host: Topping Tune cannot either. It is set on the DAC (hold the front power button while
  switching the rear switch on). Writing `11 16` = 1 or 2 only makes the DAC display "PEQ disabled"; 0 shows nothing.
- The check bytes c0 c1, in case the DAC ever rejects zeros.

## Status dump (host sends `11 01 = 1`, the DAC answers within ~0.2 s)

- `12 04`: bit 0 = DeviceEQ (128 off, 129 on; Topping Tune tests `device_eq_status == 129`). Writes are accepted but inaudible while off.
- `11 07`: sample rate in Hz. Topping Tune says "PEQ does not support the current sampling rate" at 768 kHz.
- `12 01` = hw 0x106, `12 02` = fw 0x57, `11 12`, `11 13` = 4000, `11 16`: "high sampling rate auto mute" (0/1; Topping Tune 1.16 logs it as `Sa_hight_sample_auto_mute` and shows it as System Setting "High sampling rate mute"). Presumably mutes the output at rates the PEQ can't handle instead of playing without EQ.
- PEQ rate limit: Topping Tune shows "PEQ does not support the current sampling rate" when `11 07` is above 192000 (its check is `rate < 192001`, from decompiling ToppingTune.exe 1.16). Rates it names: 44.1k to 768k PCM, 2.82 to 22.57 MHz DSD.

## Session

After the DAC has been off or idle (seen 2026-12-23 after a night), it acknowledges no writes and ignores them until the host sends `11 01 = 1`. Topping Tune sends `11 01 = 1` then `11 20 = 1` on connect and no keep-alive afterwards. `Dac.send` reopens the session (status request) once when a write gets no echo, at most every 30 s.

## Applying an edit

A band's new type/freq/gain/Q is stored but not heard until that band's enable sub (05/0a) is written again; the preamp likewise needs 9c 02/04. Topping's app re-sends the switch after every single edit. The GUI does the same; full uploads (`apply`, `flat`) write every switch anyway.
