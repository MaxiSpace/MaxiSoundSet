# MAXI SOUNDSET 1.0.5

Windows audio processing with Rust and Slint, in English and Persian.

## Features

- Device discovery runs locally at launch, sign-in, after an upgrade and when reopening the app. Missing devices retain their saved selection.
- Recovery tracks each playback role separately. If the original device cannot be identified, choose a recovery destination explicitly.

- The compact tray menu and result card use embedded Vazir and matching line icons in Persian and English. The playback row offers Run while stopped, Pause while active, and Resume while paused; Show dashboard restores the app window. Wheel input over the app's tray icon adjusts its target by 2 per notch, with Windows capped at 100 and Full mode at 200; stopped or paused processing stays stopped or paused.

- Dashboard volume notices are centered near the bottom, slide up/down over 200 ms, and expire 3 seconds after the latest notice. Repeated input renews the deadline; persistent engine errors remain until recovery or dismissal. Hidden or minimized dashboards use the native overlay. Temporary surfaces share a subtle navy gradient and circular icon dismiss controls. The current software renderer does not draw live backdrop blur or box shadows.

- Windows volume mode controls the selected output and accepts targets from 0 to 100. Full mode routes audio through VB-CABLE and supports targets up to 200.
- Loudness leveling, sound enhancement, and treble smoothing have separate controls. Sound enhancement and treble smoothing are unavailable in Windows volume mode.
- The compact sidebar can collapse, with animated opening and closing. Input, output, and gain meters are available in both languages.
- VB-CABLE detection uses its standard interface identity rather than its display name or installation path, including when the displayed channel-count label changes.
- In Full mode, the virtual input title has an explicit `?` help popup for CABLE Input and CABLE In 16ch.
- Components reuses a valid cached VB-CABLE package by default. Download Again saves a fresh package and does not launch the vendor installer.
- The optional VB-CABLE removal flow moves Windows audio roles to the selected physical output and includes checks to protect volume and mute state.
- The sidebar and About page show new-version notices. Download and installation require an explicit user action. Updates install to the existing app path and support rollback for handled failures.
- The optional Release Notes button opens notes for the selected version.
- Settings and logs are stored in the app's `Data` folder. Uninstall keeps them by default and offers a separate choice to remove app data.
- The app and installer use static C runtime linking and do not require a separate Microsoft Visual C++ runtime installation.

## Install and run

Run `MAXI-SOUNDSET-v1.0.5-Setup.exe`, choose an installation folder, and launch the app from its shortcut. In Windows volume mode, choose a target from 0 to 100. For Full mode, install VB-CABLE from the Components page, then select the virtual cable as input and a physical playback device as output. Use a physical output distinct from the virtual cable.

Choose a sound profile from the Sound page: Gentle, Voice / dialogue, Music, Cinema, Warm & relaxed, or Gaming focus. The EQ page also offers manual adjustment. Sound profiles and treble smoothing require Full mode with VB-CABLE. Loudness leveling, sound enhancement, and treble smoothing remain separate controls; the Windows volume mode does not apply sound enhancement or treble smoothing.

With automatic routing enabled, Windows mode moves defaults using the exact selected VB-CABLE input to the selected playback output. Those defaults stay on that output after Stop. Full mode opens both streams before setting Console and Multimedia to the exact selected cable input. Configure calls and per-app outputs in Windows. Full resolves System default once before routing. When the selected cable is already the Windows default, the remembered fallback must be an active, verified physical endpoint. Stop restores the roles still owned by the session and saves outstanding recovery for a later retry.

The app can check for updates automatically. Downloads and installation require your approval.

The app targets Windows 10 and Windows 11 on x64 systems. Normal app use does not require Administrator privileges; installing or repairing VB-CABLE uses the official vendor installer and may request elevation.

## Build from source

Install Rust stable 1.98 or newer, Visual Studio Build Tools with the Desktop development with C++ workload, and the Windows SDK. From this project directory, build the canonical `MaxiSoundSet.exe`:

```powershell
.\Build.ps1 -Mode Release
```

The installer embeds the app executable, so build the app first. Then, from the adjacent `MaxiSoundSet-Installer` directory, build the x64 MSVC installer:

```powershell
cargo build --release --locked --target x86_64-pc-windows-msvc
```

The `.cargo/config.toml` files set static CRT linking and an 8 MiB stack for the MSVC target. Build paths are resolved from the project; no host installation path is embedded as a production default.

## Audio engine and licensing

See [AUDIO-ENGINE.md](AUDIO-ENGINE.md) for the processing model and limitations. The app source is licensed under GNU GPL v3; third-party components and their licenses are listed in [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md) and the `licenses` directory. Slint is used under GNU GPL v3 (GPL-3.0-only). VB-CABLE is a separate product from VB-Audio and is subject to its own terms.
