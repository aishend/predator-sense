# Sound: DTS:X Ultra, headphone tuning and Purified Voice

On Windows the PHN16-72's sound goes through three pieces of vendor software. This is what each one is and
what `predator-audio` does in its place. No Acer, DTS or Realtek file is part of this repository: the
commands below fetch Acer's own driver packages for this laptop from Acer's support site, check their SHA-256
against the version this code was tested with, and take only what is needed.

| Windows | Acer package | On Linux |
|---|---|---|
| DTS:X Ultra (DTS APO 4) | XPERI DTS 1.16.11.0 | Acer's DTS engine itself, hosted in PipeWire (`predator-audio setup`) |
| DTS Sound Unbound: headphone tuning | XPERI DTS Utility 2026.1.2.0 | DTS's own headphone profiles (`predator-audio headphones import`) |
| Realtek Purified Voice | Audio_Realtek 6.0.9632.1 | DeepFilterNet (`predator-audio voice on`) |

## Quick start

```sh
predator-audio setup                       # Acer's DTS engine and this laptop's tuning
systemctl --user enable --now predator-audio
predator-audio mode movie                  # Off, Music, Movie, Voice, Game1, Game2, Game3, Custom
predator-audio headphones import           # DTS's headphone profiles (optional)
predator-audio headphones set Generic Earbuds
predator-audio voice on                    # noise suppression on the microphone (needs deepfilternet-ladspa)
predator-audio status
```

Each command that downloads also takes the zip as an argument, for when the download fails or the zip was
fetched by hand from <https://www.acer.com/us-en/support/product-support/PHN16-72> (Drivers).

## DTS:X Ultra

Acer's tuning for this laptop (sound codec SSID `10251731`) is `dts_apo4_oem_config_10251731.xml` plus its
binary tuning files, for DTS Eagle 2.0.19 (`dtstech64.dll`). The engine is a plain 64-bit Windows DLL with few
imports, so it runs as it is:

- `pe.rs` maps and relocates the DLL, binds its imports, sets up static TLS and a minimal TEB per thread.
- `win.rs` implements the ~90 Windows functions it imports (heap, locks, TLS, files, one registry value).
- `engine.rs` drives the `DTSTech_Eagle` object through its vtable: controls are set by name.
- `oem.rs` reads Acer's XML: 8 sound modes for each of 3 outputs (speakers, headphones, external).
- `chain.rs` runs the two engine positions Windows uses, SFX then MFX.
- `ladspa.rs` wraps the chain as a LADSPA plugin; mode and output changes are built off the audio thread and
  cross-faded in.
- `host.rs`, `service.rs`: the user service runs the plugin in its own PipeWire process as a WirePlumber
  *smart filter* in front of the default output, and follows the default sink (`pw-dump --monitor`, no
  polling) to tell the plugin which of Acer's outputs it is: speakers, headphones (jack, Bluetooth headsets)
  or external. The filter itself shows up among the outputs (sound menus list every
  `Audio/Sink`; there is no property that hides a filter). Picking it as the default would put the volume
  keys on the filter, in front of DTS, so the service puts the last real device back as the default (DTS
  stays in front of it), and the filter never restores a saved volume (`state.restore-props = false`).

## Headphone tuning

DTS Sound Unbound (inside the XPERI DTS Utility package, an MSIX in an appxbundle) has a headphone list: pick
your model and DTS replaces the generic headphone EQ with one measured for it.

- `Data/HeadphoneTuning/offlinedatabase_ui_*.db` (SQLite): products, brands and kinds (Over-Ear, Earbuds…).
- `Data/HeadphoneTuning/offlinedatabase_tuning_*.db` (SQLite): table `Asset` with one profile per product,
  connection (`AudioRouteEnum` 2 = line out, 3 = Bluetooth, 14 = USB) and rate (`SampleRateEnum` 1 =
  44.1 kHz, 2 = 48 kHz). Each is an 11552-byte HPEQ blob, AES-128-ECB with PKCS#7 padding (11568 bytes).
- The key is a 16-character string in `DTSSoundUnbound2.dll`. It is not written anywhere in this repository:
  `headphones import` tries the strings of that DLL on a profile until one decrypts to a valid blob.

The import gives 552 products and 600 profiles. Products without a brand are DTS's generic ones ("Generic
Over-Ear Headphones", "Generic Earbuds", …), each with a wired, a Bluetooth and a USB profile: use them for
headphones that are not listed (for example Bose QC Ultra Earbuds; DTS's list stops at the NC 700).

How it is applied: the engine takes a profile through `Eagle-HPEQ Blob 48k`/`44k`, but only on its **MFX**
instance. Acer's XML sets a neutral profile on SFX, where it has no effect. The plugin has a `Headphone`
control (profile number, 0 = Acer's tuning); the service sets it from the chosen product and the connection
of the default sink (`bluez5` → Bluetooth, USB → USB, else wired), only when the output is headphones.

Files: `~/.local/share/predator-audio/headphones/` (`catalog.json`, `profiles/N_48k.bin`, `N_44k.bin`); the
choice: `~/.config/predator-audio/headphones`.

## Purified Voice

The Realtek package (6.0.9632.1) was taken apart to see whether its microphone processing could be hosted
like DTS:

- Its DTS tuning is byte-for-byte the one in the XPERI DTS package (same 30 files).
- Purified Voice is `RtkMicUUn642.dll`, a COM audio processing object: neural-network noise suppression
  ("netstate2" weights), beamforming over the 4-microphone array and echo cancellation, run through
  OpenVINO and Intel's GNA. Unlike `dtstech64.dll` it depends on the Windows audio stack and a
  large runtime, so it is not hosted.

Instead `predator-voice.service` runs DeepFilterNet's LADSPA plugin (`deepfilternet-ladspa`, in Arch's
`extra`) as a smart filter in front of the default microphone: the array is mixed down to mono, cleaned at
48 kHz and offered as the source "Purified Voice". Applications that record from the microphone get it
without choosing anything. It is its own PipeWire process and unit, so turning it on or off never touches the
sound output.

## Debugging

| What | How |
|---|---|
| Service logs | `journalctl --user -u predator-audio -u predator-voice -f` (output changes, chains built, headphone profile) |
| Engine file and registry access | `PREDATOR_AUDIO_TRACE=1` in the service environment |
| Filter controls now | `pw-dump` → the `predator_dts` node's Props (`dts:Mode`, `dts:Output`, `dts:Headphone`) |
| Generated PipeWire configs | `$XDG_RUNTIME_DIR/predator-audio/*.conf` |
| State | `predator-audio status --json` |
| Everything at once, to share | `predatorctl report` (versions, state, last 48 h of logs) |

## Tests

`cargo test -p predator-audio` runs everything. Tests that need Acer's files, the imported profiles or a
PipeWire session say "skipped" and pass without them. With them, they check against the real thing:

- `tests/plugin.rs`: the plugin matches the engine run offline for any block size; mode changes cross-fade
  without clicks; a headphone profile changes the sound (~40 %) and is ignored off headphones.
- `tests/pipewire.rs`: in the user's PipeWire session, with test-only node names: the filter's output
  matches offline DTS; the service follows a Bluetooth-like sink, switches modes and headphone profiles live.
- `tests/headphones.rs`: imports every profile from Acer's package into a temporary folder.
- `tests/voice.rs`: a virtual microphone fed with noise and a voice-like signal, recorded through the
  filter: noise drops ~38 dB, the voice ~1 dB.
