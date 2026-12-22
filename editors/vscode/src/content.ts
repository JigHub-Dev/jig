import { jigInFolder } from "./cli";
import { JigFolder } from "./folder";
import { CatPage } from "./types";

export interface Content {
  tx: number;
  text: string;
  binary: boolean;
}

/** A file as change `tx` of the trunk holds it (the tip when `tx` is absent), page by page. */
export async function readTrunk(folder: JigFolder, file: string, tx?: number): Promise<Content> {
  const chunks: Buffer[] = [];
  let at = tx;
  let offset = 0;
  for (;;) {
    const args = ["cat", ...(at === undefined ? [] : [`@${at}`]), file, "--inline", "--offset", String(offset)];
    const page = await jigInFolder<CatPage>(folder, args);
    // Every later page comes from the same change as the first.
    at = page.tx;
    if (page.content_base64 !== undefined) {
      chunks.push(Buffer.from(page.content_base64, "base64"));
    } else {
      chunks.push(Buffer.from(page.content ?? "", "utf8"));
    }
    if (page.eof || page.length === 0) {
      break;
    }
    offset = page.offset + page.length;
  }
  const bytes = Buffer.concat(chunks);
  const binary = bytes.includes(0);
  return { tx: at ?? 0, text: binary ? "" : bytes.toString("utf8"), binary };
}
