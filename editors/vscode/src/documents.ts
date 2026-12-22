import * as path from "path";
import * as vscode from "vscode";
import { jigJson, jigText } from "./cli";
import { readTrunk } from "./content";
import { currentFolder, findFolder } from "./folder";
import { PathOp, ShowResult } from "./types";

export const BASE_SCHEME = "jig-base";
export const SHOW_SCHEME = "jig-show";

/** The left side of a diff: the file as the folder's base holds it, or nothing. */
const baseProvider: vscode.TextDocumentContentProvider = {
  async provideTextDocumentContent(uri) {
    const query = JSON.parse(uri.query) as { root: string; file: string; tx: number | null };
    const folder = findFolder(query.root);
    if (!folder || query.tx === null) {
      return "";
    }
    const content = await readTrunk(folder, query.file, query.tx);
    return content.binary ? "(archivo binario)\n" : content.text;
  },
};

function render(r: ShowResult): string {
  const date = r.time_unix_ms ? new Date(r.time_unix_ms).toLocaleString() : "";
  const out = [`@${r.tx}  ${r.agent ?? ""}  ${date}`, r.motive ?? ""];
  if (r.task && r.task !== r.motive) {
    out.push(`Tarea: ${r.task}`);
  }
  const notes = r.agent_says?.notes?.text;
  if (notes) {
    out.push("", "Notas (lo que dice el agente, sin verificar):", ...notes.split("\n").map((l) => `  | ${l}`));
  }
  for (const link of r.links?.out ?? []) {
    out.push(`${link.kind} @${link.tx}`);
  }
  for (const link of r.links?.in ?? []) {
    out.push(`${link.kind} (desde @${link.tx})`);
  }
  for (const note of r.post_notes ?? []) {
    const open = note.kind === "review-concern" && !note.closed_by ? " ABIERTA" : "";
    out.push("", `${note.id} [${note.kind}]${open} ${note.agent}`, ...note.text.split("\n").map((l) => `  | ${l}`));
  }
  for (const file of r.diff?.files ?? []) {
    const name = file.from && file.from !== file.path ? `${file.from} → ${file.path}` : file.path;
    out.push("", `diff ${name} (${file.op}, +${file.added ?? 0} -${file.removed ?? 0})`);
    if (file.note) {
      out.push(file.note);
    }
    for (const h of file.hunks ?? []) {
      out.push(`@@ -${h.old_start},${h.old_lines} +${h.new_start},${h.new_lines} @@`);
      for (const line of h.lines) {
        out.push((line.kind === "add" ? "+" : line.kind === "del" ? "-" : " ") + line.text);
        if (line.no_newline) {
          out.push("\\ No newline at end of file");
        }
      }
    }
  }
  return out.join("\n") + "\n";
}

/** A change and its diff as a read-only text document: one call, or two of plain text with an older jig. */
const showProvider: vscode.TextDocumentContentProvider = {
  async provideTextDocumentContent(uri) {
    const query = JSON.parse(uri.query) as { cwd: string; change: string };
    try {
      const shown = await jigJson<ShowResult>(query.cwd, ["show", query.change, "--diff", "--all"]);
      if (shown.diff) {
        return render(shown);
      }
    } catch {
      // The text commands below report what is wrong.
    }
    const card = await jigText(query.cwd, ["show", query.change]);
    const diff = await jigText(query.cwd, ["show", query.change, "--diff"]);
    return `${card}\n${diff}`;
  },
};

export function registerDocuments(): vscode.Disposable[] {
  return [
    vscode.workspace.registerTextDocumentContentProvider(BASE_SCHEME, baseProvider),
    vscode.workspace.registerTextDocumentContentProvider(SHOW_SCHEME, showProvider),
  ];
}

export async function openDiff(root: string, change: PathOp, baseTx: number): Promise<void> {
  const side = (tx: number | null) =>
    vscode.Uri.from({
      scheme: BASE_SCHEME,
      path: "/" + change.path,
      query: JSON.stringify({ root, file: change.path, tx }),
    });
  const left = side(change.op === "add" ? null : baseTx);
  const right = change.op === "delete" ? side(null) : vscode.Uri.file(path.join(root, change.path));
  await vscode.commands.executeCommand("vscode.diff", left, right, `${path.basename(change.path)} (@${baseTx} ↔ carpeta)`);
}

/** `change` is `@12` or `trunk@12`. */
export async function openChange(change: string, cwd?: string): Promise<void> {
  if (!/^[A-Za-z0-9._\/~+-]*@\d+$/.test(change) || change.startsWith("-")) {
    throw new Error(`Cambio no válido: ${change}`);
  }
  const from = cwd ?? currentFolder()?.root;
  if (!from) {
    throw new Error("Abre una carpeta de jig para ver un cambio.");
  }
  const uri = vscode.Uri.from({
    scheme: SHOW_SCHEME,
    path: "/" + change.replace(/\//g, "-") + ".diff",
    query: JSON.stringify({ cwd: from, change }),
  });
  const document = await vscode.workspace.openTextDocument(uri);
  await vscode.window.showTextDocument(document, { preview: true });
}
