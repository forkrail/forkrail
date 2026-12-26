// @vercel/blob and @vercel/edge-config themselves (the versions in package.json), unchanged,
// against a router's Files and Edge Config: an app that switches sets BLOB_READ_WRITE_TOKEN,
// VERCEL_BLOB_API_URL and EDGE_CONFIG, and nothing else. run.sh starts a router of this tree on a
// local S3; with FILES_LIVE=1 the same calls go to an install (run.sh has how).
//
// Every https request (the SDKs', the test's own fetches) goes through one dispatcher: the app's
// upload routes (`app.test`) are answered here; locally everything else goes to the router's
// plain port with its host, on an install to the host itself.

import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { createHmac, createPrivateKey, createPublicKey } from "node:crypto";
import { mkdtempSync, readFileSync } from "node:fs";
import http from "node:http";
import https from "node:https";
import net from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Readable } from "node:stream";
import tls from "node:tls";
import { after, before, test } from "node:test";

import { Agent, fetch as undiciFetch, setGlobalDispatcher } from "./node_modules/undici/index.js";

const LIVE = process.env.FILES_LIVE === "1";
const ROUTER = process.env.FILES_ROUTER ?? "http://127.0.0.1:5591";
const API = process.env.FILES_API_URL ?? "https://storage.files.test/_api";
const HOST = new URL(API).host;
const STORE = "sdkstore00001";
const PRIVATE = "sdkprivate001";

/** A read-write token, as control makes it (crates/common/src/files.rs `rw_token`). */
function rwToken(key, store, id) {
  const mac = createHmac("sha256", Buffer.from(key, "hex")).update(`rw:${store}:${id}`).digest("hex");
  return `vercel_blob_rw_${store}_${id}${mac.slice(0, 32)}`;
}

/** The key a store's presigned uploads' callbacks are checked with, as connect sets it (`webhook_public_key`). */
function webhookKey(key, store) {
  const seed = createHmac("sha256", Buffer.from(key, "hex")).update(`webhook:ed25519:${store}`).digest();
  const pkcs8 = Buffer.concat([Buffer.from("302e020100300506032b657004220420", "hex"), seed]);
  const spki = createPublicKey(createPrivateKey({ key: pkcs8, format: "der", type: "pkcs8" })).export({ format: "der", type: "spki" });
  return `-----BEGIN PUBLIC KEY-----${spki.toString("base64")}-----END PUBLIC KEY-----`;
}

const token = process.env.FILES_TOKEN ?? rwToken(process.env.FILES_TOKEN_KEY, STORE, "tok00001");
const privateToken = process.env.FILES_PRIVATE_TOKEN ?? rwToken(process.env.FILES_TOKEN_KEY, PRIVATE, "tok00001");
const storeOf = (t) => t.split("_")[3];
const store = storeOf(token);
const privateStore = storeOf(privateToken);
const fileUrl = (s, pathname) => `https://${HOST}/${s}/${pathname}`;

/** A 1x1 PNG, for the image optimizer on an install. */
const PNG = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==", "base64");

let server;
let blob;
let client;

before(async () => {
  const dir = mkdtempSync(join(tmpdir(), "files-tls-"));
  execFileSync("openssl", ["req", "-x509", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=files.test", "-days", "1", "-keyout", join(dir, "key.pem"), "-out", join(dir, "cert.pem")], { stdio: "ignore" });
  server = https.createServer({ key: readFileSync(join(dir, "key.pem")), cert: readFileSync(join(dir, "cert.pem")) }, async (req, res) => {
    const host = (req.headers.host ?? "").split(":")[0];
    const chunks = [];
    for await (const c of req) chunks.push(c);
    const body = chunks.length ? Buffer.concat(chunks) : undefined;
    const headers = new Headers();
    for (const [k, v] of Object.entries(req.headers)) if (typeof v === "string" && k !== "host" && k !== "transfer-encoding") headers.set(k, v);
    if (host === "app.test") {
      // The app's upload routes, as Next.js apps write them.
      const json = JSON.parse(body?.toString() ?? "{}");
      try {
        const answer =
          req.url === "/api/upload-presigned"
            ? await client.handleUploadPresigned({
                body: json,
                request: new Request(`https://app.test${req.url}`, { method: "POST", headers }),
                getSignedToken: async (pathname) => ({
                  token: await blob.issueSignedToken({ pathname, operations: ["put"] }),
                  // The router calls back only public addresses: app.test is none, so nothing comes.
                  urlOptions: { allowedContentTypes: ["text/plain"], maximumSizeInBytes: 64, tokenPayload: "user-43", callbackUrl: "https://app.test/api/upload-presigned" },
                }),
                onUploadCompleted: async () => {},
              })
            : await client.handleUpload({
                body: json,
                request: new Request(`https://app.test${req.url}`, { method: "POST", headers }),
                token,
                onBeforeGenerateToken: async () => ({ allowedContentTypes: ["text/plain"], tokenPayload: "user-42", callbackUrl: "https://app.test/api/upload" }),
                onUploadCompleted: async () => {},
              });
        res.writeHead(200, { "content-type": "application/json" }).end(JSON.stringify(answer));
      } catch (e) {
        if (process.env.FILES_DEBUG) console.error("app.test:", e);
        res.writeHead(400).end(String(e));
      }
      return;
    }
    // The router's plain port, with the host asked for.
    const forwarded = http.request(`${ROUTER}${req.url}`, { method: req.method, headers: { ...req.headers, host } }, (answer) => {
      res.writeHead(answer.statusCode ?? 502, answer.headers);
      answer.pipe(res);
    });
    forwarded.on("error", () => res.writeHead(502).end());
    forwarded.end(body);
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const port = server.address().port;
  // Node 26 wraps the global dispatcher once when its own fetch loads: load it first, so ours stays.
  new Request("https://loaded.test/");
  setGlobalDispatcher(
    new Agent({
      connect(opts, callback) {
        if (opts.protocol === "http:") {
          // The local bucket, straight.
          const socket = net.connect({ host: opts.hostname, port: Number(opts.port) || 80 });
          socket.once("connect", () => callback(null, socket));
          socket.once("error", (err) => callback(err, null));
          return;
        }
        const local = !LIVE || opts.hostname === "app.test";
        const socket = local
          ? tls.connect({ host: "127.0.0.1", port, servername: opts.servername || opts.hostname, rejectUnauthorized: false, ALPNProtocols: ["http/1.1"] })
          : tls.connect({ host: opts.hostname, port: Number(opts.port) || 443, servername: opts.servername || opts.hostname, ALPNProtocols: ["http/1.1"] });
        socket.once("secureConnect", () => callback(null, socket));
        socket.once("error", (err) => callback(err, null));
      },
    }),
  );
  globalThis.fetch = undiciFetch;
  process.env.BLOB_READ_WRITE_TOKEN = token;
  process.env.VERCEL_BLOB_API_URL = API;
  process.env.NEXT_PUBLIC_VERCEL_BLOB_API_URL = API;
  process.env.VERCEL_BLOB_RETRIES = "0";
  process.env.BLOB_WEBHOOK_PUBLIC_KEY = process.env.FILES_WEBHOOK_KEY ?? webhookKey(process.env.FILES_TOKEN_KEY, store);
  blob = await import("@vercel/blob");
  client = await import("@vercel/blob/client");
});

after(() => server?.close());

test("put, head, list, copy, rename, createFolder, del", async () => {
  const hello = await blob.put("notes/hello.txt", "Hello, Forkrail", { access: "public" });
  assert.equal(hello.url, fileUrl(store, "notes/hello.txt"));
  assert.equal(hello.pathname, "notes/hello.txt");
  assert.equal(hello.contentType, "text/plain");
  assert.equal(await (await fetch(hello.url)).text(), "Hello, Forkrail");

  await assert.rejects(blob.put("notes/hello.txt", "again", { access: "public" }), /already exists/);
  const over = await blob.put("notes/hello.txt", "again", { access: "public", allowOverwrite: true, contentType: "text/markdown", cacheControlMaxAge: 120 });
  assert.equal(over.contentType, "text/markdown");
  await assert.rejects(blob.put("notes/hello.txt", "x", { access: "public", ifMatch: hello.etag }), blob.BlobPreconditionFailedError);

  const suffixed = await blob.put("img/cat.png", Buffer.from([1, 2, 3]), { access: "public", addRandomSuffix: true });
  assert.match(suffixed.pathname, /^img\/cat-[A-Za-z0-9]{30}\.png$/);
  const streamed = await blob.put("img/stream.bin", Readable.from([Buffer.from("ab"), Buffer.from("cd")]), { access: "public" });
  assert.equal(await (await fetch(streamed.url)).text(), "abcd");

  const meta = await blob.head(over.url);
  assert.equal(meta.size, 5);
  assert.equal(meta.cacheControl, "public, max-age=120");
  assert.ok(meta.uploadedAt instanceof Date);
  await assert.rejects(blob.head("nope.txt"), blob.BlobNotFoundError);

  const all = await blob.list();
  assert.deepEqual(all.blobs.map((b) => b.pathname).sort(), ["img/stream.bin", "notes/hello.txt", suffixed.pathname].sort());
  const folded = await blob.list({ mode: "folded" });
  assert.deepEqual(folded.folders.sort(), ["img/", "notes/"]);
  const paged = await blob.list({ limit: 2 });
  assert.equal(paged.hasMore, true);
  const rest = await blob.list({ limit: 2, cursor: paged.cursor });
  assert.equal(rest.blobs.length, 1);

  const copied = await blob.copy(hello.url, "notes/copy.txt", { access: "public" });
  assert.equal(await (await fetch(copied.url)).text(), "again");
  const renamed = await blob.rename(copied.url, "notes/renamed.txt", { access: "public" });
  assert.equal(renamed.pathname, "notes/renamed.txt");
  assert.equal((await fetch(copied.url)).status, 404);
  const folder = await blob.createFolder("empty/");
  assert.equal(folder.pathname, "empty/");

  await blob.del(renamed.url);
  await blob.del([suffixed.url, streamed.url, "empty/"]);
  assert.deepEqual((await blob.list()).blobs.map((b) => b.pathname), ["notes/hello.txt"]);
  await blob.del(hello.url);

  const got = await blob.get(over.url, { access: "public" });
  assert.equal(got, null);
});

test("files are served as Vercel serves them, and never run script here", async () => {
  const page = await blob.put("pages/a.html", "<script>alert(1)</script>", { access: "public" });
  const answer = await fetch(page.url);
  assert.equal(answer.headers.get("content-type"), "text/html");
  assert.match(answer.headers.get("content-disposition"), /^attachment/);
  assert.match(answer.headers.get("content-security-policy"), /^sandbox/);
  assert.equal(answer.headers.get("x-content-type-options"), "nosniff");
  await answer.text();
  const svg = await blob.put("pages/a.svg", "<svg xmlns='http://www.w3.org/2000/svg'><script>alert(1)</script></svg>", { access: "public" });
  const image = await fetch(svg.url);
  assert.match(image.headers.get("content-disposition"), /^inline/);
  assert.match(image.headers.get("content-security-policy"), /^sandbox/);
  await image.text();
  const ranged = await fetch(page.url, { headers: { range: "bytes=1-6" } });
  assert.equal(ranged.status, 206);
  assert.equal(await ranged.text(), "script");
  const etag = (await blob.head(page.url)).etag;
  assert.equal((await fetch(page.url, { headers: { "if-none-match": etag } })).status, 304);
  const download = await fetch(`${svg.url}?download=1`);
  assert.match(download.headers.get("content-disposition"), /^attachment/);
  await download.text();
  assert.equal((await fetch(`https://${HOST}/${store}/pages/none.txt`)).status, 404);
  assert.equal((await fetch(`https://${HOST}/nostore0000/pages/a.html`)).status, 404);
  await blob.del([page.url, svg.url]);
});

test("multipart: put({ multipart: true }) and the manual calls", async () => {
  const big = Buffer.alloc(20 * 1024 * 1024 + 17, 5);
  const one = await blob.put("big/one.bin", big, { access: "public", multipart: true });
  assert.equal((await blob.head(one.url)).size, big.byteLength);
  const upload = await blob.createMultipartUpload("big/two.bin", { access: "public" });
  const p1 = await blob.uploadPart("big/two.bin", Buffer.alloc(5 * 1024 * 1024, 1), { access: "public", key: upload.key, uploadId: upload.uploadId, partNumber: 1 });
  const p2 = await blob.uploadPart("big/two.bin", "end", { access: "public", key: upload.key, uploadId: upload.uploadId, partNumber: 2 });
  const two = await blob.completeMultipartUpload("big/two.bin", [p1, p2], { access: "public", key: upload.key, uploadId: upload.uploadId });
  assert.equal((await blob.head(two.url)).size, 5 * 1024 * 1024 + 3);
  // A stream of unknown length past a part: sent in parts by the router.
  const chunks = Array.from({ length: 10 }, (_, i) => Buffer.alloc(1024 * 1024, i));
  const streamed = await blob.put("big/stream.bin", Readable.from(chunks), { access: "public" });
  assert.equal((await blob.head(streamed.url)).size, 10 * 1024 * 1024);
  await blob.del([one.url, two.url, streamed.url]);
});

test("a private store: get with the token, nothing without", async () => {
  const secret = await blob.put("keys/a.txt", "private!", { access: "private", token: privateToken });
  assert.equal(secret.url, fileUrl(privateStore, "keys/a.txt"));
  assert.equal((await fetch(secret.url)).status, 403);
  assert.equal((await fetch(secret.url, { headers: { authorization: `Bearer ${token}` } })).status, 403, "another store's token");
  const got = await blob.get(secret.url, { access: "private", token: privateToken });
  assert.ok(got && got.statusCode === 200);
  assert.equal(got.headers.get("cache-control").split(",")[0], "private");
  assert.equal(await new Response(got.stream).text(), "private!");
  const again = await blob.get(secret.url, { access: "private", token: privateToken, ifNoneMatch: got.blob.etag });
  assert.equal(again?.statusCode, 304);
  await assert.rejects(blob.put("keys/b.txt", "x", { access: "public", token: privateToken }), /private/);
  // A token reads only its own store's files.
  await assert.rejects(blob.head(secret.url, { token }), blob.BlobNotFoundError);
  await blob.del(secret.url, { token }); // another store's file: nothing happens, as on Vercel
  assert.equal((await blob.head(secret.url, { token: privateToken })).size, 8);
  await blob.del(secret.url, { token: privateToken });
});

test("client uploads: upload() through the app's handleUpload", async () => {
  const uploaded = await client.upload("client/note.txt", "from the browser", { access: "public", handleUploadUrl: "https://app.test/api/upload" });
  assert.equal(uploaded.pathname, "client/note.txt");
  assert.equal(await (await fetch(uploaded.url)).text(), "from the browser");
  await assert.rejects(client.upload("client/pic.png", "png", { access: "public", handleUploadUrl: "https://app.test/api/upload", contentType: "image/png" }), blob.BlobContentTypeNotAllowedError);

  const t = await client.generateClientTokenFromReadWriteToken({ pathname: "client/direct.txt", maximumSizeInBytes: 4 });
  await assert.rejects(client.put("client/direct.txt", "too long", { access: "public", token: t }), blob.BlobFileTooLargeError);
  assert.equal((await client.put("client/direct.txt", "fits", { access: "public", token: t })).pathname, "client/direct.txt");
  await assert.rejects(client.put("client/other.txt", "x", { access: "public", token: t }), blob.BlobPathnameMismatchError);
  // Its holder can't overwrite what the token didn't let it: neither by asking nor on a condition.
  const { etag } = await blob.head(fileUrl(store, "client/direct.txt"));
  for (const asked of [{ "x-allow-overwrite": "1" }, { "x-if-match": etag }, { "x-add-random-suffix": "0", "x-allow-overwrite": "1", "x-cache-control-max-age": "1" }]) {
    const sent = await fetch(`${API}/?pathname=client/direct.txt`, { method: "PUT", headers: { authorization: `Bearer ${t}`, "x-api-version": "13", ...asked }, body: "gone" });
    assert.ok(sent.status >= 400, JSON.stringify(asked));
    await sent.text();
  }
  assert.equal(await (await fetch(`${fileUrl(store, "client/direct.txt")}?v=${Date.now()}`)).text(), "fits");
  // A client token uploads only: it can't list or delete.
  await assert.rejects(blob.list({ token: t }));
  const expired = await client.generateClientTokenFromReadWriteToken({ pathname: "client/late.txt", validUntil: Date.now() - 1000 });
  await assert.rejects(client.put("client/late.txt", "x", { access: "public", token: expired }));
  // A visitor with an image-only token sends a page as a list of types: a browser would read the
  // last one, so no list is a type at all.
  const images = await client.generateClientTokenFromReadWriteToken({ pathname: "client/avatar.png", allowedContentTypes: ["image/png", "image/*"] });
  for (const type of ["image/png;,text/html", "image/png, text/html", "image/png;,image/svg+xml"]) {
    const sent = await fetch(`${API}/?pathname=client/avatar.png`, { method: "PUT", headers: { authorization: `Bearer ${images}`, "x-api-version": "13", "x-content-type": type }, body: "<script>alert(1)</script>" });
    assert.equal(sent.status, 400, type);
    await sent.text();
  }
  assert.equal((await fetch(fileUrl(store, "client/avatar.png"))).status, 404);
  // A type with a charset is kept as one type, and served so.
  const note = await blob.put("client/charset.txt", "hi", { access: "public", contentType: "Text/Plain; Charset=UTF-8; x=1" });
  const served = await fetch(note.url);
  assert.equal(served.headers.get("content-type"), "text/plain; charset=utf-8");
  assert.equal(served.headers.get("content-security-policy"), null, "plain text runs nothing");
  await served.text();
  await blob.del([uploaded.url, fileUrl(store, "client/direct.txt"), note.url]);
});

test("ttlDays and setTtl", async () => {
  const made = await blob.put("ttl/a.txt", "short-lived", { access: "public", ttlDays: 2 });
  assert.ok(made.expiresAt instanceof Date && made.expiresAt.getTime() > Date.now() + 86_400_000);
  assert.equal((await blob.head(made.url)).expiresAt?.toISOString(), made.expiresAt.toISOString());
  // The SDK's list() leaves expiresAt out; the API sends it.
  const listed = await (await fetch(`${API}?prefix=ttl/`, { headers: { authorization: `Bearer ${token}`, "x-api-version": "12" } })).json();
  assert.equal(listed.blobs.find((b) => b.pathname === "ttl/a.txt")?.expiresAt, made.expiresAt.toISOString());
  assert.deepEqual(await blob.setTtl(made.url, { ttlDays: null }), { url: made.url, pathname: "ttl/a.txt", ttlDays: null });
  assert.equal((await blob.head(made.url)).expiresAt, undefined);
  const batch = await blob.setTtl([made.url, "ttl/none.txt"], { ttlDays: 7 });
  assert.deepEqual(batch[0], { url: made.url, pathname: "ttl/a.txt", ttlDays: 7 });
  assert.ok("error" in batch[1] && batch[1].error.code === "not_found");
  await assert.rejects(blob.setTtl("ttl/none.txt", { ttlDays: 1 }), blob.BlobNotFoundError);
  const copied = await blob.copy(made.url, "ttl/b.txt", { access: "public", ttlDays: 1 });
  assert.ok(copied.expiresAt instanceof Date);
  await blob.del([made.url, copied.url]);
});

test("presigned URLs: issueSignedToken, presignUrl for get, head, put and delete", async () => {
  const secret = await blob.put("docs/report.txt", "for your eyes", { access: "private", token: privateToken });
  const signed = await blob.issueSignedToken({ token: privateToken, operations: ["get", "head", "put", "delete"] });
  assert.ok(signed.validUntil > Date.now() && signed.validUntil <= Date.now() + 3_600_000);
  // get: the file's URL (a pathname builds Vercel's host), no token.
  const { presignedUrl } = await blob.presignUrl(signed, { operation: "get", pathname: secret.url, access: "private" });
  assert.equal(await (await fetch(presignedUrl)).text(), "for your eyes");
  assert.equal((await fetch(presignedUrl, { method: "HEAD" })).status, 200);
  assert.equal((await fetch(secret.url)).status, 403);
  const tampered = new URL(presignedUrl);
  tampered.searchParams.set("vercel-blob-signature", `x${tampered.searchParams.get("vercel-blob-signature")}`);
  assert.equal((await fetch(tampered)).status, 403);
  // A URL for another file doesn't open this one.
  const other = await blob.presignUrl(signed, { operation: "get", pathname: fileUrl(privateStore, "docs/other.txt"), access: "private" });
  assert.equal((await fetch(new URL(`/${privateStore}/docs/report.txt${new URL(other.presignedUrl).search}`, secret.url))).status, 403);
  // A scoped delegation with a pathname: the SDK builds Vercel's host; here the same query works
  // on the file's own URL.
  const scoped = await blob.issueSignedToken({ token: privateToken, pathname: "docs/report.txt", operations: ["head"] });
  const viaVercel = new URL((await blob.presignUrl(scoped, { operation: "head", pathname: "docs/report.txt", access: "private" })).presignedUrl);
  assert.equal(viaVercel.host, `${privateStore}.private.blob.vercel-storage.com`);
  assert.equal((await fetch(new URL(`/${privateStore}${viaVercel.pathname}${viaVercel.search}`, secret.url), { method: "HEAD" })).status, 200);
  assert.equal((await fetch(new URL(`/${privateStore}${viaVercel.pathname}${viaVercel.search}`, secret.url))).status, 403);
  // A URL that expired.
  const short = await blob.presignUrl(signed, { operation: "get", pathname: secret.url, access: "private", validUntil: Date.now() + 30 });
  await new Promise((r) => setTimeout(r, 60));
  assert.equal((await fetch(short.presignedUrl)).status, 403);

  // put: within its constraints, no token.
  const up = await blob.presignUrl(signed, { operation: "put", pathname: "up/note.txt", maximumSizeInBytes: 8, allowedContentTypes: ["text/plain"], ttlDays: 3, access: "private" });
  const sent = await fetch(up.presignedUrl, { method: "PUT", headers: { "x-content-type": "text/plain" }, body: "fits" });
  assert.equal(sent.status, 200);
  const written = await sent.json();
  assert.equal(written.pathname, "up/note.txt");
  assert.ok(written.expiresAt);
  assert.equal((await fetch(up.presignedUrl, { method: "PUT", headers: { "x-content-type": "text/plain" }, body: "much too long" })).status, 400);
  // Not over what it wrote: the URL didn't allow it, whatever its holder asks.
  const again = await fetch(up.presignedUrl, { method: "PUT", headers: { "x-content-type": "text/plain", "x-allow-overwrite": "1" }, body: "again" });
  assert.ok(again.status >= 400);
  await again.text();
  assert.equal((await fetch(up.presignedUrl, { method: "PUT", headers: { "x-content-type": "image/png" }, body: "png" })).status, 400);
  // A put URL can't list, read or delete.
  assert.equal((await fetch(up.presignedUrl.replace("/_api/?", "/_api?"), { method: "GET" })).status, 403);
  assert.equal((await fetch(up.presignedUrl, { method: "DELETE" })).status, 403);

  // delete.
  const gone = await blob.presignUrl(signed, { operation: "delete", pathname: "up/note.txt", access: "private" });
  assert.equal((await fetch(gone.presignedUrl, { method: "DELETE" })).status, 200);
  assert.equal((await blob.list({ token: privateToken, prefix: "up/" })).blobs.length, 0);
  await blob.del(secret.url, { token: privateToken });
});

test("presigned uploads from the browser: uploadPresigned through handleUploadPresigned", async () => {
  const uploaded = await client.uploadPresigned("presigned/note.txt", "via a presigned URL", { access: "public", handleUploadUrl: "https://app.test/api/upload-presigned" });
  assert.equal(uploaded.pathname, "presigned/note.txt");
  assert.equal(await (await fetch(uploaded.url)).text(), "via a presigned URL");
  await assert.rejects(client.uploadPresigned("presigned/pic.png", "png", { access: "public", handleUploadUrl: "https://app.test/api/upload-presigned", contentType: "image/png" }));
  await blob.del(uploaded.url);
});

test("optimizeImage: put, putImage and putFromUrl", async () => {
  const source = await blob.put("img/source.png", PNG, { access: "public", contentType: "image/png", allowOverwrite: true });
  const one = await blob.put("img/a.png", new Blob([PNG], { type: "image/png" }), { access: "public", optimizeImage: { width: 200, format: "webp" } });
  assert.equal(one.contentType, "image/webp");
  const two = await blob.putImage("img/b.png", new Blob([PNG], { type: "image/png" }), { access: "public", optimizeImage: { width: 100 } });
  const three = await blob.putImage("img/c.png", new URL(source.url), { access: "public", optimizeImage: { width: 50 } });
  const four = await blob.putFromUrl("img/d.png", source.url, { access: "public", optimizeImage: { width: 40 }, ttlDays: 1 });
  assert.ok(four.expiresAt instanceof Date);
  if (!LIVE) {
    // The stand-in optimizer answers with what it was asked.
    assert.equal(await (await fetch(one.url)).text(), `webp 200 ${PNG.byteLength}`);
    assert.equal(await (await fetch(two.url)).text(), `webp 100 ${PNG.byteLength}`);
    assert.equal(await (await fetch(three.url)).text(), `webp 50 ${source.url}`);
  }
  if (process.env.FILES_S3) {
    // The optimizer kept each at `images/files.<store>/...`: the store's own file is the only copy left.
    const left = await (await fetch(`${process.env.FILES_S3}/${process.env.FILES_BUCKET}?list-type=2&prefix=images/`)).text();
    assert.match(left, /<KeyCount>0<\/KeyCount>/);
  }
  await blob.del([source.url, one.url, two.url, three.url, four.url]);
});

test("a token that isn't the store's, or isn't a token, is refused", async () => {
  const forged = `${token.slice(0, -1)}${token.endsWith("0") ? "1" : "0"}`;
  await assert.rejects(blob.put("x.txt", "x", { access: "public", token: forged }), blob.BlobAccessError);
  await assert.rejects(blob.list({ token: "vercel_blob_rw_nostore0000_tok00001aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" }), blob.BlobStoreNotFoundError);
  const answer = await fetch(`${API}/_stats`, { headers: { authorization: `Bearer ${token}` } });
  assert.equal(answer.status, 403, "control's calls aren't an app's");
});

test("the daily run deletes expired files, and only those", { skip: LIVE || !process.env.FILES_S3 }, async () => {
  // Written straight to the bucket as the router writes them, a day ago, with markers due.
  const s3 = `${process.env.FILES_S3}/${process.env.FILES_BUCKET}`;
  const at = Date.now() - 86_400_000;
  const object = (pathname, expires) =>
    fetch(`${s3}/files/${store}/${pathname}`, { method: "PUT", headers: { "content-type": "text/plain", "x-amz-meta-max-age": "60", ...(expires && { "x-amz-meta-expires-at": String(expires), "x-amz-meta-ttl-days": "1" }) }, body: pathname });
  const marker = (pathname) => fetch(`${s3}/files/_ttl/${store}/${String(at).padStart(15, "0")}/${pathname}`, { method: "PUT", body: "" });
  for (const r of [await object("exp/gone.txt", at), await marker("exp/gone.txt"), await object("exp/again.txt"), await marker("exp/again.txt")]) assert.equal(r.status, 200);
  assert.equal((await fetch(fileUrl(store, "exp/gone.txt"))).status, 404, "expired: gone before the run");
  const control = rwToken(process.env.FILES_TOKEN_KEY, store, "control0");
  const asked = await fetch(`${API}/_expire`, { method: "POST", headers: { authorization: `Bearer ${control}` } });
  assert.deepEqual(await asked.json(), { deleted: 1, more: false });
  assert.equal((await fetch(`${s3}/files/${store}/exp/gone.txt`, { method: "HEAD" })).status, 404);
  // Written again without that expiry: stays; its old marker goes.
  assert.equal(await (await fetch(fileUrl(store, "exp/again.txt"))).text(), "exp/again.txt");
  assert.equal((await fetch(`${s3}/files/_ttl/${store}/${String(at).padStart(15, "0")}/exp/again.txt`, { method: "HEAD" })).status, 404);
  assert.equal((await fetch(`${API}/_expire`, { method: "POST", headers: { authorization: `Bearer ${token}` } })).status, 403, "control's alone");
  await blob.del(fileUrl(store, "exp/again.txt"));
});

test("Edge Config: the SDK reads a store at the storage host", { skip: !process.env.EDGE_CONFIG }, async () => {
  const { createClient } = await import("@vercel/edge-config");
  const config = createClient(process.env.EDGE_CONFIG);
  assert.equal(await config.get("flag"), true);
  assert.equal(await config.get("greeting"), "hello");
  assert.equal(await config.has("nope"), false);
  assert.deepEqual(await config.getAll(), { flag: true, greeting: "hello" });
  assert.match(await config.digest(), /^[0-9a-f]+$/);
  const bad = createClient(process.env.EDGE_CONFIG.replace(/token=[^&]+/, "token=00000000-0000-0000-0000-000000000000"));
  await assert.rejects(bad.get("flag"));
});
