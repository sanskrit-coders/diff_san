# edit-core-comm

Focused web editor for editing **`विश्वास-प्रस्तुतिः`** side-by-side with **selected commentary blocks** across `vishvAsa` Markdown corpora — whether stored inline inside `sarva-prastutiH` files (with `<details><summary>सर्वाष् टीकाः</summary>`) or included via `<div class="js_include">` from `static/` (`vishvAsa-prastutiH/`, `mUlam/`, `sarvASh_TIkAH/`, or standalone author directories).

## Installation

```bash
pip install -e ./edit_core_comm
```

## Usage

```bash
# Point to a folder or a single Markdown file:
edit-core-comm /path/to/vedAH_yajuH/content/.../07_pAramAtmikopaniShat
edit-core-comm /path/to/mahAbhAratam/content/.../01_arjuna-viShAda-yogaH --comm "शङ्करः › आनन्दगिरिः"
# Or via Python module:
python -m edit_core_comm --dir /path/to/folder
```

Useful flags:
- `target` / `--dir`: File or directory to load (`--dir` overrides positional path).
- `-c`, `--comm`: Commentary filter key(s) to preselect on load (repeatable).
- `--port PORT`: Port to bind on `127.0.0.1` (default `8774`, advancing if busy).
- `--no-browser`: Start without opening a browser window.
- `--restart`: Stop any existing `edit-core-comm` server and start fresh.

## Features

- **Distraction-free side-by-side editing**: Shows only `विश्वास-प्रस्तुतिः` alongside the commentary(ies) you pick, hiding extraneous edition variants and `पद-पाठः` lists until selected.
- **Saves to the authoritative source block**: Edits inside prefilled `<div class="js_include">` host files are routed to the underlying `static/` target file (and transitively synced back into prefilled host files via `doc_curation`'s `surgical_prefill_transitive`).
- **Tag-balance safety & conflict detection**: Refuses saves that unbalance `<details>`/`<div>` tags or overwrite external disk changes without force.
- **Direct `local-diff-san` links**: Launch `local-diff-san` on any individual affected file or all session/dirty files together straight from the editor.
- **Sanskrit ergonomics**: `Tiro Devanagari Sanskrit` typography, `GoldenDict` lookup (`Ctrl+G`), `Ctrl+S` save, IntelliJ IDEA & VS Code file links, and shared `diff_san` theme settings.
