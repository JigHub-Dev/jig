import * as vscode from "vscode";
import { jigInFolder, jigJson } from "./cli";
import { currentFolder, JigFolder } from "./folder";
import { FolderRow, Status } from "./types";

export interface Snapshot {
  folder?: JigFolder;
  status?: Status;
  people: FolderRow[];
  error?: string;
  peopleError?: string;
}

/** What the views and the status bar show: the last `status` and `folders`. */
export class State implements vscode.Disposable {
  snapshot: Snapshot = { people: [] };
  private readonly changed = new vscode.EventEmitter<void>();
  readonly onDidChange = this.changed.event;
  private running?: Promise<void>;
  private again = false;
  private photo = false;
  /** An older jig refuses `--no-photo`; then every `status` may record one. */
  private noPhoto = true;
  private timer?: NodeJS.Timeout;

  /** Refreshes soon; several calls in a row make one. Each `jig status` records a photo. */
  schedule(delayMs = 2000): void {
    clearTimeout(this.timer);
    this.timer = setTimeout(() => void this.refresh(), delayMs);
  }

  /** `jig` may be another binary now. */
  reset(): void {
    this.noPhoto = true;
  }

  /**
   * Never two refreshes at once: a call during one repeats it afterwards. Only a refresh the person
   * asked for (`photo`) lets `status` record a photo.
   */
  refresh(photo = false): Promise<void> {
    this.photo ||= photo;
    if (this.running) {
      this.again = true;
      return this.running;
    }
    this.running = (async () => {
      do {
        this.again = false;
        const quiet = this.noPhoto && !this.photo;
        this.photo = false;
        this.snapshot = await read(quiet, () => (this.noPhoto = false));
        this.changed.fire();
      } while (this.again);
    })().finally(() => {
      this.running = undefined;
    });
    return this.running;
  }

  dispose(): void {
    clearTimeout(this.timer);
    this.changed.dispose();
  }
}

async function status(folder: JigFolder, quiet: boolean, refused: () => void): Promise<Status> {
  if (quiet) {
    try {
      return await jigInFolder<Status>(folder, ["status", "--no-photo"]);
    } catch (error) {
      if (!(error instanceof Error && error.message.includes("--no-photo"))) {
        throw error;
      }
      refused();
    }
  }
  return jigInFolder<Status>(folder, ["status"]);
}

async function read(quiet: boolean, refused: () => void): Promise<Snapshot> {
  const folder = currentFolder();
  const snapshot: Snapshot = { folder, people: [] };
  const project = folder?.project || vscode.workspace.getConfiguration("jig").get<string>("project");
  const message = (error: unknown) => (error instanceof Error ? error.message : String(error));
  if (folder) {
    try {
      snapshot.status = await status(folder, quiet, refused);
    } catch (error) {
      snapshot.error = message(error);
    }
  }
  if (project) {
    try {
      const cwd = folder?.root ?? vscode.workspace.workspaceFolders?.[0]?.uri.fsPath;
      if (cwd) {
        const result = await jigJson<{ folders: FolderRow[] }>(cwd, ["folders", "--project", project]);
        // Rows without a state are agents present from another machine.
        snapshot.people = result.folders.filter((row) => row.state === undefined || row.state === "busy");
      }
    } catch (error) {
      snapshot.peopleError = message(error);
    }
  }
  return snapshot;
}
