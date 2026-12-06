'use strict';

const { spawn } = require('node:child_process');
const { once } = require('node:events');
const { constants } = require('node:fs');
const { access, lstat, stat } = require('node:fs/promises');
const { homedir } = require('node:os');
const { delimiter, isAbsolute, join } = require('node:path');
const vscode = require('vscode');
const { LanguageClient } = require('vscode-languageclient/node');

const serverName = 'opaal-language-server';
let client;
let deactivating = false;

class OpaalLanguageClient extends LanguageClient {
    #serverProcess;
    #stopping;

    constructor(executable, args, options) {
        super('opaal', 'OPAAL', async () => {
            const child = spawn(executable, args, { cwd: homedir(), shell: false });
            this.#serverProcess = child;
            await once(child, 'spawn');
            return child;
        }, { ...options, connectionOptions: { maxRestartCount: 0 } });
    }

    stop(timeout) {
        this.#stopping ??= this.stopServer(timeout);
        return this.#stopping;
    }

    async stopServer(timeout) {
        try {
            // The language client only supports protocol shutdown after initialization.
            if (this.isRunning()) {
                await super.stop(timeout);
            }
        } catch {
            // The language client logs protocol shutdown failures.
        }

        const child = this.#serverProcess;
        if (child?.pid === undefined || child.exitCode !== null || child.signalCode !== null) {
            return;
        }
        // EOF also lets the server exit when initialization was rejected.
        child.stdin.end();
        try {
            await once(child, 'exit', { signal: AbortSignal.timeout(1000) });
        } catch {
            child.kill('SIGKILL');
        }
    }
}

function activate(context) {
    let startup;
    const start = () => {
        if (vscode.workspace.isTrusted && !deactivating) {
            startup ??= startClient();
        }
        return startup;
    };

    context.subscriptions.push(vscode.workspace.onDidGrantWorkspaceTrust(start));
    return start();
}

async function startClient() {
    if (vscode.env.remoteName || !['linux', 'darwin'].includes(process.platform)) {
        return;
    }
    const folders = vscode.workspace.workspaceFolders ?? [];
    if (folders.length > 1 || folders.some(folder => folder.uri.scheme !== 'file')) {
        void vscode.window.showWarningMessage('Open one local folder to use the OPAAL language server.');
        return;
    }

    const workspaceFolder = folders[0];
    const options = {
        documentSelector: [{ language: 'opaal', scheme: 'file' }],
        workspaceFolder,
    };
    let executable;
    try {
        executable = await serverPath();
        if (workspaceFolder && process.platform === 'darwin') {
            const manifest = vscode.Uri.joinPath(workspaceFolder.uri, 'opaal.toml');
            try {
                await lstat(manifest.fsPath);
                // The server verifies the manifest type, path and contents.
                options.initializationOptions = { opaal: { projectManifest: manifest.toString() } };
            } catch (error) {
                if (error.code !== 'ENOENT') {
                    throw error;
                }
            }
        }
    } catch (error) {
        if (!deactivating) {
            void vscode.window.showErrorMessage(`OPAAL language server: ${error.message}`);
        }
        return;
    }

    if (!vscode.workspace.isTrusted || deactivating) {
        return;
    }
    const args = workspaceFolder && process.platform === 'linux' ? ['--discover-project'] : [];
    client = new OpaalLanguageClient(executable, args, options);
    try {
        await client.start();
    } catch {
        // The language client reports the error and logs the server output.
    }
}

async function serverPath() {
    const configured = vscode.workspace.getConfiguration('opaal').inspect('serverPath')?.globalValue;
    if (configured !== undefined && configured !== '') {
        if (typeof configured !== 'string' || !isAbsolute(configured)) {
            throw new Error('Set opaal.serverPath to an absolute executable path in User Settings.');
        }
        if (!await isExecutable(configured)) {
            throw new Error('The path in opaal.serverPath is not an executable file.');
        }
        return configured;
    }

    // Relative and empty PATH entries would make selection depend on the working directory.
    for (const directory of (process.env.PATH ?? '').split(delimiter)) {
        if (isAbsolute(directory)) {
            const candidate = join(directory, serverName);
            if (await isExecutable(candidate)) {
                return candidate;
            }
        }
    }
    throw new Error(`Install ${serverName} on the editor's PATH or set opaal.serverPath in User Settings.`);
}

async function isExecutable(candidate) {
    try {
        if ((await stat(candidate)).isFile()) {
            await access(candidate, constants.X_OK);
            return true;
        }
    } catch (error) {
        if (!['EACCES', 'ENOENT', 'ENOTDIR', 'ELOOP'].includes(error.code)) {
            throw error;
        }
    }
    return false;
}

async function deactivate() {
    deactivating = true;
    await client?.dispose();
}

module.exports = { activate, deactivate };
