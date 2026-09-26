// Starts `nest-lsp` for Nest files.
//
// The server is `nest.lsp.path`, or `nest-lsp` on `PATH`. `nest.lsp.twig` and
// `nest.lsp.nestc` become `--twig` and `--nestc`, and the `twig` and `nestc`
// initialization options too, the way the Zed extension passes them.

const os = require('node:os');
const path = require('node:path');
const vscode = require('vscode');
const { LanguageClient } = require('vscode-languageclient/node');

/** @type {LanguageClient | undefined} */
let client;

/** @param {vscode.ExtensionContext} context */
async function activate(context) {
    context.subscriptions.push(
        vscode.commands.registerCommand('nest.restartServer', restart),
        vscode.workspace.onDidChangeConfiguration((event) => {
            if (event.affectsConfiguration('nest.lsp')) {
                restart();
            }
        }),
    );
    await start();
}

async function start() {
    const config = vscode.workspace.getConfiguration('nest.lsp');
    const command = absolute(config.get('path', '')) || 'nest-lsp';
    const args = [];
    const options = {};
    for (const name of ['twig', 'nestc']) {
        const value = absolute(config.get(name, ''));
        if (value) {
            args.push(`--${name}`, value);
            options[name] = value;
        }
    }

    client = new LanguageClient(
        'nest',
        'Nest',
        { command, args },
        {
            documentSelector: [{ scheme: 'file', language: 'nest' }],
            initializationOptions: options,
        },
    );
    try {
        await client.start();
    } catch (error) {
        client = undefined;
        vscode.window.showErrorMessage(
            `Could not start \`${command}\`: ${error.message ?? error}. Build it with ` +
                '`cargo build --release -p nest-lsp` in `nestc` and put it on PATH, ' +
                'or set `nest.lsp.path`.',
        );
    }
}

async function restart() {
    await stop();
    await start();
}

async function stop() {
    if (client) {
        const running = client;
        client = undefined;
        await running.stop();
    }
}

// A path from the settings, as the server has to be given it: `~/` is the home
// directory, and a relative path is relative to the first workspace folder.
function absolute(value) {
    if (!value) {
        return '';
    }
    if (value.startsWith('~/')) {
        return path.join(os.homedir(), value.slice(2));
    }
    const folder = vscode.workspace.workspaceFolders?.[0];
    if (path.isAbsolute(value) || !folder || !value.includes(path.sep)) {
        return value;
    }
    return path.join(folder.uri.fsPath, value);
}

module.exports = { activate, deactivate: stop };
