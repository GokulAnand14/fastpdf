# fastpdf

Minimal, snappy Rust PDF viewer & annotator built for brushing through dense class notes.

- **Stack**: `eframe` + `wgpu` (DX12 on Windows) + `fastframe` (`fastframe-ui`, `fastframe-titlebar`, `fastframe-fonts`, `fastframe-text`, `fastframe-scroll`, `fastframe-file`, `fastframe-dirs`, `fastframe-graphics`) + `pdfium-render`.
- **Views**: Edge-to-edge Single Slide (`1`), Continuous Scroll (`2`), Grid Overview (`G`), and live thumbnail hover scrubber.
- **Annotations**: Smoothed freehand Pen (`P`), Highlighter (`H`), Stroke Eraser (`E`), Undo/Redo (`Ctrl+Z` / `Ctrl+Y`), atomic sidecar auto-save (`.fastpdf.json`), and vector PDF export (`Ctrl+E`).
- **Fullscreen**: Borderless custom window chrome + stutter-free `F11` fullscreen + `Tab` HUD toggle.

## Quick Run (Windows)

Download the latest zip from [GitHub Releases](https://github.com/GokulAnand14/fastpdf/releases) (includes `fastpdf.exe` and `pdfium.dll`), or build from source:

```powershell
# Place Windows x64 pdfium.dll next to the binary (from bblanchon/pdfium-binaries)
cargo build --release
.\target\release\fastpdf.exe "path\to\notes.pdf"
```
