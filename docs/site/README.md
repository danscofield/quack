# QUACK documentation site

Static HTML for the QUACK documentation: a home page, an architecture section with one page per component, a performance page, and guides. The pages use plain links and inline SVG diagrams and need no JavaScript.

The default image serves this directory at `/` through the `quack-docs` module. `quack-docs/build.rs` embeds every file here, so new pages and assets need no code change; dotfiles and names containing a space are skipped. Links between pages are relative and name `.html` files explicitly, so the site also works when opened from disk.

`cargo test -p quack-docs` checks that every relative link and `#fragment` in every page resolves.

Layout:

- `index.html`: home.
- `architecture/`: overview (`index.html`) and `boot`, `kernel`, `heap`, `interrupts`, `ena`, `net`, `http3`, `https`, `modules`.
- `performance.html`: benchmark results and method. The raw data is under `bench/` in the repository.
- `guides/`: `getting-started`, `deploy`, `configuration`, `modules`, `observability`.
- `styles.css`: the only stylesheet.
