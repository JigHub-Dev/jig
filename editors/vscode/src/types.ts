// The shapes of `jig … --json`. Only the fields the extension reads.

export interface PathOp {
  path: string;
  op: "add" | "modify" | "delete";
}

export interface Conflict {
  path: string;
  kind: string;
  rule: string;
  note?: string | null;
  /** `marked`, `edited`, `pending` (jig sync has not marked it yet) or `none`. */
  marks?: string;
  theirs_change?: { tx?: number; agent?: string; motive?: string } | null;
}

/** `jig status --json` */
export interface Status {
  folder: string;
  state: string;
  task: string | null;
  agent: string | null;
  project: string;
  base_tx: number;
  tip: number;
  draft: { total: number; changes: PathOp[] };
  behind_total: number;
  conflicts: Conflict[];
}

/** One row of `jig folders --json`: a folder, or (without `folder`) an agent's presence. */
export interface FolderRow {
  id: string;
  folder?: string;
  state?: string;
  task?: string | null;
  agent?: string | null;
  path?: string;
  paths?: string[];
  omitted_paths?: number;
  draft_total?: number;
}

/** `result.line` of `jig why <path>:<line> --json` */
export interface WhyLine {
  line: number;
  text: string;
  tx: number | null;
  /** The draft wrote the line: it has not entered the trunk. */
  draft?: boolean;
  trunk?: string;
  motive?: string;
  task?: string | null;
  agent?: string | null;
  human?: string | null;
  note?: string | null;
  time_unix_ms?: number;
}

/** `jig cat … --inline --json` */
export interface CatPage {
  tx: number;
  content?: string;
  content_base64?: string;
  target?: string;
  offset: number;
  length: number;
  eof: boolean;
}

/** A file of `jig show @N --diff --json` (`result.diff.files`). */
export interface DiffFile {
  path: string;
  op: string;
  from?: string;
  note?: string;
  added?: number;
  removed?: number;
  hunks?: {
    old_start: number;
    old_lines: number;
    new_start: number;
    new_lines: number;
    lines: { kind: "add" | "del" | "context"; text: string; no_newline?: boolean }[];
  }[];
}

/** `jig show @N --diff --json`; an older jig answers without `diff`. */
export interface ShowResult {
  tx: number;
  motive?: string;
  task?: string | null;
  agent?: string | null;
  time_unix_ms?: number;
  agent_says?: { notes?: { text?: string } | null } | null;
  links?: { out?: { kind: string; tx: number }[]; in?: { kind: string; tx: number }[] };
  post_notes?: { id: string; kind: string; agent: string; text: string; closed_by?: string | null }[];
  diff?: { files: DiffFile[] };
}

/** `jig land --json` */
export interface LandResult {
  landed?: boolean;
  pending?: boolean;
  approval?: string;
  folder?: string;
  tx?: number;
  tip?: number;
  nothing_to_land?: boolean;
  already_in_trunk?: boolean;
  changes?: { total: number };
  checked?: boolean;
  check_skipped?: string;
  check?: { command?: string; duration_ms?: number } | null;
  warnings?: { code?: string; message?: string; next?: string }[];
  stays_as_draft?: string[];
  next_step?: string;
}

/** `jig sync --json` */
export interface SyncResult {
  tip: number;
  entered?: { total: number };
  conflicts?: Conflict[];
  skipped?: string[];
}

/** `jig release --json` */
export interface ReleaseResult {
  folder: string;
  already?: boolean;
  unlanded?: { total: number };
  photo?: number | null;
  warning?: string;
}

/** `jig start --json` */
export interface StartResult {
  folder: string;
  path: string;
  tip: number;
  warnings?: { code?: string; message?: string; next?: string }[];
}
