# diff_san

Diff tools tailored for Sanskrit and Indic scholarship (Devanagari, Vedic accents, Sandhi-aware diffs, punctuation-aware proofreading, and multi-repository GitHub review workflows).

- **Static browser apps (zero install / pure JS):**
  - [Hub (`sanskrit-coders.github.io/diff_san/`)](https://sanskrit-coders.github.io/diff_san/)
  - **[Local / Text / File Diff](https://sanskrit-coders.github.io/diff_san/local_diff/)** (`docs/local_diff/index.html`) — upload, drag-and-drop, or paste two texts directly in your browser.
  - **[GitHub Pull Request Diff](https://sanskrit-coders.github.io/diff_san/pull_requests/)** (`docs/pull_requests/index.html`) — load any public GitHub PR by URL (or try the offline Sample Sanskrit PR; optional GitHub PAT for private repos & commenting).

## Tools

### [`pull_requests/`](pull_requests/README.md) (`pull_requests_san`)

Interactive Axum web reviewer (Rust) for GitHub Pull Requests across an entire organization (default `vishvAsa`) or single repository:

- **Default Single-Pane Word Flow** (toggleable to 2-pane LHS/RHS) — matches space-separated strings across line breaks cleanly without failing on blank lines or reflowed paragraphs.
- **Character & Vedic Grapheme Modes** — preserves trailing Vedic accent marks (including `U+1CD3` `᳓`) on grapheme clusters, or switches to raw Unicode codepoints.
- **Unicode Normalization & Punctuation Filtering** — optional `NFC`/`NFD`/`NFKC` normalization and `Ignore punct` (`।`, `॥`, ASCII/Indic punctuation), inspired by [`bhashika-org-in/wordiff`](https://github.com/bhashika-org-in/wordiff).
- **Custom Theme Settings** — `⚙ Settings` color pickers (persisted across `pull_requests_san` and `local-diff-san`), lighter pastel deletion highlights, yellowish additions, and `Tiro Devanagari Sanskrit` Devanagari font sizing.
- **Full PR Workflow** — inline comments (`Ctrl+Click` any hunk line or click `+💬` / line number), line-range comments, expandable collapsed lines above/between/below hunks, thread replies, draft batching, approvals/request-changes reviews, resolve/unresolve threads, mergeability & 3-way merge conflict diff inspection, open in main browser (`Alt+B`), merge PR (`Alt+Shift+M`), close/reopen PR (`Alt+Shift+C`).
- **Scholarship Typography & Local Helpers** — uses the `Tiro Devanagari Sanskrit` Devanagari font stack, GoldenDict lookup, and IntelliJ IDEA jump-to-line support.

- **Static website bundle ([`pull_requests/` web app](https://sanskrit-coders.github.io/diff_san/pull_requests/))** — load any GitHub Pull Request directly in your browser via GitHub REST API + pure-JS `DiffSanEngine` (`pull_requests_san --export-static docs/pull_requests/index.html`).

```bash
cargo build --release -p pull_requests_san
pull_requests_san --owner vishvAsa --state open
pull_requests_san --export-static docs/pull_requests/index.html
```

#### Screenshots

**Single-pane word-flow diff (`Word` mode, default) with Devanagari typography & inline threads:**

![Single-pane word-flow diff](pull_requests/docs/screenshots/single_pane_word.png)

**Multi-repo PR dashboard, mergeability check, review composer & action shortcuts:**

![PR review overview](pull_requests/docs/screenshots/pr_review_overview.png)

**2-pane LHS/RHS Vedic grapheme (`\X`) diff with 3-way merge conflict inspection:**

![2-pane Vedic grapheme and 3-way conflict diff](pull_requests/docs/screenshots/two_pane_grapheme_conflict.png)

### [`local_diff/`](local_diff/README.md) (`local-diff-san`)

Local file and Git `HEAD` diff viewer built on [`pull_requests_san`](pull_requests/README.md) for side-by-side and default single-pane word-flow Sanskrit diffing:

- **Compare a local file or repo against Git `HEAD`** (or `--rev HEAD~1`, branch, or commit), discovering modified, deleted, and untracked files cleanly.
- **Compare two local files directly** with intra-word character highlights, expandable collapsed context lines, Vedic grapheme (`\X`) & codepoint modes, normalization/`Ignore punct`, custom color settings, GoldenDict lookup, and click-to-jump IntelliJ IDEA support.
- **Static website bundle ([`local_diff/` web app](https://sanskrit-coders.github.io/diff_san/local_diff/))** — pure-JS `DiffSanEngine` diffs 2 uploaded/dragged files or pasted texts right in the browser with zero server backend (`local-diff-san --export-static docs/local_diff/index.html`).

```bash
cargo build --release -p local-diff-san
local-diff-san path/to/file.md              # file vs HEAD
local-diff-san left.md right.md             # 2 local files
local-diff-san                              # all dirty files in repo vs HEAD
local-diff-san --export-static docs/local_diff/index.html
```

### [`vishvAsa/pada_svara/`](vishvAsa/pada_svara/README.md) (`vishvAsa-pada-svara`)

Review UI and corpus scanner for Sanskrit Vedic accent fix suggestions (`[[OLD|NEW]]`) alongside aligned `विश्वास-प्रस्तुतिः`, `मूलम्`, and `पद-पाठः` context across `vishvAsa` repositories:

- **Aligned three-layer context** — displays active/inactive `[[OLD|NEW]]` suggestions in `विश्वास-प्रस्तुतिः`, collapsible `मूलम्`, and `पद-पाठः` provenance bullets (`±n` configurable lines).
- **Dedicated `With !!` feedback queue** — keeps `Pending` focused by separating `+++(...!!)+++` flagged items, with inline feedback editing, undo (`Ctrl+Z`), and rescan (`Ctrl+R`).
- **Typography, lookup & VCS integration** — uses `Tiro Devanagari Sanskrit`, GoldenDict prātipadika lookup chips, IntelliJ IDEA `--line` links, `js_include` prefill sync, and scoped `git diff` / `git commit --only`.

```bash
cargo build --release -p vishvAsa-pada-svara
pada_svara --dir /path/to/vedAH_yajuH/content/maitrAyaNIyam/saMhitA/sarva-prastutiH
```

#### Screenshots

**Pending review workspace with collapsed large-font preview & GoldenDict pills:**

![Pada Svara Review Overview](vishvAsa/pada_svara/docs/screenshots/pending_review_overview.png)

**`With !!` feedback filter & inline `पद-पाठः` comments:**

![With !! Feedback Filter](vishvAsa/pada_svara/docs/screenshots/feedback_and_filter.png)

**Scoped Git diff modal after accepting suggestions:**

![Scoped Git Diff Modal](vishvAsa/pada_svara/docs/screenshots/file_diff_modal.png)

### [`edit_core_comm/`](edit_core_comm/README.md) (`edit-core-comm`)

Focused editor showing `विश्वास-प्रस्तुतिः` side-by-side with selected commentaries across inline (`sarva-prastutiH`) and `js_include`-backed (`vishvAsa-prastutiH/`, `sarvASh_TIkAH/`) Vishvasa corpora, saving edits to the authoritative source blocks with transitive prefill sync and one-click `local-diff-san` launch links:

```bash
cargo build --release -p edit-core-comm
edit-core-comm /path/to/vishvAsa/mahAbhAratam/.../01_arjuna-viShAda-yogaH
```

## IDE Integrations

Launch [`local-diff-san`](local_diff/README.md) directly from IDE context menus (diff selected files/folders against `HEAD`, or compare two selected files):

- **JetBrains IDEs (IntelliJ IDEA, etc.):** [`sanskrit-coders/jetbrains_san`](https://github.com/sanskrit-coders/jetbrains_san) — **Github-san tools** ([JetBrains Marketplace](https://plugins.jetbrains.com/plugin/36520-github-san-tools))
- **VS Code / Open VSX IDEs (VS Code, Cursor, VSCodium, Windsurf, Antigravity):** [`sanskrit-coders/vscode_san`](https://github.com/sanskrit-coders/vscode_san) — **Github-san tools** ([VS Code Marketplace](https://marketplace.visualstudio.com/items?itemName=sanskrit-coders.github-san), [Open VSX](https://open-vsx.org/extension/sanskrit-coders/github-san))

## Acknowledgements

- [`bhashika-org-in/wordiff`](https://github.com/bhashika-org-in/wordiff) for Unicode normalization, punctuation-ignoring comparison keys, and whole-block inline diffing ideas.
