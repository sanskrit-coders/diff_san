# edit-core-comm

Focused web editor for editing **`विश्वास-प्रस्तुतिः`** side-by-side with **selected commentary blocks** across `vishvAsa` Markdown corpora — whether stored inline inside `sarva-prastutiH` files (with `<details><summary>सर्वाष् टीकाः</summary>`) or included via `<div class="js_include">` from `static/` (`vishvAsa-prastutiH/`, `mUlam/`, `sarvASh_TIkAH/`, or standalone author directories).

## Installation

```bash
# From this repo (builds the `edit-core-comm` binary):
cargo build --release -p edit-core-comm
cp target/release/edit-core-comm ~/.local/bin/   # or anywhere on PATH
```

## Usage

```bash
# Point to a folder or a single Markdown file:
edit-core-comm /path/to/vedAH_yajuH/content/.../07_pAramAtmikopaniShat
edit-core-comm /path/to/mahAbhAratam/content/.../01_arjuna-viShAda-yogaH --comm "शङ्करः › आनन्दगिरिः"
```

Useful flags:
- `target` / `--dir`: File or directory to load (`--dir` overrides positional path).
- `-c`, `--comm`: Commentary filter key(s) to preselect on load (repeatable).
- `--port PORT`: Port to bind on `127.0.0.1` (default `8774`, advancing if busy).
- `--no-browser`: Start without opening a browser window.
- `--restart`: Stop any existing `edit-core-comm` server and start fresh.

## Features

- **Distraction-free editing**: Shows `विश्वास-प्रस्तुतिः` cleanly stacked above (`Stacked` default, toggleable to `Side-by-side` via `Alt+W`) the commentary(ies) you pick in a drag-reorderable picker, hiding extraneous edition variants and `पद-पाठः` lists until selected, with a collapsible subtree file tree (`Ctrl+PgUp`/`PgDn`).
- **Saves to the authoritative source block**: Edits inside prefilled `<div class="js_include">` host files are routed to the underlying `static/` target file (and transitively synced back into prefilled host files via `doc_curation`'s `surgical_prefill_transitive`).
- **Tag-balance safety & conflict detection**: Refuses saves that unbalance `<details>`/`<div>` tags or overwrite external disk changes without force.
- **Direct `local-diff-san` container launch (`Alt+D`)**: Launch `local-diff-san` in its dedicated `--app` browser window on any individual affected file or all session/dirty files together straight from the editor.
- **Optional local `hyphene` (`Alt+H`) & Sanskrit ergonomics**: One-click block hyphenation when `doc_curation.sanskrit.hyphenator` neural weights are installed locally, `Tiro Devanagari Sanskrit` typography, codepoint-exact Find (`Ctrl+F`, `Ctrl+G`/`Ctrl+Shift+G`), `स्|स` virama cursor stepping in Devanagari conjuncts, `GoldenDict` lookup (`Alt+G`), `Ctrl+S` save, IntelliJ IDEA & VS Code file links, and shared `diff_san` theme settings.
