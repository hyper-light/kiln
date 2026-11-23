// Captures the request lines and headers Node's fetch sends for the shapes t3code's Effect client builds.
// Effect's Headers lowercases keys; trace headers are set last, at execute time.
import http from "node:http";

const seen = [];
const server = http.createServer((req, res) => {
  seen.push({ method: req.method, url: req.url, httpVersion: req.httpVersion, rawHeaders: req.rawHeaders });
  req.resume();
  req.on("end", () => { res.writeHead(200, { "content-type": "application/json" }); res.end("{}"); });
});
await new Promise((r) => server.listen(0, "127.0.0.1", r));
const base = `http://127.0.0.1:${server.address().port}`;
const trace = { b3: "0123456789abcdef0123456789abcdef-0123456789abcdef-1-fedcba9876543210", traceparent: "00-0123456789abcdef0123456789abcdef-0123456789abcdef-01" };

await fetch(`${base}/v1internal:retrieveUserQuotaSummary`, {
  method: "POST", redirect: "manual",
  headers: { authorization: "Bearer TOKEN", "user-agent": "UA-SET", "content-type": "application/json", ...trace },
  body: "{}",
});
await fetch(`${base}/oauth2/v2/userinfo`, { method: "GET", redirect: "manual", headers: { authorization: "Bearer TOKEN", ...trace } });
await fetch(`${base}/manifests/linux_amd64.json`, { method: "GET", headers: { ...trace } });
server.close();
console.log(JSON.stringify({ node: process.version, seen }, null, 1));
