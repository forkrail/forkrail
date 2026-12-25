// check.mjs <variant> <url>: asks a deployed variant (make.sh) for its pages and every image in
// them, through the router, and says what answered wrong. Exits 1 when anything did.
const [variant, base] = process.argv.slice(2)
const accept = 'image/avif,image/webp,image/apng,*/*;q=0.8'
let failed = 0
const say = (ok, what, detail = '') => {
  if (!ok) failed++
  console.log(`${ok ? 'ok  ' : 'FAIL'} ${what}${detail && ` (${detail})`}`)
}
const get = async (path, headers = {}) => {
  const started = performance.now()
  const res = await fetch(new URL(path, base), { headers, redirect: 'manual' })
  const body = Buffer.from(await res.arrayBuffer())
  return { status: res.status, type: res.headers.get('content-type') ?? '', mw: res.headers.get('x-mw'), body, ms: Math.round(performance.now() - started) }
}
/** What an image's first bytes say it is. */
const kind = (b) => {
  if (b.subarray(0, 4).toString('hex') === '89504e47') return 'image/png'
  if (b.subarray(0, 4).toString() === 'RIFF' && b.subarray(8, 12).toString() === 'WEBP') return 'image/webp'
  if (b.subarray(4, 12).toString() === 'ftypavif') return 'image/avif'
  return `not an image: ${b.subarray(0, 60).toString().replace(/\s+/g, ' ')}`
}
const image = async (what, path, wanted, headers = { accept }) => {
  const r = await get(path, headers)
  const is = kind(r.body)
  say(r.status === 200 && wanted.includes(is) && r.type.startsWith(is), what, `${r.status} ${is} ${r.body.length} bytes ${r.ms} ms`)
  return r
}

const sources = new Set()
for (const [path, text] of [['/', 'home'], ['/ssr', 'ssr'], ['/old', 'old']]) {
  const r = await get(path)
  say(r.status === 200 && r.body.includes(text) && r.mw === '1', `page ${path}`, `${r.status}, middleware ${r.mw ? 'ran' : "didn't run"}, ${r.ms} ms`)
  for (const [, src] of r.body.toString().matchAll(/src="([^"]*_next\/image[^"]*)"/g)) sources.add(src.replaceAll('&amp;', '&'))
}
for (const path of ['/api/x', '/api/hello']) say((await get(path)).status === 200, path)
say(sources.size >= 6, `${sources.size} image addresses in the pages`)
const modern = ['image/avif', 'image/webp']
for (const src of sources) {
  const r = await image(`image ${decodeURIComponent(src)}`, src, modern)
  if (variant === 'mwall') say(r.mw === '1', '  answered by the app itself, after its middleware')
}
const photo = '/_next/image?url=%2Fphoto.png&w=640&q=75'
await image('the photo for a browser that takes webp', photo, ['image/webp'], { accept: 'image/webp,*/*' })
await image('the photo for a browser that takes neither', photo, ['image/png'], { accept: 'image/png' })
const original = await image('the photo as it is', '/photo.png', ['image/png'])
for (const [what, path] of [['a rewrite to the photo', '/shot'], ["the middleware's rewrite to the photo", '/mwshot']]) {
  const r = await image(what, path, ['image/png'])
  say(r.body.equals(original.body), '  the same bytes')
}
for (const [what, path] of [['a width that is not allowed', '/_next/image?url=%2Fphoto.png&w=641&q=75'], ['a site that is not allowed', '/_next/image?url=https%3A%2F%2Fexample.com%2Fa.png&w=640&q=75']]) {
  const r = await get(path, { accept })
  say(r.status === 400, `${what} is refused`, String(r.status))
}
if (variant === 'route') await image("the app's own sharp", '/api/thumb', ['image/webp'])
if (variant.startsWith('og')) {
  await image('an image drawn for each request', '/api/og', ['image/png'])
  await image('the Open Graph image', '/opengraph-image', ['image/png'])
}
if (variant === 'rewrite') await image('the photo through a rewrite', '/pic?url=%2Fphoto.png&w=640&q=75', modern)
console.log(failed ? `${failed} failed` : `${variant}: all as it should be`)
process.exit(failed ? 1 : 0)
