import * as path from "path";
import * as vscode from "vscode";
import { State } from "./state";
import { Conflict, FolderRow } from "./types";

// Server text only goes into labels, descriptions and string tooltips, which VS Code shows as plain text.

abstract class Provider<T> implements vscode.TreeDataProvider<T> {
  private readonly changed = new vscode.EventEmitter<void>();
  readonly onDidChangeTreeData = this.changed.event;

  constructor(protected readonly state: State) {
    state.onDidChange(() => this.changed.fire());
  }

  getTreeItem(element: T): vscode.TreeItem {
    return this.item(element);
  }

  abstract item(element: T): vscode.TreeItem;
  abstract getChildren(element?: T): T[];
}

function note(text: string, icon = "info"): vscode.TreeItem {
  const item = new vscode.TreeItem(text);
  item.tooltip = text;
  item.iconPath = new vscode.ThemeIcon(icon);
  return item;
}

const OPS = {
  add: { letter: "A", icon: "diff-added" },
  modify: { letter: "M", icon: "diff-modified" },
  delete: { letter: "D", icon: "diff-removed" },
};

export class ChangesView extends Provider<vscode.TreeItem> {
  item(element: vscode.TreeItem): vscode.TreeItem {
    return element;
  }

  getChildren(element?: vscode.TreeItem): vscode.TreeItem[] {
    if (element) {
      return [];
    }
    const { folder, status, error } = this.state.snapshot;
    if (!folder) {
      return [note("Esta área de trabajo no está en una carpeta de jig («jig: Start task…»).")];
    }
    if (!status) {
      return [note(error ?? "Sin datos todavía.", error ? "error" : "info")];
    }
    const items = status.draft.changes.map((change) => {
      const item = new vscode.TreeItem(path.basename(change.path));
      const dir = path.dirname(change.path);
      const op = OPS[change.op] ?? OPS.modify;
      item.description = `${op.letter}${dir === "." ? "" : "  " + dir}`;
      item.tooltip = change.path;
      item.iconPath = new vscode.ThemeIcon(op.icon);
      item.command = {
        command: "jig.openDiff",
        title: "Abrir diff",
        arguments: [folder.root, change, status.base_tx],
      };
      return item;
    });
    if (status.draft.total > items.length) {
      items.push(note(`… y ${status.draft.total - items.length} más`));
    }
    if (status.draft.total === 0) {
      items.push(note("Borrador vacío: no hay cambios sin entrar."));
    }
    if (status.behind_total > 0) {
      items.push(note(`El tronco (@${status.tip}) tiene ${status.behind_total} archivo(s) nuevos: jig: Sync`, "cloud-download"));
    }
    return items;
  }
}

export class ConflictsView extends Provider<Conflict> {
  item(conflict: Conflict): vscode.TreeItem {
    const item = new vscode.TreeItem(conflict.path);
    const theirs = conflict.theirs_change;
    item.description = theirs?.tx ? `@${theirs.tx} ${theirs.agent ?? ""}` : conflict.kind;
    const next =
      conflict.marks === "pending"
        ? "Ejecuta «jig: Sync» para marcar los tramos."
        : conflict.marks === "none"
          ? `Sin marcas: jig resolve ${conflict.path} --mine o --theirs`
          : `Edita y cierra con: jig resolve ${conflict.path}`;
    item.tooltip = [conflict.kind, theirs?.motive, conflict.note, next].filter(Boolean).join("\n");
    item.iconPath = new vscode.ThemeIcon("warning");
    const root = this.state.snapshot.folder?.root;
    if (root) {
      item.command = { command: "jig.openConflict", title: "Abrir", arguments: [root, conflict.path] };
    }
    return item;
  }

  getChildren(element?: Conflict): Conflict[] {
    return element ? [] : (this.state.snapshot.status?.conflicts ?? []);
  }
}

type Person = { row: FolderRow } | { path: string } | { message: string };

export class PeopleView extends Provider<Person> {
  item(element: Person): vscode.TreeItem {
    if ("message" in element) {
      return note(element.message);
    }
    if ("path" in element) {
      const item = new vscode.TreeItem(element.path);
      item.iconPath = vscode.ThemeIcon.File;
      return item;
    }
    const row = element.row;
    const mine = row.folder !== undefined && row.folder === this.state.snapshot.folder?.folder;
    const item = new vscode.TreeItem(
      `${row.agent ?? "(sin nombre)"}${mine ? " (esta carpeta)" : ""}`,
      row.paths?.length ? vscode.TreeItemCollapsibleState.Collapsed : vscode.TreeItemCollapsibleState.None,
    );
    item.description = `${row.folder ?? "otra máquina"} · ${row.task ?? ""}`;
    item.tooltip = [row.task, row.path].filter(Boolean).join("\n");
    item.iconPath = new vscode.ThemeIcon(row.folder ? "person" : "remote");
    return item;
  }

  getChildren(element?: Person): Person[] {
    if (element) {
      if (!("row" in element)) {
        return [];
      }
      const paths: Person[] = (element.row.paths ?? []).map((p) => ({ path: p }));
      const omitted = element.row.omitted_paths ?? 0;
      return omitted > 0 ? [...paths, { message: `… y ${omitted} más` }] : paths;
    }
    const { people, peopleError } = this.state.snapshot;
    if (peopleError) {
      return [{ message: peopleError }];
    }
    return people.length ? people.map((row) => ({ row })) : [{ message: "Nadie con una carpeta ocupada." }];
  }
}
