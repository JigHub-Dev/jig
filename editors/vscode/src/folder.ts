import * as fs from "fs";
import * as path from "path";
import * as vscode from "vscode";

export interface JigFolder {
  /** The folder's root, with links resolved. */
  root: string;
  folder: string;
  project: string;
  trunk: string;
}

export function realPath(p: string): string {
  try {
    return fs.realpathSync.native(p);
  } catch {
    return p;
  }
}

/** Walks up from `start` to the first directory that has `.jig/folder.json`, as the CLI does. */
export function findFolder(start: string): JigFolder | undefined {
  let dir = realPath(start);
  for (;;) {
    try {
      const marker = JSON.parse(fs.readFileSync(path.join(dir, ".jig", "folder.json"), "utf8"));
      if (typeof marker.folder === "string" && typeof marker.project === "string") {
        const trunk = typeof marker.trunk === "string" ? marker.trunk : "principal";
        return { root: dir, folder: marker.folder, project: marker.project, trunk };
      }
    } catch {
      // Not here: keep going up.
    }
    const parent = path.dirname(dir);
    if (parent === dir) {
      return undefined;
    }
    dir = parent;
  }
}

/** The jig folder of the active file, else of the first workspace folder that is inside one. */
export function currentFolder(): JigFolder | undefined {
  const active = vscode.window.activeTextEditor?.document.uri;
  if (active?.scheme === "file") {
    const found = findFolder(path.dirname(active.fsPath));
    if (found) {
      return found;
    }
  }
  for (const workspace of vscode.workspace.workspaceFolders ?? []) {
    const found = workspace.uri.scheme === "file" ? findFolder(workspace.uri.fsPath) : undefined;
    if (found) {
      return found;
    }
  }
  return undefined;
}

/** `file` as a path inside the folder with `/` separators; `undefined` outside it or in `.jig/`. */
export function relativeIn(folder: JigFolder, file: string): string | undefined {
  const real = path.join(realPath(path.dirname(file)), path.basename(file));
  const rel = path.relative(folder.root, real);
  if (!rel || rel === ".." || rel.startsWith(".." + path.sep) || path.isAbsolute(rel)) {
    return undefined;
  }
  const slashed = rel.split(path.sep).join("/");
  // A leading `-` would be read by the CLI as an option.
  if (slashed === ".jig" || slashed.startsWith(".jig/") || slashed.startsWith("-")) {
    return undefined;
  }
  return slashed;
}
