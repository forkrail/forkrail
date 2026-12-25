// Makes a Node app's module pack (modulepack.rs): its CommonJS and JSON files, and which file each
// `require` of theirs leads to, in one compressed file. The runtime's shim reads modules from it
// (crates/runtime/src/shim.mjs), so a cold start doesn't look for and open thousands of files.
//
//   node --experimental-import-meta-resolve modulepack.mjs APP OUT {"entry":…,"node":…,"roots":[…]}
//
// APP is the app's folder as it's packaged. Nothing of the app runs here: from its entry, each
// file's text is searched for the names it requires and imports, and Node itself says which file
// each leads to, so a name found in a comment costs a little room and is never wrong. What a search
// doesn't find (a name made up as the app runs) isn't in the pack, and the shim leaves it to Node.
//
// The answer, on stdout, is JSON: `{"files":…,"bytes":…,"packed":…}`, or `{"none":"why"}`. The file is
// the same for the same app, so an unchanged app is still an unchanged package.
import { isUtf8 } from 'node:buffer';
import crypto from 'node:crypto';
import fs from 'node:fs';
import Module from 'node:module';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import zlib from 'node:zlib';

const [appArg, out, settings] = process.argv.slice(2);
const { entry, node, roots = [], fewest = 0 } = JSON.parse(settings);
const APP = path.join(fs.realpathSync(appArg), path.sep);

// The pack holds files up to this many bytes in all.
const MOST_BYTES = 64 << 20;
// A larger file isn't held, only where it is: to open one costs the same whatever its size, and to
// unpack it costs more the larger it is.
const LARGEST_HELD = 64 << 10;
// A file larger than this isn't searched either.
const LARGEST_READ = 8 << 20;
// Files are compressed in groups of about this size, in the order the app would load them: the
// shim unpacks a group when a file of it is first asked for.
const GROUP_BYTES = 512 << 10;
const LEVEL = 9;
const MAGIC = 'FRMP1\n';

const REQUIRES = /\b(?:__)?require(?:\.resolve)?\s*\(\s*(?:"([^"\\\n]+)"|'([^'\\\n]+)'|`([^`\\\n$]+)`)\s*[,)]/g;
const IMPORTS = /\b(?:from|import)\s*\(?\s*(?:"([^"\\\n]+)"|'([^'\\\n]+)')/g;
const IMPORT_CALLS = /\bimport\s*\(\s*(?:"([^"\\\n]+)"|'([^'\\\n]+)')/g;
// How a launcher names a file beside it.
const BESIDE = /\bnew URL\(\s*(?:"([^"\\\n]+)"|'([^'\\\n]+)')\s*,\s*import\.meta\.url\s*\)/g;
const CREATED = /\bcreateRequire\(\s*import\.meta\.url\s*\)\s*\(\s*(?:"([^"\\\n]+)"|'([^'\\\n]+)')\s*\)/g;

const inside = (file) => file.startsWith(APP);
const says = (answer) => process.stdout.write(JSON.stringify(answer));

// Each folder's package `type`: 'module', 'commonjs' or null, as Node reads it.
const types = new Map();
function typeOf(dir) {
  if (types.has(dir)) return types.get(dir);
  let type = null;
  if (inside(path.join(dir, path.sep))) {
    let text;
    try {
      text = fs.readFileSync(path.join(dir, 'package.json'), 'utf8');
    } catch {
      // None here: the folder above says.
    }
    if (text !== undefined) {
      const said = JSON.parse(text)?.type;
      type = said === 'module' || said === 'commonjs' ? said : null;
    } else if (path.basename(dir) !== 'node_modules') {
      type = typeOf(path.dirname(dir));
    }
  }
  types.set(dir, type);
  return type;
}

// The folder a package's name is looked up from for a file in `dir`: the nearest above it, or
// itself, with a package.json or packages of its own. Every folder in between gives the same
// answer, and Node takes long to look (it reads the package's `exports` again each time).
const bases = new Map();
function baseOf(dir) {
  let base = bases.get(dir);
  if (base === undefined) {
    const up = path.dirname(dir);
    const own = !inside(path.join(up, path.sep)) || fs.existsSync(path.join(dir, 'package.json')) || fs.existsSync(path.join(dir, 'node_modules'));
    bases.set(dir, (base = own ? dir : baseOf(up)));
  }
  return base;
}

// Where Node takes `request` from a file in `dir`; null when nowhere, or out of the app.
const parents = new Map();
const required = new Map();
function requiredFrom(dir, request) {
  let known = required.get(dir);
  if (!known) required.set(dir, (known = new Map()));
  let file = known.get(request);
  if (file === undefined) {
    const base = /^(?:\.\.?(?:\/|$)|\/)/.test(request) ? dir : baseOf(dir);
    file = base === dir ? resolved(dir, request) : requiredFrom(base, request);
    known.set(request, file);
  }
  return file;
}

function resolved(dir, request) {
  let parent = parents.get(dir);
  if (!parent) {
    const filename = path.join(dir, 'from.js');
    parent = Object.assign(new Module(filename), { filename, paths: Module._nodeModulePaths(dir) });
    parents.set(dir, parent);
  }
  try {
    const file = Module._resolveFilename(request, parent, false);
    return inside(file) ? file : null;
  } catch {
    // Not there: Node tells the app.
    return null;
  }
}

// The same for `import`, which takes a path as it's written.
const imported = new Map();
function importedFrom(dir, request) {
  const beside = /^(?:\.\.?)?\//.test(request);
  const key = `${beside ? dir : baseOf(dir)}\0${request}`;
  let file = imported.get(key);
  if (file !== undefined) return file;
  file = null;
  try {
    const from = pathToFileURL(path.join(key.slice(0, key.indexOf('\0')), 'from.mjs')).href;
    const url = beside ? new URL(request, from).href : import.meta.resolve(request, from);
    if (url.startsWith('file:')) {
      const found = fs.realpathSync(fileURLToPath(url));
      if (inside(found) && fs.statSync(found).isFile()) file = found;
    }
  } catch {
    // Not there: Node tells the app.
  }
  imported.set(key, file);
  return file;
}

const names = function* (pattern, text) {
  pattern.lastIndex = 0;
  for (let found; (found = pattern.exec(text)); ) {
    const name = found[1] ?? found[2] ?? found[3];
    if (!Module.isBuiltin(name)) yield name;
  }
};

// The app's files, in about the order it loads them.
const files = new Map();
const seen = new Set();
// The folders of files that require something.
const asking = new Set();
let bytes = 0;
let full = false;

function follow(start) {
  const ahead = [start];
  while (ahead.length && !full) {
    const file = ahead.pop();
    if (seen.has(file)) continue;
    seen.add(file);
    const ext = path.extname(file);
    if (ext !== '.js' && ext !== '.cjs' && ext !== '.mjs' && ext !== '.json') continue;
    const content = fs.readFileSync(file);
    if (content.length > LARGEST_READ) continue;
    const text = content.toString('utf8');
    const dir = path.dirname(file);
    if (ext === '.json') {
      try {
        JSON.parse(text);
      } catch {
        // Node's to say so, with its own words.
        continue;
      }
      keep(file, content, 'json');
      continue;
    }
    const type = ext === '.mjs' ? 'module' : ext === '.cjs' ? 'commonjs' : typeOf(dir);
    const next = [];
    asking.add(dir);
    if (type === 'module') {
      for (const name of names(IMPORTS, text)) next.push(importedFrom(dir, name));
      for (const name of names(BESIDE, text)) next.push(importedFrom(dir, /^\.{0,2}\//.test(name) ? name : `./${name}`));
      for (const name of names(CREATED, text)) next.push(requiredFrom(dir, name));
    } else {
      // Bytes that aren't UTF-8 are Node's to read.
      if (isUtf8(content)) keep(file, content, type ?? '');
      for (const name of names(IMPORT_CALLS, text)) next.push(importedFrom(dir, name));
    }
    for (const name of names(REQUIRES, text)) next.push(requiredFrom(dir, name));
    for (const found of next.reverse()) if (found && !seen.has(found)) ahead.push(found);
  }
}

function keep(file, content, type) {
  if (content.length > LARGEST_HELD) {
    files.set(file, { type });
    return;
  }
  if (bytes + content.length > MOST_BYTES) {
    full = true;
    return;
  }
  bytes += content.length;
  files.set(file, { content, type });
}

// Every script in a folder the app loads from by path (Next.js's compiled pages).
function* scripts(dir) {
  let entries;
  try {
    entries = fs.readdirSync(dir, { withFileTypes: true });
  } catch {
    return;
  }
  for (const e of entries.sort((a, b) => (a.name < b.name ? -1 : 1))) {
    const at = path.join(dir, e.name);
    if (e.isDirectory()) yield* scripts(at);
    else if (e.isFile() && /\.c?js$/.test(e.name)) yield at;
  }
}

function pack() {
  if (process.versions.node.split('.')[0] !== String(node)) return { none: `this is Node ${process.versions.node}, and the app runs on ${node}` };
  if (typeof zlib.zstdCompressSync !== 'function') return { none: `Node ${process.versions.node} has no zstd` };
  Error.stackTraceLimit = 0;
  const first = path.join(APP, entry);
  if (!inside(first) || !fs.existsSync(first)) return { none: 'the entry is no file of the app' };
  follow(fs.realpathSync(first));
  for (const root of roots) for (const file of scripts(path.join(APP, root))) follow(file);
  if (files.size < fewest) return { none: `the app loads ${files.size} CommonJS files, too few to gain from it` };

  const index = [];
  const at = new Map();
  const groups = [];
  let open = { parts: [], length: 0 };
  const close = () => {
    if (open.length) groups.push(open);
    open = { parts: [], length: 0 };
  };
  for (const [file, { content, type }] of files) {
    if (content === undefined) {
      at.set(file, index.length);
      index.push([file.slice(APP.length)]);
      continue;
    }
    if (open.length && open.length + content.length > GROUP_BYTES) close();
    at.set(file, index.length);
    // With the name its code cache goes by (the shim's `compileCommonJs`).
    index.push([file.slice(APP.length), groups.length, open.length, content.length, type, ...(type === 'json' ? [] : [crypto.hash('sha256', content).slice(0, 40)])]);
    open.parts.push(content);
    open.length += content.length;
  }
  close();

  const requires = {};
  for (const [dir, known] of required) {
    // Looked up from for the folders under it alone.
    if (!asking.has(dir)) continue;
    const led = {};
    let any = false;
    for (const [request, file] of known) {
      if (file === null || !at.has(file)) continue;
      led[request] = at.get(file);
      any = true;
    }
    if (any) requires[dir.slice(APP.length)] = led;
  }

  const compress = (data) =>
    zlib.zstdCompressSync(data, { params: { [zlib.constants.ZSTD_c_compressionLevel]: LEVEL, [zlib.constants.ZSTD_c_checksumFlag]: 1 }, pledgedSrcSize: data.length });
  let offset = 0;
  const bodies = groups.map(({ parts }) => compress(Buffer.concat(parts)));
  const head = {
    node: String(node),
    // Whether `require` takes ES modules, which decides what some packages lead to.
    esm: process.features.require_module === true,
    groups: bodies.map((body, i) => [(offset += body.length) - body.length, body.length, groups[i].length]),
    files: index,
    requires,
  };
  const plain = Buffer.from(JSON.stringify(head));
  const packed = compress(plain);
  const start = Buffer.alloc(MAGIC.length + 8);
  start.write(MAGIC, 0, 'latin1');
  start.writeUInt32LE(packed.length, MAGIC.length);
  start.writeUInt32LE(plain.length, MAGIC.length + 4);
  const whole = Buffer.concat([start, packed, ...bodies]);
  fs.writeFileSync(out, whole);
  return { files: files.size, bytes, packed: whole.length };
}

says(pack());
