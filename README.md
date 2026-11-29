# latency-probe

Measures end-to-end audio latency through a mixer on Windows.

A short chirp is rendered into one endpoint (the mixer's input) and captured from
another (the mixer's output or one of its virtual buses). Bursts in the first
part of the run are dropped, because a freshly opened capture stream primes
deeper than it settles; the reported figure is the median of the remaining
bursts, with the line fit, drift and residual shown as diagnostics.

```
play    Speakers (Audio Mixer Cable 01)
record  Speakers (Audio Mixer Cable 02)  [loopback]
rate    48000 Hz, 2 ch     level -34.8 dBFS
bursts  44 of 59   (settled after 30 s)
steady  44.58 ms   (median of the settled bursts)
fit     44.92 ms at t=0, -5.0 ms/min (-5 ppm), residual 0.9 ms
drift   ok (limit 50 ppm)
probe   0.3.0 (build 2026-11-29)
```

- `steady` — the number to report.
- `fit` / `residual` — the line through the settled bursts; a residual under
  ~1 ms means the bursts agreed with each other.
- `drift` — clock difference between the two endpoints. Past
  `--drift-limit-ppm` (default 50) the run is rejected with exit code 2: the two
  devices were not tracking each other, so the figure is not a latency.
- `bursts N of M` — M includes the bursts dropped by the settle window; missing
  bursts mean dropouts or two copies of the audio.

One 30 s run is not enough. Five repeats of an unchanged configuration spread
10 ms on the machine this was built on, because each run lands somewhere in that
priming transient. Use at least 120 s and take the median of three runs — that
is what `docs\measure-latency.ps1` in Audio Mixer PRO does.

Both timestamps come from WASAPI (QPC), so the figure includes both devices'
buffering and everything the mixer does in between. Nothing about any particular
mixer is assumed: it is a standalone tool.

## Build

```
cargo build --release
```

Produces `target\release\latency-probe.exe`.

## Usage

```
latency-probe --list                     # active render and capture endpoints
latency-probe --play <render> --record <render|capture> [--seconds 60] [--level-db -12]
```

`--record` accepts a render endpoint (captured by loopback) or a capture endpoint
(recorded directly, e.g. a mixer's virtual output bus).

Other options:

| flag | meaning |
|---|---|
| `--chirp-ms N` | chirp length (default 30). Use 60 for mixers whose processing smears a short chirp |
| `--spacing-ms N` | time between chirps (default 2000) |
| `--level-db X` | chirp level (default −20) |
| `--seconds N` | capture length (default 120) |
| `--settle-ms N` | drop the first N ms of bursts before fitting (default: a quarter of `--seconds`, max 30 s) |
| `--drift-limit-ppm N` | reject the run above this clock difference (default 50) |
| `--json` | machine-readable result |
| `--debug` | per-burst matches |
| `--periods` | each endpoint's shared-mode engine periods |
| `--init-test` | try the initialisation modes and formats of a `--record` endpoint |
| `--version` | probe version and build date |

## Measuring a mixer

The convention used for the published tables: play into the mixer's own virtual
cable, record at its own virtual bus (no audio hardware output involved).

```powershell
# Audio Mixer PRO — strip input "Microphone Array (Audio Mixer Cable 01)", B1 lit
latency-probe --play "Audio Mixer Cable 01" --record "Speakers (Audio Mixer Cable 02)" --seconds 60 --level-db -12

# Patchd — strip input "Patchd Cable 1", Bus 1 lit (60 ms chirp: its engine spreads a 30 ms one)
latency-probe --play "Patchd Cable 1" --record "Patchd Bus 1 (Patchd Bus 1)" --seconds 60 --level-db -6 --chirp-ms 60

# Voicemeeter — B2 lit on the VAIO strip
latency-probe --play "Voicemeeter Input" --record "Voicemeeter Out B2 (VB-Audio Voicemeeter VAIO)" --seconds 60 --level-db -12
```

Cables on their own (what any third-party app gets):

```powershell
latency-probe --play "Audio Mixer Cable 01" --record "Microphone Array (Audio Mixer Cable 01)" --seconds 15
latency-probe --play "Speakers (USB Cable 01)" --record "Microphone (USB Cable 01)" --seconds 60
latency-probe --play "CABLE Input (VB-Audio Virtual Cable)" --record "CABLE Output (VB-Audio Virtual Cable)" --seconds 60
```

## Rules that make numbers comparable

- Only one mixer may route to the output at a time; `bursts N of N+1` means two
  copies reached it.
- Pause other audio, so the chirp is the only signal in the capture.
- A cable figure is always render → capture. A loopback of a render endpoint is
  not a cable.
- Record `latency`, `residual` and `bursts`; keep the build line that ends every
  result.

## Notes

- Requires Windows (WASAPI). The binary is standalone.
- Exclusive-mode endpoints cannot be loopback-captured; a mixer that grabs a
  hardware output exclusively must be measured at its virtual bus instead.

## Licence

MIT — see `LICENSE`.
