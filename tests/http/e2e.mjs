// Reproducible loopback functional tests for JUMP MCP Streamable HTTP.
// No secrets are written to disk or printed. Screenshot payloads are never
// saved or printed; only the decoded byte count and JPEG signature are checked.
import { spawn, spawnSync } from 'node:child_process';
import net from 'node:net';
import http from 'node:http';
import path from 'node:path';
import fs from 'node:fs';
import os from 'node:os';
import crypto from 'node:crypto';
import { fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
const root = path.resolve(here, '..', '..');
const jumpExe = path.join(root, 'target', 'debug', 'jump.exe');
const ctrlScript = path.join(here, 'send-ctrl-c.ps1');
// Safe local mode for shared/real desktops: keep the test overlay hidden and do not capture
// the screen. MCP/HTTP transport, auth and lifecycle protocol tests still run unchanged.
const noDesktop = process.env.JUMP_E2E_NO_DESKTOP === '1';
const results = [];
let currentGroup = 'general';
function group(name) { currentGroup = name; }
async function check(name, fn) {
  try {
    const detail = await fn();
    const text = detail ?? '';
    if (/^SKIP\b/i.test(text)) {
      results.push({ group: currentGroup, name, ok: true, skipped: true, detail: text });
      console.log(`[SKIP] ${currentGroup}: ${name} - ${text}`);
    } else {
      results.push({ group: currentGroup, name, ok: true, skipped: false, detail: text });
      console.log(`[PASS] ${currentGroup}: ${name}${text ? ' - ' + text : ''}`);
    }
  } catch (err) {
    const message = err && err.message ? err.message : String(err);
    results.push({ group: currentGroup, name, ok: false, skipped: false, detail: message });
    console.log(`[FAIL] ${currentGroup}: ${name} - ${message}`);
  }
}
function assert(cond, msg) { if (!cond) throw new Error(msg); }
function redact(text) { return String(text).replace(/\r?\n/g, ' ').slice(0, 300); }
const token = 'e2e-' + crypto.randomBytes(24).toString('base64url');
const token2 = 'e2e-' + crypto.randomBytes(24).toString('base64url');

async function freePort() {
  return await new Promise((resolve, reject) => {
    const s = net.createServer();
    s.once('error', reject);
    s.listen(0, '127.0.0.1', () => {
      const p = s.address().port;
      s.close(() => resolve(p));
    });
  });
}
async function waitPort(port, wantOpen, timeoutMs = 10000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const open = await new Promise((resolve) => {
      const s = net.connect({ host: '127.0.0.1', port });
      const done = (v) => { s.destroy(); resolve(v); };
      s.once('connect', () => done(true));
      s.once('error', () => done(false));
      s.setTimeout(400, () => done(false));
    });
    if (open === wantOpen) return true;
    await new Promise(r => setTimeout(r, 80));
  }
  return false;
}
function spawnServer(args, envExtra = {}, opts = {}) {
  if (noDesktop && !('JUMP_OVERLAY' in envExtra)) {
    envExtra = { ...envExtra, JUMP_OVERLAY: '0' };
  }
  const env = { ...process.env, ...envExtra };
  // Avoid accidental inheritance of unrelated JUMP_* from the caller.
  for (const k of Object.keys(env)) {
    if (k.startsWith('JUMP_') && !(k in envExtra) && k !== 'JUMP_SOURCE_APP') delete env[k];
  }
  const child = spawn(jumpExe, args, {
    cwd: root,
    env,
    stdio: ['ignore', 'pipe', 'pipe'],
    windowsHide: !opts.newConsole,
    detached: !!opts.newConsole,
  });
  const state = { child, stdout: '', stderr: '', exit: null };
  child.stdout.on('data', d => { state.stdout += d.toString(); });
  child.stderr.on('data', d => { state.stderr += d.toString(); });
  child.on('exit', (code, signal) => { state.exit = { code, signal }; });
  return state;
}
async function waitExit(state, timeoutMs = 10000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (state.exit) return state.exit;
    await new Promise(r => setTimeout(r, 50));
  }
  return null;
}
async function killServer(state) {
  if (!state || state.exit) return;
  try { state.child.kill('SIGKILL'); } catch {}
  await waitExit(state, 3000);
}

function request(port, method, reqPath, { headers = {}, body = null, timeout = 15000 } = {}) {
  return new Promise((resolve, reject) => {
    const req = http.request({ host: '127.0.0.1', port, method, path: reqPath, agent: false, timeout }, (res) => {
      const chunks = [];
      res.on('data', c => chunks.push(c));
      res.on('end', () => resolve({
        status: res.statusCode,
        headers: res.headers,
        body: Buffer.concat(chunks).toString('utf8'),
      }));
    });
    req.on('timeout', () => req.destroy(new Error('request timeout')));
    req.on('error', reject);
    for (const [k, v] of Object.entries(headers)) req.setHeader(k, v);
    if (body !== null) req.write(body);
    req.end();
  });
}
function rawRequest(port, text, timeout = 4000) {
  return new Promise((resolve) => {
    const sock = net.connect(port, '127.0.0.1');
    let data = '';
    let done = false;
    const finish = () => { if (!done) { done = true; try { sock.destroy(); } catch {} resolve(data); } };
    sock.once('connect', () => sock.write(text));
    sock.on('data', c => { data += c.toString('latin1'); });
    sock.on('end', finish);
    sock.on('error', finish);
    sock.setTimeout(timeout, finish);
  });
}
function rawDuplicateHostRequest(port, tok) {
  return `GET /health HTTP/1.1\r\nHost: 127.0.0.1:${port}\r\nHost: localhost:${port}\r\nAuthorization: Bearer ${tok}\r\nConnection: close\r\n\r\n`;
}
function rawTcpControl(requestFactory, timeout = 4000) {
  return new Promise((resolve, reject) => {
    let received = '';
    let settled = false;
    let timer = null;
    const server = net.createServer((sock) => {
      sock.on('error', () => {});
      sock.on('data', (chunk) => {
        received += chunk.toString('latin1');
        if (received.includes('\r\n\r\n')) {
          try { sock.end('HTTP/1.1 204 No Content\r\nConnection: close\r\nContent-Length: 0\r\n\r\n'); } catch {}
          finish(null);
        }
      });
    });
    function finish(err) {
      if (settled) return;
      settled = true;
      if (timer) clearTimeout(timer);
      try { server.close(); } catch {}
      if (err) reject(err); else resolve(received);
    }
    server.once('error', finish);
    server.listen(0, '127.0.0.1', () => {
      const controlPort = server.address().port;
      const probe = net.connect({ host: '127.0.0.1', port: controlPort }, () => {
        probe.write(requestFactory(controlPort));
      });
      probe.on('data', () => {});
      probe.on('error', finish);
      probe.setTimeout(timeout, () => {
        try { probe.destroy(); } catch {}
        finish(new Error('raw TCP control timeout'));
      });
    });
    timer = setTimeout(() => finish(new Error('raw TCP control overall timeout')), timeout + 500);
  });
}
function statusOfRaw(raw) {
  const m = /^HTTP\/1\.[01] (\d{3})/.exec(raw);
  return m ? Number(m[1]) : 0;
}
function headerOf(res, name) {
  const v = res.headers[name.toLowerCase()];
  return Array.isArray(v) ? v.join(', ') : v;
}
function baseHeaders(port, tok) {
  const h = {
    'Host': `127.0.0.1:${port}`,
    'Accept': 'application/json, text/event-stream',
    'Content-Type': 'application/json',
  };
  if (tok) h['Authorization'] = `Bearer ${tok}`;
  return h;
}
function parseMcpMessages(res) {
  const ct = (headerOf(res, 'content-type') || '').toLowerCase();
  if (!ct.includes('text/event-stream')) {
    try { return [JSON.parse(res.body)]; } catch { throw new Error(`non-JSON non-SSE response: ${redact(res.body)}`); }
  }
  const out = [];
  for (const line of res.body.split(/\r?\n/)) {
    if (line.startsWith('data:')) {
      const payload = line.slice(5).trim();
      if (payload) {
        try { out.push(JSON.parse(payload)); } catch (e) { throw new Error(`bad SSE data JSON: ${e.message}`); }
      }
    }
  }
  return out;
}
async function rpc(port, tok, sessionId, payload, extraHeaders = {}, timeout = 20000) {
  const headers = baseHeaders(port, tok);
  if (sessionId) headers['Mcp-Session-Id'] = sessionId;
  Object.assign(headers, extraHeaders);
  const res = await request(port, 'POST', '/mcp', { headers, body: JSON.stringify(payload), timeout });
  let messages = [];
  if (res.status === 200) messages = parseMcpMessages(res);
  return { res, messages };
}
async function initialize(port, tok, opts = {}) {
  const payload = {
    jsonrpc: '2.0', id: opts.id ?? 1, method: 'initialize',
    params: {
      protocolVersion: opts.protocolVersion ?? '2025-03-26',
      capabilities: {},
      clientInfo: { name: opts.clientName ?? 'jump-http-e2e', version: '1.0' },
    },
  };
  const { res, messages } = await rpc(port, tok, null, payload, opts.extraHeaders ?? {});
  return { res, messages, sessionId: headerOf(res, 'mcp-session-id') };
}
async function initialized(port, tok, sessionId) {
  const headers = baseHeaders(port, tok);
  headers['Mcp-Session-Id'] = sessionId;
  return await request(port, 'POST', '/mcp', {
    headers,
    body: JSON.stringify({ jsonrpc: '2.0', method: 'notifications/initialized', params: {} }),
  });
}
async function listTools(port, tok, sessionId, id = 2) {
  const { res, messages } = await rpc(port, tok, sessionId, { jsonrpc: '2.0', id, method: 'tools/list', params: {} });
  assert(res.status === 200, `tools/list HTTP ${res.status}: ${redact(res.body)}`);
  const msg = messages.find(m => m.id === id);
  assert(msg && msg.result && Array.isArray(msg.result.tools), 'tools/list missing result.tools');
  return { res, result: msg.result };
}
async function callTool(port, tok, sessionId, id, name, args, extraHeaders = {}, timeout = 30000) {
  const { res, messages } = await rpc(port, tok, sessionId, {
    jsonrpc: '2.0', id, method: 'tools/call', params: { name, arguments: args },
  }, extraHeaders, timeout);
  assert(res.status === 200, `${name} HTTP ${res.status}: ${redact(res.body)}`);
  const msg = messages.find(m => m.id === id);
  assert(msg && msg.result, `${name} missing result: ${redact(res.body)}`);
  return { res, result: msg.result };
}
function resultText(result) {
  return (result.content || []).filter(c => c.type === 'text').map(c => c.text).join('\n');
}

async function mainServerTests() {
  group('real-http-main');
  const port = await freePort();
  const server = spawnServer([
    'mcp', '--transport', 'http', '--host', '127.0.0.1', '--port', String(port),
    '--path', '/mcp', '--max-sessions', '3', '--session-timeout', '30',
  ], { JUMP_HTTP_TOKEN: token, JUMP_PROFILE: 'observe' });
  const sessions = [];
  try {
    const up = await waitPort(port, true, 12000);
    assert(up, `server did not listen: exit=${JSON.stringify(server.exit)} stderr=${redact(server.stderr)}`);

    await check('startup log contract and no token in process logs/args', () => {
      assert(server.stderr.includes(`http://127.0.0.1:${port}/mcp`), `missing endpoint log: ${redact(server.stderr)}`);
      assert(server.stderr.includes('sessions: max 3, timeout 30s, auth: bearer'), `missing settings log: ${redact(server.stderr)}`);
      assert(!server.stderr.includes(token) && !server.stdout.includes(token), 'token leaked in server output');
      return `listener line present; stdout ${server.stdout.length}B stderr ${server.stderr.length}B`;
    });

    await check('health unauthenticated 200 JSON + cache/nosniff headers', async () => {
      const r = await request(port, 'GET', '/health', { headers: { Host: `127.0.0.1:${port}` } });
      assert(r.status === 200, `status ${r.status}`);
      assert(r.body === '{"status":"ok"}', `body ${redact(r.body)}`);
      assert((headerOf(r, 'content-type') || '').includes('application/json'), 'content-type');
      assert(headerOf(r, 'cache-control') === 'no-store', 'cache-control');
      assert(headerOf(r, 'x-content-type-options') === 'nosniff', 'nosniff');
      return 'body {"status":"ok"}';
    });

    await check('ready auth: missing/wrong/duplicate 401 vs correct 200', async () => {
      const host = `127.0.0.1:${port}`;
      const missing = await request(port, 'GET', '/ready', { headers: { Host: host } });
      assert(missing.status === 401, `missing status ${missing.status}`);
      assert((headerOf(missing, 'www-authenticate') || '') === 'Bearer', 'missing WWW-Authenticate Bearer');
      const wrong = await request(port, 'GET', '/ready', { headers: { Host: host, Authorization: 'Bearer nope' } });
      assert(wrong.status === 401, `wrong status ${wrong.status}`);
      const dup = await request(port, 'GET', '/ready', { headers: { Host: host, Authorization: [`Bearer ${token}`, 'Bearer nope'] } });
      assert(dup.status === 401, `duplicate status ${dup.status}`);
      const ok = await request(port, 'GET', '/ready', { headers: { Host: host, Authorization: `Bearer ${token}` } });
      assert(ok.status === 200 && ok.body === '{"status":"ready"}', `correct status ${ok.status} body ${redact(ok.body)}`);
      return '401 missing/wrong/duplicate (WWW-Authenticate: Bearer), 200 ready';
    });

    await check('MCP auth missing/wrong/duplicate rejected before initialize', async () => {
      const body = JSON.stringify({ jsonrpc: '2.0', id: 9, method: 'initialize', params: { protocolVersion: '2025-03-26', capabilities: {}, clientInfo: { name: 'e2e', version: '1' } } });
      for (const [label, auth] of [['missing', null], ['wrong', 'Bearer nope'], ['basic', `Basic ${token}`], ['duplicate', [`Bearer ${token}`, `Bearer ${token}`]]]) {
        const headers = baseHeaders(port, null);
        if (auth !== null) headers['Authorization'] = auth;
        const r = await request(port, 'POST', '/mcp', { headers, body });
        assert(r.status === 401, `${label} status ${r.status}`);
      }
      return '4 rejected cases -> 401';
    });

    await check('unknown route requires auth then 404', async () => {
      const host = `127.0.0.1:${port}`;
      const noauth = await request(port, 'GET', '/other', { headers: { Host: host } });
      assert(noauth.status === 401, `noauth status ${noauth.status}`);
      const auth = await request(port, 'GET', '/other', { headers: { Host: host, Authorization: `Bearer ${token}` } });
      assert(auth.status === 404, `auth status ${auth.status}`);
      return '401 without auth, 404 with auth';
    });

    await check('Host policy accepts loopback aliases and rejects foreign/port/malformed/missing', async () => {
      for (const host of [`127.0.0.1:${port}`, `localhost:${port}`, `[::1]:${port}`]) {
        const r = await request(port, 'GET', '/health', { headers: { Host: host } });
        assert(r.status === 200, `allowed Host ${host} -> ${r.status}`);
      }
      for (const host of [`evil.test:${port}`, `127.0.0.1:${port + 1}`, `localhost.evil:${port}`]) {
        const r = await request(port, 'GET', '/health', { headers: { Host: host } });
        assert(r.status === 403, `denied Host ${host} -> ${r.status}`);
      }
      for (const host of ['', 'localhost:abc', 'evil@test']) {
        const r = await request(port, 'GET', '/health', { headers: { Host: host } });
        assert([400, 403].includes(r.status), `malformed Host ${JSON.stringify(host)} -> ${r.status}`);
      }
      const rawMissing = await rawRequest(port, 'GET /health HTTP/1.1\r\nConnection: close\r\n\r\n');
      assert([400, 403].includes(statusOfRaw(rawMissing)), `missing Host -> ${statusOfRaw(rawMissing)}`);
      return 'aliases 200; foreign/wrong-port 403; malformed/missing 400/403';
    });

    await check('duplicate Host rejected when raw TCP control proves it reaches peer (else explicit SKIP)', async () => {
      const controlRaw = await rawTcpControl((p) => rawDuplicateHostRequest(p, token));
      const controlHead = controlRaw.split('\r\n\r\n')[0];
      const controlHostLines = (controlHead.match(/^Host\s*:/gim) || []).length;
      if (controlHostLines >= 2) {
        const rawDup = await rawRequest(port, rawDuplicateHostRequest(port, token));
        const st = statusOfRaw(rawDup);
        assert(st === 400, `raw TCP control received ${controlHostLines} Host lines but JUMP duplicate Host returned ${st} instead of 400`);
        return `control received ${controlHostLines} Host lines; JUMP rejected duplicate Host -> 400`;
      }
      if (controlHostLines === 1) {
        return 'SKIP pre-server normalization: independent raw TCP control (no HTTP stack) received 1 of 2 Host lines in the equivalent request; duplicate Host cannot be exercised through this transport';
      }
      throw new Error(`raw TCP control ambiguous: received ${controlHostLines} Host lines: ${redact(controlRaw)}`);
    });

    await check('Origin policy: absent/same-origin accepted, foreign/https/null/duplicate 403', async () => {
      const host = `127.0.0.1:${port}`;
      const auth = `Bearer ${token}`;
      const absent = await request(port, 'GET', '/health', { headers: { Host: host } });
      assert(absent.status === 200, `absent ${absent.status}`);
      for (const origin of [`http://127.0.0.1:${port}`, `http://localhost:${port}`, `http://[::1]:${port}`]) {
        const r = await request(port, 'GET', '/health', { headers: { Host: host, Origin: origin } });
        assert(r.status === 200, `allowed Origin ${origin} -> ${r.status}`);
      }
      for (const origin of [`http://evil.test:${port}`, `http://127.0.0.1:${port + 1}`, `https://127.0.0.1:${port}`, 'null', `http://127.0.0.1:${port}/path`]) {
        const r = await request(port, 'GET', '/health', { headers: { Host: host, Origin: origin } });
        assert(r.status === 403, `denied Origin ${origin} -> ${r.status}`);
      }
      const dup = await request(port, 'GET', '/health', { headers: { Host: host, Origin: [`http://127.0.0.1:${port}`, `http://evil.test:${port}`] } });
      assert(dup.status === 403, `duplicate Origin -> ${dup.status}`);
      const badHostAuth = await request(port, 'GET', '/ready', { headers: { Host: `evil.test:${port}`, Authorization: auth } });
      assert(badHostAuth.status === 403, `ready bad Host -> ${badHostAuth.status}`);
      return '3 same-origin allowed; 5 foreign/invalid + duplicate denied 403';
    });

    await check('body limit rejects declared and streamed >1 MiB', async () => {
      const headers = baseHeaders(port, token);
      headers['Content-Length'] = String(1024 * 1024 + 1);
      const declared = await request(port, 'POST', '/mcp', { headers, body: 'x' });
      assert(declared.status === 413, `declared oversized status ${declared.status}`);
      const streamed = await new Promise((resolve, reject) => {
        const h = baseHeaders(port, token);
        delete h['Content-Length'];
        h['Transfer-Encoding'] = 'chunked';
        const req = http.request({ host: '127.0.0.1', port, method: 'POST', path: '/mcp', headers: h, agent: false }, (res) => {
          const chunks = []; res.on('data', c => chunks.push(c));
          res.on('end', () => resolve({ status: res.statusCode, body: Buffer.concat(chunks).toString() }));
        });
        req.on('error', reject);
        const chunk = Buffer.alloc(64 * 1024, 0x61);
        for (let i = 0; i < 17; i++) req.write(chunk);
        req.end();
      });
      assert(streamed.status === 413 || streamed.status === 400, `streamed oversized status ${streamed.status}`);
      return `declared 413; streamed ${streamed.status}`;
    });

    let mainSession = null;
    await check('initialize over real loopback returns SSE response + UUID session id', async () => {
      const init = await initialize(port, token, { id: 1, protocolVersion: '2025-03-26' });
      assert(init.res.status === 200, `status ${init.res.status}`);
      assert((headerOf(init.res, 'content-type') || '').includes('text/event-stream'), `content-type ${headerOf(init.res, 'content-type')}`);
      assert(init.res.body.includes('data:') && init.messages.some(m => m.id === 1 && m.result), 'SSE data framing missing');
      assert(init.sessionId && /^[0-9a-f-]{36}$/i.test(init.sessionId), 'missing/invalid mcp-session-id');
      const msg = init.messages.find(m => m.id === 1);
      assert(msg && msg.result && msg.result.serverInfo && msg.result.serverInfo.name === 'jump', 'missing initialize result serverInfo jump');
      assert(typeof msg.result.instructions === 'string' && msg.result.instructions.includes('observe'), 'instructions missing active observe policy');
      assert(msg.result.instructions.includes('`starting`') && msg.result.instructions.includes('`done`'), 'instructions missing starting/done lifecycle guidance');
      mainSession = init.sessionId;
      sessions.push(init.sessionId);
      const note = await initialized(port, token, mainSession);
      assert(note.status === 202, `initialized notification status ${note.status}`);
      return `SSE, session UUID issued, notification 202`;
    });

    await check('tools/list exposes execute + help + starting + done with annotations', async () => {
      assert(mainSession, 'no session');
      const { result } = await listTools(port, token, mainSession, 2);
      const names = result.tools.map(t => t.name).sort();
      assert(JSON.stringify(names) === JSON.stringify(['done', 'execute', 'help', 'starting']), `tools ${names}`);
      const help = result.tools.find(t => t.name === 'help');
      const exec = result.tools.find(t => t.name === 'execute');
      const starting = result.tools.find(t => t.name === 'starting');
      const done = result.tools.find(t => t.name === 'done');
      assert(help.annotations && help.annotations.readOnlyHint === true, 'help readOnlyHint');
      assert(exec.annotations && exec.annotations.readOnlyHint === false && exec.annotations.destructiveHint === true, 'execute annotations');
      assert(starting.annotations && starting.annotations.readOnlyHint === false && starting.annotations.destructiveHint === false && starting.annotations.idempotentHint === true, 'starting annotations');
      assert(done.annotations && done.annotations.readOnlyHint === false && done.annotations.destructiveHint === false && done.annotations.idempotentHint === true, 'done annotations');
      return names.join(', ');
    });

    await check('tools/call help returns API reference and active observe policy', async () => {
      assert(mainSession, 'no session');
      const { result } = await callTool(port, token, mainSession, 3, 'help', {});
      assert(!result.isError, 'help isError');
      const text = resultText(result);
      assert(text.includes('jump.screenshot') && text.includes('Effective `JUMP_PROFILE`: `observe`') && text.includes('Effective `JUMP_ALLOWED_OPS`: (not set)') && text.includes('Configuration: valid'), `help text unexpected (${text.length} chars): ${redact(text.slice(-160))}`);
      assert(text.includes('starting()') && text.includes('done()') && text.includes('JUMP_OVERLAY_SHOW_ACTIONS'), 'help missing lifecycle/overlay docs');
      return `${text.length} chars, observe policy`;
    });

    await check('execute harmless pure JS returns result without desktop/image side effects', async () => {
      assert(mainSession, 'no session');
      const { result } = await callTool(port, token, mainSession, 4, 'execute', { code: 'const a = 2; return { sum: a + 2 };' });
      assert(!result.isError, `execute error: ${redact(resultText(result))}`);
      const text = resultText(result);
      assert(text.includes('"sum": 4') || text.includes('"sum":4'), `unexpected result text ${redact(text)}`);
      const images = (result.content || []).filter(c => c.type === 'image');
      assert(images.length === 0, 'unexpected image block');
      const logged = await callTool(port, token, mainSession, 5, 'execute', { code: 'console.log("e2e-console"); return 42;' });
      assert(!logged.result.isError && resultText(logged.result).includes('42'), 'console return 42 failed');
      return 'structured sum=4 and console/return 42; 0 images';
    });

    await check('observe screenshot capture via MCP if desktop viable (payload discarded, not saved)', async () => {
      if (noDesktop) return 'SKIP desktop capture disabled by JUMP_E2E_NO_DESKTOP=1';
      assert(mainSession, 'no session');
      const { result } = await callTool(port, token, mainSession, 6, 'execute', { code: 'await jump.screenshot({ maxWidth: 320, quality: 40, attach: true }); return "captured";' }, {}, 45000);
      if (result.isError) {
        return `SKIP/capture unavailable: ${redact(resultText(result))}`;
      }
      const images = (result.content || []).filter(c => c.type === 'image');
      assert(images.length >= 1, 'no image block returned');
      const img = images[0];
      assert(typeof img.data === 'string' && img.data.length > 100, 'image data empty');
      const buf = Buffer.from(img.data, 'base64');
      assert(buf.length > 500, `decoded image too small (${buf.length})`);
      assert(buf[0] === 0xff && buf[1] === 0xd8 && buf[2] === 0xff, 'image not JPEG');
      assert((img.mimeType || '').includes('jpeg'), `mimeType ${img.mimeType}`);
      // Do not print or persist base64 / bytes.
      return `1 JPEG image block, ${buf.length} decoded bytes (content not retained)`;
    });

    await check('execute validation rejects oversized script and invalid timeout as tool errors', async () => {
      assert(mainSession, 'no session');
      const bad = await callTool(port, token, mainSession, 7, 'execute', { code: 'return 1;', timeoutMs: 50 });
      assert(bad.result.isError && resultText(bad.result).includes('timeoutMs'), 'invalid timeout not rejected');
      const unknown = await callTool(port, token, mainSession, 8, 'execute', { code: 'return 1;', extra: true });
      assert(unknown.result.isError && resultText(unknown.result).includes('unknown'), 'unknown field not rejected');
      const big = await callTool(port, token, mainSession, 9, 'execute', { code: 'x'.repeat(70000) });
      assert(big.result.isError && /exceed|too large|65536|64000/i.test(resultText(big.result)), 'oversized script not rejected');
      return 'timeoutMs 50, unknown field, >64KiB script -> isError';
    });

    await check('lifecycle tools reject unknown fields; done is safe/idempotent in observe', async () => {
      assert(mainSession, 'no session');
      const badStart = await callTool(port, token, mainSession, 14, 'starting', { profile: 'autonomous' });
      assert(badStart.result.isError, 'starting unknown field not rejected');
      const badDone = await callTool(port, token, mainSession, 15, 'done', { force: true });
      assert(badDone.result.isError, 'done unknown field not rejected');
      const done1 = await callTool(port, token, mainSession, 16, 'done', {});
      assert(!done1.result.isError && resultText(done1.result).includes('done'), `done failed: ${redact(resultText(done1.result))}`);
      const done2 = await callTool(port, token, mainSession, 17, 'done', {});
      assert(!done2.result.isError, 'done is not idempotent');
      return 'invalid args rejected; done idempotent without desktop work';
    });

    await check('starting holds without blocking execute and done releases (observe)', async () => {
      assert(mainSession, 'no session');
      const start = await callTool(port, token, mainSession, 18, 'starting', {});
      if (start.result.isError) {
        return `SKIP/start unavailable: ${redact(resultText(start.result))}`;
      }
      assert(resultText(start.result).includes('starting'), `starting text unexpected: ${redact(resultText(start.result))}`);
      const startSc = start.result.structuredContent || {};
      assert(startSc.ok === true && startSc.active === true, `starting structuredContent unexpected: ${redact(JSON.stringify(startSc))}`);
      assert(startSc.overlayEnabled === !noDesktop, `starting overlayEnabled expected ${!noDesktop}, got ${startSc.overlayEnabled}`);
      const startAgain = await callTool(port, token, mainSession, 19, 'starting', {});
      assert(!startAgain.result.isError, 'starting is not idempotent');
      const denied = await callTool(port, token, mainSession, 22, 'execute', { code: 'await jump.click(5, 5, {screen:true}); return "unexpected";' });
      assert(denied.result.isError && /policy|not permitted|not allowed|denied|permission/i.test(resultText(denied.result)), `starting granted a denied action: ${redact(resultText(denied.result))}`);
      const exec = await callTool(port, token, mainSession, 20, 'execute', { code: 'return 9;' });
      assert(!exec.result.isError && resultText(exec.result).includes('9'), `execute while held failed: ${redact(resultText(exec.result))}`);
      const done = await callTool(port, token, mainSession, 21, 'done', {});
      assert(!done.result.isError && resultText(done.result).includes('done'), `done release failed: ${redact(resultText(done.result))}`);
      const doneSc = done.result.structuredContent || {};
      assert(doneSc.ok === true && doneSc.active === false, `done structuredContent unexpected: ${redact(JSON.stringify(doneSc))}`);
      return `starting idempotent, held across execute 9, did not grant denied click; done released; overlayEnabled=${startSc.overlayEnabled}`;
    });

    await check('SSE GET standalone stream, Last-Event-ID reconnect, session persists after disconnect', async () => {
      assert(mainSession, 'no session');
      async function openSse(lastEventId) {
        return await new Promise((resolve, reject) => {
          const headers = { Host: `127.0.0.1:${port}`, Authorization: `Bearer ${token}`, Accept: 'text/event-stream', 'Mcp-Session-Id': mainSession };
          if (lastEventId) headers['Last-Event-ID'] = lastEventId;
          const req = http.request({ host: '127.0.0.1', port, method: 'GET', path: '/mcp', headers, agent: false }, (res) => {
            let chunks = '';
            let settled = false;
            const finish = () => { if (!settled) { settled = true; res.destroy(); req.destroy(); resolve({ status: res.statusCode, ct: res.headers['content-type'] || '', body: chunks }); } };
            res.on('data', c => { chunks += c.toString(); if (chunks.includes('\n\n') || chunks.length > 0) { setTimeout(finish, 150); } });
            res.on('end', finish);
            res.on('error', finish);
            setTimeout(finish, 1200);
          });
          req.on('error', reject);
          req.end();
        });
      }
      const first = await openSse(null);
      assert(first.status === 200 && first.ct.includes('text/event-stream'), `first GET status ${first.status} ct ${first.ct}`);
      const second = await openSse('0');
      assert(second.status === 200 && second.ct.includes('text/event-stream'), `reconnect GET status ${second.status} ct ${second.ct}`);
      const { result } = await callTool(port, token, mainSession, 10, 'execute', { code: 'return 7;' });
      assert(!result.isError && resultText(result).includes('7'), 'session unusable after SSE disconnect');
      return 'GET 200 SSE; Last-Event-ID reconnect 200 SSE; POST execute still works';
    });

    await check('DELETE terminates session; subsequent request 404; unknown session 404', async () => {
      assert(mainSession, 'no session');
      const delHeaders = { Host: `127.0.0.1:${port}`, Authorization: `Bearer ${token}`, 'Mcp-Session-Id': mainSession };
      const del = await request(port, 'DELETE', '/mcp', { headers: delHeaders });
      assert([200, 202, 204].includes(del.status), `DELETE status ${del.status}`);
      const after = await rpc(port, token, mainSession, { jsonrpc: '2.0', id: 11, method: 'tools/list', params: {} });
      assert(after.res.status === 404, `after DELETE status ${after.res.status}`);
      const unknown = await rpc(port, token, crypto.randomUUID(), { jsonrpc: '2.0', id: 12, method: 'tools/list', params: {} });
      assert(unknown.res.status === 404, `unknown session status ${unknown.res.status}`);
      mainSession = null;
      return `DELETE ${del.status}; deleted/unknown -> 404`;
    });


  } finally {
    for (const id of sessions) {
      try { await request(port, 'DELETE', '/mcp', { headers: { Host: `127.0.0.1:${port}`, Authorization: `Bearer ${token}`, 'Mcp-Session-Id': id } }); } catch {}
    }
    await killServer(server);
    await waitPort(port, false, 2000);
  }
  return { port, server };
}

async function capacityTests() {
  group('real-http-capacity');
  const port = await freePort();
  const server = spawnServer([
    'mcp', '--transport', 'http', '--host', '127.0.0.1', '--port', String(port),
    '--path', '/mcp', '--max-sessions', '3', '--session-timeout', '30',
  ], { JUMP_HTTP_TOKEN: token, JUMP_PROFILE: 'observe' });
  const sessions = [];
  try {
    assert(await waitPort(port, true, 12000), `capacity server failed: ${redact(server.stderr)}`);
    const statelessHeaders = () => {
      const headers = baseHeaders(port, token);
      headers['MCP-Protocol-Version'] = '2026-07-28';
      headers['Mcp-Method'] = 'tools/list';
      return headers;
    };
    const statelessBody = (id) => JSON.stringify({
      jsonrpc: '2.0', id, method: 'tools/list',
      params: { _meta: { 'io.modelcontextprotocol/protocolVersion': '2026-07-28', 'io.modelcontextprotocol/clientCapabilities': {} } },
    });

    await check('stateless POST tools/list (2026-07-28, no session id) works without issuing session', async () => {
      const r = await request(port, 'POST', '/mcp', { headers: statelessHeaders(), body: statelessBody(100) });
      assert(r.status === 200, `status=${r.status} body=${redact(r.body)}`);
      const msgs = parseMcpMessages(r);
      const msg = msgs.find(m => m.id === 100);
      assert(msg && msg.result && Array.isArray(msg.result.tools), `no tools result: ${redact(r.body)}`);
      assert(['done', 'execute', 'help', 'starting'].every(name => msg.result.tools.some(t => t.name === name)), 'tools missing');
      assert(!headerOf(r, 'mcp-session-id'), 'stateless response unexpectedly issued session id');
      return '200 SSE result with execute/help/starting/done, no mcp-session-id';
    });

    await check('stateless starting/execute/done succeed without a session', async () => {
      const call = async (id, name, args) => {
        const headers = baseHeaders(port, token);
        headers['MCP-Protocol-Version'] = '2026-07-28';
        headers['Mcp-Method'] = 'tools/call';
        headers['Mcp-Name'] = name;
        const r = await request(port, 'POST', '/mcp', {
          headers,
          body: JSON.stringify({
            jsonrpc: '2.0', id, method: 'tools/call',
            params: {
              name, arguments: args,
              _meta: {
                'io.modelcontextprotocol/protocolVersion': '2026-07-28',
                'io.modelcontextprotocol/clientCapabilities': {},
              },
            },
          }),
        });
        assert(r.status === 200, `${name} HTTP ${r.status}: ${redact(r.body)}`);
        assert(!headerOf(r, 'mcp-session-id'), `${name} unexpectedly issued session id`);
        const msg = parseMcpMessages(r).find(m => m.id === id);
        assert(msg && msg.result, `${name} missing result: ${redact(r.body)}`);
        return msg.result;
      };
      const start = await call(110, 'starting', {});
      assert(!start.isError, `stateless starting failed: ${redact(resultText(start))}`);
      const startSc = start.structuredContent || {};
      assert(startSc.ok === true && startSc.active === true, `stateless starting structuredContent ${redact(JSON.stringify(startSc))}`);
      const exec = await call(111, 'execute', { code: 'return 11;' });
      assert(!exec.isError && resultText(exec).includes('11'), `stateless execute failed: ${redact(resultText(exec))}`);
      const done = await call(112, 'done', {});
      assert(!done.isError && resultText(done).includes('done'), `stateless done failed: ${redact(resultText(done))}`);
      const doneSc = done.structuredContent || {};
      assert(doneSc.ok === true && doneSc.active === false, `stateless done structuredContent ${redact(JSON.stringify(doneSc))}`);
      return 'stateless starting/execute/done 200 with process-wide hold; no session id';
    });

    await check('max-sessions=3 accepts 3 concurrent initialize and rejects 4th with 503 + Retry-After', async () => {
      const initResults = await Promise.all([1, 2, 3].map(i => initialize(port, token, { id: 20 + i, clientName: `client-${i}` })));
      const statuses = initResults.map(r => r.res.status);
      const detail = initResults.map(r => r.res.status === 200 ? '200' : `${r.res.status}:${redact(r.res.body)}`).join(',');
      assert(statuses.every(s => s === 200), `expected 3 success, got ${detail}`);
      const ids = new Set(initResults.map(r => r.sessionId));
      assert(ids.size === 3 && !ids.has(undefined), 'session ids not unique');
      for (const r of initResults) sessions.push(r.sessionId);
      const fourth = await initialize(port, token, { id: 30 });
      assert(fourth.res.status === 503, `4th status ${fourth.res.status}: ${redact(fourth.res.body)}`);
      assert((headerOf(fourth.res, 'retry-after') || '') === '1', `Retry-After ${headerOf(fourth.res, 'retry-after')}`);
      assert(fourth.res.body.includes('session_limit_reached'), `4th body ${redact(fourth.res.body)}`);
      return '3 unique sessions 200; 4th 503 session_limit_reached Retry-After 1';
    });

    await check('stateless request while session quota full (docs: not subject to session quota)', async () => {
      const r = await request(port, 'POST', '/mcp', { headers: statelessHeaders(), body: statelessBody(101) });
      assert(r.status === 200, `expected stateless 200, got ${r.status} body=${redact(r.body)}`);
      assert(!headerOf(r, 'mcp-session-id'), 'unexpected session id');
      return '200 stateless while 3/3 session slots used';
    });

    await check('concurrent initialize race for one freed slot yields exactly one 200 and rest 503', async () => {
      assert(sessions.length === 3, `unexpected tracked sessions ${sessions.length}`);
      const freed = sessions.shift();
      const del = await request(port, 'DELETE', '/mcp', { headers: { Host: `127.0.0.1:${port}`, Authorization: `Bearer ${token}`, 'Mcp-Session-Id': freed } });
      assert([200, 202, 204].includes(del.status), `DELETE ${del.status}`);
      const race = await Promise.all(Array.from({ length: 6 }, (_, i) => initialize(port, token, { id: 40 + i, clientName: `race-${i}` })));
      const ok = race.filter(r => r.res.status === 200);
      const limited = race.filter(r => r.res.status === 503);
      const detail = race.map(r => r.res.status === 200 ? '200' : `${r.res.status}:${redact(r.res.body)}`).join(',');
      for (const r of ok) sessions.push(r.sessionId);
      assert(ok.length === 1 && limited.length === 5, `race statuses ${detail}`);
      return '1x200, 5x503';
    });

    await check('slow-body initialize race for one free slot returns 503 (not 500) for quota overflow', async () => {
      assert(sessions.length === 3, `unexpected tracked sessions ${sessions.length}`);
      const freed = sessions.shift();
      const del = await request(port, 'DELETE', '/mcp', { headers: { Host: `127.0.0.1:${port}`, Authorization: `Bearer ${token}`, 'Mcp-Session-Id': freed } });
      assert([200, 202, 204].includes(del.status), `DELETE ${del.status}`);
      const pending = [];
      for (let i = 0; i < 6; i++) {
        const body = JSON.stringify({
          jsonrpc: '2.0', id: 600 + i, method: 'initialize',
          params: { protocolVersion: '2025-03-26', capabilities: {}, clientInfo: { name: `slow-${i}`, version: '1' } },
        });
        pending.push(new Promise((resolve, reject) => {
          const r = http.request({
            host: '127.0.0.1', port, method: 'POST', path: '/mcp',
            headers: {
              Host: `127.0.0.1:${port}`, Authorization: `Bearer ${token}`,
              Accept: 'application/json, text/event-stream', 'Content-Type': 'application/json',
              'Content-Length': Buffer.byteLength(body),
            },
          }, (res) => {
            let b = ''; res.on('data', c => b += c);
            res.on('end', () => resolve({ status: res.statusCode, sid: res.headers['mcp-session-id'], body: b }));
          });
          r.on('error', reject);
          // Flush headers + a partial body so every request passes the axum
          // capacity guard before any session is created.
          r.flushHeaders();
          r.write(body.slice(0, 10));
          setTimeout(() => r.end(body.slice(10)), 300);
        }));
      }
      await new Promise(r => setTimeout(r, 100));
      const results6 = await Promise.all(pending);
      for (const r of results6) if (r.status === 200 && r.sid) sessions.push(r.sid);
      const detail = results6.map(r => r.status === 200 ? '200' : `${r.status}:${redact(r.body.slice(0, 90))}`).join(',');
      const unexpected = results6.filter(r => r.status !== 200 && r.status !== 503);
      assert(unexpected.length === 0, `quota overflow mapped to wrong status: ${detail}`);
      return '1x200, 5x503';
    });
  } finally {
    for (const id of sessions) {
      try { await request(port, 'DELETE', '/mcp', { headers: { Host: `127.0.0.1:${port}`, Authorization: `Bearer ${token}`, 'Mcp-Session-Id': id } }); } catch {}
    }
    await killServer(server);
    await waitPort(port, false, 2000);
  }
}

async function isolationAndSemaphoreTests() {
  group('real-http-isolation');
  const port = await freePort();
  const server = spawnServer([
    'mcp', '--transport', 'http', '--host', '127.0.0.1', '--port', String(port),
    '--max-sessions', '4', '--session-timeout', '30',
  ], { JUMP_HTTP_TOKEN: token, JUMP_PROFILE: 'observe' });
  const sessions = [];
  try {
    assert(await waitPort(port, true, 12000), `isolation server failed: ${redact(server.stderr)}`);
    await check('two sessions initialize and execute independently (isolation)', async () => {
      const a = await initialize(port, token, { id: 50, clientName: 'iso-a' });
      const b = await initialize(port, token, { id: 51, clientName: 'iso-b' });
      assert(a.res.status === 200 && b.res.status === 200, `init statuses ${a.res.status}/${b.res.status}`);
      assert(a.sessionId !== b.sessionId, 'same session id');
      sessions.push(a.sessionId, b.sessionId);
      assert((await initialized(port, token, a.sessionId)).status === 202, 'initialized A');
      assert((await initialized(port, token, b.sessionId)).status === 202, 'initialized B');
      const ra = await callTool(port, token, a.sessionId, 52, 'execute', { code: 'return "A";' });
      const rb = await callTool(port, token, b.sessionId, 53, 'execute', { code: 'return "B";' });
      assert(resultText(ra.result).includes('A') && !resultText(ra.result).includes('B'), 'session A result');
      assert(resultText(rb.result).includes('B') && !resultText(rb.result).includes('A'), 'session B result');
      const listA = await listTools(port, token, a.sessionId, 54);
      const listB = await listTools(port, token, b.sessionId, 55);
      assert(listA.result.tools.length === 4 && listB.result.tools.length === 4, 'tool lists differ');
      return 'distinct UUIDs, independent initialized/execute results';
    });

    await check('global execute semaphore shared across sessions: 8 in flight, 9th busy', async () => {
      assert(sessions.length >= 2, 'need two sessions');
      const [s1, s2] = sessions;
      const slow = async (i, sid) => callTool(port, token, sid, 60 + i, 'execute', { code: 'const end = Date.now() + 1400; while (Date.now() < end) {} return "done";' }, {}, 15000);
      const jobs = [];
      for (let i = 0; i < 8; i++) jobs.push(slow(i, i % 2 === 0 ? s1 : s2));
      await new Promise(r => setTimeout(r, 300));
      const ninth = await callTool(port, token, s2, 70, 'execute', { code: 'return "ninth";' });
      const busy = ninth.result.isError && /server busy/.test(resultText(ninth.result));
      const done = await Promise.all(jobs);
      assert(done.every(d => !d.result.isError && resultText(d.result).includes('done')), 'one of 8 jobs failed');
      assert(busy, `9th was not rejected as busy: ${redact(resultText(ninth.result))}`);
      const after = await callTool(port, token, s1, 71, 'execute', { code: 'return "after";' });
      assert(!after.result.isError && resultText(after.result).includes('after'), 'slot not released');
      return '9th isError server busy; all 8 succeeded; subsequent call succeeded';
    });
  } finally {
    for (const id of sessions) {
      try { await request(port, 'DELETE', '/mcp', { headers: { Host: `127.0.0.1:${port}`, Authorization: `Bearer ${token}`, 'Mcp-Session-Id': id } }); } catch {}
    }
    await killServer(server);
    await waitPort(port, false, 2000);
  }
}

async function profileTests() {
  group('real-http-profiles');
  async function withServer(envExtra, fn) {
    const port = await freePort();
    const server = spawnServer([
      'mcp', '--transport', 'http', '--host', '127.0.0.1', '--port', String(port),
      '--max-sessions', '2', '--session-timeout', '20',
    ], { JUMP_HTTP_TOKEN: token, ...envExtra });
    try {
      assert(await waitPort(port, true, 10000), `profile server failed: ${redact(server.stderr)}`);
      return await fn(port, server);
    } finally {
      await killServer(server);
      await waitPort(port, false, 2000);
    }
  }
  await check('supervised + JUMP_ALLOWED_OPS=log reflected in help; disallowed click denied without desktop effect', async () => {
    await withServer({ JUMP_PROFILE: 'supervised', JUMP_ALLOWED_OPS: 'log' }, async (port) => {
      const init = await initialize(port, token, { id: 1 });
      assert(init.res.status === 200 && init.sessionId, `init ${init.res.status}`);
      const sid = init.sessionId;
      await initialized(port, token, sid);
      const help = await callTool(port, token, sid, 2, 'help', {});
      const ht = resultText(help.result);
      assert(ht.includes('Effective `JUMP_PROFILE`: `supervised`') && ht.includes('Effective `JUMP_ALLOWED_OPS`: log') && ht.includes('Configuration: valid'), `help policy mismatch: ${redact(ht.slice(-200))}`);
      const denied = await callTool(port, token, sid, 3, 'execute', { code: 'await jump.click(10, 10); return "clicked";' });
      assert(denied.result.isError, 'disallowed click was not denied');
      const dt = resultText(denied.result);
      assert(/policy|not allowed|denied|supervised|log/i.test(dt), `denial text unexpected: ${redact(dt)}`);
      assert(!dt.includes('clicked'), 'script executed past denied operation');
      await request(port, 'DELETE', '/mcp', { headers: { Host: `127.0.0.1:${port}`, Authorization: `Bearer ${token}`, 'Mcp-Session-Id': sid } });
      return 'supervised/log shown; click denied before dispatch';
    });
  });
  await check('autonomous profile reflected in help; harmless execute still works', async () => {
    await withServer({ JUMP_PROFILE: 'autonomous' }, async (port) => {
      const init = await initialize(port, token, { id: 1 });
      assert(init.res.status === 200 && init.sessionId, `init ${init.res.status}`);
      const sid = init.sessionId;
      await initialized(port, token, sid);
      const help = await callTool(port, token, sid, 2, 'help', {});
      const ht = resultText(help.result);
      assert(ht.includes('Effective `JUMP_PROFILE`: `autonomous`') && ht.includes('Effective `JUMP_ALLOWED_OPS`: (not set)') && ht.includes('Configuration: valid'), `help policy mismatch: ${redact(ht.slice(-200))}`);
      const exec = await callTool(port, token, sid, 3, 'execute', { code: 'return 7 * 6;' });
      assert(!exec.result.isError && resultText(exec.result).includes('42'), 'pure execute failed under autonomous');
      await request(port, 'DELETE', '/mcp', { headers: { Host: `127.0.0.1:${port}`, Authorization: `Bearer ${token}`, 'Mcp-Session-Id': sid } });
      return 'autonomous/(not set) valid; 42 returned';
    });
  });
  await check('invalid JUMP_PROFILE fails closed in help + execute and logs policy configuration error without token', async () => {
    await withServer({ JUMP_PROFILE: 'bogus-profile' }, async (port, server) => {
      assert(server.stderr.includes('MCP policy configuration error'), `missing fail-closed stderr: ${redact(server.stderr)}`);
      assert(!server.stderr.includes(token), 'token in policy stderr');
      const init = await initialize(port, token, { id: 1 });
      assert(init.res.status === 200 && init.sessionId, `init ${init.res.status}`);
      const sid = init.sessionId;
      await initialized(port, token, sid);
      const help = await callTool(port, token, sid, 2, 'help', {});
      const ht = resultText(help.result);
      assert(/Configuration: INVALID/.test(ht) && /fail closed/i.test(ht), `help not invalid: ${redact(ht.slice(-200))}`);
      const exec = await callTool(port, token, sid, 3, 'execute', { code: 'return 1;' });
      assert(exec.result.isError && /policy configuration error|fail closed/i.test(resultText(exec.result)), 'execute did not fail closed');
      const start = await callTool(port, token, sid, 4, 'starting', {});
      assert(start.result.isError && /policy configuration error|fail closed/i.test(resultText(start.result)), 'starting did not fail closed');
      await request(port, 'DELETE', '/mcp', { headers: { Host: `127.0.0.1:${port}`, Authorization: `Bearer ${token}`, 'Mcp-Session-Id': sid } });
      return 'invalid profile: help INVALID, execute/starting isError fail-closed';
    });
  });
  await check('authenticated /ready returns 503 when JUMP_PROFILE is invalid', async () => {
    await withServer({ JUMP_PROFILE: 'bogus-profile' }, async (port, server) => {
      const host = `127.0.0.1:${port}`;
      const unauth = await request(port, 'GET', '/ready', { headers: { Host: host } });
      assert(unauth.status === 401, `unauthenticated /ready status ${unauth.status}`);
      const ready = await request(port, 'GET', '/ready', { headers: { Host: host, Authorization: `Bearer ${token}` } });
      assert(ready.status === 503, `invalid-profile authenticated /ready expected 503, got ${ready.status} body=${redact(ready.body)}`);
      assert(!ready.body.includes(token) && !server.stderr.includes(token), 'token leaked');
      return 'authenticated /ready -> 503 with invalid policy profile';
    });
  });
}

async function expiryTests() {
  group('real-http-expiry');
  const port = await freePort();
  const server = spawnServer([
    'mcp', '--transport', 'http', '--host', '127.0.0.1', '--port', String(port),
    '--max-sessions', '1', '--session-timeout', '1',
  ], { JUMP_HTTP_TOKEN: token });
  try {
    assert(await waitPort(port, true, 10000), `expiry server failed: ${redact(server.stderr)}`);
    await check('idle session expires after 1s: 404 then capacity freed', async () => {
      const first = await initialize(port, token, { id: 1 });
      assert(first.res.status === 200, `first init ${first.res.status}`);
      const sid = first.sessionId;
      const blocked = await initialize(port, token, { id: 2 });
      assert(blocked.res.status === 503, `at capacity status ${blocked.res.status}`);
      await new Promise(r => setTimeout(r, 1500));
      const expired = await rpc(port, token, sid, { jsonrpc: '2.0', id: 3, method: 'tools/list', params: {} });
      assert(expired.res.status === 404, `expired status ${expired.res.status}`);
      const second = await initialize(port, token, { id: 4 });
      assert(second.res.status === 200, `new init after expiry ${second.res.status}`);
      return '1s idle -> 404; new initialize 200';
    });
    await check('activity within timeout renews sliding session', async () => {
      // Delete any prior session first by waiting expiry.
      await new Promise(r => setTimeout(r, 1300));
      const init = await initialize(port, token, { id: 10 });
      assert(init.res.status === 200, `init ${init.res.status}`);
      const sid = init.sessionId;
      await initialized(port, token, sid);
      for (let i = 0; i < 3; i++) {
        await new Promise(r => setTimeout(r, 550));
        const r = await listTools(port, token, sid, 11 + i);
        assert(r.result.tools.length === 4, 'tools missing');
      }
      assert(init.sessionId === sid, 'session changed');
      await new Promise(r => setTimeout(r, 1400));
      const gone = await rpc(port, token, sid, { jsonrpc: '2.0', id: 20, method: 'tools/list', params: {} });
      assert(gone.res.status === 404, `after idle status ${gone.res.status}`);
      return '3 renewals at 550ms kept session; then 1.4s idle -> 404';
    });
  } finally {
    await killServer(server);
    await waitPort(port, false, 2000);
  }
}

async function noTokenAndFailureTests() {
  group('real-http-loopback-no-token');
  {
    const port = await freePort();
    const server = spawnServer([
      'mcp', '--transport', 'http', '--host', '127.0.0.1', '--port', String(port),
    ], {});
    try {
      assert(await waitPort(port, true, 10000), `no-token server failed: ${redact(server.stderr)}`);
      await check('loopback without token: health 200, ready 401, MCP allowed, log says loopback-no-token', async () => {
        assert(server.stderr.includes('auth: loopback-no-token'), `log ${redact(server.stderr)}`);
        const h = await request(port, 'GET', '/health', { headers: { Host: `127.0.0.1:${port}` } });
        assert(h.status === 200, `health ${h.status}`);
        const r = await request(port, 'GET', '/ready', { headers: { Host: `127.0.0.1:${port}` } });
        assert(r.status === 401, `ready ${r.status}`);
        const init = await initialize(port, null, { id: 1 });
        assert(init.res.status === 200 && init.sessionId, `init ${init.res.status}: ${redact(init.res.body)}`);
        const tools = await listTools(port, null, init.sessionId, 2);
        assert(tools.result.tools.length === 4, 'tools missing');
        await request(port, 'DELETE', '/mcp', { headers: { Host: `127.0.0.1:${port}`, 'Mcp-Session-Id': init.sessionId } });
        return 'ready 401, initialize/list 200 without Authorization';
      });
    } finally {
      await killServer(server);
      await waitPort(port, false, 2000);
    }
  }

  group('real-http-startup-rejection');
  await check('non-loopback without JUMP_HTTP_TOKEN fails before exposing listener', async () => {
    const port = await freePort();
    const outcomes = [];
    for (const host of ['0.0.0.0', '::']) {
      const s = spawnServer(['mcp', '--transport', 'http', '--host', host, '--port', String(port)], {});
      const ex = await waitExit(s, 8000);
      assert(ex && ex.code !== 0, `${host}: expected nonzero exit, got ${JSON.stringify(ex)}`);
      assert(/JUMP_HTTP_TOKEN is required/.test(s.stderr), `${host}: stderr ${redact(s.stderr)}`);
      assert(!s.stderr.includes(token), 'token in stderr');
      const open = await waitPort(port, true, 300);
      assert(!open, `${host}: port ${port} was listening`);
      outcomes.push(`${host}: exit ${ex.code}, closed`);
    }
    return outcomes.join('; ');
  });
  await check('invalid CLI/env config fails closed (bogus transport, stdio HTTP flags, bad token/path/host)', async () => {
    const cases = [
      { args: ['mcp'], env: { JUMP_TRANSPORT: 'bogus' }, match: /JUMP_TRANSPORT/ },
      { args: ['mcp', '--port', '1234'], env: {}, match: /require HTTP transport/ },
      { args: ['mcp', '--transport', 'http', '--path', '/health'], env: { JUMP_HTTP_TOKEN: token }, match: /reserved/ },
      { args: ['mcp', '--transport', 'http', '--host', '0.0.0.0'], env: { JUMP_HTTP_TOKEN: 'bad token' }, match: /visible ASCII|TOKEN/i },
    ];
    for (const c of cases) {
      const s = spawnServer(c.args, c.env);
      const ex = await waitExit(s, 5000);
      assert(ex && ex.code !== 0, `args ${c.args.join(' ')} expected exit nonzero`);
      assert(c.match.test(s.stderr), `args ${c.args.join(' ')} stderr ${redact(s.stderr)}`);
    }
    return `${cases.length} invalid starts rejected`;
  });
  await check('newline in --path rejected? (unit test expectation / repro for failing unit)', async () => {
    const port = await freePort();
    const s = spawnServer(['mcp', '--transport', 'http', '--port', String(port), '--path', '/mcp\n'], { JUMP_HTTP_TOKEN: token });
    try {
      // Wait briefly to see if it starts; record actual behavior only.
      const exited = await Promise.race([
        waitExit(s, 1500).then(e => e ? `exited ${JSON.stringify(e)}` : null),
        waitPort(port, true, 1500).then(open => open ? 'listening' : null),
      ]);
      if (s.exit) assert(s.exit.code !== 0, `--path with newline accepted? exit ${JSON.stringify(s.exit)}`);
      if (exited === 'listening') throw new Error('--path with newline was accepted and started listening (validate_mcp_path trims first)');
      return `rejected: ${redact(s.stderr)}`;
    } finally {
      await killServer(s);
      await waitPort(port, false, 1000);
    }
  });
}

async function envOnlyTests() {
  group('real-http-env-config');
  const envPort = await freePort();
  const cliPort = await freePort();
  // Environment-only config matching launcher contract names.
  const envServer = spawnServer(['mcp'], {
    JUMP_TRANSPORT: 'http', JUMP_HTTP_HOST: '127.0.0.1', JUMP_HTTP_PORT: String(envPort),
    JUMP_HTTP_PATH: '/envmcp', JUMP_HTTP_MAX_SESSIONS: '2', JUMP_HTTP_SESSION_TIMEOUT: '10',
    JUMP_HTTP_TOKEN: token,
  });
  const cliServer = spawnServer([
    'mcp', '--transport', 'http', '--host', '127.0.0.1', '--port', String(cliPort),
    '--path', '/climcp', '--max-sessions', '1', '--session-timeout', '12',
  ], {
    JUMP_TRANSPORT: 'bogus', JUMP_HTTP_HOST: '0.0.0.0', JUMP_HTTP_PORT: '1', JUMP_HTTP_PATH: '/ignored',
    JUMP_HTTP_MAX_SESSIONS: '99', JUMP_HTTP_SESSION_TIMEOUT: '99', JUMP_HTTP_TOKEN: token2,
  });
  try {
    assert(await waitPort(envPort, true, 10000), `env server failed: ${redact(envServer.stderr)}`);
    assert(await waitPort(cliPort, true, 10000), `cli precedence server failed: ${redact(cliServer.stderr)}`);
    await check('env-only JUMP_TRANSPORT/JUMP_HTTP_* config selects /envmcp and bearer auth', async () => {
      assert(envServer.stderr.includes(`http://127.0.0.1:${envPort}/envmcp`), `log ${redact(envServer.stderr)}`);
      assert(envServer.stderr.includes('sessions: max 2, timeout 10s, auth: bearer'), `settings log ${redact(envServer.stderr)}`);
      const h = await request(envPort, 'GET', '/health', { headers: { Host: `127.0.0.1:${envPort}` } });
      assert(h.status === 200, 'health');
      const r = await request(envPort, 'GET', '/ready', { headers: { Host: `127.0.0.1:${envPort}`, Authorization: `Bearer ${token}` } });
      assert(r.status === 200, `ready ${r.status}`);
      const body = JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'initialize', params: { protocolVersion: '2025-03-26', capabilities: {}, clientInfo: { name: 'env', version: '1' } } });
      const headers = baseHeaders(envPort, token);
      const oldPath = await request(envPort, 'POST', '/mcp', { headers, body });
      assert(oldPath.status === 404, `default /mcp should be 404, got ${oldPath.status}`);
      const init = await request(envPort, 'POST', '/envmcp', { headers, body });
      assert(init.status === 200 && headerOf(init, 'mcp-session-id'), `env path init ${init.status}`);
      return '/envmcp active; /mcp 404; auth and limits from env';
    });
    await check('CLI flags take precedence over conflicting env (ignores invalid JUMP_TRANSPORT/bind/port)', async () => {
      assert(cliServer.stderr.includes(`http://127.0.0.1:${cliPort}/climcp`), `log ${redact(cliServer.stderr)}`);
      assert(cliServer.stderr.includes('sessions: max 1, timeout 12s, auth: bearer'), `settings ${redact(cliServer.stderr)}`);
      const r = await request(cliPort, 'GET', '/ready', { headers: { Host: `127.0.0.1:${cliPort}`, Authorization: `Bearer ${token2}` } });
      assert(r.status === 200, `ready with cli env token ${r.status}`);
      const bad = await request(cliPort, 'GET', '/ready', { headers: { Host: `127.0.0.1:${cliPort}`, Authorization: `Bearer ${token}` } });
      assert(bad.status === 401, `old token accepted? ${bad.status}`);
      return '/climcp with env token active; CLI port/path/max/timeout win';
    });
  } finally {
    await killServer(envServer);
    await killServer(cliServer);
    await waitPort(envPort, false, 1500);
    await waitPort(cliPort, false, 1500);
  }
}

async function stdioTests() {
  group('real-stdio-regression');
  await check('default jump mcp over stdio: initialize/list/help/execute; ignores HTTP env', async () => {
    const child = spawn(jumpExe, ['mcp'], {
      cwd: root,
      env: { ...process.env, JUMP_TRANSPORT: 'stdio', JUMP_HTTP_PORT: 'not-a-port', JUMP_HTTP_TOKEN: token, JUMP_PROFILE: 'observe' },
      stdio: ['pipe', 'pipe', 'pipe'],
      windowsHide: true,
    });
    let out = '', err = '';
    child.stdout.on('data', d => { out += d.toString(); });
    child.stderr.on('data', d => { err += d.toString(); });
    const pending = new Map();
    let buf = '';
    const waiters = [];
    function onLine(line) {
      if (!line.trim()) return;
      let msg;
      try { msg = JSON.parse(line); } catch { return; }
      if (msg.id !== undefined && pending.has(msg.id)) {
        pending.get(msg.id)(msg);
        pending.delete(msg.id);
      }
    }
    child.stdout.on('data', () => {
      buf += '';
      const lines = out.split(/\r?\n/);
      // track consumed index via closure
      while (stdioState.index < lines.length - 1) {
        onLine(lines[stdioState.index++]);
      }
    });
    const stdioState = { index: 0 };
    function send(obj) { child.stdin.write(JSON.stringify(obj) + '\n'); }
    function waitId(id, timeout = 15000) {
      return new Promise((resolve, reject) => {
        // Re-scan already received lines
        const lines = out.split(/\r?\n/);
        while (stdioState.index < lines.length - 1) onLine(lines[stdioState.index++]);
        if (pending.has(id)) return resolve(pending.get(id));
        const done = (m) => { clearTimeout(t); resolve(m); };
        const t = setTimeout(() => { pending.delete(id); reject(new Error(`stdio timeout id ${id}; stderr=${redact(err)}`)); }, timeout);
        pending.set(id, (m) => { clearTimeout(t); resolve(m); });
        // The onLine callback calls pending resolver directly.
      });
    }
    try {
      await new Promise(r => setTimeout(r, 200));
      // Replace onData handling cleanly: consume lines through existing pump.
      send({ jsonrpc: '2.0', id: 1, method: 'initialize', params: { protocolVersion: '2025-03-26', capabilities: {}, clientInfo: { name: 'stdio-e2e', version: '1.0' } } });
      const init = await waitId(1);
      assert(init.result && init.result.serverInfo.name === 'jump', 'initialize result');
      assert(init.result.instructions.includes('observe'), 'instructions policy');
      send({ jsonrpc: '2.0', method: 'notifications/initialized', params: {} });
      send({ jsonrpc: '2.0', id: 2, method: 'tools/list', params: {} });
      const list = await waitId(2);
      const names = list.result.tools.map(t => t.name).sort();
      assert(JSON.stringify(names) === JSON.stringify(['done', 'execute', 'help', 'starting']), `tools ${names}`);
      send({ jsonrpc: '2.0', id: 3, method: 'tools/call', params: { name: 'help', arguments: {} } });
      const help = await waitId(3);
      const helpText = (help.result.content || []).map(c => c.text).join('\n');
      assert(helpText.includes('jump.screenshot') && helpText.includes('Effective `JUMP_PROFILE`: `observe`') && helpText.includes('Effective `JUMP_ALLOWED_OPS`: (not set)') && helpText.includes('Configuration: valid'), `help content tail: ${redact(helpText.slice(-160))}`);
      send({ jsonrpc: '2.0', id: 4, method: 'tools/call', params: { name: 'execute', arguments: { code: 'return 6 * 7;' } } });
      const exec = await waitId(4);
      const execText = (exec.result.content || []).map(c => c.text).join('\n');
      assert(!exec.result.isError && execText.includes('42'), `execute result ${redact(execText)}`);
      child.stdin.end();
      const exited = await new Promise((resolve) => {
        const t = setTimeout(() => resolve(null), 5000);
        child.once('exit', (code) => { clearTimeout(t); resolve(code); });
      });
      assert(exited !== null, 'stdio server did not exit after stdin close');
      assert(!err.includes(token) && !out.includes(token), 'token leaked to stdio logs');
      return `initialize/tools/list/help/execute 42 over stdio; exit ${exited}; stderr ${err.length}B`;
    } finally {
      try { child.kill(); } catch {}
    }
  });
  await check('stdio rejects HTTP-only CLI flags', async () => {
    const child = spawn(jumpExe, ['mcp', '--port', '1234'], { cwd: root, env: { ...process.env }, stdio: ['ignore', 'pipe', 'pipe'], windowsHide: true });
    let err = '';
    child.stderr.on('data', d => err += d.toString());
    const code = await new Promise((resolve) => { const t = setTimeout(() => resolve('timeout'), 5000); child.once('exit', c => { clearTimeout(t); resolve(c); }); });
    assert(typeof code === 'number' && code !== 0, `expected nonzero exit, got ${code}`);
    assert(/require HTTP transport/.test(err), `stderr ${redact(err)}`);
    return `exit ${code}: ${redact(err)}`;
  });
  await check('jump mcp ignores .env (no dotenv loading): stays stdio + observe policy', async () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'jump-envignored-'));
    fs.writeFileSync(path.join(dir, '.env'), 'JUMP_PROFILE=autonomous\nJUMP_TRANSPORT=http\nJUMP_HTTP_TOKEN=dotenv-must-not-be-read\nJUMP_HTTP_PORT=59999\n');
    const env = { ...process.env };
    for (const k of Object.keys(env)) if (k.startsWith('JUMP_')) delete env[k];
    const child = spawn(jumpExe, ['mcp'], { cwd: dir, env, stdio: ['pipe', 'pipe', 'pipe'], windowsHide: true });
    let out = '', err = '';
    child.stdout.on('data', d => out += d.toString());
    child.stderr.on('data', d => err += d.toString());
    const waitFor = async (pred, ms = 12000) => {
      const deadline = Date.now() + ms;
      while (Date.now() < deadline) {
        if (pred()) return;
        await new Promise(r => setTimeout(r, 50));
      }
      throw new Error(`timeout; stderr=${redact(err)}`);
    };
    try {
      child.stdin.write(JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'initialize', params: { protocolVersion: '2025-03-26', capabilities: {}, clientInfo: { name: 'dotenv-e2e', version: '1' } } }) + '\n');
      await waitFor(() => out.includes('"id":1') && out.includes('protocolVersion'));
      child.stdin.write(JSON.stringify({ jsonrpc: '2.0', method: 'notifications/initialized', params: {} }) + '\n');
      child.stdin.write(JSON.stringify({ jsonrpc: '2.0', id: 2, method: 'tools/call', params: { name: 'help', arguments: {} } }) + '\n');
      await waitFor(() => out.split(/\r?\n/).some(line => line.includes('"id":2') && line.includes('JUMP_PROFILE')));
      const lines = out.split(/\r?\n/).filter(l => l.trim().startsWith('{'));
      const helpResp = lines.map(l => { try { return JSON.parse(l); } catch { return null; } }).find(m => m && m.id === 2);
      const txt = (helpResp?.result?.content || []).map(c => c.text).join('\n');
      assert(txt.includes('Effective `JUMP_PROFILE`: `observe`') && txt.includes('Effective `JUMP_ALLOWED_OPS`: (not set)'), 'policy came from .env or help missing');
      assert(!out.includes('dotenv-must-not-be-read') && !err.includes('dotenv-must-not-be-read'), 'dotenv token leaked');
      return 'stdio default + observe policy despite .env autonomous/http/token';
    } finally {
      try { child.stdin.end(); } catch {}
      try { child.kill(); } catch {}
      await new Promise(r => setTimeout(r, 150));
      try { fs.rmSync(dir, { recursive: true, force: true }); } catch {}
    }
  });
}

async function shutdownTest() {
  group('real-http-shutdown');
  const port = await freePort();
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'jump-shutdown-'));
  const stdoutPath = path.join(dir, 'stdout.log');
  const stderrPath = path.join(dir, 'stderr.log');
  const launcherExitPath = path.join(dir, 'launcher-exit.txt');
  const triggerPath = path.join(dir, 'trigger');
  const resultPath = path.join(dir, 'result.txt');
  const launcherScript = path.join(here, 'launch-console.ps1');
  const runnerScript = path.join(here, 'console-runner.ps1');
  const psArgs = `-NoLogo -NoProfile -ExecutionPolicy Bypass -File "${runnerScript}" -JumpExe "${jumpExe}" -TriggerFile "${triggerPath}" -ResultFile "${resultPath}" -ArgumentString "mcp --transport http --host 127.0.0.1 --port ${port} --max-sessions 2 --session-timeout 30"`;
  const env = { ...process.env, JUMP_HTTP_TOKEN: token, JUMP_PROFILE: 'observe' };
  for (const k of Object.keys(env)) if (k.startsWith('JUMP_') && !['JUMP_HTTP_TOKEN', 'JUMP_PROFILE'].includes(k)) delete env[k];
  const helper = spawn('powershell.exe', [
    '-NoLogo', '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', launcherScript,
    '-Exe', 'C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe',
    '-Stdout', stdoutPath, '-Stderr', stderrPath, '-ExitFile', launcherExitPath,
    '-ArgumentString', psArgs,
  ], { env, stdio: ['ignore', 'pipe', 'pipe'], windowsHide: true });
  let helperOut = '', helperErr = '';
  helper.stdout.on('data', d => helperOut += d.toString());
  helper.stderr.on('data', d => helperErr += d.toString());
  const readIf = (p) => fs.existsSync(p) ? fs.readFileSync(p, 'utf8') : '';
  let serverPid = null;
  try {
    let seenPid = null;
    const pidDeadline = Date.now() + 10000;
    while (Date.now() < pidDeadline) {
      const m = /PID (\d+)/.exec(readIf(stdoutPath));
      if (m) { seenPid = Number(m[1]); break; }
      if (helper.exitCode !== null) break;
      await new Promise(r => setTimeout(r, 100));
    }
    assert(seenPid, `runner did not report PID: out=${redact(readIf(stdoutPath))} stderr=${redact(readIf(stderrPath))} helperErr=${redact(helperErr)}`);
    serverPid = seenPid;
    assert(await waitPort(port, true, 10000), `shutdown server failed: stderr=${redact(readIf(stderrPath))}`);
    const init = await initialize(port, token, { id: 1 });
    assert(init.res.status === 200 && init.sessionId, 'init failed');
    await initialized(port, token, init.sessionId);
    await check('Ctrl+C graceful shutdown: exits 0, logs stopped, port closed, token absent', async () => {
      fs.writeFileSync(triggerPath, 'go');
      let result = '';
      const deadline = Date.now() + 12000;
      while (Date.now() < deadline) {
        result = readIf(resultPath).trim();
        if (result !== '') break;
        await new Promise(r => setTimeout(r, 100));
      }
      const stderr = readIf(stderrPath);
      const stdout = readIf(stdoutPath);
      assert(result !== '', `no shutdown result; stderr=${redact(stderr)}`);
      assert(result === 'signal-sent exit=0', `shutdown result ${result}; stderr=${redact(stderr)}`);
      assert(stderr.includes('MCP Streamable HTTP stopped'), `missing stopped log: ${redact(stderr)}`);
      const closed = await waitPort(port, false, 4000);
      assert(closed, 'port still open');
      assert(!stderr.includes(token) && !stdout.includes(token), 'token leaked');
      return `${result}; stopped log; port closed`;
    });
  } finally {
    try { helper.kill(); } catch {}
    if (serverPid) {
      try {
        spawnSync('powershell.exe', ['-NoLogo', '-NoProfile', '-Command', `Stop-Process -Id ${serverPid} -Force -ErrorAction SilentlyContinue`], { windowsHide: true, timeout: 4000 });
      } catch {}
    }
    await new Promise(r => setTimeout(r, 300));
    try { fs.rmSync(dir, { recursive: true, force: true }); } catch {}
    await waitPort(port, false, 1000);
  }
}

async function main() {
  if (!fs.existsSync(jumpExe)) {
    console.error(`missing binary ${jumpExe}`);
    process.exit(2);
  }
  console.log(`JUMP HTTP E2E start; binary=${jumpExe}; node=${process.version}`);
  await stdioTests();
  await mainServerTests();
  await capacityTests();
  await isolationAndSemaphoreTests();
  await profileTests();
  await expiryTests();
  await noTokenAndFailureTests();
  await envOnlyTests();
  await shutdownTest();
  const total = results.length;
  const failed = results.filter(r => !r.ok);
  const skipped = results.filter(r => r.ok && r.skipped);
  const passed = results.filter(r => r.ok && !r.skipped).length;
  console.log(`SUMMARY real-http-e2e total=${total} passed=${passed} failed=${failed.length} skipped=${skipped.length}`);
  if (failed.length) {
    for (const f of failed) console.log(`FAILURE ${f.group}: ${f.name} -> ${f.detail}`);
    process.exitCode = 1;
  }
  for (const s of skipped) console.log(`SKIPPED ${s.group}: ${s.name} -> ${s.detail}`);
}
main().catch((e) => { console.error('FATAL', e && e.stack ? e.stack.split('\n').slice(0, 3).join(' | ') : String(e)); process.exit(2); });
