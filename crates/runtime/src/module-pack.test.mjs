// The module pack: made by the build's script (crates/cli/src/modulepack.mjs) and read as the app
// starts (module-pack.cjs). An app must be the same with it as without: which file each
// `require` leads to, what a module sees of itself, what a stack says, and what tools that change
// how modules are loaded get to see.
//
// Run: node --test crates/runtime/src/module-pack.test.mjs

import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import http from 'node:http';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { after, before, test } from 'node:test';
import { fileURLToPath } from 'node:url';

const SHIM = process.env.FORKRAIL_TEST_SHIM ?? fileURLToPath(new URL('./shim.mjs', import.meta.url));
const READER = fileURLToPath(new URL('./module-pack.cjs', import.meta.url));
const MAKER = fileURLToPath(new URL('../../cli/src/modulepack.mjs', import.meta.url));
const NODE = process.versions.node.split('.')[0];

// An app that loads modules every way there is, and says what it got.
const FILES = {
  'package.json': '{"name":"app","imports":{"#inner":"./inner/one.js"}}',
  'launch.mjs': `const app = await import(new URL("./server.js", import.meta.url).href);
    import { createRequire } from 'node:module';
    globalThis.created = createRequire(import.meta.url)('./created.cjs').name;
    app.default.listen(Number(process.env.PORT), '127.0.0.1');`,
  'created.cjs': `exports.name = 'created ' + __filename.split('/').pop();`,
  'server.js': `const http = require('node:http');
const seen = {};
const say = (name, get) => { try { seen[name] = get(); } catch (e) { seen[name] = e.code + ' ' + e.message.split('\\n')[0]; } };
const at = (module) => [module.id, module.filename, module.loaded, module.paths.length, module.children.length].join(' ');
say('no extension', () => require('./lib').name);
say('a folder', () => require('./folder').name);
say('json', () => require('./data.json').list.length);
say('json is one object', () => (require('./data.json').list.push(1), require('./data').list.length));
say('a package', () => require('pkg').version);
say('a package in a package', () => require('outer').version);
say('a path in a package', () => require('pkg/extra').name);
say('exports for require', () => require('dual').kind);
say('its own name', () => require('dual').self);
say('imports', () => require('#inner').name);
say('a link', () => require('linked').where);
say('type commonjs', () => require('strict').name);
say('a circle', () => require('./a').done);
say('a name made up', () => require('./lang/' + ['e', 'n'].join('')).hello);
say('none', () => require('not-installed'));
say('no file', () => require('./nowhere'));
say('not exported', () => require('dual/secret'));
say('resolve', () => [require.resolve('pkg'), require.resolve('./lib'), require.resolve('node:fs')]);
say('resolve with paths', () => require.resolve('pkg', { paths: [__dirname + '/node_modules/outer'] }));
say('resolve paths', () => require.resolve.paths('pkg').length);
say('itself', () => at(module));
say('main', () => require.main === undefined);
say('cached', () => Object.keys(require.cache).filter((file) => file.startsWith(__dirname)).sort());
say('children', () => module.children.map((child) => child.id));
say('its parent', () => require('./lib').parent);
say('loaded again', () => { const first = require('./lib'); delete require.cache[require.resolve('./lib')]; return first !== require('./lib') && require('./lib').name; });
say('a stack', () => require('./lib').fails().stack.split('\\n').slice(0, 2));
say('a syntax error', () => require('./broken'));
say('a shebang', () => require('./tool').name);
say('not ascii', () => require('./words').word);
say('an es module', () => require('./esm.mjs').name);
say('its options', () => [process.env.NODE_OPTIONS || null, process.env.FORKRAIL_MODULE_PACK_FILE, Object.getOwnPropertySymbols(globalThis).filter((s) => String(s).includes('Pack')).length]);
say('an es module by its syntax', () => require('./syntax').name);
module.exports = http.createServer(async (req, res) => {
  if (req.url === '/late') return res.end(require('./late').name);
  seen['import of commonjs'] = Object.keys(await import('./lib.js')).sort();
  seen['import of both'] = (await import('dual')).kind;
  seen.created = globalThis.created;
  res.end(JSON.stringify(seen));
});`,
  'lib.js': `exports.name = 'lib';
exports.parent = module.parent && module.parent.filename;
exports.fails = () => new Error('here');`,
  'late.js': `exports.name = 'late';`,
  'folder/index.js': `exports.name = require('../lib').name + ' from a folder';`,
  'data.json': '{"list":[1,2,3]}',
  'inner/one.js': `exports.name = 'inner';`,
  'a.js': `exports.done = false; exports.b = require('./b').saw; exports.done = 'a saw ' + exports.b;`,
  'b.js': `exports.saw = require('./a').done;`,
  'lang/en.js': `exports.hello = 'hello';`,
  'broken.js': `exports.a = ;`,
  'tool.js': `#!/usr/bin/env node\nexports.name = 'tool';`,
  'words.js': `exports.word = 'héllo – ধন্যবাদ \ufffd';`,
  'esm.mjs': `export const name = 'esm';`,
  'syntax.js': `export const name = 'esm by its syntax';`,
  'node_modules/pkg/package.json': '{"name":"pkg","version":"1.0.0","main":"./lib/main"}',
  'node_modules/pkg/lib/main.js': `exports.version = require('../package.json').version;`,
  'node_modules/pkg/extra.js': `exports.name = 'extra';`,
  'node_modules/outer/index.js': `exports.version = require('pkg').version;`,
  'node_modules/outer/node_modules/pkg/index.js': `exports.version = '2.0.0';`,
  'node_modules/dual/package.json': '{"name":"dual","exports":{".":{"import":"./index.mjs","require":"./index.cjs"},"./kind":"./kind.cjs"}}',
  'node_modules/dual/index.cjs': `exports.kind = require('./kind.cjs') + ' for require'; exports.self = require('dual/kind');`,
  'node_modules/dual/index.mjs': `export const kind = 'dual for import';`,
  'node_modules/dual/kind.cjs': `module.exports = 'dual';`,
  'node_modules/dual/secret.js': `exports.secret = 1;`,
  'node_modules/strict/package.json': '{"name":"strict","type":"commonjs"}',
  'node_modules/strict/index.js': `exports.name = 'strict';`,
  'node_modules/.pnpm/linked@1/node_modules/linked/index.js': `exports.where = [__dirname.split('/').slice(-2).join('/'), require('beside').name];`,
  'node_modules/.pnpm/linked@1/node_modules/beside/index.js': `exports.name = 'beside';`,
};

let task;
let app;
let pack;

before(() => {
  task = realpathSync(mkdtempSync(join(tmpdir(), 'forkrail-module-pack-')));
  app = join(task, 'app');
  pack = join(task, 'modules.pack');
  for (const [name, text] of Object.entries(FILES)) {
    mkdirSync(dirname(join(app, name)), { recursive: true });
    writeFileSync(join(app, name), text);
  }
  symlinkSync('.pnpm/linked@1/node_modules/linked', join(app, 'node_modules/linked'));
});

after(() => rmSync(task, { recursive: true, force: true }));

function make(settings = {}, out = pack) {
  const answer = execFileSync(process.execPath, ['--no-warnings', '--experimental-import-meta-resolve', MAKER, app, out, JSON.stringify({ entry: 'launch.mjs', node: NODE, ...settings })]);
  return JSON.parse(answer);
}

// The app under the shim, with the env the runtime gives it.
async function start(env = {}) {
  const { NODE_OPTIONS = '', ...others } = env;
  const child = spawn(process.execPath, ['--import', SHIM, 'launch.mjs'], {
    cwd: app,
    env: {
      ...process.env,
      ...others,
      NODE_OPTIONS: env.FORKRAIL_MODULE_PACK_FILE ? `--require=${READER} ${NODE_OPTIONS}` : NODE_OPTIONS,
      PORT: '0',
      FORKRAIL_CONTROL_FD: '3',
    },
    stdio: ['ignore', 'pipe', 'pipe', 'pipe'],
  });
  let stderr = '';
  child.stderr.on('data', (d) => (stderr += d));
  child.stdout.resume();
  let control = '';
  const listening = await new Promise((resolve, reject) => {
    child.stdio[3].on('data', (d) => {
      control += d;
      for (const line of control.split('\n').slice(0, -1)) {
        const message = JSON.parse(line);
        if (message.type === 'listening') resolve(message);
      }
    });
    child.on('exit', (code) => reject(new Error(`the app exited (${code}): ${stderr}`)));
  });
  return {
    said: listening.code_cache,
    get: (path) =>
      new Promise((resolve, reject) => {
        http
          .get({ host: '127.0.0.1', port: listening.port, path, headers: { 'x-forkrail-request-id': 'abc' } }, (res) => {
            let text = '';
            res.setEncoding('utf8').on('data', (d) => (text += d)).on('end', () => resolve(text));
          })
          .on('error', reject);
      }),
    stop: () => child.kill('SIGKILL'),
  };
}

async function answers(env) {
  const running = await start(env);
  try {
    return { said: running.said, seen: JSON.parse(await running.get('/')), late: await running.get('/late') };
  } finally {
    running.stop();
  }
}

const WITH = () => ({ FORKRAIL_MODULE_PACK_FILE: pack });
const read = (said) => Number(/(\d+) modules read from the module pack/.exec(said ?? '')?.[1] ?? 0);

test('an app is the same with its module pack as without', async () => {
  const made = make();
  assert.ok(made.files >= 20, JSON.stringify(made));
  assert.deepEqual(readFileSync(pack), (make({}, `${pack}.again`), readFileSync(`${pack}.again`)), 'the same app makes the same pack');
  const secret = { FORKRAIL_CODE_CACHE_SECRET: 'a'.repeat(32) };
  const [plain, packed, both] = await Promise.all([answers(), answers(WITH()), answers({ ...WITH(), ...secret })]);
  assert.equal(read(plain.said), 0);
  assert.ok(read(packed.said) >= 18, packed.said);
  assert.ok(read(both.said) >= 18, both.said);
  assert.deepEqual(packed, { ...plain, said: packed.said });
  assert.deepEqual(both, { ...plain, said: both.said });
  // And what it is, for a reader of this test.
  assert.equal(plain.seen['a package'], '1.0.0');
  assert.equal(plain.seen['a package in a package'], '2.0.0');
  assert.equal(plain.seen['exports for require'], 'dual for require');
  assert.deepEqual(plain.seen['a link'], ['node_modules/linked', 'beside']);
  assert.match(plain.seen.none, /^MODULE_NOT_FOUND/);
  assert.match(plain.seen['a stack'][1], /lib\.js:3:/);
  assert.equal(plain.late, 'late');
});

test('modules come from the pack, those it lacks from their files', async () => {
  make();
  const lib = join(app, 'lib.js');
  const en = join(app, 'lang/en.js');
  try {
    // A package's files never change on Lambda: here they do, to tell the two apart.
    writeFileSync(lib, FILES['lib.js'].replace("'lib'", "'changed'"));
    writeFileSync(en, FILES['lang/en.js'].replace("'hello'", "'changed'"));
    const { seen } = await answers(WITH());
    assert.equal(seen['no extension'], 'lib');
    assert.equal(seen['a name made up'], 'changed');
    assert.equal((await answers()).seen['no extension'], 'changed');
  } finally {
    writeFileSync(lib, FILES['lib.js']);
    writeFileSync(en, FILES['lang/en.js']);
  }
});

test('a folder the app loads from by path, and an app too small for a pack', () => {
  const alone = make().files;
  assert.equal(make({ roots: ['lang', 'nowhere'] }).files, alone + 1);
  rmSync(pack);
  assert.match(make({ fewest: 1000 }).none, /too few/);
  assert.match(make({ entry: 'gone.js' }).none, /entry/);
  assert.match(make({ entry: '../outside.js' }).none, /entry/);
  assert.match(make({ node: '18' }).none, /runs on 18/);
  assert.ok(!existsSync(pack));
});

test('a pack that is broken, or for another Node, is as none', async () => {
  make();
  const whole = readFileSync(pack);
  const plain = await answers();
  const altered = (change) => {
    const bytes = Buffer.from(whole);
    change(bytes);
    return bytes;
  };
  const broken = {
    empty: Buffer.alloc(0),
    'something else': Buffer.from('<html>'.repeat(100)),
    'cut in its index': whole.subarray(0, 40),
    'cut in its files': whole.subarray(0, whole.length - 200),
    'a changed byte in its index': altered((b) => (b[60] ^= 1)),
    'a changed byte in its files': altered((b) => (b[b.length - 300] ^= 1)),
  };
  await Promise.all(
    Object.entries(broken).map(async ([what, bytes], i) => {
      const file = join(task, `broken-${i}.pack`);
      writeFileSync(file, bytes);
      const got = await answers({ FORKRAIL_MODULE_PACK_FILE: file });
      assert.equal(read(got.said), 0, what);
      assert.deepEqual({ ...got, said: undefined }, { ...plain, said: undefined }, what);
    }),
  );
  const gone = await answers({ FORKRAIL_MODULE_PACK_FILE: join(task, 'gone.pack') });
  assert.deepEqual(gone, plain);
});

test('tools that change how modules load see every module', async () => {
  make();
  const hook = (name, text) => {
    const file = join(task, name);
    writeFileSync(file, text);
    return file;
  };
  // Each counts what it sees of the app, and says so in a header the app answers with.
  const counted = `process.on('exit', () => {}); const seen = new Set(); globalThis.saw = (file) => String(file).includes('/app/') && seen.add(String(file).split('/app/')[1]);
    const http = require('node:http'); const { end } = http.ServerResponse.prototype;
    http.ServerResponse.prototype.end = function (...args) { return this.req.url === '/saw' ? end.call(this, JSON.stringify([...seen].sort())) : end.apply(this, args); };\n`;
  const tools = {
    // As ts-node, Babel and pirates do: the extension's loader, with a \`_compile\` of its own.
    extension: `const Module = require('node:module'); const js = Module._extensions['.js'];
      Module._extensions['.js'] = (module, file) => { const compile = module._compile; module._compile = function (code, name, ...rest) { saw(name); return compile.call(this, code.replace("'lib'", "'transformed'"), name, ...rest); }; js(module, file); };`,
    // As require-in-the-middle does (OpenTelemetry, Sentry, Datadog).
    require: `const Module = require('node:module'); const { require: original } = Module.prototype;
      Module.prototype.require = function (id) { const file = Module._resolveFilename(id, this); saw(file); return original.call(this, id); };`,
    // Node's own hooks.
    hooks: `require('node:module').registerHooks({ load(url, context, next) { saw(url); const got = next(url, context); return url.endsWith('/app/lib.js') ? { ...got, source: String(got.source).replace("'lib'", "'transformed'") } : got; } });`,
    // As module-alias and app-module-path do: a folder of the app's own before node_modules.
    paths: `const Module = require('node:module'); const paths = Module._nodeModulePaths; require('node:fs').mkdirSync(${JSON.stringify(join(task, 'own/pkg'))}, { recursive: true });
      require('node:fs').writeFileSync(${JSON.stringify(join(task, 'own/pkg/index.js'))}, "exports.version = 'own';");
      Module._nodeModulePaths = (from) => (from.includes('node_modules') ? paths(from) : [${JSON.stringify(join(task, 'own'))}, ...paths(from)]);`,
  };
  await Promise.all(
    Object.entries(tools).map(async ([name, text]) => {
      const NODE_OPTIONS = `--require=${hook(`${name}.cjs`, counted + text)}`;
      const run = async (env) => {
        const running = await start({ ...env, NODE_OPTIONS });
        try {
          return { seen: JSON.parse(await running.get('/')), saw: JSON.parse(await running.get('/saw')) };
        } finally {
          running.stop();
        }
      };
      const [plain, packed] = await Promise.all([run(), run(WITH())]);
      assert.deepEqual(packed, plain, name);
      if (name === 'extension' || name === 'hooks') assert.equal(packed.seen['no extension'], 'transformed', name);
      if (name === 'paths') assert.equal(packed.seen['a package'], 'own');
      else assert.ok(packed.saw.length > 10, `${name}: ${packed.saw}`);
    }),
  );
});

test("an app that says how its modules are found isn't given the pack's answers", async () => {
  make();
  for (const options of ['--preserve-symlinks', '--conditions=special', '-C special']) {
    const [plain, packed] = await Promise.all([answers({ NODE_OPTIONS: options }), answers({ ...WITH(), NODE_OPTIONS: options })]);
    assert.equal(read(packed.said), 0, options);
    assert.deepEqual(packed, plain, options);
  }
});
