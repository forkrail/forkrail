// WebSockets in a Node app under the shim (shim.mjs), as the runtime asks for one
// (crates/runtime/src/websocket.rs): an HTTP/1.1 upgrade on a connection of its own.
//
// Each way an app takes a socket on Vercel: its server's own 'upgrade' listeners (`ws`, Socket.IO,
// Hono's), a request handler calling `upgradeWebSocket()` from `@vercel/functions` (which asks the
// request context for `{ req, socket, head }`), `export default server`, and a function's module
// that listens. A handler that doesn't take the socket answers as for any request. The apps here
// speak the protocol themselves (`ws-lite.mjs`), so what goes over the socket is exact.
//
// Run: node --test crates/runtime/src/websocket.test.mjs

import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createHash, randomBytes } from 'node:crypto';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

const SHIM = process.env.FORKRAIL_TEST_SHIM ?? fileURLToPath(new URL('./shim.mjs', import.meta.url));
const GUID = '258EAFA5-E914-47DA-95CA-C5AB0DC85B11';

// The apps' side: a 101 for the request's key, then every text frame back with a prefix.
const WS_LITE = `
import crypto from 'node:crypto';
export function accept(req, socket, head, prefix) {
  const key = req.headers['sec-websocket-key'];
  const accept = crypto.createHash('sha1').update(key + '${GUID}').digest('base64');
  socket.write('HTTP/1.1 101 Switching Protocols\\r\\nUpgrade: websocket\\r\\nConnection: Upgrade\\r\\nSec-WebSocket-Accept: ' + accept + '\\r\\n\\r\\n');
  let buf = head ?? Buffer.alloc(0);
  socket.on('error', () => {});
  socket.on('data', (chunk) => {
    buf = Buffer.concat([buf, chunk]);
    while (buf.length >= 6) {
      const opcode = buf[0] & 15;
      const len = buf[1] & 127;
      if (buf.length < 6 + len) return;
      const mask = buf.subarray(2, 6);
      const payload = Buffer.from(buf.subarray(6, 6 + len));
      for (let i = 0; i < len; i++) payload[i] ^= mask[i & 3];
      buf = buf.subarray(6 + len);
      if (opcode === 8) { socket.end(Buffer.from([0x88, 2, 3, 232])); return; }
      const text = Buffer.from(prefix + ':' + payload.toString());
      socket.write(Buffer.concat([Buffer.from([0x81, text.length]), text]));
    }
  });
}
export const context = () => globalThis[Symbol.for('@vercel/request-context')].get();
`;

async function freePort() {
  const server = http.createServer();
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  const { port } = server.address();
  await new Promise((resolve) => server.close(resolve));
  return port;
}

// The app in `files` (name -> source), started as the runtime starts it.
async function start(files, entry) {
  const dir = mkdtempSync(join(tmpdir(), 'forkrail-ws-test-'));
  for (const [name, source] of Object.entries({ 'ws-lite.mjs': WS_LITE, ...files })) {
    mkdirSync(dirname(join(dir, name)), { recursive: true });
    writeFileSync(join(dir, name), source);
  }
  const port = await freePort();
  const child = spawn(process.execPath, ['--import', SHIM, entry], {
    cwd: dir,
    env: { ...process.env, PORT: String(port), FORKRAIL_CONTROL_FD: '3' },
    stdio: ['ignore', 'pipe', 'pipe', 'pipe'],
  });
  const out = { stdout: '', stderr: '', exited: null };
  child.stdout.on('data', (d) => (out.stdout += d));
  child.stderr.on('data', (d) => (out.stderr += d));
  child.on('exit', (code) => (out.exited = code));
  let partial = '';
  const listening = new Promise((resolve, reject) => {
    child.stdio[3].on('data', (d) => {
      const lines = (partial + d).split('\n');
      partial = lines.pop();
      for (const line of lines) if (JSON.parse(line).type === 'listening') resolve(JSON.parse(line).port);
    });
    child.on('exit', (code) => reject(new Error(`app exited (${code}): ${out.stderr}`)));
  });
  const appPort = await listening;
  return {
    port: appPort,
    out,
    stop() {
      child.kill('SIGKILL');
      rmSync(dir, { recursive: true, force: true });
    },
  };
}

// The runtime's upgrade (websocket.rs), and what comes back: the answer's head, then frames.
function upgrade(port, path, headers = {}) {
  return new Promise((resolve, reject) => {
    const key = randomBytes(16).toString('base64');
    const socket = net.connect(port, '127.0.0.1');
    let data = Buffer.alloc(0);
    let head = null;
    const waiting = [];
    const frames = [];
    const take = () => {
      while (data.length >= 2 && head) {
        const len = data[1] & 127;
        if (data.length < 2 + len) return;
        frames.push({ opcode: data[0] & 15, text: data.subarray(2, 2 + len).toString() });
        data = data.subarray(2 + len);
      }
      while (waiting.length && frames.length) waiting.shift()(frames.shift());
    };
    const lines = [`GET ${path} HTTP/1.1`, 'Host: app.test', 'Upgrade: websocket', 'Connection: Upgrade', `Sec-WebSocket-Key: ${key}`, 'Sec-WebSocket-Version: 13', 'x-forkrail-request-id: 0123456789abcdef'];
    for (const [k, v] of Object.entries(headers)) lines.push(`${k}: ${v}`);
    socket.write(lines.join('\r\n') + '\r\n\r\n');
    const ended = new Promise((done) => socket.on('close', done));
    socket.on('error', reject);
    socket.on('data', (chunk) => {
      data = Buffer.concat([data, chunk]);
      if (head === null) {
        const at = data.indexOf('\r\n\r\n');
        if (at === -1) return;
        const [first, ...rest] = data.subarray(0, at).toString().split('\r\n');
        head = { status: Number(first.split(' ')[1]), headers: Object.fromEntries(rest.map((l) => [l.split(':')[0].toLowerCase(), l.slice(l.indexOf(':') + 1).trim()])) };
        data = data.subarray(at + 4);
        if (head.status !== 101) {
          ended.then(() => resolve({ ...head, body: data.toString() }));
          return;
        }
        resolve({
          ...head,
          acceptOk: head.headers['sec-websocket-accept'] === createHash('sha1').update(key + GUID).digest('base64'),
          send(text) {
            const payload = Buffer.from(text);
            const mask = randomBytes(4);
            const masked = Buffer.from(payload.map((b, i) => b ^ mask[i & 3]));
            socket.write(Buffer.concat([Buffer.from([0x81, 0x80 | payload.length]), mask, masked]));
          },
          next: () => new Promise((got) => { waiting.push(got); take(); }),
          rest: () => data,
          reset: () => socket.resetAndDestroy(),
          close: () => socket.destroy(),
          ended,
        });
      }
      take();
    });
  });
}

function get(port, path) {
  return new Promise((resolve, reject) => {
    http.get({ host: '127.0.0.1', port, path }, (res) => {
      let text = '';
      res.on('data', (d) => (text += d));
      res.on('end', () => resolve({ status: res.statusCode, text }));
    }).on('error', reject);
  });
}

const SERVER_APP = `
import http from 'node:http';
import { accept, context } from './ws-lite.mjs';
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
http.createServer(async (req, res) => {
  const ctx = context();
  if (req.url.startsWith('/ws')) {
    const { req: r, socket, head } = ctx.upgradeWebSocket();
    accept(r, socket, head, ctx.headers['x-test'] + '@' + ctx.url);
    res.writeHead(204).end();
    return;
  }
  if (req.url === '/twice') {
    const first = ctx.upgradeWebSocket();
    let again = 'none';
    try { ctx.upgradeWebSocket(); } catch (e) { again = e.message; }
    accept(first.req, first.socket, first.head, again);
    return res.writeHead(204).end();
  }
  if (req.url === '/late') {
    res.writeHead(200, { 'content-type': 'text/plain' });
    let said = 'none';
    try { ctx.upgradeWebSocket(); } catch (e) { said = e.message; }
    return res.end(said);
  }
  if (req.url === '/slow') await sleep(200);
  res.end('page ' + req.url + ' upgrade=' + typeof ctx.upgradeWebSocket);
}).listen(Number(process.env.PORT), '127.0.0.1');
`;

test('a request handler takes the socket with upgradeWebSocket()', async () => {
  const app = await start({ 'server.mjs': SERVER_APP }, 'server.mjs');
  try {
    const ws = await upgrade(app.port, '/ws?room=1', { 'x-test': 'visitor-7' });
    assert.equal(ws.status, 101);
    assert.ok(ws.acceptOk);
    ws.send('hi');
    assert.deepEqual(await ws.next(), { opcode: 1, text: 'visitor-7@https://app.test/ws?room=1:hi' });
    ws.send('again');
    assert.equal((await ws.next()).text, 'visitor-7@https://app.test/ws?room=1:again');
    // The handler's 204 after it went nowhere.
    assert.equal(ws.rest().length, 0);
    ws.close();
    // A plain request has no upgradeWebSocket in its context.
    assert.deepEqual(await get(app.port, '/plain'), { status: 200, text: 'page /plain upgrade=undefined' });
  } finally {
    app.stop();
  }
});

test("an upgrade the handler doesn't take is answered as a page, and the connection closes", async () => {
  const app = await start({ 'server.mjs': SERVER_APP }, 'server.mjs');
  try {
    const answer = await upgrade(app.port, '/page');
    assert.equal(answer.status, 200);
    assert.match(answer.headers.connection, /close/i);
    assert.match(answer.body, /page \/page upgrade=function/);
  } finally {
    app.stop();
  }
});

test('upgradeWebSocket() once, and never once the answer has begun', async () => {
  const app = await start({ 'server.mjs': SERVER_APP }, 'server.mjs');
  try {
    const ws = await upgrade(app.port, '/twice');
    ws.send('x');
    assert.equal((await ws.next()).text, 'upgradeWebSocket() was already called for this request:x');
    ws.close();
    const late = await upgrade(app.port, '/late');
    assert.equal(late.status, 200);
    assert.match(late.body, /answer has begun/);
  } finally {
    app.stop();
  }
});

test("an app's own 'upgrade' listener gets the socket, in the request's context", async () => {
  const app = await start(
    {
      'server.mjs': `
        import http from 'node:http';
        import { accept, context } from './ws-lite.mjs';
        const server = http.createServer((req, res) => res.end('plain'));
        server.on('upgrade', (req, socket, head) => {
          const ctx = context();
          if (req.url === '/raw') { socket.on('data', () => {}); return; }
          accept(req, socket, head, ctx.headers['x-test'] + '|' + typeof ctx.upgradeWebSocket);
        });
        server.listen(Number(process.env.PORT), '127.0.0.1');
      `,
    },
    'server.mjs',
  );
  try {
    const ws = await upgrade(app.port, '/chat', { 'x-test': 'own' });
    assert.equal(ws.status, 101);
    ws.send('hello');
    assert.equal((await ws.next()).text, 'own|function:hello');
    ws.close();
    assert.deepEqual(await get(app.port, '/'), { status: 200, text: 'plain' });
  } finally {
    app.stop();
  }
});

test('a socket reset before or after its answer never ends the app', async () => {
  const files = {
    'server.mjs': `
      import http from 'node:http';
      const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
      http.createServer(async (req, res) => { if (req.url === '/slow') await sleep(200); res.end('ok ' + req.url); }).listen(Number(process.env.PORT), '127.0.0.1');
    `,
    'own.mjs': `
      import http from 'node:http';
      const server = http.createServer((req, res) => res.end('ok ' + req.url));
      // No 'error' listener of its own on the socket.
      server.on('upgrade', (req, socket) => setTimeout(() => socket.write('late'), 200));
      server.listen(Number(process.env.PORT), '127.0.0.1');
    `,
  };
  for (const entry of ['server.mjs', 'own.mjs']) {
    const app = await start(files, entry);
    try {
      for (let i = 0; i < 20; i++) {
        const socket = net.connect(app.port, '127.0.0.1');
        await new Promise((resolve) => socket.on('connect', resolve));
        socket.write(`GET /slow HTTP/1.1\r\nHost: a\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: ${randomBytes(16).toString('base64')}\r\nSec-WebSocket-Version: 13\r\n\r\n`);
        await new Promise((resolve) => setTimeout(resolve, 20));
        socket.resetAndDestroy();
      }
      await new Promise((resolve) => setTimeout(resolve, 400));
      assert.equal(app.out.exited, null, app.out.stderr);
      assert.deepEqual(await get(app.port, '/after'), { status: 200, text: 'ok /after' }, entry);
    } finally {
      app.stop();
    }
  }
});

test("a function's `export default server`, its own module's listening server, and a handler that takes the socket", async () => {
  const app = await start(
    {
      'api/server.mjs': `
        import http from 'node:http';
        import { accept } from '../ws-lite.mjs';
        const server = http.createServer((req, res) => res.end('plain server'));
        server.on('upgrade', (req, socket, head) => accept(req, socket, head, 'exported'));
        export default server;
      `,
      'api/listens.mjs': `
        import http from 'node:http';
        import { accept } from '../ws-lite.mjs';
        const server = http.createServer((req, res) => res.end('plain listens'));
        server.on('upgrade', (req, socket, head) => accept(req, socket, head, 'listens'));
        server.listen(3000);
      `,
      'api/handler.mjs': `
        import { accept, context } from '../ws-lite.mjs';
        export default (req, res) => {
          const { req: r, socket, head } = context().upgradeWebSocket();
          accept(r, socket, head, 'handler ' + req.query.room);
          res.status(204).end();
        };
      `,
      'api/plain.mjs': `export default (req, res) => res.send('plain ' + req.headers.upgrade);`,
      'functions.mjs': `
        globalThis[Symbol.for('forkrail.functions')]([
          { file: 'api/server.mjs', paths: ['/api/server'], load: () => import('./api/server.mjs') },
          { file: 'api/listens.mjs', paths: ['/api/listens'], load: () => import('./api/listens.mjs') },
          { file: 'api/handler.mjs', paths: ['/api/handler'], load: () => import('./api/handler.mjs') },
          { file: 'api/plain.mjs', paths: ['/api/plain'], load: () => import('./api/plain.mjs') },
        ]);
      `,
    },
    'functions.mjs',
  );
  try {
    for (const [path, prefix] of [['/api/server', 'exported'], ['/api/listens', 'listens'], ['/api/handler?room=9', 'handler 9']]) {
      const ws = await upgrade(app.port, path);
      assert.equal(ws.status, 101, path);
      ws.send('m');
      assert.equal((await ws.next()).text, `${prefix}:m`);
      ws.close();
    }
    assert.deepEqual(await get(app.port, '/api/server'), { status: 200, text: 'plain server' });
    assert.deepEqual(await get(app.port, '/api/listens'), { status: 200, text: 'plain listens' });
    // A function that doesn't take sockets: its answer, as to any request.
    const page = await upgrade(app.port, '/api/plain');
    assert.equal(page.status, 200);
    assert.equal(page.body.endsWith('plain websocket'), true, page.body);
  } finally {
    app.stop();
  }
});
