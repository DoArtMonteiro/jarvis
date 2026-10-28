import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import { PREVIEW_MARKER, previewLeaks } from "./check-dist.mjs";

let dir;
const build = (layout) => {
  dir = mkdtempSync(join(tmpdir(), "donna-dist-"));
  for (const [name, text] of Object.entries(layout)) {
    mkdirSync(join(dir, name, ".."), { recursive: true });
    writeFileSync(join(dir, name), text);
  }
  return dir;
};

afterEach(() => rmSync(dir, { recursive: true, force: true }));

describe("previewLeaks", () => {
  it("accepts a production build", () => {
    expect(previewLeaks(build({ "index.html": "<div>", "assets/index-1.js": "app()" }))).toEqual([]);
  });

  it("rejects the preview page, preview chunks and fixture code", () => {
    const leaks = previewLeaks(
      build({
        "index.html": "<div>",
        "preview.html": "<div>",
        "assets/preview-2.js": "x",
        "assets/index-1.js": `document.documentElement.dataset.mode="${PREVIEW_MARKER}"`,
      }),
    );
    expect(leaks).toHaveLength(4);
    expect(leaks.join("\n")).toContain("assets/index-1.js: contains preview fixture code");
  });
});
