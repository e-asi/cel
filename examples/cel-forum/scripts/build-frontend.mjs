// Zero-dependency TypeScript -> public/*.js compiler for examples/cel-forum.
// Uses `tsc` when installed locally/globally, or falls back cleanly to system `@babel/core` + `@babel/preset-typescript`.
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import { createRequire } from 'node:module';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const projectRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const frontendDir = path.join(projectRoot, 'frontend');
const publicDir = path.join(projectRoot, 'public');

export function buildFrontend({ quiet = false } = {}) {
  fs.mkdirSync(publicDir, { recursive: true });
  const localTsc = path.join(projectRoot, 'node_modules', '.bin', process.platform === 'win32' ? 'tsc.cmd' : 'tsc');
  if (fs.existsSync(localTsc)) {
    const run = spawnSync(localTsc, ['--project', path.join(projectRoot, 'tsconfig.json')], {
      cwd: projectRoot,
      encoding: 'utf8',
    });
    if (run.status !== 0) {
      throw new Error(`tsc failed:\n${run.stdout || ''}\n${run.stderr || ''}`);
    }
    if (!quiet) console.log('[build-frontend] Compiled frontend/*.ts via local tsc');
    return;
  }

  let babel = null;
  let presetTs = null;
  try {
    const sysRequire = createRequire('/usr/share/nodejs/index.js');
    babel = sysRequire('@babel/core');
    presetTs = sysRequire('@babel/preset-typescript');
  } catch {
    const run = spawnSync('tsc', ['--project', path.join(projectRoot, 'tsconfig.json')], {
      cwd: projectRoot,
      encoding: 'utf8',
    });
    if (run.status !== 0) {
      throw new Error(`Neither system @babel/preset-typescript nor global tsc is available:\n${run.stderr || run.stdout || ''}`);
    }
    if (!quiet) console.log('[build-frontend] Compiled frontend/*.ts via global tsc');
    return;
  }

  const entries = fs.readdirSync(frontendDir)
    .filter((f) => f.endsWith('.ts') && !f.endsWith('.d.ts'))
    .sort();

  for (const name of entries) {
    const inPath = path.join(frontendDir, name);
    const outName = name.replace(/\.ts$/, '.js');
    const outPath = path.join(publicDir, outName);
    const source = fs.readFileSync(inPath, 'utf8');
    const transformed = babel.transformSync(source, {
      filename: name,
      presets: [[presetTs, { allExtensions: true }]],
      comments: false,
      compact: false,
      retainLines: false,
    });
    const js = `"use strict";\n${(transformed.code || '').trim()}\n`;
    fs.writeFileSync(outPath, js, 'utf8');
    if (!quiet) {
      console.log(`[build-frontend] ${name} -> public/${outName} (${Buffer.byteLength(js)} B)`);
    }
  }
}

const isDirectMain = process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isDirectMain) {
  buildFrontend();
}
