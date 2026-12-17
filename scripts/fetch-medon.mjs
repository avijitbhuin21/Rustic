#!/usr/bin/env node
// Installs the pinned medon (Automedon browser) build as a Tauri sidecar:
// src-tauri/binaries/medon-<target-triple>[.exe]. Used by the release workflow
// (and by hand for a local bundle). The Automedon repo is private, so the
// download goes through `gh` with AUTOMEDON_TOKEN / GH_TOKEN.
//
//   node scripts/fetch-medon.mjs [target-triple] [--version X.Y.Z] [--local path/to/medon]
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { chmodSync, copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, statSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

// Rustic needs `medon attach --launch` (protocol 2) and the session env
// (MEDON_SESSION_KEY / MEDON_UPLOAD_ROOTS / MEDON_FULL_AUTO) of Automedon 0.3.0.
export const MEDON_VERSION = '0.3.0';
const REPO = 'avijitbhuin21/automedon';
const ASSETS = {
  'aarch64-apple-darwin': 'medon-macos-arm64.tar.gz',
  'x86_64-apple-darwin': 'medon-macos-x64.tar.gz',
  'x86_64-pc-windows-msvc': 'medon-windows-x64.zip',
  'x86_64-unknown-linux-gnu': 'medon-linux-x64.tar.gz',
};

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const argv = process.argv.slice(2);
const flag = (name) => {
  const i = argv.indexOf(name);
  if (i < 0) return undefined;
  const v = argv[i + 1];
  argv.splice(i, 2);
  return v;
};
const version = flag('--version') || process.env.MEDON_VERSION || MEDON_VERSION;
const local = flag('--local');
const target = argv[0] || execFileSync('rustc', ['-vV'], { encoding: 'utf8' }).match(/^host: (.+)$/m)[1].trim();
const exe = target.includes('windows') ? '.exe' : '';
const outDir = join(root, 'src-tauri', 'binaries');
const out = join(outDir, `medon-${target}${exe}`);
mkdirSync(outDir, { recursive: true });

/** Finds the medon binary anywhere under `dir`. */
function findBinary(dir) {
  for (const name of readdirSync(dir)) {
    const p = join(dir, name);
    if (statSync(p).isDirectory()) {
      const hit = findBinary(p);
      if (hit) return hit;
    } else if (name === `medon${exe}`) {
      return p;
    }
  }
  return null;
}

if (local) {
  copyFileSync(local, out);
} else {
  const asset = ASSETS[target];
  if (!asset) {
    console.error(`no medon build for ${target}; known: ${Object.keys(ASSETS).join(', ')}`);
    process.exit(1);
  }
  const work = mkdtempSync(join(tmpdir(), 'medon-'));
  const env = { ...process.env };
  if (process.env.AUTOMEDON_TOKEN) env.GH_TOKEN = process.env.AUTOMEDON_TOKEN;
  try {
    execFileSync('gh', ['release', 'download', `v${version}`, '-R', REPO, '-p', asset, '-p', `${asset}.sha256`, '-D', work], { stdio: 'inherit', env });
  } catch {
    console.error(`could not download ${asset} from ${REPO} v${version} (private repo: set AUTOMEDON_TOKEN to a token that can read it)`);
    process.exit(1);
  }
  const archive = join(work, asset);
  const want = readFileSync(`${archive}.sha256`, 'utf8').trim().split(/\s+/)[0].toLowerCase();
  const got = createHash('sha256').update(readFileSync(archive)).digest('hex');
  if (want !== got) {
    console.error(`sha256 mismatch for ${asset}: expected ${want}, got ${got}`);
    process.exit(1);
  }
  const unpack = join(work, 'x');
  mkdirSync(unpack);
  if (asset.endsWith('.zip')) {
    if (process.platform === 'win32') {
      execFileSync('powershell', ['-NoProfile', '-Command', `Expand-Archive -LiteralPath '${archive}' -DestinationPath '${unpack}'`], { stdio: 'inherit' });
    } else {
      execFileSync('unzip', ['-q', archive, '-d', unpack], { stdio: 'inherit' });
    }
  } else {
    execFileSync('tar', ['-xzf', archive, '-C', unpack], { stdio: 'inherit' });
  }
  const bin = findBinary(unpack);
  if (!bin) {
    console.error(`no medon${exe} inside ${asset}`);
    process.exit(1);
  }
  copyFileSync(bin, out);
  rmSync(work, { recursive: true, force: true });
}
if (!exe) chmodSync(out, 0o755);
if (!existsSync(out)) process.exit(1);
console.log(`medon ${local ? '(local build)' : `v${version}`} -> ${out}`);
