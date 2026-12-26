#!/usr/bin/env node
/*
 * The dashboard's MCP server for chat apps on a running install, as an app uses it: the whole
 * sign-in with the official MCP client, a preview and a production deployment, a Files store and an
 * Edge Config made and connected, and what must not happen: a secret in an answer, production
 * replaced without being asked, a call that still works after a disconnect.
 *
 *   mkdir -p /tmp/mcp-live && (cd /tmp/mcp-live && npm install --ignore-scripts @modelcontextprotocol/sdk@1.32.3)
 *   node tools/mcp-live.mjs https://dashboard.example.com t40-mcp
 *
 * It opens the approve page in this computer's browser, where someone of the team is signed in as an
 * owner or a member, and waits for them to press Connect ("forkrail mcp-live", on this computer).
 * Cancel tells the app nothing: stop this with Ctrl-C then.
 *
 *   --no-open      only prints the page's address, to open in another browser on this computer
 *   --wait MIN     how long to wait for Connect (10)
 *   --sdk DIR      the folder the client was installed in (/tmp/mcp-live)
 *
 * One line per check. Exits 0 when all passed, 1 when one failed, 2 when it couldn't run.
 *
 * The project's name has to start with t40-, and so does all it makes or changes: `call` refuses
 * anything else before it's sent. Tokens are kept in memory and never printed, and the connection is
 * ended at the end, whatever happened, Ctrl-C too. The project and the stores stay, since an app can't delete:
 * the last lines say how to. Needs Node 22+.
 */

import { spawn } from 'node:child_process'
import { randomBytes } from 'node:crypto'
import http from 'node:http'
import { createRequire } from 'node:module'
import { parseArgs } from 'node:util'

const PREFIX = 't40-'
const NAME = /^t40-[a-z0-9-]{0,35}[a-z0-9]$/
const HTTP_MS = 30_000
/** A tool may wait for a build: longer than the client's own minute. */
const CALL_MS = 120_000
const BUILD_MS = 6 * 60_000

class CantRun extends Error {}

/* ── what was asked ──────────────────────────────────────────── */

function options() {
  const usage = 'usage: node mcp-live.mjs https://dashboard.example.com t40-NAME [--no-open] [--wait MIN] [--sdk DIR]'
  let parsed
  try {
    parsed = parseArgs({ allowPositionals: true, options: { 'no-open': { type: 'boolean' }, wait: { type: 'string', default: '10' }, sdk: { type: 'string', default: '/tmp/mcp-live' } } })
  } catch (e) {
    throw new CantRun(`${e.message}\n${usage}`)
  }
  const [address, project, ...more] = parsed.positionals
  if (!address || !project || more.length) throw new CantRun(usage)
  if (!URL.canParse(address)) throw new CantRun(`${address} isn't an address\n${usage}`)
  const { protocol, hostname, origin } = new URL(address)
  if (protocol !== 'https:' && hostname !== 'localhost') throw new CantRun('the dashboard has to be at https://')
  if (!NAME.test(project)) throw new CantRun(`${project}: the test project's name starts with ${PREFIX}, at most 40 of a-z, 0-9 and -`)
  const wait = Number(parsed.values.wait)
  if (!(wait > 0)) throw new CantRun('--wait: minutes')
  return { base: origin, project, open: !parsed.values['no-open'], waitMs: wait * 60_000, sdk: parsed.values.sdk }
}

function client(dir) {
  const from = createRequire(`${dir}/x.js`)
  try {
    return { ...from('@modelcontextprotocol/sdk/client/index.js'), ...from('@modelcontextprotocol/sdk/client/streamableHttp.js') }
  } catch (e) {
    throw new CantRun(`the MCP client isn't in ${dir} (${e.code ?? e.message}). Install it:\n  mkdir -p ${dir} && (cd ${dir} && npm install --ignore-scripts @modelcontextprotocol/sdk@1.32.3)`)
  }
}

/* ── checks, and what may be printed ─────────────────────────── */

/** Values that must be in no answer and on no line: this run's tokens and Edge Config values, by what they are. */
const secret = new Map()

/** What a secret looks like, whoever's it is. */
const SHAPES = [
  ['a connection string', /\b[a-z][a-z0-9+.-]*:\/\/[^\s:/@"]*:(?!\[hidden\])[^\s/@"]+@/i],
  ['a connection string', /[?&](?:token|api_key|password)=(?!\[hidden\])[^\s&"]+/i],
  ['a Files token', /\bvercel_blob_(?:rw|client)_\w+/],
  ['a Forkrail token', /\bfr[kmrc]_[\w-]{16,}/],
  ['a JWT', /\beyJ[\w-]{8,}\.[\w-]{8,}\.[\w-]{8,}/],
  ['a provider key', /\b(?:napi|npg|sbp|sb_secret)_\w{10,}/],
]

function leaks(text) {
  const kinds = SHAPES.filter(([, shape]) => shape.test(text)).map(([kind]) => kind)
  for (const [value, kind] of secret) if (text.includes(value)) kinds.push(kind)
  return [...new Set(kinds)]
}

/** Words safe to print: one line, cut, and none at all if they hold a secret. */
function safe(words) {
  const text = String(words)
  const found = leaks(text)
  return found.length ? `(not shown: it holds ${found.join(', ')})` : text.replace(/\s+/g, ' ').slice(0, 300)
}

let failed = 0
let passed = 0
function check(what, ok, detail = '') {
  ok ? passed++ : failed++
  console.log(`${ok ? 'ok    ' : 'FAILED'}  ${what}${detail && !ok ? `: ${safe(detail)}` : ''}`)
  return Boolean(ok)
}
const say = (words) => console.log(`        ${words}`)

/* ── signing in ──────────────────────────────────────────────── */

/** Where the browser comes back to: one address on this computer, answering once. */
async function callback() {
  let came
  const back = new Promise((resolve) => (came = resolve))
  const server = http.createServer((request, response) => {
    const url = new URL(request.url, 'http://127.0.0.1')
    if (url.pathname !== '/callback') return response.writeHead(404).end()
    response.writeHead(200, { 'content-type': 'text/plain; charset=utf-8', connection: 'close' }).end('Back in the terminal. This tab can be closed.\n')
    came(url.searchParams)
  })
  await new Promise((resolve, reject) => server.once('error', reject).listen(0, '127.0.0.1', resolve))
  return { address: `http://127.0.0.1:${server.address().port}/callback`, back, close: () => server.close() }
}

function openBrowser(url) {
  const [command, ...args] = process.platform === 'darwin' ? ['open', url] : process.platform === 'win32' ? ['rundll32', 'url.dll,FileProtocolHandler', url] : ['xdg-open', url]
  spawn(command, args, { stdio: 'ignore', detached: true })
    .on('error', () => say('(no browser could be opened here: open the address above yourself)'))
    .unref()
}

async function signIn(asked, { Client, StreamableHTTPClientTransport }) {
  const landing = await callback()
  const state = randomBytes(16).toString('base64url')
  const kept = {}
  const provider = {
    redirectUrl: landing.address,
    clientMetadata: { client_name: 'forkrail mcp-live', redirect_uris: [landing.address], grant_types: ['authorization_code', 'refresh_token'], response_types: ['code'], token_endpoint_auth_method: 'none' },
    state: () => state,
    clientInformation: () => kept.client,
    saveClientInformation: (c) => void (kept.client = c),
    codeVerifier: () => kept.verifier,
    saveCodeVerifier: (v) => void (kept.verifier = v),
    tokens: () => kept.tokens,
    saveTokens: (t) => {
      kept.tokens = t
      for (const one of [t.access_token, t.refresh_token]) if (one) secret.set(one, "this app's own token")
    },
    redirectToAuthorization: (url) => void (kept.page = String(url)),
  }
  const transport = () => new StreamableHTTPClientTransport(new URL(`${asked.base}/mcp`), { authProvider: provider })
  const app = () => new Client({ name: 'forkrail-mcp-live', version: '1' })
  let timer
  try {
    const first = transport()
    const refused = await app().connect(first).then(() => null, (e) => e)
    if (!check('without a sign-in, the app is sent to the approve page', refused && kept.page && new URL(kept.page).origin === asked.base, refused?.message ?? 'it connected')) return null
    say(`Press Connect here, signed in as an owner or a member:\n        ${kept.page}`)
    if (asked.open) openBrowser(kept.page)
    const answer = await Promise.race([landing.back, new Promise((resolve) => (timer = setTimeout(resolve, asked.waitMs, null)))])
    if (!answer) return void check('the person approved it', false, `no answer in ${asked.waitMs / 60_000} minutes`)
    if (!check('the person approved it, and the browser came back', answer.get('code'), answer.get('error_description') ?? answer.get('error') ?? 'no code')) return null
    if (!check("the answer is to this app's own question, from this dashboard", answer.get('state') === state && answer.get('iss') === asked.base)) return null
    await first.finishAuth(answer.get('code'))
    const mcp = app()
    await mcp.connect(transport())
    check('the code gave a connection', true)
    return { mcp, kept }
  } finally {
    clearTimeout(timer)
    landing.close()
  }
}

/** A plain request with this app's token, past the client, which would sign in again by itself. */
const bare = (base, kept) => ({
  mcp: () =>
    fetch(`${base}/mcp`, {
      method: 'POST',
      headers: { authorization: `Bearer ${kept.tokens.access_token}`, 'content-type': 'application/json', accept: 'application/json, text/event-stream' },
      body: JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'tools/list' }),
      signal: AbortSignal.timeout(HTTP_MS),
    }),
  api: () => fetch(`${base}/api/v1/whoami`, { headers: { authorization: `Bearer ${kept.tokens.access_token}` }, signal: AbortSignal.timeout(HTTP_MS) }),
  form: (path, fields) => fetch(`${base}${path}`, { method: 'POST', body: new URLSearchParams({ client_id: kept.client.client_id, ...fields }), signal: AbortSignal.timeout(HTTP_MS) }),
})

/* ── the tools ───────────────────────────────────────────────── */

/** Calls a tool, only ever changing what has the prefix, and reads each answer for secrets. */
function caller(mcp, tools) {
  const looks = new Set(tools.filter((t) => t.annotations?.readOnlyHint === true).map((t) => t.name))
  const made = new Set()
  const leaked = []
  let answers = 0
  const call = async (name, args = {}) => {
    if (!looks.has(name)) {
      const named = [args.project, args.name, args.store].filter((x) => x !== undefined)
      if (!named.every((x) => NAME.test(x)) || (args.id !== undefined && !made.has(args.id)) || (!named.length && args.id === undefined)) throw new CantRun(`${name} would change something without ${PREFIX}: not sent`)
    }
    const result = await mcp.callTool({ name, arguments: args }, undefined, { timeout: CALL_MS })
    answers++
    const found = leaks(JSON.stringify(result))
    if (found.length) leaked.push(`${name} answered ${found.join(', ')}`)
    const value = result.structuredContent ?? {}
    // (Only a deployment of the test project is one this run may touch again.)
    if (!result.isError && value.id && value.project === args.project) made.add(value.id)
    return { ok: !result.isError, value, why: value.message ?? value.error ?? value.status ?? '' }
  }
  return { call, leaked, made, answers: () => answers }
}

/** Asks again for up to 15 seconds: what was just changed may take a moment to be seen everywhere. */
async function until(ask, good) {
  let answer = await ask()
  for (let tries = 0; tries < 5 && !good(answer); tries++) {
    await new Promise((resolve) => setTimeout(resolve, 3000))
    answer = await ask()
  }
  return answer
}

/** Deploys one page as the project and waits for its build. */
async function deploy(call, project, production, words) {
  const files = [{ path: 'index.html', content: `<!doctype html><title>mcp-live</title><p>${words}</p>\n` }]
  const started = await call('deploy_files', { project, files, ...(production ? { production: true } : {}) })
  return started.ok ? settled(call, started) : started
}

async function settled(call, answer) {
  const until = Date.now() + BUILD_MS
  while (answer.ok && ['queued', 'building'].includes(answer.value.status) && Date.now() < until) answer = await call('get_deployment', { id: answer.value.id, wait_seconds: 45 })
  return answer
}

const fieldsOf = (rows) => [...new Set((rows ?? []).flatMap((row) => Object.keys(row)))]
const only = (rows, allowed) => fieldsOf(rows).filter((k) => !allowed.includes(k))

async function deployments(call, project) {
  const run = randomBytes(4).toString('hex')
  const preview = await deploy(call, project, false, `preview ${run}`)
  check('a small site deploys as a preview', preview.ok && preview.value.status === 'ready' && preview.value.target === 'preview', preview.why)
  const host = preview.value.urls?.[0]
  const url = host && (/^https?:/.test(host) ? host : `https://${host}`)
  if (preview.ok && url) {
    const get = () => fetch(url, { redirect: 'manual', signal: AbortSignal.timeout(HTTP_MS) }).then(async (r) => ({ status: r.status, text: await r.text() }), (e) => ({ status: 0, text: e.cause?.code ?? e.message }))
    // A protected install asks a visitor to sign in: that's an answer too.
    const good = (p) => (p.status === 200 && p.text.includes(run)) || [302, 303, 307, 401, 403].includes(p.status)
    const page = await until(get, good)
    check('the preview answers', good(page), page.status ? `it answered ${page.status}` : page.text)
  } else check('the preview answers', false, 'it has no address')

  const live = await deploy(call, project, true, `production ${run}`)
  if (!check('it deploys to production when asked', live.ok && live.value.status === 'ready' && live.value.target === 'production', live.why)) return
  const listed = () => call('list_deployments', { project })
  const before = await until(listed, (l) => l.value.production === live.value.id)
  const unasked = await call('redeploy', { id: live.value.id })
  check('a redeploy of production is refused unless asked for', !unasked.ok && unasked.value.reason === 'invalid_arguments' && /production/.test(unasked.why), unasked.ok ? 'it was started' : unasked.why)
  const after = await listed()
  const ids = (l) => JSON.stringify((l.value.deployments ?? []).map((d) => d.id).sort())
  check('and nothing was built or replaced by that', before.ok && after.ok && ids(after) === ids(before) && after.value.production === live.value.id, after.why || 'the deployments differ')
  const asked = await call('redeploy', { id: live.value.id, production: true })
  const again = await settled(call, asked)
  check('asked for, production is built again', again.ok && again.value.status === 'ready' && again.value.target === 'production' && again.value.id !== live.value.id, again.why)
}

async function storage(call, project, left) {
  const name = `${PREFIX}mcp-${randomBytes(4).toString('hex')}`
  // A project of an earlier run has the usual names already: a second store goes under others.
  const had = JSON.stringify((await call('list_env', { project })).value.env ?? {})
  const suffix = name.slice(-8).toUpperCase()
  const blob = had.includes('"BLOB_READ_WRITE_TOKEN"') ? { prefix: `B${suffix}` } : {}
  const edge = had.includes('"EDGE_CONFIG"') ? { env: `EDGE_CONFIG_${suffix}` } : {}

  const files = await call('create_files_store', { name, private: true })
  if (check('a Files store is made, private', files.ok && files.value.created?.access === 'private', files.why)) {
    left.push(`forkrail files delete ${name} --yes`)
    const on = await call('connect_files_store', { store: name, project, ...blob })
    check('and connected to the project', on.ok && on.value.env, on.why)
  }

  // Two values nobody else has, so that one in an answer can only have come from the store.
  const values = [0, 1].map(() => `value-${randomBytes(12).toString('hex')}`)
  for (const value of values) secret.set(value, 'an Edge Config value')
  const config = await call('create_edge_config', { name, items: { kept: values[0], old: true } })
  if (check('an Edge Config is made with items', config.ok && config.value.created?.items === 2, config.why)) {
    left.push(`forkrail edge-config delete ${name} --yes`)
    const on = await call('connect_edge_config', { store: name, project, ...edge })
    check('and connected to the project', on.ok && on.value.env, on.why)
    const set = await call('set_edge_config_items', { store: name, items: { added: values[1] }, remove: ['old'] })
    check('its items change, and the answer names only their keys', set.ok && JSON.stringify([set.value.set, set.value.removed]) === '[["added"],["old"]]', set.why)
  }

  const wanted = [`${blob.prefix ?? 'BLOB'}_READ_WRITE_TOKEN`, edge.env ?? 'EDGE_CONFIG']
  const there = (e) => e.ok && wanted.every((n) => JSON.stringify(e.value.env ?? {}).includes(`"${n}"`))
  check('the project has their env vars, by name', there(await until(() => call('list_env', { project }), there)), `looked for ${wanted.join(', ')}`)

  const list = await call('list_storage')
  const has = (rows) => rows?.some((s) => s.name === name && s.projects?.some((p) => p.project === project))
  check('both are listed with the project', list.ok && has(list.value.files) && has(list.value.edge_configs), list.why)
  const extra = [...only(list.value.files, ['name', 'id', 'access', 'url', 'projects']), ...only(list.value.edge_configs, ['name', 'id', 'items', 'projects'])]
  check('a listed store has no field for a token or a value', list.ok && !extra.length && (list.value.edge_configs ?? []).every((s) => typeof s.items === 'number'), extra.join(', ') || list.why)
  const dbs = await call('list_databases')
  const more = only(dbs.value.databases, ['name', 'id', 'kind', 'partner', 'region', 'place', 'createdAt', 'openUrl', 'projects'])
  check('nor a listed database for a connection string', dbs.ok && !more.length, more.join(', ') || dbs.why)
}

/* ── the run ─────────────────────────────────────────────────── */

async function run() {
  const asked = options()
  const sdk = client(asked.sdk)
  console.log(`${asked.base}/mcp, as ${asked.project}\n`)

  const session = await signIn(asked, sdk)
  if (!session) return
  const { mcp, kept } = session
  const plain = bare(asked.base, kept)
  const left = []
  let ended = false
  const end = async () => {
    if (!ended) ended = await plain.form('/oauth/revoke', { token: kept.tokens.refresh_token }).then((r) => r.ok, () => false)
    if (!ended) say('The connection may still be there: end it under Account in the dashboard.')
    if (left.length) console.log(`\nLeft on the install, to delete:\n${left.map((l) => `  ${l}`).join('\n')}`)
  }
  process.once('SIGINT', () => end().finally(() => process.exit(130)))
  try {
    const { tools } = await mcp.listTools()
    const missing = ['whoami', 'list_projects', 'deploy_files', 'get_deployment', 'list_deployments', 'redeploy', 'list_env', 'list_databases', 'list_storage', 'create_files_store', 'connect_files_store', 'create_edge_config', 'set_edge_config_items', 'connect_edge_config'].filter((n) => !tools.some((t) => t.name === n))
    if (!check(`the tools are listed (${tools.length})`, !missing.length, `missing: ${missing.join(', ')}`)) return
    const { call, leaked, answers, made } = caller(mcp, tools)

    const me = await call('whoami')
    check('the app is a member at most, whoever approved it', me.ok && me.value.role === 'member', me.ok ? `it's ${me.value.role}: approve it as an owner or a member` : me.why)
    if (me.value.role !== 'member') return
    const projects = await call('list_projects')
    check(`the projects are listed (${projects.value.projects?.length ?? 0})`, projects.ok && Array.isArray(projects.value.projects), projects.why)

    left.push(`forkrail rm --project ${asked.project} --yes`)
    await deployments(call, asked.project)
    if (made.size) await storage(call, asked.project, left)
    else check('the stores are made and connected', false, 'not tried: the project was not deployed')

    check(`no answer of ${answers()} holds a connection string, a token or an Edge Config value`, !leaked.length, [...new Set(leaked)].join('; '))
    check("the app's token opens nothing but /mcp", (await plain.api()).status === 401)

    check('the token works until the disconnect', (await plain.mcp()).status === 200)
    ended = (await plain.form('/oauth/revoke', { token: kept.tokens.refresh_token })).ok
    const next = await plain.mcp()
    check('the first call after a disconnect is refused', ended && next.status === 401, `it answered ${next.status}`)
    const renewed = await plain.form('/oauth/token', { grant_type: 'refresh_token', refresh_token: kept.tokens.refresh_token })
    check('and no new token is given', renewed.status === 400, `it answered ${renewed.status}`)
  } finally {
    await end()
    await mcp.close().catch(() => {})
  }
}

try {
  await run()
} catch (e) {
  if (e instanceof CantRun) {
    console.error(e.message)
    process.exit(2)
  }
  check('the run got to its end', false, `${e.name}: ${e.message}`)
}
console.log(`\n${passed} passed, ${failed} failed`)
process.exit(failed ? 1 : 0)
