# Editor support

- `tree-sitter-nest/` — the tree-sitter grammar.
- `zed/` — the Zed extension, which builds that grammar and starts the language
  server (`nestc/lsp`).
- `vscode/` — the VS Code extension (experimental): a TextMate grammar and a
  client for the same language server.

The docs site's Extensions section says how to run each in development mode.

## Changing the grammar

```sh
cd editors/tree-sitter-nest
npm install              # tree-sitter-cli, pinned
npx tree-sitter generate # rewrites src/parser.c, which is committed
npx tree-sitter test     # test/corpus
```

Every `.nest` file in the repository should parse with no `ERROR` or `MISSING`
node:

```sh
npx tree-sitter parse --quiet --stat $(git -C ../.. ls-files '*.nest' | sed 's|^|../../|')
```

`queries/highlights.scm` is the source of truth. `zed/languages/nest/highlights.scm`
is a copy of it, so copy it again after editing.

VS Code does not use tree-sitter. Its grammar,
`vscode/syntaxes/nest.tmLanguage.json`, is a copy of the docs site's
`docs/src/nest/nest.tmLanguage.json`, which is the source of truth; copy it
again after editing that.

## Running in VS Code (experimental)

```sh
cd editors/vscode
npm install
code --extensionDevelopmentPath="$PWD" /path/to/a/project
```

Or open `editors/vscode` in VS Code and press F5. The settings are
`nest.lsp.path`, `nest.lsp.twig` and `nest.lsp.nestc`, and mean what the Zed
ones below do.

## Installing in Zed

Zed builds the grammar from `repository` at `rev` (see `zed/extension.toml`), so
that commit has to be reachable: pushed to GitHub. To try an unpushed grammar,
point `repository` at `file:///<absolute path to this repository>` and `rev` at a
local commit. Don't commit that change.

Then run `zed: install dev extension` and pick `editors/zed`.

## The language server

```sh
cd nestc
cargo build --release -p nest-lsp   # target/release/nest-lsp
```

Put `nest-lsp`, `twig` and `nestc` on `PATH`, or say where they are in Zed's
settings:

```json
"lsp": {
  "nest-lsp": {
    "binary": { "path": "/path/to/nest-lsp" },
    "settings": { "twig": "/path/to/twig", "nestc": "/path/to/nestc" }
  }
}
```

`twig` and `nestc` there become `nest-lsp --twig <path> --nestc <path>`, and
the `twig` and `nestc` initialization options too, since Zed starts a
`binary.path` without asking the extension for its arguments. Without
`nestc`, twig finds it as it always does (`NESTC`, then `PATH`). twig's `nestc`
must be the same build as the server: the server reads libraries it wrote.

The server answers diagnostics, hover, go-to-definition and completion. Hover
shows a definition's `///` lines as its documentation. Completion offers names
that are not imported yet, and adds the import when one is chosen.
