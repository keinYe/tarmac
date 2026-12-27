#!/usr/bin/env node
// Extracts the packaged Linux `.deb` into `.tmp/rust-rewrite/g7-smoke/` and verifies:
// 1. Package metadata, files, permissions, symlinks, unmodified bundled fonts & licenses
// 2. Legacy Electron hook/ctl shim (`/opt/tarmac/Tarmac` with `ELECTRON_RUN_AS_NODE=1`)
//    routes cleanly to `/opt/tarmac/tarmac` and reaches an isolated daemon without touching
//    real user data directories or system hooks.

import {
  lstat,
  mkdir,
  readFile,
  readlink,
  rm,
  stat,
} from 'node:fs/promises';
import { execFileSync, spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import assert from 'node:assert/strict';
import path from 'node:path';

const root = path.resolve(import.meta.dirname, '..');
const smokeRoot = path.join(root, '.tmp/rust-rewrite/g7-smoke');
const extractDir = path.join(smokeRoot, 'root');
const dataDir = path.join(smokeRoot, 'data');
const fakeHome = path.join(smokeRoot, 'home');
const workDir = path.join(smokeRoot, 'work');

async function sha256(file) {
  return createHash('sha256').update(await readFile(file)).digest('hex');
}

async function readCargoVersion() {
  const toml = await readFile(path.join(root, 'Cargo.toml'), 'utf8');
  const section = toml.match(/\[workspace\.package\]([\s\S]*?)(\n\[|$)/);
  const m = (section ? section[1] : toml).match(/^version\s*=\s*"([^"]+)"/m);
  if (!m) throw new Error('missing version in Cargo.toml');
  return m[1];
}

async function waitFor(fn, timeoutMs, label) {
  const start = Date.now();
  while (Date.now() - start < timeoutMs) {
    try {
      const val = await fn();
      if (val) return val;
    } catch {
      // retry until timeout
    }
    await new Promise((r) => setTimeout(r, 80));
  }
  throw new Error(`timeout waiting for ${label}`);
}

const version = await readCargoVersion();
const debPath = path.join(root, `dist/package/Tarmac-${version}-linux-x64.deb`);
assert.ok((await stat(debPath)).isFile(), `.deb exists at ${debPath}`);

const debInfo = execFileSync('dpkg-deb', ['-I', debPath], { encoding: 'utf8' });
assert.match(debInfo, /Package:\s*tarmac-app/);
assert.match(debInfo, new RegExp(`Version:\\s*${version.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}`));
assert.match(debInfo, /Architecture:\s*amd64/);

await rm(smokeRoot, { recursive: true, force: true });
await mkdir(extractDir, { recursive: true });
await mkdir(dataDir, { recursive: true });
await mkdir(fakeHome, { recursive: true });
await mkdir(workDir, { recursive: true });

execFileSync('dpkg-deb', ['-x', debPath, extractDir], { stdio: 'inherit' });

const optDir = path.join(extractDir, 'opt/tarmac');
for (const exe of ['Tarmac', 'tarmac', 'tarmac-app', 'tarmac-linux-x64']) {
  const st = await stat(path.join(optDir, exe));
  assert.ok(st.isFile(), `${exe} present`);
  assert.notEqual(st.mode & 0o111, 0, `${exe} executable`);
}

const usrLink = path.join(extractDir, 'usr/bin/tarmac');
assert.ok((await lstat(usrLink)).isSymbolicLink(), 'usr/bin/tarmac is symlink');
assert.equal(await readlink(usrLink), '/opt/tarmac/tarmac');

const desktopFile = await readFile(
  path.join(extractDir, 'usr/share/applications/tarmac.desktop'),
  'utf8',
);
assert.match(desktopFile, /StartupWMClass=tarmac/);
assert.match(desktopFile, /Exec=\/opt\/tarmac\/tarmac-app/);

assert.equal(await sha256(path.join(optDir, 'LICENSE')), await sha256(path.join(root, 'LICENSE')));
assert.equal(
  await sha256(path.join(optDir, 'tarmac.svg')),
  await sha256(path.join(root, 'apps/tarmac-app/assets/tarmac.svg')),
);

for (const fontFile of [
  'ubuntu-sans-mono.ttf',
  'ubuntu-sans-mono-italic.ttf',
  'ubuntu.ttf',
  'misans-regular.ttf',
  'symbols-nerd-font-mono.ttf',
  'ubuntu-font-licence.txt',
  'misans-license.pdf',
  'symbols-nerd-font-license.txt',
  'symbols-nerd-font-readme.md',
]) {
  assert.equal(
    await sha256(path.join(optDir, 'fonts', fontFile)),
    await sha256(path.join(root, 'apps/tarmac-app/assets/fonts', fontFile)),
    `byte-exact bundled font/license ${fontFile}`,
  );
}

// Launch packaged daemon with isolated HOME and TARMAC_DATA_DIR and test legacy Electron hook shim.
const daemonBin = path.join(optDir, 'tarmac');
const shimBin = path.join(optDir, 'Tarmac');
const isoEnv = {
  ...process.env,
  HOME: fakeHome,
  XDG_CONFIG_HOME: path.join(fakeHome, '.config'),
  TARMAC_DATA_DIR: dataDir,
};

const daemon = spawn(daemonBin, ['daemon', '--data-dir', dataDir], {
  env: isoEnv,
  stdio: ['ignore', 'ignore', 'pipe'],
});
let daemonStderr = '';
daemon.stderr.on('data', (chunk) => {
  daemonStderr += chunk.toString();
});

try {
  await waitFor(
    async () => (await stat(path.join(dataDir, 'daemon.sock'))).isSocket(),
    5000,
    'smoke daemon socket',
  );

  const shimEnv = {
    ...isoEnv,
    ELECTRON_RUN_AS_NODE: '1',
  };
  // The daemon binds its socket before it is ready, so the first calls may be refused.
  const emptyListRaw = await waitFor(
    () =>
      execFileSync(
        shimBin,
        ['/legacy/install/resources/app/dist/cli.cjs', 'ctl', 'list', '--data-dir', dataDir],
        { env: shimEnv, encoding: 'utf8' },
      ),
    5000,
    'smoke daemon to answer ctl list',
  );
  const emptyList = JSON.parse(emptyListRaw);
  assert.equal(emptyList.ok, true);
  assert.deepEqual(emptyList.sessions, []);

  const createdRaw = execFileSync(
    shimBin,
    [
      '/legacy/install/resources/app/dist/cli.cjs',
      'ctl',
      'create',
      '--data-dir',
      dataDir,
      '--cwd',
      workDir,
      '--',
      '/bin/sh',
      '-c',
      'sleep 20',
    ],
    { env: shimEnv, encoding: 'utf8' },
  );
  const created = JSON.parse(createdRaw);
  assert.equal(created.ok, true);
  const { sessionId, instanceId, pid } = created.session;
  assert.ok(sessionId && instanceId && pid);

  const hookEnv = {
    ...shimEnv,
    TARMAC_SOCKET: path.join(dataDir, 'daemon.sock'),
    TARMAC_SESSION_ID: sessionId,
    TARMAC_INSTANCE_ID: instanceId,
  };
  execFileSync(
    shimBin,
    ['/legacy/install/resources/app/dist/cli.cjs', 'hook', 'claude'],
    {
      env: hookEnv,
      input: JSON.stringify({
        session_id: 'smoke-claude-1',
        hook_event_name: 'UserPromptSubmit',
        prompt: 'shim ok',
      }),
      encoding: 'utf8',
    },
  );

  const listedAfter = JSON.parse(
    execFileSync(
      shimBin,
      ['/legacy/install/resources/app/dist/cli.cjs', 'ctl', 'list', '--data-dir', dataDir],
      { env: shimEnv, encoding: 'utf8' },
    ),
  );
  assert.equal(listedAfter.ok, true);
  assert.equal(listedAfter.sessions.length, 1);

  const closedRaw = execFileSync(
    shimBin,
    [
      '/legacy/install/resources/app/dist/cli.cjs',
      'ctl',
      'close',
      '--data-dir',
      dataDir,
      '--session',
      sessionId,
      '--instance',
      instanceId,
      '--expect-pid',
      String(pid),
    ],
    { env: shimEnv, encoding: 'utf8' },
  );
  assert.equal(JSON.parse(closedRaw).ok, true);
} finally {
  daemon.kill('SIGTERM');
  await new Promise((resolve) => {
    const timer = setTimeout(() => {
      daemon.kill('SIGKILL');
      resolve();
    }, 3000);
    daemon.once('exit', () => {
      clearTimeout(timer);
      resolve();
    });
  });
}

assert.equal(daemonStderr.trim(), '', `unexpected smoke daemon stderr: ${daemonStderr}`);
await rm(smokeRoot, { recursive: true, force: true });
console.log('RUST_PACKAGE_SMOKE_OK');
