# vodka-dub: Brazilian Portuguese dubbing for VODKA

A mod that plays Portuguese voice lines in place of the game's English ones. It changes neither VODKA nor the game files: it is a DLL in VODKA's `mods` folder, with a data folder beside it.

Your own translation and voice system makes the Portuguese audio. The mod only exports the English lines and, while the game runs, swaps each line for its Portuguese version.

## Install

Extract the zip made by `build-mod.bat` into the VODKA folder, where `vodka.exe` is. You get:

```
mods\
  vodka_dub.dll
  vodka-dub\
    dub.ini
    ptbr\          ← Portuguese lines (<id>.wav)
    manifest.tsv   ← written by dump mode, or shipped with the package
```

VODKA loads the DLL by itself. The mod loader does not look inside the `vodka-dub` subfolder. The launcher's **Mods** page lists the DLL and can turn it off.

## Modes (`mode` in `dub.ini`)

| Mode | What it does |
|------|--------------|
| `trace` | Phase 0: records the speech lines the game plays and the decoder voices in `trace\trace-*.jsonl` |
| `dump` | Phase 1: saves each untranslated English line as `en\<id>.wav` and a row in `manifest.tsv`; lines that already have `ptbr\<id>.wav` are dubbed as in `on` |
| `on` | Phases 2 and 3: plays `ptbr\<id>.wav` in place of the English line; a line without one plays in English |
| `off` | Turns the mod off |

While producing the dub, leave `mode = dump`: translated lines play in Portuguese and new lines keep being collected, with no mode switch. Ship `mode = on` to players, so that nothing is written to their disk.

The `LARP_DUB` environment variable also sets the mode and wins over `dub.ini`. The mod logs what it does to `vodka-dub\vodka-dub.log`.

## Workflow

Run the commands from this project folder. `<VODKA folder>` is where `vodka.exe` is (on another PC, its network path, such as `\\pc\share\vodka`).

1. **Trace (once per game version).** Play a few minutes with conversations, cutscenes and a phone call. Then run:

   ```powershell
   python scripts\dubtool.py trace <VODKA folder>\mods\vodka-dub\trace\trace-<number>.jsonl
   ```

   The summary shows whether speech lines are being matched to voices and whether a setting would help.

2. **Dump.** Play with `mode = dump`. Each line is saved once, in the longest version that played. The more of the game you play, the more lines you get.

3. **Pick the speech.** Most saved voices are effects and ambience. Rank them with a voice detector (`pip install silero-vad` first):

   ```powershell
   python scripts\find-speech.py <VODKA folder>\mods\vodka-dub\en --copy-to speech
   ```

4. **Translate.** For each `en\<id>.wav`, your system makes `ptbr\<id>.wav`.
   - **Start:** the Portuguese line starts where the English one does. Keep the leading silence.
   - **Length:** the same as the English line or shorter. The game ends the voice on the English timing, and lip movement and subtitles follow it. Longer lines are sped up without changing pitch, up to `max_stretch` (1.25× by default), and whatever is still left over is cut with a fade.
   - **Format:** PCM WAV at 8, 16, 24 or 32 bits, or 32-bit float, at any sample rate and channel count.

5. **Check the lines.**

   ```powershell
   python scripts\dubtool.py check <VODKA folder>\mods\vodka-dub --todo <VODKA folder>\mods\vodka-dub\todo.txt
   ```

   Shows coverage, which lines will be sped up or cut, unreadable files and what is left to translate.

6. **Keep playing** with `mode = dump`. New `ptbr\` files are picked up at the next game start: those lines play in Portuguese and are no longer saved.

## How it works

- **Finding the game.** VODKA loads mods before it maps the game. A mod thread reads the game's `.exe`, taken from the `vodka.exe run <exe>` command line, and waits for a module with the same image size to appear. Then it installs its hooks.
- **Line names.** A detour on `aud_speech_line_play_q` (build 1.0.2.1) records the name of each speech line the game plays. On another build the checked bytes do not match and the hook is not installed. Lines are still recognised by their audio, but they are not loaded ahead of time, and dump only saves unnamed voices (`dump_all = 1`).
- **Audio.** The mod takes over the `xapu.dll` import slots (`XApuDequeueResult`, `XApuConnect`, `XApuDisconnect`). Each decode result carries the Opus packet and the float PCM, still in the game's memory. To recognise a line, the mod hashes its first sounding packets, which are always the same bytes. It then writes the Portuguese PCM in place before the game reads it. The game still applies 3D position, reverb, the phone or radio filter and volume.
- **XMA (off by default).** The game's dialogue is Opus: a test muting each decoder in turn silenced the voices only with Opus. XMA, which VODKA decodes for `AcpHal.dll`, plays effects and ambience; `codecs = opus,xma` handles it too. The mod takes over `AcpHalAllocateShapeContexts` (where the decoder contexts are) and `AcpHalCreate` (the command method). The game plays a sound in chunks: every mixer tick it enables a context at the next frame of the input, takes about 90 ms of samples, uses about one frame (16 ms) and disables it. The mod gathers the chunks of one input into a line and places each one in it by counting the XMA frames between read positions. A line is recognised by the hashes of the input packets it starts from. While a translated line plays, VODKA decodes the English into a scratch ring and the game's own ring is filled with Portuguese samples ahead of its reads.
- **Loading.** A thread reads the WAV, converts the rate and channels, fits the length and caches the result (`cache_mb`). A line that is not ready within `wait_ms` plays in English.

## Limitations

- **Effects in the dump.** Most voices the dump saves are effects, ambience and short grunts. `scripts\find-speech.py` picks out the speech.
- **Pointers kept by the game.** If the game stores the `xapu.dll` pointers before the mod takes over the slots, voices do not pass through the mod. The trace shows this as speech lines without voices.
- **Sync.** Lip movement follows the English animation, and subtitles follow the language chosen in the game.
- **Game patches.** The speech hook address has to be found again for each patch.
- **Actors' voices.** Portuguese voices based on the original performances may need permission. Distribute the voice packs separately.

## Building the mod for distribution

Requires Rust (`rust-toolchain.toml` pins the version) and Visual Studio with **Desktop development with C++** and the Windows SDK. Rust finds the MSVC linker by itself; no Developer PowerShell is needed.

1. Put the translated lines in `audio\ptbr\<id>.wav` and the dump's `manifest.tsv` in `audio\manifest.tsv`.
2. Double-click `build-mod.bat`, or run:

   ```powershell
   .\scripts\build-mod.ps1                        # DLL + dub.ini + voice lines, mode = on
   .\scripts\build-mod.ps1 -NoAudio               # DLL + dub.ini only (voice lines ship separately)
   .\scripts\build-mod.ps1 -Mode dump -NoAudio    # package that collects the English lines
   ```

The script runs the tests, builds in release, checks the lines with `dubtool check` and writes `out\vodka-dub-<version>.zip`:

```
README.txt
mods\vodka_dub.dll
mods\vodka-dub\dub.ini
mods\vodka-dub\manifest.tsv
mods\vodka-dub\ptbr\*.wav
```

Users only extract the zip into the VODKA folder, where `vodka.exe` is. For a new release, change `version` in `Cargo.toml`.

`mod\dub.ini` and `mod\README.txt` are the templates that go into the package.

## The project folder and the VODKA repository

This folder sits inside the VODKA checkout but outside its version control. Only this machine ignores it, through VODKA's `.git\info\exclude`, which never goes to GitHub. No tracked VODKA file is changed, so `git pull` updates VODKA without conflicts. `Cargo.toml` declares its own `[workspace]` so that Cargo does not mistake the mod for part of the VODKA workspace.

## Settings (`dub.ini`)

| Key | Variable | Default | Meaning |
|-----|----------|---------|---------|
| `mode` | `LARP_DUB` | `on` | `off`, `trace`, `dump` or `on` |
| `dir` | `LARP_DUB_DIR` | `vodka-dub` beside the DLL | Data folder |
| `log` | `LARP_DUB_LOG` | `info` | `debug` logs each line and each file loaded |
| `trace` | `LARP_DUB_TRACE` | `0` | `1` also writes the trace in the other modes |
| `codecs` | `LARP_DUB_CODECS` | `opus` | `opus`, `xma` or both: the decoders the mod handles. The dialogue is Opus |
| `speech_channels` | `LARP_DUB_SPEECH_CHANNELS` | `mono` | The game's dialogue is mono; stereo voices with singing are radio music. `any` also saves and dubs stereo voices |
| `mute` | `LARP_DUB_MUTE` | none | `opus`, `xma` or both: silences every voice of that decoder. A test only: play a scene with dialogue and hear whether it goes quiet |
| `window_ms` | `LARP_DUB_WINDOW_MS` | `400` | Longest gap between a speech line and its voice for them to be matched |
| `dump_all` | `LARP_DUB_DUMP_ALL` | `0` | `1` also saves unnamed voices |
| `dump_min_ms` | `LARP_DUB_DUMP_MIN_MS` | `0` | Voices shorter than this are not saved in dump |
| `prints` | `LARP_DUB_PRINTS` | `8` | Sounding packets used to recognise each line |
| `max_stretch` | `LARP_DUB_MAX_STRETCH` | `1.25` | Most a long line is sped up |
| `wait_ms` | `LARP_DUB_WAIT_MS` | `150` | How long a line stays silent waiting for its audio |
| `cache_mb` | `LARP_DUB_CACHE_MB` | `384` | Memory for Portuguese audio already prepared |
| `gain` | `LARP_DUB_GAIN` | `1.0` | Volume of the Portuguese lines |
| `max_capture_s` | `LARP_DUB_MAX_CAPTURE_S` | `120` | Voices longer than this are not saved in dump |
| — | `LARP_DUB_GAME_EXE` | from the command line | Path to the game's `.exe` |
