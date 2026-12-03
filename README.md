# NLightin

RGB lighting control for the PC itself (board, RAM, GPU, coolers, strips) through OpenRGB, Windows and Linux. Keyboards are never touched.

Downloads (Windows installer, Linux binary): **Releases**, on the right.

## Build

Windows, in PowerShell (builds the app, then its installer with the app's SHA-256 inside):

```powershell
powershell -ExecutionPolicy Bypass -File dist.ps1 -OpenRgb <folder of the OpenRGB release>
```

Result: `target\dist\NLightin Installer\` (setup.exe, NLightin.exe, Установка.txt).

Linux:

```sh
cargo build --release -p nlightin
```

## Layout

```
crates/nlightin/    the app
crates/setup/       its installer (setup.exe)
crates/common/      shared code (palette, Windows helpers)
crates/ui/          shared Slint widgets
crates/buildkit/    build-time helpers (icons, Windows resources)
assets/             logo, icon fonts
```
