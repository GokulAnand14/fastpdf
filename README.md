# fastpdf

Minimal, snappy Rust PDF viewer & annotator built for brushing through dense class notes.

- **Stack**: `eframe` + `wgpu` (DX12 on Windows) + `fastframe` (`fastframe-ui`, `fastframe-titlebar`, `fastframe-fonts`, `fastframe-text`, `fastframe-scroll`, `fastframe-file`, `fastframe-dirs`, `fastframe-graphics`) + `pdfium-render`.
- **Views**: Edge-to-edge Single Slide (`1`), Continuous Scroll (`2`), Grid Overview (`G`), visible Zoom controls (`-` / `Fit` / `+`, `Ctrl+Wheel`, double-click reset), and live thumbnail hover scrubber.
- **macOS-inspired Liquid Glass HUD**: Obsidian translucent pills, top-right macOS traffic lights, inactivity auto-hide (`2.2s`) with hover reveal, and stutter-free `F11` fullscreen.
- **Annotations**: Smoothed freehand Pen (`P`), Highlighter (`H`), Stroke Eraser (`E`), Undo/Redo (`Ctrl+Z` / `Ctrl+Y`), atomic sidecar auto-save (`.fastpdf.json`), and vector PDF export (`Ctrl+E`).

## Install (Windows x64)

Download from [GitHub Releases](https://github.com/GokulAnand14/fastpdf/releases):
- **Installer (`fastpdf-setup-windows-x64.exe`)**: Per-user Windows setup (no admin required), Start Menu & Desktop shortcuts, optional `"Open with fastpdf"` `.pdf` registration.
- **Portable (`fastpdf-windows-x64.zip`)**: Extract and run `fastpdf.exe` (keep `pdfium.dll` beside it).

## Build from Source

```powershell
# Place Windows x64 pdfium.dll next to the binary (from bblanchon/pdfium-binaries)
cargo build --release
.\target\release\fastpdf.exe "path\to\notes.pdf"
```
