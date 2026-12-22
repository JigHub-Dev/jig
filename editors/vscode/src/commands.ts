import * as os from "os";
import * as path from "path";
import * as vscode from "vscode";
import { JigError, jigInFolder, jigJson, showError } from "./cli";
import { currentFolder, findFolder, JigFolder, realPath } from "./folder";
import { State } from "./state";
import { LandResult, ReleaseResult, StartResult, SyncResult } from "./types";

export class Commands {
  /** A writing command in flight: a second one waits for the person to try again. */
  private busy?: string;

  constructor(
    private readonly state: State,
    private readonly output: vscode.OutputChannel,
  ) {}

  private async write(title: string, action: () => Promise<void>): Promise<void> {
    if (this.busy) {
      await vscode.window.showInformationMessage(`jig: espera a que termine ${this.busy}.`);
      return;
    }
    this.busy = title;
    try {
      await action();
    } catch (error) {
      this.log(title, [error instanceof Error ? error.message : String(error), ...errorLines(error)]);
      void showError(error);
    } finally {
      this.busy = undefined;
      void this.state.refresh();
    }
  }

  private progress<T>(title: string, task: () => Promise<T>): Thenable<T> {
    return vscode.window.withProgress({ location: vscode.ProgressLocation.Notification, title }, task);
  }

  private log(title: string, lines: string[]): void {
    this.output.appendLine(`== ${title} · ${new Date().toLocaleTimeString()}`);
    for (const line of lines) {
      this.output.appendLine(line);
    }
  }

  /** Writes the result to the output channel and notifies with its first line. */
  private report(title: string, lines: string[], warning = false): void {
    this.log(title, lines);
    const show = "Ver detalle";
    const text = `jig: ${lines[0]}`;
    const buttons = lines.length > 1 ? [show] : [];
    const shown = warning
      ? vscode.window.showWarningMessage(text, ...buttons)
      : vscode.window.showInformationMessage(text, ...buttons);
    void shown.then((answer) => {
      if (answer === show) {
        this.output.show();
      }
    });
  }

  private folder(): JigFolder {
    const folder = currentFolder();
    if (!folder) {
      throw new JigError("Esta área de trabajo no está en una carpeta de jig (usa «jig: Start task…»).");
    }
    return folder;
  }

  /** What is on the screen is what enters: the folder's unsaved files are saved first. */
  private async save(folder: JigFolder): Promise<void> {
    for (const document of vscode.workspace.textDocuments) {
      if (document.isDirty && document.uri.scheme === "file") {
        if (findFolder(path.dirname(document.uri.fsPath))?.root === folder.root && !(await document.save())) {
          throw new JigError(`No se pudo guardar ${document.uri.fsPath}.`);
        }
      }
    }
  }

  land(): Promise<void> {
    return this.write("jig land", async () => {
      const folder = this.folder();
      const status = this.state.snapshot.folder?.root === folder.root ? this.state.snapshot.status : undefined;
      const motive = await vscode.window.showInputBox({
        title: `jig land · ${folder.folder}${status?.agent ? " · " + status.agent : ""}`,
        prompt: status?.task ? `Por qué (tarea: ${status.task})` : "Por qué",
        ignoreFocusOut: true,
        validateInput: validText,
      });
      if (motive === undefined) {
        return;
      }
      const notes = await vscode.window.showInputBox({
        title: "jig land · notas",
        prompt: "Notas (opcional; Enter para omitir, Esc cancela el land)",
        ignoreFocusOut: true,
      });
      if (notes === undefined) {
        return;
      }
      await this.save(folder);
      const args = ["land", motive.trim(), ...(notes.trim() ? ["--notes", "-"] : [])];
      const result = await this.progress("jig land…", () =>
        jigInFolder<LandResult>(folder, args, { write: true, input: notes.trim() ? notes : undefined }),
      );
      this.report("jig land", landLines(result), result.pending === true || result.checked === false);
    });
  }

  sync(): Promise<void> {
    return this.write("jig sync", async () => {
      const folder = this.folder();
      await this.save(folder);
      const result = await this.progress("jig sync…", () =>
        jigInFolder<SyncResult>(folder, ["sync"], { write: true }),
      );
      const conflicts = result.conflicts ?? [];
      const lines = [
        `Al día con @${result.tip}: ${result.entered?.total ?? 0} archivo(s) llegaron del tronco` +
          (conflicts.length ? `, ${conflicts.length} en conflicto.` : "."),
        ...conflicts.map((c) => `conflicto: ${c.path} (${c.kind})`),
        ...(result.skipped?.length ? [`No se tocaron: ${result.skipped.join(", ")}`] : []),
      ];
      this.report("jig sync", lines, conflicts.length > 0);
      if (conflicts.length) {
        await vscode.commands.executeCommand("jig.conflicts.focus");
      }
    });
  }

  release(): Promise<void> {
    return this.write("jig release", async () => {
      const folder = this.folder();
      await this.save(folder);
      await this.state.refresh();
      const status = this.state.snapshot.status;
      const total = status?.draft.total;
      const yes = "Liberar";
      const answer = await vscode.window.showWarningMessage(
        `¿Liberar la carpeta ${folder.folder}${status?.agent ? " (agente " + status.agent + ")" : ""}?` +
          (total ? ` Tiene ${total} archivo(s) sin entrar; quedan guardados en una foto.` : ""),
        { modal: true },
        yes,
      );
      if (answer !== yes) {
        return;
      }
      const result = await jigInFolder<ReleaseResult>(folder, ["release"], { write: true });
      const pending = result.unlanded?.total ?? 0;
      this.report("jig release", [
        result.already ? `La carpeta ${result.folder} ya no estaba a tu nombre.` : `Carpeta ${result.folder} liberada.`,
        ...(pending && result.photo ? [`${pending} archivo(s) sin entrar, en la foto ${result.photo} (jig undo ${result.photo}).`] : []),
        ...(result.warning ? [`Aviso: ${result.warning}`] : []),
      ]);
    });
  }

  start(): Promise<void> {
    return this.write("jig start", async () => {
      const task = await vscode.window.showInputBox({
        title: "jig start",
        prompt: "Tarea",
        ignoreFocusOut: true,
        validateInput: validText,
      });
      if (task === undefined) {
        return;
      }
      const config = vscode.workspace.getConfiguration("jig");
      const folder = currentFolder();
      const cwd = folder?.root ?? vscode.workspace.workspaceFolders?.[0]?.uri.fsPath ?? os.homedir();
      const agent = config.get<string>("agent")?.trim() || "vscode";
      const run = (project?: string) =>
        this.progress("jig start…", () =>
          jigJson<StartResult>(
            cwd,
            ["start", task.trim(), "--agent", agent, ...(project ? ["--project", project] : [])],
            { write: true },
          ),
        );
      let project = folder ? undefined : config.get<string>("project")?.trim();
      if (!folder && !project) {
        const names = await projectNames(cwd);
        if (names.length > 1) {
          project = await vscode.window.showQuickPick(names, { title: "jig start · proyecto", ignoreFocusOut: true });
          if (!project) {
            return;
          }
        }
      }
      let result: StartResult;
      try {
        result = await run(project);
      } catch (error) {
        // The CLI picks the only project by itself; with several it asks for one.
        if (project || folder || !(error instanceof JigError) || !error.message.includes("--project")) {
          throw error;
        }
        project = await vscode.window.showInputBox({
          title: "jig start · proyecto",
          prompt: error.message,
          ignoreFocusOut: true,
          validateInput: validText,
        });
        if (!project) {
          return;
        }
        result = await run(project.trim());
      }
      this.log("jig start", [
        `Carpeta ${result.folder}: ${result.path}`,
        ...(result.warnings ?? []).map((w) => `Aviso (${w.code}): ${w.message} ${w.next ?? ""}`),
      ]);
      if (folder && realPath(result.path) === folder.root) {
        void vscode.window.showInformationMessage(`jig: ya estás en la carpeta ${result.folder}.`);
        return;
      }
      const here = "Abrir aquí";
      const window = "Abrir en ventana nueva";
      const answer = await vscode.window.showInformationMessage(`jig: carpeta ${result.folder} lista.`, window, here);
      if (answer) {
        await vscode.commands.executeCommand("vscode.openFolder", vscode.Uri.file(result.path), answer === window);
      }
    });
  }
}

/** Empty with a jig that has no `projects` command: `start` then asks as before. */
async function projectNames(cwd: string): Promise<string[]> {
  try {
    const result = await jigJson<{ projects?: string[] }>(cwd, ["projects"]);
    return result.projects ?? [];
  } catch {
    return [];
  }
}

/** The CLI reads an argument that starts with `-` as an option. */
function validText(value: string): string | undefined {
  const text = value.trim();
  if (!text) {
    return "No puede estar vacío.";
  }
  return text.startsWith("-") ? "No puede empezar por «-»." : undefined;
}

function landLines(r: LandResult): string[] {
  if (r.pending) {
    return [
      `Pendiente de aprobación de una persona (${r.approval}); no entró y sigue guardado.`,
      `La carpeta ${r.folder ?? ""} quedó libre.`,
    ];
  }
  if (r.landed !== true) {
    return [
      r.already_in_trunk
        ? `Ya estaba en el tronco (@${r.tx}).`
        : `Nada que entrar (el tronco está en @${r.tip}). No se registró ningún cambio.`,
    ];
  }
  const lines = [`Entró @${r.tx} (${r.changes?.total ?? 0} archivo(s)).`];
  if (r.checked === false) {
    const why: Record<string, string> = {
      host_only: "este servidor no ejecuta pruebas; las corre un runner",
      server_exec_off: "este proyecto no puede ejecutar órdenes en el servidor",
      no_check_declared: "sin check declarado",
    };
    const reason = why[r.check_skipped ?? ""] ?? r.check_skipped;
    lines[0] = `Entró @${r.tx} sin probar${reason ? ": " + reason : ""}.`;
    lines.push(`${r.changes?.total ?? 0} archivo(s).`);
  } else if (r.check) {
    lines.push(`check: pasó «${r.check.command ?? ""}».`);
  } else if (r.checked) {
    lines.push("check: pasó.");
  }
  for (const w of r.warnings ?? []) {
    lines.push(`Aviso (${w.code}): ${w.message} ${w.next ?? ""}`);
  }
  if (r.stays_as_draft?.length) {
    lines.push(`${r.stays_as_draft.length} archivo(s) siguen como borrador.`);
  }
  lines.push(r.next_step ?? "¿Terminaste la tarea? «jig: Release» (land no libera la carpeta).");
  return lines;
}

/** What a refusal carries besides its message. */
function errorLines(error: unknown): string[] {
  if (!(error instanceof JigError)) {
    return [];
  }
  const d = error.details;
  const lines: string[] = [];
  for (const c of Array.isArray(d.conflicts) ? d.conflicts : []) {
    lines.push(`conflicto: ${c.path} (${c.kind})`);
  }
  if (error.code === "Conflict") {
    lines.push("Siguiente paso: «jig: Sync», edita los tramos marcados, jig resolve <ruta> y otra vez «jig: Land…».");
  }
  for (const key of ["command", "output", "needed", "next"]) {
    if (typeof d[key] === "string" && d[key]) {
      lines.push(`${key}: ${d[key]}`);
    }
  }
  return lines;
}
