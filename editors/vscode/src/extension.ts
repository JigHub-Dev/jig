import * as path from "path";
import * as vscode from "vscode";
import { showError } from "./cli";
import { Commands } from "./commands";
import { openChange, openDiff, registerDocuments } from "./documents";
import { findFolder, relativeIn } from "./folder";
import { State } from "./state";
import { ChangesView, ConflictsView, PeopleView } from "./views";
import { Why } from "./why";

export function activate(context: vscode.ExtensionContext): void {
  const state = new State();
  const output = vscode.window.createOutputChannel("jig");
  const commands = new Commands(state, output);
  const why = new Why();

  const bar = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Left, 100);
  bar.command = "jig.changes.focus";
  const paintBar = () => {
    const { folder, status, error } = state.snapshot;
    if (!folder) {
      bar.hide();
      return;
    }
    // `$(…)` in the task would be drawn as an icon.
    const task = (status?.task ?? "").replace(/\$\(/g, "$ (");
    const short = task.length > 40 ? task.slice(0, 39) + "…" : task;
    const conflicts = status?.conflicts.length ?? 0;
    bar.text = status
      ? `$(source-control) ${folder.folder}${short ? " · " + short : ""} · ${status.draft.total}` +
        (conflicts ? ` $(warning) ${conflicts}` : "")
      : `$(source-control) ${folder.folder}${error ? " $(error)" : ""}`;
    bar.tooltip = status
      ? `jig ${folder.folder}: ${status.draft.total} cambio(s), base @${status.base_tx}, tronco @${status.tip}\n${status.task ?? ""}`
      : (error ?? "jig");
    bar.show();
  };
  state.onDidChange(paintBar);
  // After a land or a sync the same line may answer something else.
  state.onDidChange(() => why.clear());

  const run = (command: string, action: (...args: any[]) => unknown) =>
    vscode.commands.registerCommand(command, async (...args: any[]) => {
      try {
        await action(...args);
      } catch (error) {
        await showError(error);
      }
    });

  // Edits made outside the editor (an agent in a terminal) count too, while the window is in front.
  const changedOnDisk = (uri: vscode.Uri) => {
    const folder = state.snapshot.folder;
    if (uri.scheme === "file" && folder && vscode.window.state.focused && relativeIn(folder, uri.fsPath)) {
      state.schedule(5000);
    }
  };
  const watcher = vscode.workspace.createFileSystemWatcher("**/*");

  context.subscriptions.push(
    state,
    output,
    bar,
    watcher,
    watcher.onDidCreate(changedOnDisk),
    watcher.onDidChange(changedOnDisk),
    watcher.onDidDelete(changedOnDisk),
    ...registerDocuments(),
    vscode.window.registerTreeDataProvider("jig.changes", new ChangesView(state)),
    vscode.window.registerTreeDataProvider("jig.conflicts", new ConflictsView(state)),
    vscode.window.registerTreeDataProvider("jig.people", new PeopleView(state)),
    vscode.languages.registerHoverProvider({ scheme: "file" }, why),
    run("jig.start", () => commands.start()),
    run("jig.land", () => commands.land()),
    run("jig.sync", () => commands.sync()),
    run("jig.release", () => commands.release()),
    run("jig.refresh", () => {
      why.reset();
      state.reset();
      return state.refresh(true);
    }),
    run("jig.why", () => why.show()),
    run("jig.showChange", async (change?: string, cwd?: string) => {
      let wanted = change;
      if (!wanted) {
        const typed = await vscode.window.showInputBox({ prompt: "Cambio (@12 o tronco@12)" });
        if (!typed) {
          return;
        }
        wanted = /^\d+$/.test(typed.trim()) ? `@${typed.trim()}` : typed.trim();
      }
      await openChange(wanted, cwd);
    }),
    run("jig.openDiff", openDiff),
    run("jig.openConflict", async (root: string, file: string) => {
      if (!findFolder(root)) {
        return;
      }
      const document = await vscode.workspace.openTextDocument(vscode.Uri.file(path.join(root, file)));
      const editor = await vscode.window.showTextDocument(document);
      for (let line = 0; line < document.lineCount; line++) {
        if (document.lineAt(line).text.startsWith("<<<<<<<")) {
          const at = new vscode.Position(line, 0);
          editor.selection = new vscode.Selection(at, at);
          editor.revealRange(new vscode.Range(at, at), vscode.TextEditorRevealType.InCenter);
          break;
        }
      }
    }),
    vscode.workspace.onDidSaveTextDocument(() => state.schedule()),
    vscode.workspace.onDidChangeWorkspaceFolders(() => state.schedule(100)),
    vscode.workspace.onDidChangeConfiguration((e) => {
      if (e.affectsConfiguration("jig")) {
        why.reset();
        state.reset();
        state.schedule(100);
      }
    }),
    vscode.window.onDidChangeActiveTextEditor((editor) => {
      const uri = editor?.document.uri;
      // Only a file of another jig folder changes what is shown.
      if (uri?.scheme === "file") {
        const folder = findFolder(path.dirname(uri.fsPath));
        if (folder && folder.root !== state.snapshot.folder?.root) {
          state.schedule(100);
        }
      }
    }),
    vscode.window.onDidChangeWindowState((w) => {
      if (w.focused) {
        state.schedule();
      }
    }),
  );

  void state.refresh();
}

export function deactivate(): void {}
