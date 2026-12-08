#!/usr/bin/env node
// Builds platform installers / archives for the Rust binaries without modifying user hooks
// or shell startup files (`docs/app-rust-spec.md` section 12).
// Usage: node scripts/package-rust.mjs --platform <linux|windows|macos> [--arch <x64|arm64>] [--target-dir <dir>] [--linux-tarmac <path>] [--dry-stage]

import {
  chmod,
  copyFile,
  lstat,
  mkdir,
  readFile,
  rm,
  stat,
  symlink,
  writeFile,
} from 'node:fs/promises';
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import path from 'node:path';
import { inflateRawSync } from 'node:zlib';

const root = path.resolve(import.meta.dirname, '..');

// Microsoft's ConPTY (conpty.dll + OpenConsole.exe) shipped next to tarmac.exe. portable-pty loads
// a sideloaded conpty.dll before the inbox one; the inbox conhost swallows the alternate screen and
// mouse modes of full-screen agents, so the terminal never learns to forward the wheel.
const CONPTY_VERSION = '1.25.261109001';
const CONPTY_SHA256 = '3d77f535df848e44225c2a8912ac844fecb23f3057732b639f3034b587496f09';
const CONPTY_FILES = {
  'runtimes/win-x64/native/conpty.dll': 'conpty.dll',
  'build/native/runtimes/x64/OpenConsole.exe': 'OpenConsole.exe',
};

function parseArgs(argv) {
  const opts = {
    platform: process.platform === 'win32' ? 'windows' : process.platform === 'darwin' ? 'macos' : 'linux',
    arch: null,
    targetDir: path.join(root, 'target'),
    linuxTarmac: null,
    version: null,
    dryStage: false,
  };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === '--platform' && argv[i + 1]) {
      opts.platform = argv[++i];
    } else if (arg === '--arch' && argv[i + 1]) {
      opts.arch = argv[++i];
    } else if (arg === '--target-dir' && argv[i + 1]) {
      opts.targetDir = path.resolve(argv[++i]);
    } else if (arg === '--linux-tarmac' && argv[i + 1]) {
      opts.linuxTarmac = path.resolve(argv[++i]);
    } else if (arg === '--version' && argv[i + 1]) {
      opts.version = argv[++i];
    } else if (arg === '--dry-stage') {
      opts.dryStage = true;
    } else {
      throw new Error(`unknown or incomplete argument: ${arg}`);
    }
  }
  return opts;
}

async function readCargoVersion() {
  const toml = await readFile(path.join(root, 'Cargo.toml'), 'utf8');
  const section = toml.match(/\[workspace\.package\]([\s\S]*?)(\n\[|$)/);
  const m = (section ? section[1] : toml).match(/^version\s*=\s*"([^"]+)"/m);
  if (!m) throw new Error('failed to read workspace version from Cargo.toml');
  return m[1];
}

async function copyFontsAndLicenses(fontsDest, licenseDestDir) {
  const fontsSrc = path.join(root, 'apps/tarmac-app/assets/fonts');
  const fontFiles = [
    'ubuntu-sans-mono.ttf',
    'ubuntu-sans-mono-italic.ttf',
    'ubuntu.ttf',
    'misans-regular.ttf',
    'symbols-nerd-font-mono.ttf',
    'ubuntu-font-licence.txt',
    'misans-license.pdf',
    'symbols-nerd-font-license.txt',
    'symbols-nerd-font-readme.md',
  ];
  await mkdir(fontsDest, { recursive: true });
  for (const name of fontFiles) {
    await copyFile(path.join(fontsSrc, name), path.join(fontsDest, name));
  }
  await copyFile(path.join(root, 'LICENSE'), path.join(licenseDestDir, 'LICENSE'));
}

async function fileExists(p) {
  return Boolean(await stat(p).catch(() => null)?.then((s) => s?.isFile()));
}

async function copyExecutable(src, dest) {
  await mkdir(path.dirname(dest), { recursive: true });
  await copyFile(src, dest);
  if (process.platform !== 'win32') {
    await chmod(dest, 0o755);
  }
}

function renderTemplate(raw, vars) {
  let out = raw;
  for (const [k, v] of Object.entries(vars)) {
    out = out.replaceAll(`@${k}@`, v);
  }
  return out;
}

async function sha256File(p) {
  const bytes = await readFile(p);
  return createHash('sha256').update(bytes).digest('hex');
}

/// Reads the named entries of a zip archive (stored or deflated, no zip64).
function readZipEntries(zip, names) {
  const eocd = zip.lastIndexOf(Buffer.from([0x50, 0x4b, 0x05, 0x06]));
  if (eocd < 0) throw new Error('not a zip archive');
  const count = zip.readUInt16LE(eocd + 10);
  let entry = zip.readUInt32LE(eocd + 16);
  const found = new Map();
  for (let i = 0; i < count; i += 1) {
    if (zip.readUInt32LE(entry) !== 0x02014b50) throw new Error('corrupt zip central directory');
    const method = zip.readUInt16LE(entry + 10);
    const compressedSize = zip.readUInt32LE(entry + 20);
    const size = zip.readUInt32LE(entry + 24);
    const nameLength = zip.readUInt16LE(entry + 28);
    const extraLength = zip.readUInt16LE(entry + 30);
    const commentLength = zip.readUInt16LE(entry + 32);
    const local = zip.readUInt32LE(entry + 42);
    const name = zip.toString('utf8', entry + 46, entry + 46 + nameLength);
    entry += 46 + nameLength + extraLength + commentLength;
    if (!names.includes(name)) continue;
    if (zip.readUInt32LE(local) !== 0x04034b50) throw new Error(`corrupt zip entry: ${name}`);
    const start = local + 30 + zip.readUInt16LE(local + 26) + zip.readUInt16LE(local + 28);
    const raw = zip.subarray(start, start + compressedSize);
    const data = method === 0 ? raw : method === 8 ? inflateRawSync(raw) : null;
    if (!data || data.length !== size) throw new Error(`cannot extract zip entry: ${name}`);
    found.set(name, data);
  }
  for (const name of names) {
    if (!found.has(name)) throw new Error(`zip entry not found: ${name}`);
  }
  return found;
}

async function stageConpty(opts, stageDir) {
  const name = `microsoft.windows.console.conpty.${CONPTY_VERSION}.nupkg`;
  const cached = path.join(opts.targetDir, 'conpty', name);
  let nupkg = await readFile(cached).catch(() => null);
  const downloaded = !nupkg;
  if (downloaded) {
    const url = `https://api.nuget.org/v3-flatcontainer/microsoft.windows.console.conpty/${CONPTY_VERSION}/${name}`;
    const response = await fetch(url);
    if (!response.ok) throw new Error(`failed to download ${url}: HTTP ${response.status}`);
    nupkg = Buffer.from(await response.arrayBuffer());
  }
  const digest = createHash('sha256').update(nupkg).digest('hex');
  if (digest !== CONPTY_SHA256) {
    throw new Error(`ConPTY package sha256 mismatch: expected ${CONPTY_SHA256}, got ${digest} (${cached})`);
  }
  if (downloaded) {
    await mkdir(path.dirname(cached), { recursive: true });
    await writeFile(cached, nupkg);
  }
  const entries = readZipEntries(nupkg, Object.keys(CONPTY_FILES));
  for (const [entry, file] of Object.entries(CONPTY_FILES)) {
    await writeFile(path.join(stageDir, file), entries.get(entry));
  }
  await copyFile(
    path.join(root, 'packaging/windows/conpty-license.txt'),
    path.join(stageDir, 'ConPTY-LICENSE.txt'),
  );
}

async function packageLinux(opts, version) {
  const tarmacBin = path.join(opts.targetDir, 'release/tarmac');
  const appBin = path.join(opts.targetDir, 'release/tarmac-app');
  if (!opts.dryStage) {
    if (!(await fileExists(tarmacBin))) throw new Error(`missing release binary: ${tarmacBin}`);
    if (!(await fileExists(appBin))) throw new Error(`missing release binary: ${appBin}`);
  }

  const outBase = path.join(root, 'dist/package');
  const bundleDir = path.join(outBase, 'Tarmac-linux-x64');
  await rm(bundleDir, { recursive: true, force: true });
  await mkdir(bundleDir, { recursive: true });

  if (await fileExists(appBin)) {
    await copyExecutable(appBin, path.join(bundleDir, 'tarmac-app'));
  }
  if (await fileExists(tarmacBin)) {
    await copyExecutable(tarmacBin, path.join(bundleDir, 'tarmac'));
    await copyExecutable(tarmacBin, path.join(bundleDir, 'tarmac-linux-x64'));
    await copyExecutable(tarmacBin, path.join(outBase, 'tarmac-linux-x64'));
  }

  const shimSrc = await readFile(path.join(root, 'packaging/linux/tarmac-shim.sh'), 'utf8');
  await writeFile(path.join(bundleDir, 'Tarmac'), shimSrc, { mode: 0o755 });
  await chmod(path.join(bundleDir, 'Tarmac'), 0o755);

  await copyFontsAndLicenses(path.join(bundleDir, 'fonts'), bundleDir);
  await copyFile(path.join(root, 'apps/tarmac-app/assets/tarmac.svg'), path.join(bundleDir, 'tarmac.svg'));
  await copyFile(path.join(root, 'apps/tarmac-app/assets/tarmac.png'), path.join(bundleDir, 'tarmac.png'));

  const tarPath = path.join(outBase, `Tarmac-${version}-linux-x64.tar.gz`);
  if (!opts.dryStage) {
    execFileSync(
      'tar',
      ['-C', outBase, '--owner=0', '--group=0', '--numeric-owner', '-czf', tarPath, 'Tarmac-linux-x64'],
      { stdio: 'inherit' },
    );
  }

  // Build Debian .deb layout.
  const debStage = path.join(outBase, 'deb-stage');
  await rm(debStage, { recursive: true, force: true });
  await mkdir(path.join(debStage, 'DEBIAN'), { recursive: true });
  await mkdir(path.join(debStage, 'opt'), { recursive: true });
  await mkdir(path.join(debStage, 'usr/bin'), { recursive: true });
  await mkdir(path.join(debStage, 'usr/share/applications'), { recursive: true });
  await mkdir(path.join(debStage, 'usr/share/icons/hicolor/scalable/apps'), { recursive: true });

  const controlTpl = await readFile(path.join(root, 'packaging/linux/control.in'), 'utf8');
  await writeFile(
    path.join(debStage, 'DEBIAN/control'),
    renderTemplate(controlTpl, { VERSION: version }),
    { mode: 0o644 },
  );

  execFileSync('cp', ['-a', bundleDir, path.join(debStage, 'opt/tarmac')]);
  const binLink = path.join(debStage, 'usr/bin/tarmac');
  if (await lstat(binLink).catch(() => null)) {
    await rm(binLink, { force: true });
  }
  await symlink('/opt/tarmac/tarmac', binLink);

  const desktopTpl = await readFile(path.join(root, 'packaging/linux/tarmac.desktop.in'), 'utf8');
  await writeFile(path.join(debStage, 'usr/share/applications/tarmac.desktop'), desktopTpl, {
    mode: 0o644,
  });
  await copyFile(
    path.join(root, 'apps/tarmac-app/assets/tarmac.svg'),
    path.join(debStage, 'usr/share/icons/hicolor/scalable/apps/tarmac.svg'),
  );

  const debPath = path.join(outBase, `Tarmac-${version}-linux-x64.deb`);
  if (!opts.dryStage) {
    execFileSync('dpkg-deb', ['--build', '--root-owner-group', debStage, debPath], {
      stdio: 'inherit',
    });
    const debSha = await sha256File(debPath);
    console.log(`packaged ${debPath} (sha256=${debSha})`);
  }
  console.log(`staged ${bundleDir}`);
}

async function packageWindows(opts, version) {
  const outBase = path.join(root, 'dist/package');
  const stageDir = path.join(outBase, 'Tarmac-win32-x64');
  await rm(stageDir, { recursive: true, force: true });
  await mkdir(stageDir, { recursive: true });

  const winTarget = path.join(opts.targetDir, 'x86_64-pc-windows-msvc/release');
  const appExe = path.join(winTarget, 'tarmac-app.exe');
  const tarmacExe = path.join(winTarget, 'tarmac.exe');
  const linuxTarmac = opts.linuxTarmac || path.join(opts.targetDir, 'release/tarmac');

  if (!opts.dryStage) {
    if (!(await fileExists(appExe))) throw new Error(`missing Windows binary: ${appExe}`);
    if (!(await fileExists(tarmacExe))) throw new Error(`missing Windows binary: ${tarmacExe}`);
  }
  if (await fileExists(appExe)) {
    await copyFile(appExe, path.join(stageDir, 'tarmac-app.exe'));
  }
  if (await fileExists(tarmacExe)) {
    await copyFile(tarmacExe, path.join(stageDir, 'tarmac.exe'));
    // Legacy hook CLI shim location (`docs/app-rust-spec.md` §5 & §12).
    const shimDir = path.join(stageDir, 'resources/app/dist/native');
    await mkdir(shimDir, { recursive: true });
    await copyFile(tarmacExe, path.join(shimDir, 'tarmac-native.exe'));
  }
  if (await fileExists(linuxTarmac)) {
    await copyExecutable(linuxTarmac, path.join(stageDir, 'tarmac-linux-x64'));
  }

  await stageConpty(opts, stageDir);
  await copyFontsAndLicenses(path.join(stageDir, 'fonts'), stageDir);
  await copyFile(path.join(root, 'apps/tarmac-app/assets/tarmac.ico'), path.join(stageDir, 'tarmac.ico'));
  await copyFile(
    path.join(root, 'packaging/windows/Replace-Tarmac-App.ps1'),
    path.join(stageDir, 'Replace-Tarmac-App.ps1'),
  );

  const issTpl = await readFile(path.join(root, 'packaging/windows/tarmac.iss.in'), 'utf8');
  const issOut = path.join(outBase, `Tarmac-${version}-win32-x64.iss`);
  await writeFile(
    issOut,
    renderTemplate(issTpl, {
      VERSION: version,
      STAGE_DIR: stageDir,
      OUTPUT_DIR: outBase,
    }),
  );
  console.log(`staged ${stageDir} and generated ${issOut}`);
}

async function packageMacos(opts, version) {
  const arch = opts.arch || 'x64';
  const targetMap = {
    x64: 'x86_64-apple-darwin',
    arm64: 'aarch64-apple-darwin',
  };
  const targetTriple = targetMap[arch];
  if (!targetTriple) {
    throw new Error(`unsupported macOS arch: ${arch}`);
  }

  const outBase = path.join(root, 'dist/package');
  const stageDir = path.join(outBase, `Tarmac-darwin-${arch}`);
  const appRoot = path.join(stageDir, 'Tarmac.app/Contents');
  const macTarget = path.join(opts.targetDir, targetTriple, 'release');
  const appBin = path.join(macTarget, 'tarmac-app');
  const tarmacBin = path.join(macTarget, 'tarmac');
  const linuxTarmac = opts.linuxTarmac || path.join(opts.targetDir, 'release/tarmac');

  await rm(stageDir, { recursive: true, force: true });
  await mkdir(path.join(appRoot, 'MacOS'), { recursive: true });
  await mkdir(path.join(appRoot, 'Resources/fonts'), { recursive: true });

  const plistTpl = await readFile(path.join(root, 'packaging/macos/Info.plist.in'), 'utf8');
  await writeFile(
    path.join(appRoot, 'Info.plist'),
    renderTemplate(plistTpl, { VERSION: version }),
  );

  if (!opts.dryStage) {
    if (!(await fileExists(appBin))) throw new Error(`missing macOS binary: ${appBin}`);
    if (!(await fileExists(tarmacBin))) throw new Error(`missing macOS binary: ${tarmacBin}`);
  }
  if (await fileExists(appBin)) {
    await copyExecutable(appBin, path.join(appRoot, 'MacOS/tarmac-app'));
  }
  if (await fileExists(tarmacBin)) {
    await copyExecutable(tarmacBin, path.join(appRoot, 'MacOS/tarmac'));
  }
  if (await fileExists(linuxTarmac)) {
    await copyExecutable(linuxTarmac, path.join(appRoot, 'Resources/tarmac-linux-x64'));
  }

  await copyFontsAndLicenses(path.join(appRoot, 'Resources/fonts'), path.join(appRoot, 'Resources'));
  await copyFile(
    path.join(root, 'apps/tarmac-app/assets/tarmac.icns'),
    path.join(appRoot, 'Resources/tarmac.icns'),
  );
  await copyFile(
    path.join(root, 'apps/tarmac-app/assets/tarmac.svg'),
    path.join(appRoot, 'Resources/tarmac.svg'),
  );

  if (!opts.dryStage) {
    const tarPath = path.join(outBase, `Tarmac-${version}-darwin-${arch}.tar.gz`);
    await rm(tarPath, { force: true });
    execFileSync(
      'tar',
      ['-C', stageDir, '-czf', tarPath, 'Tarmac.app'],
      {
        stdio: 'inherit',
        env: { ...process.env, COPYFILE_DISABLE: '1' },
      },
    );
    const tarSha = await sha256File(tarPath);
    console.log(`packaged ${tarPath} (sha256=${tarSha})`);

    if (process.platform === 'darwin') {
      const dmgPath = path.join(outBase, `Tarmac-${version}-darwin-${arch}.dmg`);
      await rm(dmgPath, { force: true });
      try {
        execFileSync(
          'hdiutil',
          ['create', '-volname', 'Tarmac', '-srcfolder', stageDir, '-ov', '-format', 'UDZO', dmgPath],
          { stdio: 'inherit' },
        );
        const dmgSha = await sha256File(dmgPath);
        console.log(`packaged ${dmgPath} (sha256=${dmgSha})`);
      } catch (err) {
        await rm(dmgPath, { force: true });
        console.warn(`warning: hdiutil failed to create ${dmgPath}; keeping .tar.gz (${err.message})`);
      }
    }
  }
  console.log(`staged ${stageDir}`);
}

const opts = parseArgs(process.argv.slice(2));
const version = opts.version || (await readCargoVersion());
if (opts.platform === 'linux') {
  await packageLinux(opts, version);
} else if (opts.platform === 'windows') {
  await packageWindows(opts, version);
} else if (opts.platform === 'macos') {
  await packageMacos(opts, version);
} else {
  throw new Error(`unsupported platform: ${opts.platform}`);
}
