import { execFile } from "child_process";
import * as os from "os";
import * as path from "path";
import * as vscode from "vscode";
import { JigFolder } from "./folder";

const READ_TIMEOUT_MS = 60_000;
const MAX_OUTPUT = 64 * 1024 * 1024;

export class JigError extends Error {
  constructor(
    message: string,
    readonly code: string = "",
    readonly details: Record<string, any> = {},
    readonly notFound: boolean = false,
  ) {
    super(message);
  }
}

export interface RunOptions {
  /** Text for the standard input (`--notes -`). */
  input?: string;
  /** Commands that write are never killed by a timeout. */
  write?: boolean;
}

export function jigPath(): string {
  const configured = vscode.workspace.getConfiguration("jig").get<string>("path") || "~/.jig/bin/jig";
  return configured.startsWith("~/") ? path.join(os.homedir(), configured.slice(2)) : configured;
}

function environment(): NodeJS.ProcessEnv {
  const env = { ...process.env };
  // An editor opened from an agent's terminal must not act as that agent, or on its folder.
  delete env.JIG_AGENT;
  delete env.JIG_FOLDER_PATH;
  return env;
}

interface Raw {
  stdout: string;
  stderr: string;
  failed: boolean;
}

function exec(cwd: string, args: string[], options: RunOptions): Promise<Raw> {
  const binary = jigPath();
  return new Promise((resolve, reject) => {
    const child = execFile(
      binary,
      args,
      {
        cwd,
        env: environment(),
        maxBuffer: MAX_OUTPUT,
        timeout: options.write ? 0 : READ_TIMEOUT_MS,
        encoding: "utf8",
      },
      (error, stdout, stderr) => {
        if (error && (error as { code?: unknown }).code === "ENOENT") {
          reject(new JigError(`No se encontró jig en ${binary}. Revisa el ajuste «jig.path».`, "", {}, true));
          return;
        }
        if (error && error.killed) {
          reject(new JigError(`jig ${args[0]} no respondió a tiempo.`));
          return;
        }
        if (error && !stdout && !stderr) {
          reject(new JigError(error.message));
          return;
        }
        resolve({ stdout, stderr, failed: !!error });
      },
    );
    // A child that exits before reading closes the pipe; its own answer tells what happened.
    child.stdin?.on("error", () => undefined);
    child.stdin?.end(options.input ?? "");
  });
}

/** Runs `jig <args> --json` and returns `result`. A `sync` with conflicts exits 3 and still succeeds. */
export async function jigJson<T>(cwd: string, args: string[], options: RunOptions = {}): Promise<T> {
  const raw = await exec(cwd, [...args, "--json"], options);
  let reply: any;
  try {
    reply = JSON.parse(raw.stdout);
  } catch {
    // Usage errors and refusals made by the client itself are plain text on stderr.
    throw new JigError(raw.stderr.trim() || raw.stdout.trim() || "jig no devolvió una respuesta.");
  }
  if (reply?.ok !== true) {
    const error = reply?.error ?? {};
    throw new JigError(String(error.message ?? "jig falló."), String(error.code ?? ""), error.details ?? {});
  }
  return reply.result as T;
}

/** Runs a command for the text a person reads (the CLI escapes it). */
export async function jigText(cwd: string, args: string[]): Promise<string> {
  const raw = await exec(cwd, args, {});
  if (raw.failed) {
    throw new JigError(raw.stderr.trim() || raw.stdout.trim());
  }
  return raw.stdout;
}

/**
 * A command in a jig folder. Where the project demands an identity (`identity_required`), reads repeat
 * as the folder's owner; writes ask the person first.
 */
export async function jigInFolder<T>(
  folder: JigFolder,
  args: string[],
  options: RunOptions = {},
): Promise<T> {
  try {
    return await jigJson<T>(folder.root, args, options);
  } catch (error) {
    if (!(error instanceof JigError) || error.details.reason !== "identity_required") {
      throw error;
    }
    const owner = String(error.details.owner ?? "");
    if (!owner) {
      throw error;
    }
    const mine = vscode.workspace.getConfiguration("jig").get<string>("agent");
    if (options.write && owner !== mine) {
      const yes = "Actuar como ese agente";
      const answer = await vscode.window.showWarningMessage(
        `La carpeta ${folder.folder} es del agente «${owner}». ¿Ejecutar jig ${args[0]} en su nombre?`,
        { modal: true },
        yes,
      );
      if (answer !== yes) {
        throw error;
      }
    }
    return jigJson<T>(folder.root, [...args, "--agent", owner], options);
  }
}

export async function showError(error: unknown): Promise<void> {
  const message = error instanceof Error ? error.message : String(error);
  if (error instanceof JigError && error.notFound) {
    const open = "Abrir ajustes";
    if ((await vscode.window.showErrorMessage(message, open)) === open) {
      await vscode.commands.executeCommand("workbench.action.openSettings", "jig.path");
    }
    return;
  }
  await vscode.window.showErrorMessage(`jig: ${message}`);
}
