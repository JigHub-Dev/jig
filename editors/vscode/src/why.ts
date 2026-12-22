import * as vscode from "vscode";
import { JigError, jigInFolder } from "./cli";
import { readTrunk } from "./content";
import { findFolder, JigFolder, relativeIn } from "./folder";
import { lineInTip, splitLines } from "./lines";
import { WhyLine } from "./types";

/** How long the tip's content of a file is reused. */
const CACHE_MS = 30_000;
const MAX_CHARS = 2_000_000;

type Answer = { kind: "change"; line: WhyLine } | { kind: "message"; text: string };

interface Entry {
  at: number;
  lines: Promise<string[]>;
  why: Map<number, Promise<WhyLine | undefined>>;
}

/** `jig why <path>:<line> --json`; `folder` and `base_tx` mean the line was read as one of the draft. */
interface WhyReply {
  folder?: string;
  base_tx?: number;
  line?: WhyLine;
}

export class Why implements vscode.HoverProvider {
  private readonly cache = new Map<string, Entry>();
  private readonly drafts = new Map<string, { at: number; reply: Promise<WhyReply> }>();
  /** Whether this jig takes draft line numbers; unknown until an answer says so. */
  private draftLines?: boolean;
  /** The position `jig: Why…` asked for, so the hover answers even with `jig.why.hover` off. */
  private asked?: string;

  clear(): void {
    this.cache.clear();
    this.drafts.clear();
  }

  /** Forgets what jig can do too: its binary may be another now. */
  reset(): void {
    this.clear();
    this.draftLines = undefined;
  }

  async show(): Promise<void> {
    const editor = vscode.window.activeTextEditor;
    if (!editor) {
      return;
    }
    this.asked = key(editor.document, editor.selection.active);
    await vscode.commands.executeCommand("editor.action.showHover");
  }

  async provideHover(
    document: vscode.TextDocument,
    position: vscode.Position,
    token: vscode.CancellationToken,
  ): Promise<vscode.Hover | undefined> {
    const asked = this.asked === key(document, position);
    if (asked) {
      this.asked = undefined;
    }
    if (!asked && !vscode.workspace.getConfiguration("jig").get<boolean>("why.hover")) {
      return undefined;
    }
    if (document.uri.scheme !== "file" || document.getText().length > MAX_CHARS) {
      return undefined;
    }
    const folder = findFolder(vscode.Uri.joinPath(document.uri, "..").fsPath);
    const file = folder && relativeIn(folder, document.uri.fsPath);
    if (!folder || !file) {
      return undefined;
    }
    let answer: Answer;
    try {
      answer = await this.ask(folder, file, document, position.line);
    } catch (error) {
      // A file that no change of the trunk has is the ordinary case of a new one.
      if (error instanceof JigError && error.code === "NotFound") {
        answer = { kind: "message", text: "Este archivo todavía no está en el tronco." };
      } else {
        answer = { kind: "message", text: error instanceof Error ? error.message : String(error) };
        if (!asked) {
          return undefined;
        }
      }
    }
    return token.isCancellationRequested ? undefined : hover(answer, folder);
  }

  private async ask(folder: JigFolder, file: string, document: vscode.TextDocument, line: number): Promise<Answer> {
    if (this.draftLines === false) {
      return this.askTip(folder, file, document, line);
    }
    let failure: unknown;
    try {
      const answer = await this.askDraft(folder, file, document, line);
      if (answer) {
        return answer;
      }
    } catch (error) {
      // An older jig refuses a new file, or a line past the end of the tip's.
      const refused = error instanceof JigError && ["NotFound", "InvalidArgument"].includes(error.code);
      if (this.draftLines || !refused) {
        throw error;
      }
      failure = error;
    }
    try {
      return await this.askTip(folder, file, document, line);
    } catch (error) {
      // `askTip` may find out that this jig does read draft lines: then the first refusal stands.
      throw failure && this.draftLines ? failure : error;
    }
  }

  /** Asks with the line of the saved file. `undefined`: this jig read it as a line of the tip. */
  private async askDraft(
    folder: JigFolder,
    file: string,
    document: vscode.TextDocument,
    line: number,
  ): Promise<Answer | undefined> {
    const stat = await vscode.workspace.fs.stat(document.uri);
    let saved = line;
    if (line >= splitLines(document.getText()).length) {
      return { kind: "message", text: "" };
    }
    if (document.isDirty) {
      const disk = Buffer.from(await vscode.workspace.fs.readFile(document.uri)).toString("utf8");
      const found = lineInTip(splitLines(document.getText()), splitLines(disk), line);
      if (typeof found !== "number") {
        return { kind: "message", text: "Línea sin guardar." };
      }
      saved = found;
    }
    const id = `${folder.root}\0${file}:${saved}:${stat.mtime}:${stat.size}`;
    let entry = this.drafts.get(id);
    if (!entry || Date.now() - entry.at > CACHE_MS) {
      const reply = jigInFolder<WhyReply>(folder, ["why", `${file}:${saved + 1}`]);
      entry = { at: Date.now(), reply };
      this.drafts.set(id, entry);
      reply.catch(() => this.drafts.delete(id));
    }
    const reply = await entry.reply;
    if (reply.folder === undefined || reply.base_tx === undefined) {
      this.draftLines = false;
      this.drafts.clear();
      return undefined;
    }
    this.draftLines = true;
    const found = reply.line;
    if (found?.draft) {
      return { kind: "message", text: "Línea de tu borrador: todavía no ha entrado al tronco." };
    }
    if (!found || found.tx === null) {
      return { kind: "message", text: "jig no pudo atribuir esta línea a un cambio." };
    }
    return { kind: "change", line: found };
  }

  /** For a jig whose `why` only knows the tip: maps the editor's line to it. */
  private async askTip(folder: JigFolder, file: string, document: vscode.TextDocument, line: number): Promise<Answer> {
    const id = `${folder.root}\0${file}`;
    let entry = this.cache.get(id);
    if (!entry || Date.now() - entry.at > CACHE_MS) {
      const lines = readTrunk(folder, file).then((c) => {
        if (c.binary) {
          throw new JigError("El archivo del tronco es binario.");
        }
        return splitLines(c.text);
      });
      entry = { at: Date.now(), lines, why: new Map() };
      this.cache.set(id, entry);
      lines.catch(() => this.cache.delete(id));
    }
    const tip = await entry.lines;
    const draft = document.getText().split("\n").map((l) => (l.endsWith("\r") ? l.slice(0, -1) : l));
    // The editor shows an empty line after a final newline; the file does not have it.
    if (draft.length > 1 && draft[draft.length - 1] === "") {
      draft.pop();
    }
    if (line >= draft.length) {
      return { kind: "message", text: "" };
    }
    const at = lineInTip(draft, tip, line);
    if (at === null) {
      return { kind: "message", text: "Línea de tu borrador: todavía no ha entrado al tronco." };
    }
    if (at === undefined) {
      return { kind: "message", text: "El borrador difiere demasiado del tronco para saber qué línea es." };
    }
    let pending = entry.why.get(at);
    if (!pending) {
      pending = jigInFolder<WhyReply>(folder, ["why", `${file}:${at + 1}`]).then((r) => {
        if (r.folder !== undefined) {
          this.draftLines = true;
          throw new JigError("jig lee líneas del borrador; vuelve a pasar el ratón.");
        }
        return r.line;
      });
      entry.why.set(at, pending);
      pending.catch(() => entry?.why.delete(at));
    }
    const found = await pending;
    // `text` is cut at 200 characters. A difference means the tip moved since it was read.
    if (found && !Array.from(tip[at]).slice(0, 200).join("").startsWith(found.text.replace(/\r$/, ""))) {
      this.cache.delete(id);
      return { kind: "message", text: "El tronco cambió; vuelve a pasar el ratón." };
    }
    if (!found || found.tx === null) {
      return { kind: "message", text: "jig no pudo atribuir esta línea a un cambio." };
    }
    return { kind: "change", line: found };
  }
}

function key(document: vscode.TextDocument, position: vscode.Position): string {
  return `${document.uri.toString()}:${position.line}`;
}

function hover(answer: Answer, folder: JigFolder): vscode.Hover | undefined {
  // Everything the server wrote goes through `appendText` into an untrusted string.
  const info = new vscode.MarkdownString();
  info.isTrusted = false;
  if (answer.kind === "message") {
    if (!answer.text) {
      return undefined;
    }
    info.appendText(`jig: ${answer.text}`);
    return new vscode.Hover(info);
  }
  const line = answer.line;
  const tx = Number(line.tx);
  const date = line.time_unix_ms ? new Date(line.time_unix_ms).toLocaleString() : "";
  const who = [line.human, line.agent].filter(Boolean).join(" · ");
  info.appendText(`@${tx} · ${who || "?"} · ${date}\n\n`);
  info.appendText(`${line.motive ?? ""}\n\n`);
  if (line.task && line.task !== line.motive) {
    info.appendText(`Tarea: ${line.task}\n\n`);
  }
  if (line.note) {
    info.appendText(line.note);
  }
  // The only trusted text is this link, built here, and it may run one command.
  const change = `${line.trunk ?? folder.trunk}@${tx}`;
  const args = encodeURIComponent(JSON.stringify([change, folder.root])).replace(/\(/g, "%28").replace(/\)/g, "%29");
  const link = new vscode.MarkdownString(`[Show change](command:jig.showChange?${args})`);
  link.isTrusted = { enabledCommands: ["jig.showChange"] };
  return new vscode.Hover([info, link]);
}
