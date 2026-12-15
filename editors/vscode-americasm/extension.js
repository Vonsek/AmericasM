// AmericasM editor support: points the Lua language server at the bundled AmericasM stubs and
// can drop the TypeScript declarations into a resource folder.
"use strict";

const vscode = require("vscode");
const path = require("path");
const fs = require("fs");

const LUA_EXTENSION = "sumneko.lua";
const GLOBALS = ["exports", "lib", "source", "GlobalState", "Citizen", "vector3", "json"];

function sdkDir(context) {
  return path.join(context.extensionPath, "sdk");
}

/** Adds the bundled stubs to Lua.workspace.library, dropping copies from older versions. */
async function setupLua(context, quiet) {
  const folders = vscode.workspace.workspaceFolders;
  if (!folders || folders.length === 0) {
    if (!quiet) {
      vscode.window.showWarningMessage("AmericasM: open a resource folder first.");
    }
    return;
  }
  const config = vscode.workspace.getConfiguration("Lua");
  const ours = sdkDir(context);
  const library = (config.get("workspace.library") || []).filter(
    (p) => typeof p !== "string" || !/vscode-americasm[^\\/]*[\\/]sdk$/.test(p) || p === ours
  );
  const changed = !library.includes(ours);
  if (changed) {
    library.push(ours);
    await config.update("workspace.library", library, vscode.ConfigurationTarget.Workspace);
  }
  if (config.get("runtime.version") !== "Lua 5.4") {
    await config.update("runtime.version", "Lua 5.4", vscode.ConfigurationTarget.Workspace);
  }
  const globals = config.get("diagnostics.globals") || [];
  const missing = GLOBALS.filter((g) => !globals.includes(g));
  if (missing.length > 0) {
    await config.update(
      "diagnostics.globals",
      globals.concat(missing),
      vscode.ConfigurationTarget.Workspace
    );
  }
  if (!quiet) {
    vscode.window.showInformationMessage("AmericasM: Lua completion and types are set up for this workspace.");
  } else if (changed && !vscode.extensions.getExtension(LUA_EXTENSION)) {
    const pick = await vscode.window.showInformationMessage(
      "AmericasM: install the Lua extension (sumneko.lua) to get completion for natives and events.",
      "Install"
    );
    if (pick === "Install") {
      await vscode.commands.executeCommand("workbench.extensions.installExtension", LUA_EXTENSION);
    }
  }
}

/** Copies americasm.d.ts into types/ of the chosen folder so TypeScript picks it up. */
async function setupTypeScript(context, uri) {
  let folder = uri && uri.fsPath;
  if (!folder) {
    const ws = await vscode.window.showWorkspaceFolderPick({ placeHolder: "Resource folder for the TypeScript types" });
    if (!ws) {
      return;
    }
    folder = ws.uri.fsPath;
  }
  if (fs.existsSync(folder) && fs.statSync(folder).isFile()) {
    folder = path.dirname(folder);
  }
  const dest = path.join(folder, "types", "americasm.d.ts");
  fs.mkdirSync(path.dirname(dest), { recursive: true });
  fs.copyFileSync(path.join(sdkDir(context), "americasm.d.ts"), dest);
  vscode.window.showInformationMessage(
    `AmericasM: wrote ${path.relative(folder, dest)}. Keep it inside the folders your tsconfig.json includes.`
  );
}

function activate(context) {
  context.subscriptions.push(
    vscode.commands.registerCommand("americasm.setupLua", () => setupLua(context, false)),
    vscode.commands.registerCommand("americasm.setupTypeScript", (uri) => setupTypeScript(context, uri))
  );
  if (vscode.workspace.getConfiguration("americasm").get("autoSetupLua", true)) {
    setupLua(context, true).catch((err) => console.error("AmericasM Lua setup failed", err));
  }
}

function deactivate() {}

module.exports = { activate, deactivate };
