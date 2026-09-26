---
title: Zed
description: Install the Nest extension for Zed from the repository.
---

The Zed extension lives in `editors/zed`, with the tree-sitter grammar it
builds beside it in `editors/tree-sitter-nest`. It gives `.nest` files syntax
highlighting, an outline, bracket matching and indentation, and starts
`nest-lsp` for diagnostics, hover, go-to-definition and completion.

## What you need

- Zed, with Rust installed through [rustup](https://rustup.rs): Zed compiles a
  dev extension to WebAssembly itself.
- `nest-lsp`, `twig` and `nestc`, built by
  [Building from source](../../building-from-source/).

## Installing it in development mode

Run **zed: install dev extension** from the command palette and pick
`editors/zed`.

Zed builds the grammar from the `repository` and `rev` in
`editors/zed/extension.toml`, so that commit has to be reachable: pushed to
GitHub. To try an unpushed grammar, point `repository` at
`file:///<absolute path to the checkout>` and `rev` at a local commit. Don't
commit that change.

## Finding the server

The extension runs `nest-lsp` from your `PATH`, with your shell's environment,
so `twig` and `nestc` are found there too. Otherwise say where they are in
Zed's settings:

```json
"lsp": {
    "nest-lsp": {
        "binary": { "path": "/path/to/nest-lsp" },
        "settings": { "twig": "/path/to/twig", "nestc": "/path/to/nestc" }
    }
}
```

Paths may start with `~/`, and a relative path is relative to the worktree.
`nestc` has to be the same build as `nest-lsp`: the server reads the libraries
twig's `nestc` writes.

The server's log is in **dev: open language server logs**.
