# local-diff-san

Single-pane word-flow, intra-word character/Vedic-grapheme, and 2-pane local diff viewer for Sanskrit and Indic scholarship. Implemented in Rust (binary `local-diff-san`); the JavaScript frontend in `templates/local_diff.html` plus the shared assets in `../assets/` is served verbatim.

## Install

```bash
# From this repo (builds the `local-diff-san` binary):
cargo build --release -p local-diff-san
cp target/release/local-diff-san ~/.local/bin/   # or anywhere on PATH
```

## Usage

```bash
# Compare a local file against Git HEAD (or another revision via --rev)
local-diff-san path/to/file.md
local-diff-san path/to/file.md --rev HEAD~1

# Compare two given local files side-by-side or in single-pane word flow
local-diff-san old_file.md new_file.md

# Browse all changed files in the current git repository (or a directory) vs HEAD
local-diff-san
local-diff-san path/to/dir

- Live web app (pure-JS file/text diff): [sanskrit-coders.github.io/diff_san/local_diff/](https://sanskrit-coders.github.io/diff_san/local_diff/)

# Export a standalone static HTML website (pure JS client-side file/text diffing)
local-diff-san --export-static docs/local_diff/index.html
```

## Key Features

- **Single-pane word-flow diff** (default) with intra-word character highlights and **2-pane LHS/RHS mode**, powered by `pull_requests_san.diff` on the CLI or pure-JS `DiffSanEngine` in static browser mode.
- **Vedic grapheme (`\X`) & raw codepoint modes** keeping Vedic svara marks (`U+1CD3` `᳓`, etc.) attached to their akṣara (`Alt+W` toggles between `Word` and `Char (Grapheme \X)`).
- **Expandable collapsed context lines** (click any collapsed-lines bar to expand), **Sandhi diff** highlighting (active by default for interword sandhi like `अस्ति इति` ↔ `अस्तीति` or `ऽस्मिन्न् इति` ↔ `ऽस्मिन् इति`, with `◀`/`▶` & `Alt+Shift+↑`/`↓` jump between sandhi diffs), unified **OLD/NEW dashed-pair boxing**, keyboard & mouse navigation (`Shift+Click` or `↑`/`↓` select line, `Tab`/`Shift+Tab` step across individual diffs, `Ctrl+Space` **"Checked until here"** green checkpoint, right-click **Copy diff for bug report**, `Ctrl+F` codepoint-exact find supporting combining marks like `ँ`, `PgUp`/`PgDn` scroll page & select first visible line, `Alt+↑`/`Alt+↓` jump prev/next diff line), Unicode normalization (`NFC`/`NFD`/`NFKC`/`NFKD`), `Ignore punct`, customizable **Settings color pickers**, **GoldenDict** lookup, and click-to-jump **IntelliJ IDEA** line opening.

## IDE Integrations

Launch `local-diff-san` straight from your editor's file tree, editor tab, or VCS view:

- **JetBrains IDEs:** [`sanskrit-coders/jetbrains_san`](https://github.com/sanskrit-coders/jetbrains_san) ([JetBrains Marketplace](https://plugins.jetbrains.com/plugin/36520-github-san-tools))
- **VS Code / Open VSX:** [`sanskrit-coders/vscode_san`](https://github.com/sanskrit-coders/vscode_san) ([VS Code Marketplace](https://marketplace.visualstudio.com/items?itemName=sanskrit-coders.github-san), [Open VSX](https://open-vsx.org/extension/sanskrit-coders/github-san))
