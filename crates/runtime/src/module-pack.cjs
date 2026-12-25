// The module pack (the CLI's modulepack.rs): the app's CommonJS and JSON files, and which file each
// `require` of theirs leads to, in one compressed file the build puts beside `app/`. To start, a
// Node app looks for and opens every module it loads, thousands in many apps, and in a new
// environment each look and each open is slow. Here `require` is answered from the pack: the same
// path, the same text. What isn't in it (a name made up as the app runs, an ES module, a file with
// another extension) is found and read by Node, as always, and so is everything when the pack was
// made for another Node or the app changes how modules are found.
//
// The runtime loads this before anything of the app's, the preloads in its NODE_OPTIONS included
// (modulepack.rs there), so that a tool which changes how modules load (OpenTelemetry, ts-node,
// Node's own hooks) finds this as it would find Node's own loader. Never fails the app.
//
// The file: `FRMP1\n`, the index's length packed and plain (u32, little-endian), the index (JSON),
// then the files' text in groups, each a zstd frame with a checksum. A group is unpacked when a
// file of it is first asked for, and let go a while after the last one.
'use strict';

const file = process.env.FORKRAIL_MODULE_PACK_FILE;
delete process.env.FORKRAIL_MODULE_PACK_FILE;
// How this was loaded isn't the app's to see, nor its child processes' to load again.
const loaded = `--require=${__filename}`;
if (process.env.NODE_OPTIONS?.startsWith(loaded)) {
  const own = process.env.NODE_OPTIONS.slice(loaded.length).trimStart();
  if (own) process.env.NODE_OPTIONS = own;
  else delete process.env.NODE_OPTIONS;
}
delete require.cache[__filename];
if (file) readModulePack(file);

function readModulePack(file) {
  const Module = require('node:module');
  const { closeSync, openSync, readSync } = require('node:fs');
  const { basename, dirname, join, sep } = require('node:path');
  const { zstdDecompressSync } = require('node:zlib');
  const MAGIC = 'FRMP1\n';
  const KEPT_MS = 5000;
  const { _resolveFilename: resolve, _extensions: extensions, registerHooks } = Module;
  const { '.js': loadJs, '.json': loadJson } = extensions;
  if (typeof zstdDecompressSync !== 'function' || typeof resolve !== 'function' || typeof loadJs !== 'function' || typeof loadJson !== 'function') return;
  // The app says itself how its modules are found.
  const flags = [...process.execArgv, process.env.NODE_OPTIONS ?? ''].join(' ');
  if (/(?:^|\s)(?:-C|--conditions|--preserve-symlinks|--no-(?:experimental-)?require-module)/.test(flags)) return;

  const app = join(dirname(file), 'app', sep);
  let fd;
  let start;
  let groups;
  // Each file's place in the pack, by its path; and each folder's requires.
  const files = new Map();
  const folders = new Map();
  const read = (offset, length) => {
    const bytes = Buffer.allocUnsafeSlow(length);
    for (let at = 0; at < length; ) {
      const n = readSync(fd, bytes, at, length - at, offset + at);
      if (n === 0) throw new Error('the module pack is cut short');
      at += n;
    }
    return bytes;
  };
  const unpack = (packed, length) => {
    // Its length in one piece: zlib would otherwise join it from pieces of 16 KB.
    const plain = zstdDecompressSync(packed, { chunkSize: Math.max(length, 64), maxOutputLength: Math.max(length, 64) });
    if (plain.length !== length) throw new Error('the module pack is cut short');
    return plain;
  };
  try {
    fd = openSync(file, 'r');
    const head = read(0, MAGIC.length + 8);
    if (head.toString('latin1', 0, MAGIC.length) !== MAGIC) throw new Error('not a module pack');
    const packed = head.readUInt32LE(MAGIC.length);
    const index = JSON.parse(unpack(read(head.length, packed), head.readUInt32LE(MAGIC.length + 4)).toString('utf8'));
    if (index.node !== process.versions.node.split('.')[0] || index.esm !== process.features.require_module) throw new Error('for another Node');
    start = head.length + packed;
    groups = index.groups;
    const names = index.files.map(([name]) => app + name);
    index.files.forEach((place, i) => files.set(names[i], place));
    for (const [folder, requires] of Object.entries(index.requires)) {
      const dir = folder ? app + folder : app.slice(0, -1);
      const found = new Map();
      for (const [request, i] of Object.entries(requires)) found.set(request, names[i]);
      folders.set(dir, { found, first: basename(dir) === 'node_modules' ? dir : join(dir, 'node_modules') });
    }
  } catch {
    // None that can be read: every module is Node's.
    if (fd !== undefined) closeSync(fd);
    return;
  }

  // For the shim: the modules read, and the last one's text with the name of its code cache.
  const said = { read: 0, text: undefined, name: undefined };
  globalThis[Symbol.for('forkrail.modulePack')] = said;

  const unpacked = new Map();
  const later = setTimeout;
  let letGo;
  // A file's text; undefined when the pack hasn't it, or can't be read.
  const textOf = (filename) => {
    const place = files.get(filename);
    // A large file has only its name there.
    if (place === undefined || place.length === 1) return undefined;
    const [, group, offset, length] = place;
    let texts = unpacked.get(group);
    if (texts === undefined) {
      try {
        const [at, packed, plain] = groups[group];
        texts = unpack(read(start + at, packed), plain);
      } catch {
        files.clear();
        return undefined;
      }
      unpacked.set(group, texts);
      if (letGo) letGo.refresh();
      else letGo = later(() => unpacked.clear(), KEPT_MS).unref();
    }
    said.read++;
    return texts.toString('utf8', offset, offset + length);
  };

  // Hooks that see every module (`module.registerHooks`) see them only through Node's own loader.
  let hooked = false;
  if (typeof registerHooks === 'function') {
    Module.registerHooks = function () {
      hooked = true;
      return Reflect.apply(registerHooks, this, arguments);
    };
    Module.syncBuiltinESMExports();
  }

  Module._resolveFilename = function (request, parent, isMain, options) {
    if (!options && !hooked && typeof request === 'string') {
      if (request.startsWith(app)) {
        if (files.has(request)) return request;
      } else if (typeof parent?.filename === 'string') {
        const folder = folders.get(dirname(parent.filename));
        const found = folder?.found.get(request);
        // A package is looked for in the folders the module names, which the app may have changed.
        if (found !== undefined && files.has(found) && (request[0] === '.' || request[0] === '#' || parent.paths?.[0] === folder.first)) return found;
      }
    }
    return Reflect.apply(resolve, this, arguments);
  };
  extensions['.js'] = function (module, filename) {
    const text = hooked ? undefined : textOf(filename);
    if (text === undefined) return Reflect.apply(loadJs, this, arguments);
    const [, , , , format, name] = files.get(filename);
    said.text = text;
    said.name = name;
    module._compile(text, filename, format || undefined);
  };
  extensions['.json'] = function (module, filename) {
    const text = hooked ? undefined : textOf(filename);
    if (text === undefined) return Reflect.apply(loadJson, this, arguments);
    module.exports = JSON.parse(text);
  };
}
