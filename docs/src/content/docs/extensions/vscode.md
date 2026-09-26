---
title: VS Code
description: Run the experimental Nest extension for VS Code from the repository.
---

:::caution[Experimental]
The VS Code extension is **experimental**. It is not on the Marketplace, it is
run from a checkout in development mode, and its settings may change without
notice. [Zed](../zed/) is the better-supported editor for now.
:::

The extension lives in `editors/vscode`. It gives `.nest` files:

- syntax highlighting, from the same TextMate grammar as the code blocks on
  this site;
- comment toggling, bracket matching and auto-closing pairs;
- diagnostics, hover, go-to-definition and completion from `nest-lsp`, the
  language server. Hover shows a definition's `///` lines as its
  documentation, and completion offers names that are not imported yet,
  adding the import when one is chosen.

## What you need

- VS Code 1.91 or newer.
- Node.js and `npm`, to install the extension's one dependency
  (`vscode-languageclient`).
- `nest-lsp`, `twig` and `nestc`, built by
  [Building from source](../../building-from-source/). Highlighting works
  without them; everything else needs the server.

## Running it in development mode

Install the dependency once:

```sh
cd editors/vscode
npm install
```

Then start a VS Code window with the extension loaded. Either open
`editors/vscode` in VS Code and press <kbd>F5</kbd> (the **Run the Nest
extension** launch configuration), or from a terminal:

```sh
code --extensionDevelopmentPath="$PWD/editors/vscode" path/to/your/project
```

The window that opens is an *Extension Development Host*: it has the extension
loaded, and your normal windows do not. Open a folder with a `nest.toml` in it
and then a `.nest` file; the status bar should say **Nest**, and the server
starts.

There is no build step, since the extension is plain JavaScript. After
changing it, run **Developer: Reload Window** in the development host.

## Finding the server

With nothing configured, the extension runs `nest-lsp` from your `PATH`, and
the server finds `twig` and `nestc` there too. If they are not on `PATH` as VS
Code sees it — a VS Code started from the Dock does not read your shell
profile — say where they are in the settings:

```json
{
    "nest.lsp.path": "/path/to/Nest/nestc/target/release/nest-lsp",
    "nest.lsp.twig": "/path/to/Nest/twig/build/release/twig",
    "nest.lsp.nestc": "/path/to/Nest/nestc/target/release/nestc"
}
```

| Setting | Meaning |
|---|---|
| `nest.lsp.path` | the `nest-lsp` to run (default: `nest-lsp` on `PATH`) |
| `nest.lsp.twig` | the `twig` the server prepares workspaces with (default: `NEST_TWIG`, then `PATH`) |
| `nest.lsp.nestc` | the `nestc` twig compiles with (default: twig's own choice, `NESTC` then `PATH`) |
| `nest.trace.server` | `messages` or `verbose` logs the protocol traffic |

Paths may start with `~/`. `twig` and `nestc` there are passed to the server as
`--twig` and `--nestc`. The server restarts on its own when one of the
`nest.lsp` settings changes, and **Nest: Restart Language Server** restarts
it by hand — after rebuilding it, for example.

:::note
`nestc` has to be the same build as `nest-lsp`: the server reads the libraries
twig's `nestc` writes. Rebuild both together with `just build`.
:::

## When something is wrong

The server's log is in the **Output** panel, under **Nest**. It starts with
the arguments the server was given and which `twig` and `nestc` it uses. If
`nest-lsp` cannot be started at all, the extension says so in a notification.
