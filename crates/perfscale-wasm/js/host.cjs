// perfscale-wasm Node host bridge — installs `globalThis.__perfscaleHost`,
// the seam the wasm engine reaches for everything `fetch`/`WebSocket` alone
// cannot do in Node (and WebContainers):
//
//   files       readFile/writeFile/appendFile/removeFile/stat → node:fs
//   insecure    `insecure: true` HTTP steps → node:http(s) with
//               rejectUnauthorized: false (fetch has no per-request switch)
//   websockets  createWebSocket → the `ws` npm package when installed:
//               ping/pong, handshake headers, skipTLSVerify. Without it the
//               engine falls back to the global WebSocket (no ping).
//
// `cli.cjs` requires this before loading the engine; embedders call
// `require("./host.cjs").install()` themselves.
"use strict";
const fs = require("fs");
const http = require("http");
const https = require("https");
const { Readable } = require("stream");

// The engine tags requests of `insecure: true` steps with this header — but
// only when the host advertises `insecureFetch` — and the fetch wrapper below
// strips it, so it never reaches the target.
const INSECURE_HEADER = "x-perfscale-insecure";

// Used only for requests of steps that opt in with `insecure: true` (testing
// targets with self-signed certs, like k6's insecureSkipTLSVerify); every
// other request keeps the host fetch with full verification.
const insecureAgents = {
  "http:": new http.Agent({ keepAlive: true }),
  // codeql[js/disabling-certificate-validation] — deliberate, per-step opt-in (see above).
  "https:": new https.Agent({ keepAlive: true, rejectUnauthorized: false }),
};

function headersToObject(h) {
  const out = {};
  if (!h) return out;
  if (typeof h.forEach === "function") h.forEach((v, k) => (out[k] = v));
  else Object.assign(out, h);
  return out;
}

// Minimal fetch over node:http(s) for the insecure path: method, headers,
// string/bytes body, streamed response; follows up to 10 redirects like the
// native engine's client.
async function insecureFetch(input, init = {}, hops = 0) {
  // reqwest's fetch backend passes a Request and no init: method, headers
  // and body all live on the Request.
  const req = input instanceof Request ? input : null;
  const url = new URL(req ? req.url : String(input));
  const method = (init.method || (req && req.method) || "GET").toUpperCase();
  const headers = headersToObject(init.headers || (req && req.headers));
  for (const k of Object.keys(headers)) {
    if (k.toLowerCase() === INSECURE_HEADER) delete headers[k];
  }
  let body = init.body;
  if (body == null && req && req.body && method !== "GET" && method !== "HEAD") {
    body = new Uint8Array(await req.arrayBuffer());
  }
  const signal = init.signal || (req && req.signal);
  return new Promise((resolve, reject) => {
    const lib = url.protocol === "https:" ? https : http;
    const r = lib.request(
      url,
      { method, headers, agent: insecureAgents[url.protocol] },
      (res) => {
        const loc = res.headers.location;
        if (res.statusCode >= 300 && res.statusCode < 400 && loc && hops < 10) {
          res.resume();
          const next = new URL(loc, url);
          const keep = res.statusCode === 307 || res.statusCode === 308;
          resolve(
            insecureFetch(
              next.href,
              { method: keep ? method : "GET", headers, body: keep ? body : undefined },
              hops + 1,
            ),
          );
          return;
        }
        const h = new Headers();
        for (const [k, v] of Object.entries(res.headers)) {
          if (Array.isArray(v)) v.forEach((x) => h.append(k, x));
          else if (v != null) h.set(k, String(v));
        }
        const nobody = method === "HEAD" || res.statusCode === 204 || res.statusCode === 304;
        const resp = new Response(nobody ? null : Readable.toWeb(res), {
          status: res.statusCode,
          statusText: res.statusMessage,
          headers: h,
        });
        // A constructed Response has url "" — reqwest's fetch backend parses
        // it (`Response::url`) and aborts on an empty one.
        Object.defineProperty(resp, "url", { value: url.href });
        resolve(resp);
      },
    );
    r.on("error", reject);
    if (signal) signal.addEventListener("abort", () => r.destroy(new Error("aborted")));
    if (body == null) r.end();
    else if (typeof body === "string" || body instanceof Uint8Array) r.end(body);
    else if (body instanceof ArrayBuffer) r.end(Buffer.from(body));
    else r.end(String(body));
  });
}

function isInsecure(input, init) {
  const h = (init && init.headers) || (input instanceof Request ? input.headers : null);
  if (!h) return false;
  if (typeof h.get === "function") return h.get(INSECURE_HEADER) != null;
  return Object.keys(h).some((k) => k.toLowerCase() === INSECURE_HEADER);
}

function loadWs() {
  try {
    return require("ws");
  } catch {
    return null;
  }
}

// WebSocket factory with the browser event surface (onopen/onmessage/
// onclose/onerror, binaryType, protocol, send, close) plus `ping(bytes)` and
// an `onpong` handler — normalized from the `ws` package's EventEmitter.
function makeCreateWebSocket(WS) {
  return (url, { protocols = [], headers = {}, insecure = false } = {}) => {
    const sock = new WS(url, protocols.length ? protocols : undefined, {
      headers,
      rejectUnauthorized: !insecure,
    });
    sock.on("pong", (data) => {
      if (typeof sock.onpong === "function") sock.onpong({ data: new Uint8Array(data) });
    });
    return sock;
  };
}

function install(target = globalThis) {
  const WS = loadWs();
  const nativeFetch = target.fetch.bind(target);
  target.fetch = (input, init) =>
    isInsecure(input, init) ? insecureFetch(input, init) : nativeFetch(input, init);
  target.__perfscaleHost = {
    readFile: (p) => new Uint8Array(fs.readFileSync(p)),
    writeFile: (p, bytes) => fs.writeFileSync(p, bytes),
    appendFile: (p, bytes) => fs.appendFileSync(p, bytes),
    removeFile: (p) => fs.unlinkSync(p),
    stat: (p) => {
      const s = fs.statSync(p);
      return { size: s.size, mtimeMs: s.mtimeMs };
    },
    insecureFetch: true,
    insecureHeader: INSECURE_HEADER,
    ...(WS ? { createWebSocket: makeCreateWebSocket(WS) } : {}),
  };
  return target.__perfscaleHost;
}

module.exports = { install, INSECURE_HEADER };
