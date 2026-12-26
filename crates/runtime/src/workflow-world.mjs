// Forkrail's World for the Workflow SDK (`workflow`), loaded by the SDK through
// WORKFLOW_TARGET_WORLD, which the runtime points here (crates/runtime/src/app.rs) unless the app
// set its own. With it, an app that runs on Vercel's backend runs here unchanged.
//
// - Storage: every run is an event log with slot-numbered ids, as the SDK's host guide asks
//   (vercel/workflow docs/content/worlds/v5/building-a-world.mdx). Its rules are the SDK's own
//   local backend's (@workflow/world-local, Apache-2.0), kept for what this World declares: spec 8
//   runs, no optional capabilities. The log and the entities folded from it are kept by the
//   router, one store per project and environment (crates/router/src/workflow.rs): each write
//   reads what it needs, then commits only if nothing it read changed (every event moves its
//   run's head, so two writers of one run never both commit), else reads again.
// - Queue: messages go to `__wkf_workflow_*` topics on the router's queue, the one
//   `@vercel/queue` uses, and come back to the flow route the build made a consumer of them.
// - Streams: numbered chunks in the same store.
//
// The calls go to `https://<region>.vercel-queue.com/…`, which the shim (shim.mjs) sends to the
// runtime and the runtime to the router as this deployment, so a call is always its own
// project's. FORKRAIL_WORKFLOW_BACKEND=memory keeps everything in this process instead and
// delivers to the app's own port: for tests only.
//
// Process-wide state is on globalThis (the SDK's guide: a bundler may load this file more than
// once). Nothing here depends on the app's node_modules.

import { createHash, randomBytes } from 'node:crypto';

const VERSION = 1;
const STATE = Symbol.for(`forkrail.workflow-world/v${VERSION}`);
const SPEC_VERSION = 8;
const SPEC_MIN = 6;
const FLOW_PREFIX = /^__(?:[a-z][a-z0-9]*_)?wkf_workflow_/;
const DEFAULT_MAX_EVENTS = 25_000;
const PAGE = 1000;
const PAGE_MAX = 10_000;
const COMMIT_TRIES = 12;
/** A sleep longer than this is sent in hops; the SDK asks again when one ends. */
const MAX_DELAY_S = 6 * 24 * 3600;
/** The topic, after the flow route's prefix, of the dashboard's asks of a run. */
const ASKS = 'forkrail-dashboard';
const RETENTION_S = 7 * 24 * 3600;
const STREAM_POLL_MS = 200;
const STREAM_FLUSH_MS = 50;
/** How often a long run's data is kept on (the router keeps an item 400 days from its last write). */
const TOUCH_EVERY_MS = 30 * 24 * 3600 * 1000;
/** Content type of a workflow message: this file's JSON, see `pack`. */
const MESSAGE_TYPE = 'application/vnd.forkrail.workflow+json';

const g = globalThis;

// ---------------------------------------------------------------------------------------------
// Values: JSON that keeps the SDK's bytes, dates and bigints. A key that starts with `$` is
// written with one more, so a tag never meets a key of the SDK's.

export function pack(v) {
  if (v instanceof Uint8Array) return { $u8: Buffer.from(v.buffer, v.byteOffset, v.byteLength).toString('base64') };
  if (v instanceof ArrayBuffer) return { $u8: Buffer.from(v).toString('base64') };
  if (v instanceof Date) return { $dt: Number.isNaN(v.getTime()) ? null : v.toISOString() };
  if (typeof v === 'bigint') return { $bi: v.toString() };
  if (Array.isArray(v)) return v.map((x) => (x === undefined ? null : pack(x)));
  if (v && typeof v === 'object') {
    const out = {};
    for (const [k, x] of Object.entries(v)) {
      if (x === undefined || typeof x === 'function') continue;
      out[k.startsWith('$') ? `$${k}` : k] = pack(x);
    }
    return out;
  }
  return v;
}

export function unpack(v) {
  if (Array.isArray(v)) return v.map(unpack);
  if (v && typeof v === 'object') {
    const keys = Object.keys(v);
    if (keys.length === 1) {
      const [k] = keys;
      if (k === '$u8') return new Uint8Array(Buffer.from(v.$u8, 'base64'));
      if (k === '$dt') return v.$dt === null ? new Date(Number.NaN) : new Date(v.$dt);
      if (k === '$bi') return BigInt(v.$bi);
    }
    const out = {};
    for (const [k, x] of Object.entries(v)) out[k.startsWith('$$') ? k.slice(1) : k] = unpack(x);
    return out;
  }
  return v;
}

const encode = (v) => JSON.stringify(pack(v));
const decode = (s) => unpack(JSON.parse(s));

// ---------------------------------------------------------------------------------------------
// Errors, as the SDK tells them apart: by name (`@workflow/errors`' `X.is()`), with its fields.

function worldError(name, message, fields = {}) {
  const e = new Error(message);
  e.name = name;
  Object.assign(e, fields);
  return e;
}
const WorldError = (message, fields) => worldError('WorkflowWorldError', message, fields);
const Conflict = (message) => worldError('EntityConflictError', message, { status: 409 });
const RunNotFound = (runId) => worldError('WorkflowRunNotFoundError', `Workflow run "${runId}" not found`, { runId });
const RunExpired = (message, runId, runStatus) => worldError('RunExpiredError', message, { status: 410, code: 'run-expired', runId, runStatus });
const HookNotFound = (token) => worldError('HookNotFoundError', 'Hook not found', { token });
const TooEarly = (message, retryAfter) => worldError('TooEarlyError', message, { retryAfter });
const Throttled = (message) => worldError('ThrottleError', message, { retryAfter: 1 });

/** A commit that lost to another writer: read again and retry. */
class StaleRead extends Error {}

// ---------------------------------------------------------------------------------------------
// Ids

const CROCKFORD = '0123456789ABCDEFGHJKMNPQRSTVWXYZ';

/** A monotonic ULID: within one millisecond, the last one plus one. */
function ulid(now = Date.now()) {
  const s = (g[STATE] ??= newState());
  if (now <= s.ulidTime) {
    let i = 15;
    while (i >= 0 && s.ulidRandom[i] === 31) s.ulidRandom[i--] = 0;
    if (i >= 0) s.ulidRandom[i] += 1;
    now = s.ulidTime;
  } else {
    s.ulidTime = now;
    const bytes = randomBytes(16);
    for (let i = 0; i < 16; i++) s.ulidRandom[i] = bytes[i] & 31;
  }
  let time = '';
  let t = now;
  for (let i = 0; i < 10; i++) {
    time = CROCKFORD[t % 32] + time;
    t = Math.floor(t / 32);
  }
  return time + s.ulidRandom.map((d) => CROCKFORD[d]).join('');
}

const eventId = (slot) => `evnt_${String(slot).padStart(26, '0')}`;
const slotOf = (id) => {
  const m = /^evnt_(\d{26})$/.exec(id ?? '');
  return m ? Number(m[1]) : null;
};
const pad = (n) => String(n).padStart(12, '0');
const sha = (s) => createHash('sha256').update(s).digest('hex');

// Keys: a partition and a sort key, both strings. The router adds the project and environment.
const RUN = (runId) => `run/${runId}`;
const HEAD = 'h';
const EVENT = (slot) => `e/${pad(slot)}`;
const STEP = (stepId) => `s/${stepId}`;
const HOOK = (hookId) => `k/${hookId}`;
const WAIT = (id) => `w/${id}`;
const DISPOSED = (hookId) => `d/${hookId}`;
const RESUME = (resumeId) => `r/${resumeId}`;
const ATTR = (id) => `a/${id}`;
const STREAMED = (name) => `t/${name}`;
const HOOK_INDEX = (hookId) => `hook/${hookId}`;
const TOKEN = (token) => `tok/${sha(token)}`;
const RUNS = 'runs';
const RUN_ROW = (createdAt, runId) => `${pad(createdAt.getTime())}/${runId}`;
const STREAM = (name) => `str/${name}`;
const CHUNK = (index) => `c/${pad(index)}`;

// ---------------------------------------------------------------------------------------------
// What the SDK reads off events and entities.

const TERMINAL_RUN = new Set(['completed', 'failed', 'cancelled']);
const TERMINAL_STEP = new Set(['completed', 'failed', 'cancelled']);
const RUN_EVENTS = new Set(['run_created', 'run_started', 'run_completed', 'run_failed', 'run_cancelled']);
const TERMINAL_RUN_EVENTS = new Set(['run_completed', 'run_failed', 'run_cancelled']);
const STEP_EVENTS = new Set(['step_created', 'step_completed', 'step_failed', 'step_retrying', 'step_started']);
const CHILD_CREATION = new Set(['step_created', 'hook_created', 'wait_created']);
const KNOWN = new Set([...RUN_EVENTS, 'attr_set', ...STEP_EVENTS, 'hook_created', 'hook_received', 'hook_disposed', 'wait_created', 'wait_completed']);
const REF_FIELDS = {
  run_created: ['input'],
  run_started: ['input'],
  run_completed: ['output'],
  run_failed: ['error'],
  step_created: ['input'],
  step_started: ['input'],
  step_completed: ['result'],
  step_failed: ['error'],
  step_retrying: ['error'],
  hook_created: ['metadata'],
  hook_received: ['payload'],
};

/** An event as the SDK asked for it: 'none' leaves out its payloads, 'skip-step-inputs' a step's input. */
function shaped(event, resolveData) {
  if (!event || !event.eventData || typeof event.eventData !== 'object') return event;
  let fields = [];
  if (resolveData === 'none') fields = REF_FIELDS[event.eventType] ?? [];
  else if (resolveData === 'skip-step-inputs' && (event.eventType === 'step_created' || event.eventType === 'step_started')) fields = ['input'];
  if (fields.length === 0) return event;
  const eventData = { ...event.eventData };
  for (const f of fields) delete eventData[f];
  const { eventData: _, ...rest } = event;
  return Object.keys(eventData).length > 0 ? { ...rest, eventData } : rest;
}

function isChildCreation(data) {
  if (CHILD_CREATION.has(data.eventType)) return true;
  return data.eventType === 'step_started' && typeof data.eventData?.stepName === 'string' && data.eventData.input !== undefined;
}

function maxEvents() {
  const n = Number(process.env.WORKFLOW_MAX_EVENTS);
  return Number.isSafeInteger(n) && n > 0 ? n : DEFAULT_MAX_EVENTS;
}

function attributeChanges(changes) {
  if (!Array.isArray(changes)) throw WorldError('attr_set needs eventData.changes', { status: 400 });
  for (const c of changes) {
    if (!c || typeof c.key !== 'string' || c.key.length === 0 || c.key.length > 256) throw WorldError('An attribute key is 1 to 256 characters', { status: 400 });
    if (c.value !== null && typeof c.value !== 'string') throw WorldError(`Attribute "${c.key}" must be a string or null`, { status: 400 });
    if (typeof c.value === 'string' && c.value.length > 2048) throw WorldError(`Attribute "${c.key}" is 2048 characters at most`, { status: 400 });
  }
  return changes;
}

function applyAttributes(existing, changes) {
  const next = { ...(existing ?? {}) };
  for (const { key, value } of changes) {
    if (value === null) delete next[key];
    else next[key] = value;
  }
  return next;
}

// ---------------------------------------------------------------------------------------------
// One write: what it read, at which versions, and what it changes. The commit holds only if
// every item it changes is still at the version it read (or still missing).

class Tx {
  constructor(store) {
    this.store = store;
    this.seen = new Map();
    this.ops = new Map();
  }

  static key(pk, sk) {
    return `${pk}\n${sk}`;
  }

  /** Reads what isn't read yet, in one call. */
  async load(pairs) {
    const missing = pairs.filter(([pk, sk]) => !this.seen.has(Tx.key(pk, sk)));
    if (missing.length === 0) return;
    const items = await this.store.get(missing.map(([pk, sk]) => ({ pk, sk })));
    missing.forEach(([pk, sk], i) => {
      const item = items[i];
      this.seen.set(Tx.key(pk, sk), item ? { ver: item.ver, value: decode(item.v) } : { ver: 0, value: null });
    });
  }

  async get(pk, sk) {
    await this.load([[pk, sk]]);
    return this.view(pk, sk);
  }

  /** What `pk`/`sk` holds once this write commits. */
  view(pk, sk) {
    const k = Tx.key(pk, sk);
    const op = this.ops.get(k);
    if (op) return op.del ? null : op.value;
    return this.seen.get(k)?.value ?? null;
  }

  put(pk, sk, value, cond) {
    this.ops.set(Tx.key(pk, sk), { pk, sk, value, cond });
  }

  del(pk, sk, cond) {
    this.ops.set(Tx.key(pk, sk), { pk, sk, del: true, cond });
  }

  async commit(info) {
    if (this.ops.size === 0) return;
    const ops = [];
    for (const [k, op] of this.ops) {
      const read = this.seen.get(k);
      const cond = op.cond ?? (read ? (read.ver ? { ver: read.ver } : 'absent') : undefined);
      ops.push({ pk: op.pk, sk: op.sk, ...(op.del ? { del: true } : { v: encode(op.value) }), ...(cond !== undefined && { if: cond }) });
    }
    await this.store.write(ops, info);
  }
}

// ---------------------------------------------------------------------------------------------
// Storage

function createStorage(store) {
  const env = process.env;
  const projectId = env.VERCEL_PROJECT_ID || 'project';
  const environment = env.VERCEL_ENV || 'production';

  /** The run's head (what `runs.get` returns, less its payloads, plus where they are). */
  function runOf(head, payloads = {}) {
    if (!head) return null;
    const { n: _n, inSlot: _i, outSlot: _o, errSlot: _e, ...run } = head;
    return { ...run, attributes: run.attributes ?? {}, ...payloads };
  }

  async function payloadsOf(tx, runId, head, resolveData) {
    if (!head || resolveData === 'none') return {};
    const wanted = [[RUN(runId), EVENT(head.inSlot ?? 1)]];
    if (head.outSlot) wanted.push([RUN(runId), EVENT(head.outSlot)]);
    if (head.errSlot) wanted.push([RUN(runId), EVENT(head.errSlot)]);
    await tx.load(wanted);
    const out = {};
    const created = tx.view(RUN(runId), EVENT(head.inSlot ?? 1));
    if (created?.eventData && 'input' in created.eventData) out.input = created.eventData.input;
    if (head.outSlot) out.output = tx.view(RUN(runId), EVENT(head.outSlot))?.eventData?.output;
    if (head.errSlot) out.error = tx.view(RUN(runId), EVENT(head.errSlot))?.eventData?.error;
    return out;
  }

  function stepOf(entity, payloads = {}) {
    if (!entity) return null;
    const { inSlot: _i, outSlot: _o, errSlot: _e, ...step } = entity;
    return { ...step, ...payloads };
  }

  async function stepPayloads(tx, runId, entity, resolveData, known = {}) {
    if (!entity || resolveData === 'none') return {};
    const out = { ...known };
    const wanted = [];
    if (!('input' in out) && entity.inSlot) wanted.push(entity.inSlot);
    if (!('output' in out) && entity.outSlot) wanted.push(entity.outSlot);
    if (!('error' in out) && entity.errSlot) wanted.push(entity.errSlot);
    await tx.load(wanted.map((s) => [RUN(runId), EVENT(s)]));
    if (!('input' in out) && entity.inSlot) out.input = tx.view(RUN(runId), EVENT(entity.inSlot))?.eventData?.input;
    if (!('output' in out) && entity.outSlot) out.output = tx.view(RUN(runId), EVENT(entity.outSlot))?.eventData?.result;
    if (!('error' in out) && entity.errSlot) out.error = tx.view(RUN(runId), EVENT(entity.errSlot))?.eventData?.error;
    return out;
  }

  function hookOf(entity, resolveData) {
    if (!entity) return null;
    if (resolveData === 'none') {
      const { metadata: _, ...rest } = entity;
      return rest;
    }
    return entity;
  }

  async function page(runId, { cursor, limit, sortOrder } = {}, resolveData) {
    const desc = sortOrder === 'desc';
    const after = cursor === undefined || cursor === null ? undefined : Number(cursor);
    if (after !== undefined && !Number.isSafeInteger(after)) throw WorldError(`Not a cursor: ${cursor}`, { status: 400 });
    const want = Math.min(Math.max(1, limit ?? PAGE_MAX), PAGE_MAX);
    const { items, more } = await store.query({
      pk: RUN(runId),
      prefix: 'e/',
      ...(after !== undefined && (desc ? { before: EVENT(after) } : { after: EVENT(after) })),
      limit: want,
      desc,
    });
    const events = items.map((item) => shaped(decode(item.v), resolveData));
    const last = events.at(-1);
    return { events, cursor: last ? String(slotOf(last.eventId)) : (cursor ?? null), hasMore: more };
  }

  /** The run's whole log, for a run_started preload. */
  async function preload(runId, resolveData) {
    const all = [];
    let cursor;
    for (;;) {
      const p = await page(runId, { cursor, limit: PAGE_MAX }, resolveData);
      all.push(...p.events);
      if (!p.hasMore || all.length >= maxEvents() + 10) return { events: all, cursor: p.cursor, hasMore: p.hasMore };
      cursor = p.cursor;
    }
  }

  // ----------------------------------------------------------------------------- events.create

  async function create(runIdArg, data, params = {}) {
    if (!data || !KNOWN.has(data.eventType)) {
      throw WorldError(`This World doesn't take "${data?.eventType}" events`, { status: 400 });
    }
    if (data.eventType === 'run_created' && data.eventData?.startHook) {
      throw WorldError('Starting a run with a hook is not available on Forkrail yet', { status: 400, code: 'START_HOOK_ADMISSION_DISABLED' });
    }
    const runId = data.eventType === 'run_created' ? (runIdArg ?? `wrun_${ulid()}`) : runIdArg;
    if (typeof runId !== 'string' || !/^[A-Za-z0-9_-]{1,200}$/.test(runId)) throw WorldError('A run id is 1 to 200 letters, digits, - or _', { status: 400 });
    for (let attempt = 1; ; attempt++) {
      const tx = new Tx(store);
      try {
        const out = await createIn(tx, runId, data, params);
        if (out.write) await tx.commit(out.info);
        for (const after of out.after ?? []) await after().catch(() => {});
        return out.result ? await out.result() : out.value;
      } catch (e) {
        if (!(e instanceof StaleRead)) throw e;
        if (attempt >= COMMIT_TRIES) throw Throttled(`Run "${runId}" is changing too fast to write to; try again`);
        await new Promise((r) => setTimeout(r, Math.min(200, 4 * 2 ** attempt) * (0.5 + Math.random())));
      }
    }
  }

  async function createIn(tx, runId, data, params) {
    const now = new Date();
    const specVersion = data.specVersion ?? SPEC_VERSION;
    const resolveData = params.resolveData ?? 'all';
    const type = data.eventType;
    const corr = data.correlationId;
    const pk = RUN(runId);
    const wanted = [[pk, HEAD]];
    if (type === 'run_started') wanted.push([pk, EVENT(1)]);
    if (STEP_EVENTS.has(type) && type !== 'step_created' && corr) wanted.push([pk, STEP(corr)]);
    if (type === 'step_created' && corr) wanted.push([pk, STEP(corr)]);
    if ((type === 'hook_received' || type === 'hook_disposed' || type === 'hook_created') && corr) wanted.push([pk, HOOK(corr)], [pk, DISPOSED(corr)]);
    if (type === 'hook_received' && params.resumeId) wanted.push([pk, RESUME(params.resumeId)]);
    if ((type === 'wait_created' || type === 'wait_completed') && corr) wanted.push([pk, WAIT(corr)]);
    if (type === 'attr_set' && corr) wanted.push([pk, ATTR(corr)]);
    await tx.load(wanted);

    let head = tx.view(pk, HEAD);
    const headRead = head;
    const appended = [];
    const info = { run: runId, events: [] };
    const after = [];
    const append = (event) => {
      const slot = head.n + 1;
      head.n = slot;
      const stored = { eventId: eventId(slot), runId, ...event };
      tx.put(pk, EVENT(slot), stored, 'absent');
      appended.push(stored);
      // For the dashboard: a sleep's end, as a time.
      const until = stored.eventType === 'wait_created' && stored.eventData?.resumeAt != null ? new Date(stored.eventData.resumeAt).getTime() : undefined;
      info.events.push({ slot, type: stored.eventType, corr: stored.correlationId, step: stored.eventData?.stepName, ...(Number.isFinite(until) && { until }) });
      return stored;
    };
    const writeHead = () => {
      head.updatedAt = head.updatedAt ?? now;
      tx.put(pk, HEAD, head);
      info.workflow = head.workflowName;
      info.status = head.status;
      info.deployment = head.deploymentId;
    };
    const indexRow = () => {
      tx.put(RUNS, RUN_ROW(head.createdAt, runId), { runId, workflowName: head.workflowName, status: head.status, createdAt: head.createdAt, updatedAt: head.updatedAt ?? now });
    };
    const newHead = (seed) => ({
      runId,
      deploymentId: seed.deploymentId,
      status: 'pending',
      workflowName: seed.workflowName,
      specVersion,
      ...(seed.executionContext !== undefined && { executionContext: seed.executionContext }),
      attributes: seed.attributes ?? {},
      ...(seed.encryptionPublicKey !== undefined && { encryptionPublicKey: seed.encryptionPublicKey }),
      createdAt: now,
      updatedAt: now,
      n: 0,
      inSlot: 1,
    });
    const createdEvent = (seed) => ({
      eventType: 'run_created',
      createdAt: now,
      specVersion,
      eventData: {
        deploymentId: seed.deploymentId,
        workflowName: seed.workflowName,
        input: seed.input,
        ...(seed.executionContext !== undefined && { executionContext: seed.executionContext }),
        ...(seed.attributes !== undefined && { attributes: seed.attributes }),
        ...(seed.encryptionPublicKey !== undefined && { encryptionPublicKey: seed.encryptionPublicKey }),
      },
    });
    const finishWith = (extra) => ({ write: true, info, after, result: () => finish(extra) });
    const finish = async ({ event, run, step, hook, wait, stepCreated } = {}) => {
      const result = {
        ...(event && { event: shaped(event, resolveData) }),
        ...(run && { run }),
        ...(step && { step }),
        ...(hook && { hook }),
        ...(wait && { wait }),
        ...(stepCreated && { stepCreated: true }),
        ...(run && { maxEvents: maxEvents() }),
      };
      if (type === 'run_started' && run && !params.skipPreload) Object.assign(result, await preload(runId, resolveData));
      if (typeof params.sinceCursor === 'string') Object.assign(result, await page(runId, { cursor: params.sinceCursor }, resolveData));
      return result;
    };

    // ---- run_created
    if (type === 'run_created') {
      if (head) throw Conflict(`Workflow run "${runId}" already exists`);
      const seed = data.eventData ?? {};
      if (seed.attributes) attributeChanges(Object.entries(seed.attributes).map(([key, value]) => ({ key, value })));
      head = newHead(seed);
      const event = append(createdEvent(seed));
      writeHead();
      indexRow();
      tx.seen.set(Tx.key(pk, HEAD), { ver: 0, value: null });
      return finishWith({ event, run: runOf(head, { input: seed.input }) });
    }

    // ---- a run_started for a run whose run_created never landed: start() sends first, then writes.
    if (type === 'run_started' && !head && data.eventData) {
      const seed = data.eventData;
      if (seed.deploymentId && seed.workflowName && seed.input !== undefined) {
        head = newHead(seed);
        append(createdEvent(seed));
        indexRow();
      }
    }
    if (!head) throw RunNotFound(runId);
    head = { ...head };
    if (head.specVersion !== undefined && head.specVersion > SPEC_VERSION) {
      throw worldError('RunNotSupportedError', `Run "${runId}" needs a newer World (spec ${head.specVersion})`, { runSpecVersion: head.specVersion, worldSpecVersion: SPEC_VERSION });
    }
    // A step's result or retry may come in after its run ended.
    const checksRun = type !== 'step_completed' && type !== 'step_retrying';
    const terminal = TERMINAL_RUN.has(head.status);
    const childCreation = isChildCreation(data);
    const lazyStart = type === 'step_started' && childCreation;

    if (checksRun && terminal) {
      if (type === 'run_cancelled' && head.status === 'cancelled') {
        const event = append({ ...data, createdAt: now, specVersion });
        writeHead();
        return finishWith({ event, run: runOf(head) });
      }
      if (type === 'run_started') throw RunExpired(`Workflow run "${runId}" is already in terminal state "${head.status}"`, runId, head.status);
      if (TERMINAL_RUN_EVENTS.has(type)) throw Conflict(`Cannot transition run from terminal state "${head.status}"`);
      if (childCreation) throw Conflict(`Cannot create new entities on run in terminal state "${head.status}"`);
      if (type === 'attr_set') throw Conflict(`Cannot set attributes on run in terminal state "${head.status}"`);
    }

    // ---- step order
    let step = null;
    if (STEP_EVENTS.has(type) && type !== 'step_created' && corr) {
      step = tx.view(pk, STEP(corr));
      if (!step && !lazyStart) throw WorldError(`Step "${corr}" not found`, { status: 404 });
      if (lazyStart && step) throw Conflict(`Step "${corr}" already created`);
      if (step) {
        if (TERMINAL_STEP.has(step.status)) throw Conflict(`Cannot modify step in terminal state "${step.status}"`);
        if (checksRun && terminal && (step.status !== 'running' || type === 'step_started')) {
          throw RunExpired(`Cannot ${type === 'step_started' ? 'start' : 'modify non-running'} step on run in terminal state "${head.status}"`, runId, head.status);
        }
      }
    }

    // ---- hooks that must exist
    let hook = null;
    if ((type === 'hook_received' || type === 'hook_disposed') && corr) {
      if (type === 'hook_received' && params.resumeId) {
        const committed = tx.view(pk, RESUME(params.resumeId));
        if (committed) {
          if (committed.hookId !== corr) throw Conflict(`hook_received resumeId "${params.resumeId}" already recorded for a different hook`);
          if (params.resumePayloadDigest && committed.digest && committed.digest !== params.resumePayloadDigest) {
            throw Conflict(`hook_received resumeId "${params.resumeId}" already recorded with a different payload`);
          }
          await tx.load([[pk, EVENT(committed.slot)]]);
          const event = tx.view(pk, EVENT(committed.slot));
          return { write: false, value: { event: shaped(event, resolveData) } };
        }
      }
      if (type === 'hook_received' && tx.view(pk, DISPOSED(corr))) throw HookNotFound(corr);
      hook = tx.view(pk, HOOK(corr));
      if (!hook || hook.runId !== runId) throw HookNotFound(corr);
      if (type === 'hook_received' && terminal) throw RunExpired(`Workflow run "${runId}" is already in a terminal state`, runId, head.status);
    }

    // ---- the event
    let event = {
      ...data,
      createdAt: now,
      specVersion,
      ...(type === 'hook_received' && params.resumeId ? { resumeId: params.resumeId } : {}),
    };
    if (type === 'run_started') delete event.eventData;
    if (type === 'run_created' && event.eventData) {
      const { dynamicWorkflowCode: _c, dynamicWorkflowCodeRef: _r, ...rest } = event.eventData;
      event = { ...event, eventData: rest };
    }
    if (lazyStart && event.eventData) {
      const { input: _input, ...rest } = event.eventData;
      event = { ...event, eventData: rest };
    }

    switch (type) {
      case 'run_started': {
        const run = runOf(head);
        if (head.status === 'running') {
          // Started by another invocation already: nothing to write.
          await tx.load([[pk, EVENT(1)]]);
          const input = tx.view(pk, EVENT(1))?.eventData?.input;
          const full = { ...run, input };
          return { write: false, value: undefined, result: () => finish({ run: full }) };
        }
        head.status = 'running';
        head.startedAt = head.startedAt ?? now;
        head.updatedAt = now;
        delete head.completedAt;
        delete head.outSlot;
        delete head.errSlot;
        delete head.errorCode;
        // A run that lives long keeps its data: every month a wake moves all of it 400 days on.
        if (!head.touchedAt || Date.now() - new Date(head.touchedAt).getTime() > TOUCH_EVERY_MS) {
          const first = !head.touchedAt;
          head.touchedAt = now;
          if (!first) after.push(() => store.touch(runId));
        }
        const stored = append(event);
        writeHead();
        indexRow();
        const input = tx.view(pk, EVENT(1))?.eventData?.input;
        return finishWith({ event: stored, run: runOf(head, { input }) });
      }
      case 'run_completed':
      case 'run_failed':
      case 'run_cancelled': {
        const stored = append(event);
        head.status = type === 'run_completed' ? 'completed' : type === 'run_failed' ? 'failed' : 'cancelled';
        head.completedAt = now;
        head.updatedAt = now;
        delete head.outSlot;
        delete head.errSlot;
        delete head.errorCode;
        if (type === 'run_completed') head.outSlot = slotOf(stored.eventId);
        if (type === 'run_failed') {
          head.errSlot = slotOf(stored.eventId);
          if (data.eventData?.errorCode !== undefined) head.errorCode = data.eventData.errorCode;
        }
        writeHead();
        indexRow();
        // Its hooks go, and their tokens are free again (no token retention here).
        const { items } = await store.query({ pk, prefix: 'k/', limit: PAGE_MAX });
        const hooks = items.map((i) => decode(i.v));
        await tx.load(hooks.flatMap((h) => [[TOKEN(h.token), 'o']]));
        for (const h of hooks) {
          tx.del(pk, HOOK(h.hookId));
          tx.del(HOOK_INDEX(h.hookId), 'o');
          const owner = tx.view(TOKEN(h.token), 'o');
          if (owner && owner.hookId === h.hookId) tx.del(TOKEN(h.token), 'o');
        }
        // The run's data is kept a week from now: its items, its row in the
        // list of runs and its streams.
        const rowKey = { pk: RUNS, sk: RUN_ROW(new Date(head.createdAt), runId) };
        after.push(async () => {
          const streams = [];
          let from;
          for (;;) {
            const { items: named, more } = await store.query({ pk, prefix: 't/', ...(from && { after: from }), limit: 1000 });
            streams.push(...named.map((i) => STREAM(decode(i.v).name)));
            if (!more || named.length === 0) break;
            from = named.at(-1).sk;
          }
          for (let i = 0; i < Math.max(1, streams.length); i += 100) await store.finish(runId, [rowKey], streams.slice(i, i + 100));
        });
        const payloads = {};
        if (type === 'run_completed') payloads.output = data.eventData?.output;
        if (type === 'run_failed') payloads.error = data.eventData?.error;
        return finishWith({ event: stored, run: runOf(head, payloads) });
      }
      case 'attr_set': {
        const changes = attributeChanges(data.eventData?.changes);
        if (corr && data.eventData?.writer?.type === 'workflow') {
          if (tx.view(pk, ATTR(corr))) throw Conflict(`Attribute event "${corr}" already exists`);
          tx.put(pk, ATTR(corr), { at: now }, 'absent');
        }
        head.attributes = applyAttributes(head.attributes, changes);
        head.updatedAt = now;
        const stored = append(event);
        writeHead();
        return finishWith({ event: stored, run: runOf(head) });
      }
      case 'step_created': {
        if (!corr) throw WorldError('step_created needs a correlationId', { status: 400 });
        if (tx.view(pk, STEP(corr))) throw Conflict(`Step "${corr}" already created`);
        const stored = append(event);
        const entity = {
          runId,
          stepId: corr,
          stepName: data.eventData?.stepName,
          status: 'pending',
          attempt: 0,
          createdAt: now,
          updatedAt: now,
          specVersion,
          inSlot: slotOf(stored.eventId),
        };
        tx.put(pk, STEP(corr), entity, 'absent');
        writeHead();
        return finishWith({ event: stored, step: stepOf(entity, { input: data.eventData?.input }) });
      }
      case 'step_started': {
        let created = false;
        let entity = step;
        const known = {};
        if (!entity && lazyStart) {
          // The step_created replay relies on (spec 8), just before this start.
          const synthetic = append({ eventType: 'step_created', correlationId: corr, createdAt: now, specVersion, eventData: { stepName: data.eventData.stepName, input: data.eventData.input } });
          entity = { runId, stepId: corr, stepName: data.eventData.stepName, status: 'pending', attempt: 0, createdAt: now, updatedAt: now, specVersion, inSlot: slotOf(synthetic.eventId) };
          known.input = data.eventData.input;
          created = true;
        }
        if (entity.retryAfter && new Date(entity.retryAfter).getTime() > Date.now()) {
          const wait = Math.ceil((new Date(entity.retryAfter).getTime() - Date.now()) / 1000);
          throw TooEarly(`Cannot start step "${corr}": retryAfter timestamp has not been reached yet`, wait);
        }
        entity = { ...entity, status: 'running', startedAt: entity.startedAt ?? now, attempt: (entity.attempt ?? 0) + 1, updatedAt: now };
        delete entity.retryAfter;
        const stored = append(event);
        tx.put(pk, STEP(corr), entity, created ? 'absent' : undefined);
        writeHead();
        const payloads = await stepPayloads(tx, runId, entity, 'all', known);
        return finishWith({ event: stored, step: stepOf(entity, payloads), stepCreated: created });
      }
      case 'step_completed':
      case 'step_failed':
      case 'step_retrying': {
        const stored = append(event);
        const slot = slotOf(stored.eventId);
        let entity = { ...step, updatedAt: now };
        const known = {};
        if (type === 'step_completed') {
          entity = { ...entity, status: 'completed', completedAt: now, outSlot: slot };
          delete entity.errSlot;
          known.output = data.eventData?.result;
        } else if (type === 'step_failed') {
          entity = { ...entity, status: 'failed', completedAt: now, errSlot: slot };
          known.error = data.eventData?.error;
        } else {
          entity = { ...entity, status: 'pending', errSlot: slot, ...(data.eventData?.retryAfter !== undefined && { retryAfter: data.eventData.retryAfter }) };
          known.error = data.eventData?.error;
        }
        tx.put(pk, STEP(corr), entity);
        writeHead();
        return finishWith({ event: stored, step: stepOf(entity, known) });
      }
      case 'hook_created': {
        if (!corr) throw WorldError('hook_created needs a correlationId', { status: 400 });
        const hookData = data.eventData ?? {};
        if (typeof hookData.token !== 'string' || hookData.token.length === 0) throw WorldError('hook_created needs a token', { status: 400 });
        if (hookData.force === true) throw WorldError('Taking over a hook token (experimental_force) is not available on Forkrail yet', { status: 400 });
        if (tx.view(pk, DISPOSED(corr)) || tx.view(pk, HOOK(corr))) throw Conflict(`Hook "${corr}" already created`);
        const tokenKey = TOKEN(hookData.token);
        await tx.load([[tokenKey, 'o']]);
        const owner = tx.view(tokenKey, 'o');
        if (owner) {
          if (owner.runId === runId && owner.hookId === corr) throw Conflict(`Hook "${corr}" already created`);
          if (!(await releasable(tx, owner))) {
            const stored = append({ eventType: 'hook_conflict', correlationId: corr, createdAt: now, specVersion, eventData: { token: hookData.token, conflictingRunId: owner.runId } });
            writeHead();
            return { write: true, info, after, result: async () => ({ event: shaped(stored, resolveData), ...(typeof params.sinceCursor === 'string' ? await page(runId, { cursor: params.sinceCursor }, resolveData) : {}) }) };
          }
          // Its owner let go of it: the old hook goes with it.
          if (owner.runId !== runId || owner.hookId !== corr) {
            tx.del(RUN(owner.runId), HOOK(owner.hookId));
            tx.del(HOOK_INDEX(owner.hookId), 'o');
          }
        }
        const stored = append(event);
        const entity = {
          runId,
          hookId: corr,
          token: hookData.token,
          ...(hookData.metadata !== undefined && { metadata: hookData.metadata }),
          ownerId: projectId,
          projectId,
          environment,
          createdAt: now,
          specVersion,
          isWebhook: hookData.isWebhook ?? false,
          isSystem: hookData.isSystem ?? false,
        };
        tx.put(pk, HOOK(corr), entity, 'absent');
        tx.put(HOOK_INDEX(corr), 'o', { runId }, undefined);
        tx.put(tokenKey, 'o', { token: hookData.token, hookId: corr, runId });
        writeHead();
        return finishWith({ event: stored, hook: hookOf(entity, resolveData) });
      }
      case 'hook_received': {
        const stored = append(event);
        if (params.resumeId) tx.put(pk, RESUME(params.resumeId), { hookId: corr, slot: slotOf(stored.eventId), digest: params.resumePayloadDigest }, 'absent');
        writeHead();
        return finishWith({ event: stored });
      }
      case 'hook_disposed': {
        if (tx.view(pk, DISPOSED(corr))) throw Conflict(`Hook "${corr}" already disposed`);
        tx.put(pk, DISPOSED(corr), { at: now }, 'absent');
        tx.del(pk, HOOK(corr));
        tx.del(HOOK_INDEX(corr), 'o');
        const tokenKey = TOKEN(hook.token);
        await tx.load([[tokenKey, 'o']]);
        const owner = tx.view(tokenKey, 'o');
        if (owner && owner.hookId === corr && owner.runId === runId) tx.del(tokenKey, 'o');
        const stored = append(event);
        writeHead();
        return finishWith({ event: stored });
      }
      case 'wait_created': {
        if (!corr) throw WorldError('wait_created needs a correlationId', { status: 400 });
        if (tx.view(pk, WAIT(corr))) throw Conflict(`Wait "${corr}" already exists`);
        const stored = append(event);
        const wait = { waitId: `${runId}-${corr}`, runId, status: 'waiting', resumeAt: data.eventData?.resumeAt, createdAt: now, updatedAt: now, specVersion };
        tx.put(pk, WAIT(corr), wait, 'absent');
        writeHead();
        return finishWith({ event: stored, wait });
      }
      case 'wait_completed': {
        const existing = tx.view(pk, WAIT(corr));
        if (!existing) throw WorldError(`Wait "${corr}" not found`, { status: 404 });
        if (existing.status === 'completed') throw Conflict(`Wait "${corr}" already completed`);
        const wait = { ...existing, status: 'completed', completedAt: now, updatedAt: now };
        const stored = append(event);
        tx.put(pk, WAIT(corr), wait);
        writeHead();
        return finishWith({ event: stored, wait });
      }
      default:
        throw WorldError(`This World doesn't take "${type}" events`, { status: 400 });
    }

  }

  /** Whether a token's owner has let go of it: its hook was disposed, or its run ended or is gone. */
  async function releasable(tx, owner) {
    await tx.load([[RUN(owner.runId), HEAD], [RUN(owner.runId), DISPOSED(owner.hookId)], [RUN(owner.runId), HOOK(owner.hookId)]]);
    if (tx.view(RUN(owner.runId), DISPOSED(owner.hookId))) return true;
    if (!tx.view(RUN(owner.runId), HOOK(owner.hookId))) return true;
    const ownerRun = tx.view(RUN(owner.runId), HEAD);
    return !ownerRun || TERMINAL_RUN.has(ownerRun.status);
  }

  // ----------------------------------------------------------------------------- reads

  const runs = {
    async get(id, params = {}) {
      const tx = new Tx(store);
      const head = await tx.get(RUN(id), HEAD);
      if (!head) throw RunNotFound(id);
      return runOf(head, await payloadsOf(tx, id, head, params.resolveData ?? 'all'));
    },
    async list(params = {}) {
      const statuses = params.status === undefined ? null : new Set(Array.isArray(params.status) ? params.status : [params.status]);
      if (statuses && statuses.size === 0) return { data: [], cursor: null, hasMore: false };
      const limit = Math.min(Math.max(1, params.pagination?.limit ?? 20), 100);
      const desc = (params.pagination?.sortOrder ?? 'desc') === 'desc';
      const resolveData = params.resolveData ?? 'all';
      const data = [];
      let cursor = params.pagination?.cursor ?? null;
      let more = true;
      while (data.length < limit && more) {
        const { items, more: m } = await store.query({ pk: RUNS, prefix: '', ...(cursor && (desc ? { before: cursor } : { after: cursor })), limit: 100, desc });
        more = m;
        for (const item of items) {
          cursor = item.sk;
          const row = decode(item.v);
          if (params.workflowName && row.workflowName !== params.workflowName) continue;
          if (statuses && !statuses.has(row.status)) continue;
          data.push(row.runId);
          if (data.length >= limit) break;
        }
        if (items.length === 0) more = false;
      }
      const found = await Promise.all(data.map((id) => runs.get(id, { resolveData }).catch(() => null)));
      return { data: found.filter(Boolean), cursor: more ? cursor : null, hasMore: more };
    },
  };

  const steps = {
    async get(runId, stepId, params = {}) {
      const tx = new Tx(store);
      const entity = await tx.get(RUN(runId), STEP(stepId));
      if (!entity) throw WorldError(`Step "${stepId}" not found`, { status: 404 });
      return stepOf(entity, await stepPayloads(tx, runId, entity, params.resolveData ?? 'all'));
    },
    async list(params) {
      const limit = Math.min(Math.max(1, params.pagination?.limit ?? 100), 1000);
      const desc = params.pagination?.sortOrder === 'desc';
      const cursor = params.pagination?.cursor;
      const { items, more } = await store.query({ pk: RUN(params.runId), prefix: 's/', ...(cursor && (desc ? { before: STEP(cursor) } : { after: STEP(cursor) })), limit, desc });
      const tx = new Tx(store);
      const entities = items.map((i) => decode(i.v));
      const data = await Promise.all(entities.map(async (e) => stepOf(e, await stepPayloads(tx, params.runId, e, params.resolveData ?? 'all'))));
      return { data, cursor: entities.length ? entities.at(-1).stepId : (cursor ?? null), hasMore: more };
    },
  };

  const events = {
    create,
    async get(runId, id, params = {}) {
      const slot = slotOf(id);
      if (!slot) throw WorldError(`Event "${id}" not found`, { status: 404 });
      const [item] = await store.get([{ pk: RUN(runId), sk: EVENT(slot) }]);
      if (!item) throw WorldError(`Event "${id}" not found`, { status: 404 });
      return shaped(decode(item.v), params.resolveData ?? 'all');
    },
    async list(params) {
      const p = await page(params.runId, params.pagination ?? {}, params.resolveData ?? 'all');
      return { data: p.events, cursor: p.cursor, hasMore: p.hasMore, maxEvents: maxEvents() };
    },
    async listByCorrelationId(params) {
      // Every event of the run, kept to the correlation id: runs are short enough to read whole.
      const all = [];
      let cursor;
      for (;;) {
        const p = await page(params.runId, { cursor, limit: PAGE_MAX }, params.resolveData ?? 'all');
        all.push(...p.events.filter((e) => e.correlationId === params.correlationId));
        if (!p.hasMore) break;
        cursor = p.cursor;
      }
      const desc = params.pagination?.sortOrder === 'desc';
      const ordered = desc ? all.reverse() : all;
      const after = params.pagination?.cursor ? Number(params.pagination.cursor) : null;
      const from = after === null ? 0 : ordered.findIndex((e) => (desc ? slotOf(e.eventId) < after : slotOf(e.eventId) > after));
      const limit = Math.min(Math.max(1, params.pagination?.limit ?? 100), 1000);
      const data = from < 0 ? [] : ordered.slice(from, from + limit);
      const hasMore = from >= 0 && from + limit < ordered.length;
      return { data, cursor: data.length ? String(slotOf(data.at(-1).eventId)) : null, hasMore };
    },
  };

  const hooks = {
    async get(hookId, params = {}) {
      const [index] = await store.get([{ pk: HOOK_INDEX(hookId), sk: 'o' }]);
      if (!index) throw HookNotFound(hookId);
      const { runId } = decode(index.v);
      const [item] = await store.get([{ pk: RUN(runId), sk: HOOK(hookId) }]);
      if (!item) throw HookNotFound(hookId);
      return hookOf(decode(item.v), params.resolveData ?? 'all');
    },
    async getByToken(token, params = {}) {
      const [owner] = await store.get([{ pk: TOKEN(token), sk: 'o' }]);
      if (!owner) throw HookNotFound(token);
      const { runId, hookId } = decode(owner.v);
      const [item] = await store.get([{ pk: RUN(runId), sk: HOOK(hookId) }]);
      if (!item) throw HookNotFound(token);
      return hookOf(decode(item.v), params.resolveData ?? 'all');
    },
    async list(params = {}) {
      if (!params.runId) return { data: [], cursor: null, hasMore: false };
      const limit = Math.min(Math.max(1, params.pagination?.limit ?? 100), 1000);
      const cursor = params.pagination?.cursor;
      const { items, more } = await store.query({ pk: RUN(params.runId), prefix: 'k/', ...(cursor && { after: HOOK(cursor) }), limit });
      const data = items.map((i) => hookOf(decode(i.v), params.resolveData ?? 'all'));
      return { data, cursor: data.length ? data.at(-1).hookId : (cursor ?? null), hasMore: more };
    },
  };

  return { runs, steps, events, hooks };
}

// ---------------------------------------------------------------------------------------------
// Streams: chunks numbered from 0 under the stream's name, its head saying how many and whether
// it ended. An append reads the head and commits only if no other writer moved it.

function createStreamer(store) {
  const chunkBytes = (c) => (typeof c === 'string' ? new Uint8Array(Buffer.from(c, 'utf8')) : c);

  async function append(runId, name, chunks, close) {
    for (let attempt = 1; ; attempt++) {
      const tx = new Tx(store);
      const head = (await tx.get(STREAM(name), HEAD)) ?? { runId, count: 0, done: false };
      if (head.done) return;
      const next = { ...head };
      for (const c of chunks) {
        tx.put(STREAM(name), CHUNK(next.count), { d: chunkBytes(c) }, 'absent');
        next.count += 1;
      }
      if (close) next.done = true;
      tx.put(STREAM(name), HEAD, next);
      if (head.count === 0 && !head.listed) {
        next.listed = true;
        tx.put(RUN(runId), STREAMED(name), { name }, undefined);
      }
      try {
        await tx.commit({ stream: name, run: runId, chunks: chunks.length });
        return;
      } catch (e) {
        if (!(e instanceof StaleRead) || attempt >= COMMIT_TRIES * 2) {
          if (e instanceof StaleRead) throw Throttled(`Stream "${name}" is changing too fast to write to`);
          throw e;
        }
        await new Promise((r) => setTimeout(r, Math.min(100, 2 * 2 ** attempt) * (0.5 + Math.random())));
      }
    }
  }

  async function info(name) {
    const [item] = await store.get([{ pk: STREAM(name), sk: HEAD }]);
    const head = item ? decode(item.v) : null;
    return { count: head?.count ?? 0, done: head?.done ?? false };
  }

  async function chunksFrom(name, from, limit) {
    const { items, more } = await store.query({ pk: STREAM(name), prefix: 'c/', ...(from > 0 && { after: CHUNK(from - 1) }), limit });
    return { data: items.map((i) => ({ index: Number(i.sk.slice(2)), data: decode(i.v).d })), more };
  }

  // Writes of one stream go through here one after another, so its chunks keep their order.
  const queues = new Map();
  const serial = (key, fn) => {
    const prev = queues.get(key) ?? Promise.resolve();
    const next = prev.then(fn, fn);
    const tail = next.catch(() => {});
    queues.set(key, tail);
    tail.then(() => queues.get(key) === tail && queues.delete(key));
    return next;
  };

  const streams = {
    write: (runId, name, chunk) => serial(name, () => append(runId, name, [chunk], false)),
    writeMulti: (runId, name, chunks) => serial(name, () => (chunks.length ? append(runId, name, chunks, false) : undefined)),
    close: (runId, name) => serial(name, () => append(runId, name, [], true)),
    async get(_runId, name, startIndex = 0) {
      let index = startIndex;
      if (index < 0) {
        const { count } = await info(name);
        index = Math.max(0, count + index);
      }
      let cancelled = false;
      return new ReadableStream({
        async pull(controller) {
          for (;;) {
            if (cancelled) return;
            const { data } = await chunksFrom(name, index, 100);
            if (data.length > 0) {
              for (const c of data) {
                if (c.index !== index) break;
                controller.enqueue(c.data);
                index += 1;
              }
              return;
            }
            const { count, done } = await info(name);
            if (done && index >= count) {
              controller.close();
              return;
            }
            await new Promise((r) => setTimeout(r, STREAM_POLL_MS));
          }
        },
        cancel() {
          cancelled = true;
        },
      });
    },
    async list(runId) {
      const names = [];
      let after;
      for (;;) {
        const { items, more } = await store.query({ pk: RUN(runId), prefix: 't/', ...(after && { after }), limit: 1000 });
        for (const i of items) names.push(decode(i.v).name);
        if (!more || items.length === 0) return names;
        after = items.at(-1).sk;
      }
    },
    async getChunks(_runId, name, options = {}) {
      const limit = Math.min(Math.max(1, options.limit ?? 100), 1000);
      const from = options.cursor ? Number(options.cursor) : 0;
      if (!Number.isSafeInteger(from) || from < 0) throw WorldError(`Not a cursor: ${options.cursor}`, { status: 400 });
      const { data, more } = await chunksFrom(name, from, limit);
      const last = data.at(-1);
      const { done } = more ? { done: false } : await info(name);
      return { data, cursor: last ? String(last.index + 1) : (options.cursor ?? null), hasMore: more, done };
    },
    async getInfo(_runId, name) {
      const { count, done } = await info(name);
      return { tailIndex: count - 1, done };
    },
  };

  return { streams, streamFlushIntervalMs: STREAM_FLUSH_MS };
}

// ---------------------------------------------------------------------------------------------
// Queue

function createQueue(store) {
  const own = () => process.env.VERCEL_DEPLOYMENT_ID || '';

  async function queue(queueName, payload, opts = {}) {
    if (!FLOW_PREFIX.test(queueName)) throw WorldError(`Not a workflow queue: ${queueName}`, { status: 400 });
    const deploymentId = opts.deploymentId || own();
    const body = encode({ payload, queueName, deploymentId });
    const delay = Number.isFinite(opts.delaySeconds) && opts.delaySeconds > 0 ? Math.min(Math.ceil(opts.delaySeconds), MAX_DELAY_S) : 0;
    const messageId = await store.send(queueName.replace(/[^A-Za-z0-9_-]/g, '-'), body, {
      delaySeconds: delay,
      retentionSeconds: RETENTION_S,
      ...(opts.idempotencyKey && { idempotencyKey: String(opts.idempotencyKey).slice(0, 256) }),
      ...(deploymentId && deploymentId !== own() && { deploymentId }),
    });
    return { messageId };
  }

  function createQueueHandler(prefix, handler) {
    return async (req) => {
      const h = req.headers;
      const messageId = h.get('ce-vqsmessageid');
      const deliveryCount = Number(h.get('ce-vqsdeliverycount') || '1');
      const createdAt = h.get('ce-vqscreatedat');
      if (!messageId) return Response.json({ error: 'Not a queue delivery' }, { status: 400 });
      let wrapper;
      try {
        wrapper = decode(await req.text());
      } catch {
        return Response.json({ error: 'The message could not be read' }, { status: 400 });
      }
      const { payload, queueName, deploymentId } = wrapper ?? {};
      if (typeof queueName !== 'string' || !queueName.startsWith(prefix)) {
        return Response.json({ error: 'Unhandled queue', detail: `This route handles queue prefix "${prefix}", not "${queueName}".` }, { status: 400 });
      }
      if (queueName === `${prefix}${ASKS}`) {
        // Answered once: an ask that fails says why in the logs, and isn't tried again.
        try {
          console.log(`[workflows] ${await answer(prefix, payload)}`);
        } catch (error) {
          console.error(`[workflows] The dashboard's ask couldn't be done: ${String(error?.message ?? error)}`);
        }
        return Response.json({ ok: true });
      }
      try {
        const result = await handler(payload, {
          queueName,
          messageId,
          attempt: deliveryCount,
          deliveryCount,
          ...(createdAt && { createdAt: new Date(createdAt) }),
        });
        if (result && typeof result === 'object' && typeof result.timeoutSeconds === 'number') {
          // Again later, as a new message: once per delivery, whatever happens to this answer.
          await queue(queueName, payload, {
            delaySeconds: Math.max(0, result.timeoutSeconds),
            deploymentId,
            idempotencyKey: `${messageId}:${deliveryCount}:again`,
          });
          return Response.json({ timeoutSeconds: result.timeoutSeconds });
        }
        return Response.json({ ok: true });
      } catch (error) {
        return Response.json({ error: String(error?.message ?? error) }, { status: 500 });
      }
    };
  }

  /**
   * The dashboard's Cancel run and Run again, which the platform puts on this line
   * (`crates/cli/src/workflows.rs`): what the SDK's own `cancelRun()` and
   * `recreateRunFromExisting()` do, here, for a World with no locks and no start hooks. Run
   * again starts on this deployment, the one the run ran on, as the SDK's does.
   */
  async function answer(prefix, ask) {
    const world = g[STATE].world;
    const runId = ask?.runId;
    if (typeof runId !== 'string' || !/^wrun_[0-9A-Za-z]{10,40}$/.test(runId)) throw WorldError('Not a run id', { status: 400 });
    if (ask.forkrail === 'cancel') {
      const run = await world.runs.get(runId, { resolveData: 'none' });
      if (TERMINAL_RUN.has(run.status)) return `Run ${runId} had already ended (${run.status})`;
      const specVersion = run.specVersion ?? 1;
      await world.events.create(runId, { eventType: 'run_cancelled', specVersion, eventData: { cancelReason: 'Cancelled from the dashboard' } }, { v1Compat: specVersion <= 1 });
      return `Run ${runId} cancelled from the dashboard`;
    }
    if (ask.forkrail === 'rerun') {
      const run = await world.runs.get(runId, { resolveData: 'all' });
      const { traceCarrier: _t, replayedFromRunId: _r, completionParentRunId: _p, ...context } = run.executionContext ?? {};
      if (context.dynamicWorkflow) throw WorldError(`Run ${runId} is a dynamic workflow run: start it again from its source`, { status: 400 });
      const specVersion = run.specVersion ?? 1;
      const seed = { deploymentId: own(), workflowName: run.workflowName, input: run.input, executionContext: { ...context, replayedFromRunId: runId } };
      const created = await world.events.create(null, { eventType: 'run_created', specVersion, eventData: seed }, { v1Compat: specVersion <= 1 });
      const newId = created?.run?.runId ?? created?.event?.runId;
      await world.queue(`${prefix}${run.workflowName}`, { runId: newId, ...(specVersion >= 3 && { runInput: { ...seed, specVersion, environment: world.getEnvironment() } }) }, { deploymentId: own() });
      return `Run ${runId} started again from the dashboard, as ${newId}`;
    }
    throw WorldError('Not an ask this deployment knows', { status: 400 });
  }

  return {
    // Only the router delivers to the flow route: the build makes it a queue consumer, and the
    // router answers a visitor's request to it as not found.
    queueAuthMode: 'skip',
    queue,
    createQueueHandler,
    getDeploymentId: async () => own(),
  };
}

// ---------------------------------------------------------------------------------------------
// Where it all is kept: the router (through the runtime), or this process for tests.

function routerStore() {
  const base = () => `https://${process.env.VERCEL_REGION || 'iad1'}.vercel-queue.com`;

  async function call(path, body) {
    let response;
    try {
      response = await fetch(`${base()}/forkrail/v1/workflow/${path}`, { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(body) });
    } catch (e) {
      throw Throttled(`Workflow storage didn't answer: ${e?.message ?? e}`);
    }
    const text = await response.text();
    if (response.status === 409) throw new StaleRead();
    if (!response.ok) {
      let message = text;
      try {
        message = JSON.parse(text).error ?? text;
      } catch {}
      if (response.status === 429 || response.status >= 500) throw Throttled(`Workflow storage: ${message}`);
      throw WorldError(`Workflow storage: ${message}`, { status: response.status });
    }
    return JSON.parse(text);
  }

  return {
    get: async (keys) => (await call('get', { keys })).items,
    query: (q) => call('query', q),
    write: (ops, info) => call('write', { ops, info }),
    touch: (runId) => call('touch', { run: runId }),
    finish: (runId, keys = [], partitions = []) => call('finish', { run: runId, keys, partitions }),
    async send(topic, body, opts) {
      const headers = { 'content-type': MESSAGE_TYPE, 'vqs-retention-seconds': String(opts.retentionSeconds) };
      if (opts.delaySeconds) headers['vqs-delay-seconds'] = String(opts.delaySeconds);
      if (opts.idempotencyKey) headers['vqs-idempotency-key'] = opts.idempotencyKey;
      if (opts.deploymentId) headers['vqs-deployment-id'] = opts.deploymentId;
      let response;
      try {
        response = await fetch(`${base()}/api/v3/topic/${encodeURIComponent(topic)}`, { method: 'POST', headers, body });
      } catch (e) {
        throw Throttled(`The workflow queue didn't answer: ${e?.message ?? e}`);
      }
      const text = await response.text();
      if (!response.ok) {
        let message = text;
        try {
          message = JSON.parse(text).error ?? text;
        } catch {}
        if (response.status === 429 || response.status >= 500) throw Throttled(`The workflow queue: ${message}`);
        throw WorldError(`The workflow queue: ${message}`, { status: response.status });
      }
      return JSON.parse(text).messageId ?? null;
    },
  };
}

/** The same calls, kept in this process, delivering to the app's own port (PORT). Tests only. */
export function memoryStore() {
  const items = new Map();
  const k = (pk, sk) => `${pk}\n${sk}`;
  const sent = new Map();

  const deliver = async (msg) => {
    for (;;) {
      msg.count += 1;
      let ok = false;
      try {
        const res = await fetch(`http://127.0.0.1:${process.env.PORT}/.well-known/workflow/v1/flow`, {
          method: 'POST',
          headers: {
            'content-type': MESSAGE_TYPE,
            'ce-type': 'com.vercel.queue.v2beta',
            'ce-vqsqueuename': msg.topic,
            'ce-vqsmessageid': msg.id,
            'ce-vqsdeliverycount': String(msg.count),
            'ce-vqscreatedat': msg.createdAt,
          },
          body: msg.body,
        });
        await res.arrayBuffer();
        ok = res.ok;
      } catch {}
      if (ok) return;
      await new Promise((r) => setTimeout(r, 1000));
    }
  };

  return {
    async get(keys) {
      return keys.map(({ pk, sk }) => {
        const item = items.get(k(pk, sk));
        return item ? { v: item.v, ver: item.ver } : null;
      });
    },
    async query({ pk, prefix = '', after, before, limit = 1000, desc = false }) {
      const start = `${pk}\n${prefix}`;
      let found = [...items.keys()].filter((key) => key.startsWith(start)).map((key) => key.slice(pk.length + 1));
      found.sort();
      if (desc) found.reverse();
      if (after !== undefined) found = found.filter((sk) => sk > after);
      if (before !== undefined) found = found.filter((sk) => sk < before);
      const page = found.slice(0, limit);
      return { items: page.map((sk) => ({ sk, v: items.get(k(pk, sk)).v, ver: items.get(k(pk, sk)).ver })), more: found.length > limit };
    },
    async write(ops) {
      for (const op of ops) {
        const cur = items.get(k(op.pk, op.sk));
        if (op.if === 'absent' && cur) throw new StaleRead();
        if (op.if && typeof op.if === 'object' && (!cur || cur.ver !== op.if.ver)) throw new StaleRead();
      }
      for (const op of ops) {
        const key = k(op.pk, op.sk);
        if (op.del) items.delete(key);
        else items.set(key, { v: op.v, ver: (items.get(key)?.ver ?? 0) + 1 });
      }
      return { ok: true };
    },
    async touch() {},
    async finish() {},
    async send(topic, body, opts) {
      if (opts.idempotencyKey && sent.has(opts.idempotencyKey)) return sent.get(opts.idempotencyKey);
      const id = `msg_${ulid()}`;
      if (opts.idempotencyKey) sent.set(opts.idempotencyKey, id);
      const msg = { id, topic, body, count: 0, createdAt: new Date().toISOString() };
      setTimeout(() => void deliver(msg), (opts.delaySeconds ?? 0) * 1000).unref?.();
      return id;
    },
  };
}

// ---------------------------------------------------------------------------------------------

function newState() {
  return { ulidTime: 0, ulidRandom: new Array(16).fill(0), world: null };
}

function specVersion() {
  const wanted = Number(process.env.WORKFLOW_SPEC_VERSION);
  return Number.isSafeInteger(wanted) && wanted >= SPEC_MIN && wanted <= SPEC_VERSION ? wanted : SPEC_VERSION;
}

export function createWorld() {
  const s = (g[STATE] ??= newState());
  if (s.world) return s.world;
  const store = process.env.FORKRAIL_WORKFLOW_BACKEND === 'memory' ? (s.memory ??= memoryStore()) : routerStore();
  const storage = createStorage(store);
  const streamer = createStreamer(store);
  const queue = createQueue(store);
  s.world = {
    specVersion: specVersion(),
    capabilities: {},
    ...queue,
    ...storage,
    ...streamer,
    getEnvironment: () => process.env.VERCEL_ENV || 'production',
  };
  return s.world;
}

export default createWorld;
