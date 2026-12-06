#!/usr/bin/env node
// Smoke test for the docker test server: status, capabilities, WebDAV listing
// of the seeded files, and a real notify_push round trip (upload a file and
// expect a push notification). Needs Node 22+ (global fetch and WebSocket).
//
//   node docker/smoke-test.mjs [base-url]

const BASE = (process.argv[2] ?? process.env.NC_URL ?? "http://localhost:8080").replace(/\/$/, "");
const USER = "alice";
const PASS = "bettersync-alice-dev"; // test credential, see docker/README.md
const AUTH = "Basic " + Buffer.from(`${USER}:${PASS}`).toString("base64");
const DAV = `${BASE}/remote.php/dav/files/${USER}`;

let failures = 0;
function check(name, ok, detail = "") {
  console.log(`${ok ? "ok  " : "FAIL"} ${name}${detail ? ` — ${detail}` : ""}`);
  if (!ok) failures++;
}

async function req(method, url, { headers = {}, body } = {}) {
  return fetch(url, { method, headers: { Authorization: AUTH, ...headers }, body });
}

// 1. Server status
const status = await (await fetch(`${BASE}/status.php`)).json();
check("server installed", status.installed === true, `Nextcloud ${status.versionstring}`);
check("not in maintenance", status.maintenance === false);

// 2. Capabilities
const capsRes = await req("GET", `${BASE}/ocs/v2.php/cloud/capabilities?format=json`, {
  headers: { "OCS-APIRequest": "true" },
});
const caps = (await capsRes.json()).ocs.data.capabilities;
check("dav chunking v2", Number.parseFloat(caps.dav?.chunking ?? "0") >= 1, `chunking=${caps.dav?.chunking}`);
check("dav bulk upload", Boolean(caps.dav?.bulkupload), `bulkupload=${caps.dav?.bulkupload}`);
const wsUrl = caps.notify_push?.endpoints?.websocket;
check("notify_push advertised", Boolean(wsUrl), wsUrl ?? "missing from capabilities");

// 3. WebDAV listing of the seeded files
const propfind = await req("PROPFIND", `${DAV}/`, {
  headers: { Depth: "1", "Content-Type": "application/xml" },
  body: `<?xml version="1.0"?>
<d:propfind xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns">
  <d:prop><d:getetag/><oc:fileid/><oc:permissions/><oc:size/></d:prop>
</d:propfind>`,
});
const listing = await propfind.text();
check("PROPFIND root", propfind.status === 207, `HTTP ${propfind.status}`);
for (const name of ["Documents", "Photos", "Nested", "Unicode", "Spaces%20and%20(parens)"]) {
  check(`seeded folder ${decodeURIComponent(name)}`, listing.includes(`/files/${USER}/${name}/`));
}

// 4. notify_push round trip
if (wsUrl) {
  const pushed = await new Promise((resolve) => {
    const ws = new WebSocket(wsUrl);
    const timer = setTimeout(() => {
      ws.close();
      resolve({ ok: false, why: "no notify_file within 15 s" });
    }, 15000);
    ws.addEventListener("open", () => {
      ws.send(USER);
      ws.send(PASS);
    });
    ws.addEventListener("error", () => {
      clearTimeout(timer);
      resolve({ ok: false, why: `cannot connect to ${wsUrl}` });
    });
    ws.addEventListener("message", async (ev) => {
      const msg = String(ev.data);
      if (msg === "authenticated") {
        const put = await req("PUT", `${DAV}/smoke-test-${Date.now()}.txt`, { body: "push me\n" });
        if (put.status >= 300) {
          clearTimeout(timer);
          ws.close();
          resolve({ ok: false, why: `upload failed: HTTP ${put.status}` });
        }
      } else if (msg.startsWith("err")) {
        clearTimeout(timer);
        ws.close();
        resolve({ ok: false, why: `push server: ${msg}` });
      } else if (msg.startsWith("notify_file")) {
        clearTimeout(timer);
        ws.close();
        resolve({ ok: true, why: msg });
      }
    });
  });
  check("notify_push delivers file change", pushed.ok, pushed.why);
}

// Clean up uploaded smoke files
const after = await (await req("PROPFIND", `${DAV}/`, { headers: { Depth: "1" } })).text();
for (const m of after.matchAll(/<d:href>([^<]*smoke-test-\d+\.txt)<\/d:href>/g)) {
  await req("DELETE", `${BASE}${m[1]}`);
}

console.log(failures ? `\n${failures} check(s) failed` : "\nall checks passed");
process.exit(failures ? 1 : 0);
