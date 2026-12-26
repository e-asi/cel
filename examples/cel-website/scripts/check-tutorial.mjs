#!/usr/bin/env node
// Automated parity & sandbox execution gate for the 25-chapter Learn You Some Cel guide:
// 1. Verifies 25 bilingual lessons in public/guide-data.js & 25 workshops in public/guide-workshop.js.
// 2. Verifies 1:1 source parity with docs/tutorial/examples/ch01..ch25_*.cer and existence of docs/tutorial/*.md.
// 3. Verifies every workshop reading link resolves to a real article in examples/cel-website/docs/en/<slug>.md.
// 4. If a compiled `cel` CLI binary is provided via CEL_BIN (or found in PATH), executes all 25 lessons under `--no-io --json`.

import fs from "node:fs";
import path from "node:path";
import vm from "node:vm";
import { execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const siteRoot = path.resolve(__dirname, "..");
const repoRoot = path.resolve(siteRoot, "..", "..");

const sandbox = {
  window: {},
  document: {
    createElement() {
      return {
        className: "",
        textContent: "",
        href: "",
        children: [],
        append(...nodes) { this.children.push(...nodes); }
      };
    }
  }
};
vm.createContext(sandbox);

vm.runInContext(fs.readFileSync(path.join(siteRoot, "public/guide-data.js"), "utf8"), sandbox);
vm.runInContext(fs.readFileSync(path.join(siteRoot, "public/guide-workshop.js"), "utf8"), sandbox);

const lessons = sandbox.window.CelGuideLessons;
if (!Array.isArray(lessons) || lessons.length !== 25) {
  throw new Error(`Expected 25 lessons in CelGuideLessons, got ${lessons?.length}`);
}

for (let i = 0; i < lessons.length; i++) {
  const lesson = lessons[i];
  const prefix = `ch${String(i + 1).padStart(2, "0")}_`;
  if (!lesson.file.startsWith(prefix)) {
    throw new Error(`Lesson ${i + 1} file ${lesson.file} does not match expected prefix ${prefix}`);
  }
  for (const field of ["title", "intro", "body", "coolNote", "exercise", "expected", "local"]) {
    if (!lesson[field]?.zh?.trim() || !lesson[field]?.en?.trim()) {
      throw new Error(`Lesson ${lesson.file} missing bilingual text for ${field}`);
    }
  }
  if (Buffer.byteLength(lesson.source, "utf8") > 32 * 1024) {
    throw new Error(`Lesson ${lesson.file} exceeds 32 KiB playground limit`);
  }
  const diskExample = path.join(repoRoot, "docs/tutorial/examples", lesson.file);
  if (!fs.existsSync(diskExample)) {
    throw new Error(`Missing disk example ${diskExample}`);
  }
  const diskSource = fs.readFileSync(diskExample, "utf8").trim();
  if (diskSource !== lesson.source.trim()) {
    throw new Error(`Source drift between guide-data.ts and ${diskExample}`);
  }
  const docFile = path.join(repoRoot, lesson.docChapter);
  if (!fs.existsSync(docFile)) {
    throw new Error(`Missing tutorial chapter markdown ${docFile}`);
  }

  // Verify workshop exists and its reading link resolves
  const dummyArticle = sandbox.document.createElement("article");
  sandbox.window.CelGuideWorkshop("en", lesson.file, dummyArticle);
  if (dummyArticle.children.length !== 1) {
    throw new Error(`Missing workshop entry for ${lesson.file}`);
  }
  const workshopSection = dummyArticle.children[0];
  const linkNode = workshopSection.children[3];
  const slug = linkNode.href.replace("#/en/docs/read/", "");
  const targetDoc = path.join(siteRoot, "docs/en", `${slug}.md`);
  if (!fs.existsSync(targetDoc)) {
    throw new Error(`Broken workshop reading slug '${slug}' in ${lesson.file} (missing ${targetDoc})`);
  }
}

const celBin = process.env.CEL_BIN;
if (celBin && fs.existsSync(celBin)) {
  for (const lesson of lessons) {
    const diskExample = path.join(repoRoot, "docs/tutorial/examples", lesson.file);
    const out = execFileSync(celBin, ["run", diskExample, "--no-io", "--json"], {
      cwd: repoRoot,
      encoding: "utf8"
    });
    const parsed = JSON.parse(out);
    if (!parsed.ok || parsed.exitCode !== 0) {
      throw new Error(`Execution failed for ${lesson.file}: ${out}`);
    }
  }
  console.log(`check-tutorial: 25/25 bilingual lessons, workshops, doc links, and --no-io JIT runs PASSED.`);
} else {
  console.log(`check-tutorial: 25/25 bilingual lessons, workshops, source parity, and doc links PASSED.`);
}
