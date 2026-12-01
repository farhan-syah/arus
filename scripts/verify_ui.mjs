#!/usr/bin/env node
/**
 * Zero-dependency headless Chromium visual & DOM-layout QA harness via CDP.
 * Usage: node scripts/verify_ui.mjs [base_url] [out_dir]
 */

import { spawn } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

const DEFAULT_BASE_URL = 'https://staging.arus.mata.ngo';
const DEFAULT_OUT_DIR = '/tmp/arus-qa';
const SETTLE_MS = 3000;
const NAV_TIMEOUT_MS = 30000;
const OVERFLOW_TOLERANCE_PX = 2;
const OVERLAP_THRESHOLD_PX2 = 25;

const VIEWPORTS = [
  { name: 'desktop_1440', width: 1440, height: 900, mobile: false },
  { name: 'laptop_1280', width: 1280, height: 720, mobile: false },
  { name: 'mobile_390', width: 390, height: 844, mobile: true },
];

const VIEWS = [
  { key: 'live', label: 'Live', path: '/' },
  { key: 'sim', label: 'Simulate', path: '/?tab=simulate&lat=3.028&lon=101.749&zoom=13' },
];

const OVERFLOW_SELECTORS = [
  '.topbar',
  '.timeline',
  '#forecast-bar',
  '#drawer',
  '.layer-panel',
];

const HUD_SELECTORS = [
  '#drawer',
  '.layer-panel',
  '.maplibregl-ctrl-top-right',
  '#live-metrics',
  '#site-verdict',
  '#inspector',
  '#timeline',
  '#forecast-bar',
  '#tool-hud',
  '.status-pill',
];

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function findChromeBinary() {
  const envBin = process.env.CHROME_BIN || process.env.CHROMIUM_BIN;
  if (envBin && fs.existsSync(envBin)) return envBin;

  const pwCache = path.join(os.homedir(), '.cache', 'ms-playwright');
  if (fs.existsSync(pwCache)) {
    const dirs = fs
      .readdirSync(pwCache)
      .filter((d) => d.startsWith('chromium-'))
      .sort()
      .reverse();
    for (const dir of dirs) {
      for (const rel of ['chrome-linux64/chrome', 'chrome-linux/chrome']) {
        const candidate = path.join(pwCache, dir, rel);
        if (fs.existsSync(candidate)) return candidate;
      }
    }
  }

  for (const candidate of [
    '/usr/bin/chromium',
    '/usr/bin/chromium-browser',
    '/usr/bin/google-chrome',
    '/usr/bin/google-chrome-stable',
  ]) {
    if (fs.existsSync(candidate)) return candidate;
  }

  throw new Error('Chromium binary not found. Set CHROME_BIN or install Playwright Chromium.');
}

async function launchChrome(chromeBin, userDataDir) {
  const args = [
    '--headless=new',
    '--no-sandbox',
    '--disable-gpu-sandbox',
    '--use-gl=angle',
    '--use-angle=swiftshader',
    '--enable-unsafe-swiftshader',
    '--remote-debugging-port=0',
    '--disable-dev-shm-usage',
    '--no-first-run',
    '--no-default-browser-check',
    `--user-data-dir=${userDataDir}`,
  ];

  const proc = spawn(chromeBin, args, { stdio: ['ignore', 'pipe', 'pipe'] });

  const wsUrl = await new Promise((resolve, reject) => {
    let stderrBuf = '';
    const timer = setTimeout(() => {
      reject(new Error(`Timed out waiting for DevTools WebSocket URL.\nstderr:\n${stderrBuf}`));
    }, 15000);

    const onData = (chunk) => {
      stderrBuf += chunk.toString('utf8');
      const match = stderrBuf.match(/DevTools listening on (ws:\/\/[^\s]+)/);
      if (match) {
        clearTimeout(timer);
        proc.stderr.off('data', onData);
        resolve(match[1]);
      }
    };

    proc.stderr.on('data', onData);
    proc.once('error', (err) => {
      clearTimeout(timer);
      reject(err);
    });
    proc.once('exit', (code, signal) => {
      clearTimeout(timer);
      reject(new Error(`Chrome exited early (code=${code}, signal=${signal}).\nstderr:\n${stderrBuf}`));
    });
  });

  return { proc, wsUrl };
}

class CDPClient {
  constructor(ws) {
    this.ws = ws;
    this.nextId = 1;
    this.pending = new Map();
    this.listeners = new Map();

    ws.addEventListener('message', (evt) => {
      const msg = JSON.parse(typeof evt.data === 'string' ? evt.data : evt.data.toString());
      if (msg.id) {
        const entry = this.pending.get(msg.id);
        if (entry) {
          this.pending.delete(msg.id);
          if (msg.error) {
            entry.reject(new Error(`CDP ${entry.method}: ${msg.error.message}`));
          } else {
            entry.resolve(msg.result);
          }
        }
      } else if (msg.method) {
        const handlers = this.listeners.get(msg.method);
        if (handlers) {
          for (const h of handlers) {
            if (!h.sessionId || h.sessionId === msg.sessionId) {
              h.fn(msg.params, msg.sessionId);
            }
          }
        }
      }
    });

    ws.addEventListener('close', () => {
      for (const [, entry] of this.pending) {
        entry.reject(new Error('CDP WebSocket closed'));
      }
      this.pending.clear();
    });
  }

  static async connect(wsUrl) {
    const ws = new WebSocket(wsUrl);
    await new Promise((resolve, reject) => {
      ws.addEventListener('open', resolve, { once: true });
      ws.addEventListener('error', (e) => reject(new Error(`WebSocket error: ${e.message || 'failed'}`)), {
        once: true,
      });
    });
    return new CDPClient(ws);
  }

  send(method, params = {}, sessionId = undefined) {
    const id = this.nextId++;
    const payload = { id, method, params };
    if (sessionId) payload.sessionId = sessionId;
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject, method });
      this.ws.send(JSON.stringify(payload));
    });
  }

  on(method, fn, sessionId = undefined) {
    if (!this.listeners.has(method)) this.listeners.set(method, new Set());
    const entry = { fn, sessionId };
    this.listeners.get(method).add(entry);
    return () => this.listeners.get(method)?.delete(entry);
  }

  close() {
    if (this.ws.readyState === WebSocket.OPEN || this.ws.readyState === WebSocket.CONNECTING) {
      this.ws.close();
    }
  }
}

function buildLayoutCheckExpression() {
  return `(() => {
    const overflowSelectors = ${JSON.stringify(OVERFLOW_SELECTORS)};
    const hudSelectors = ${JSON.stringify(HUD_SELECTORS)};
    const overflowTolerance = ${OVERFLOW_TOLERANCE_PX};
    const overlapThreshold = ${OVERLAP_THRESHOLD_PX2};

    const roundRect = (r) => ({
      x: Math.round(r.left),
      y: Math.round(r.top),
      w: Math.round(r.width),
      h: Math.round(r.height),
      right: Math.round(r.right),
      bottom: Math.round(r.bottom),
    });

    const isVisible = (el) => {
      const rect = el.getBoundingClientRect();
      if (rect.width <= 0 || rect.height <= 0) return false;
      if (rect.right <= 0 || rect.left >= window.innerWidth || rect.bottom <= 0 || rect.top >= window.innerHeight) {
        return false;
      }
      let cur = el;
      while (cur && cur.nodeType === 1) {
        const cs = getComputedStyle(cur);
        if (cs.display === 'none' || cs.visibility === 'hidden' || parseFloat(cs.opacity) <= 0.01) {
          return false;
        }
        cur = cur.parentElement;
      }
      return true;
    };

    const overflows = [];
    const seenOverflow = new Set();
    for (const sel of overflowSelectors) {
      for (const el of document.querySelectorAll(sel)) {
        if (seenOverflow.has(el) || !isVisible(el)) continue;
        seenOverflow.add(el);
        const sw = el.scrollWidth;
        const cw = el.clientWidth;
        if (cw > 0 && sw > cw + overflowTolerance) {
          overflows.push({
            selector: sel,
            id: el.id || null,
            className: typeof el.className === 'string' ? el.className.trim() : null,
            scrollWidth: Math.round(sw),
            clientWidth: Math.round(cw),
            overflowPx: Math.round(sw - cw),
            rect: roundRect(el.getBoundingClientRect()),
          });
        }
      }
    }

    const hudItems = [];
    const seenHud = new Set();
    for (const sel of hudSelectors) {
      const nodes = document.querySelectorAll(sel);
      nodes.forEach((el, idx) => {
        if (seenHud.has(el) || !isVisible(el)) return;
        seenHud.add(el);
        const label = nodes.length > 1 ? sel + '[' + idx + ']' : sel;
        hudItems.push({ el, selector: label, rect: el.getBoundingClientRect() });
      });
    }

    const overlaps = [];
    for (let i = 0; i < hudItems.length; i++) {
      for (let j = i + 1; j < hudItems.length; j++) {
        const a = hudItems[i];
        const b = hudItems[j];
        if (a.el.contains(b.el) || b.el.contains(a.el)) continue;
        const xOverlap = Math.max(0, Math.min(a.rect.right, b.rect.right) - Math.max(a.rect.left, b.rect.left));
        const yOverlap = Math.max(0, Math.min(a.rect.bottom, b.rect.bottom) - Math.max(a.rect.top, b.rect.top));
        const area = xOverlap * yOverlap;
        if (area > overlapThreshold) {
          overlaps.push({
            a: a.selector,
            b: b.selector,
            overlapArea: Math.round(area),
            overlapW: Math.round(xOverlap),
            overlapH: Math.round(yOverlap),
            rectA: roundRect(a.rect),
            rectB: roundRect(b.rect),
          });
        }
      }
    }

    return {
      viewport: { width: window.innerWidth, height: window.innerHeight },
      visibleHudCount: hudItems.length,
      visibleHudSelectors: hudItems.map((h) => h.selector),
      overflows,
      overlaps,
    };
  })()`;
}

function formatRemoteArg(arg) {
  if (arg.value !== undefined) return String(arg.value);
  if (arg.description) return arg.description;
  return arg.type || '';
}

async function runCase(cdp, baseUrl, outDir, view, vp) {
  const url = new URL(view.path, baseUrl).toString();
  const screenshotName = `${view.key}_${vp.name}.png`;
  const screenshotPath = path.join(outDir, screenshotName);

  const { targetId } = await cdp.send('Target.createTarget', { url: 'about:blank' });
  const { sessionId } = await cdp.send('Target.attachToTarget', { targetId, flatten: true });

  const pageErrors = [];
  const consoleErrors = [];
  const unsubs = [];

  try {
    await cdp.send('Page.enable', {}, sessionId);
    await cdp.send('Runtime.enable', {}, sessionId);
    await cdp.send('Log.enable', {}, sessionId);

    await cdp.send(
      'Emulation.setDeviceMetricsOverride',
      {
        width: vp.width,
        height: vp.height,
        deviceScaleFactor: 1,
        mobile: vp.mobile,
      },
      sessionId
    );

    unsubs.push(
      cdp.on(
        'Runtime.exceptionThrown',
        (params) => {
          const ex = params.exceptionDetails || {};
          const msg = ex.exception?.description || ex.text || 'Uncaught exception';
          pageErrors.push({
            message: msg,
            url: ex.url || null,
            line: ex.lineNumber ?? null,
          });
        },
        sessionId
      )
    );

    unsubs.push(
      cdp.on(
        'Runtime.consoleAPICalled',
        (params) => {
          if (params.type === 'error') {
            const text = (params.args || []).map(formatRemoteArg).join(' ');
            consoleErrors.push({ source: 'console', message: text });
          }
        },
        sessionId
      )
    );

    unsubs.push(
      cdp.on(
        'Log.entryAdded',
        (params) => {
          if (params.entry?.level === 'error') {
            consoleErrors.push({
              source: params.entry.source || 'log',
              message: params.entry.text || '',
              url: params.entry.url || null,
            });
          }
        },
        sessionId
      )
    );

    let loadResolved = false;
    const loadPromise = new Promise((resolve) => {
      const off = cdp.on(
        'Page.loadEventFired',
        () => {
          loadResolved = true;
          off();
          resolve();
        },
        sessionId
      );
      setTimeout(() => {
        if (!loadResolved) {
          off();
          resolve();
        }
      }, NAV_TIMEOUT_MS);
    });

    await cdp.send('Page.navigate', { url }, sessionId);
    await loadPromise;
    await sleep(SETTLE_MS);

    // Dismiss first-run disclaimer modal if present so screenshots and HUD checks see unobstructed UI.
    await cdp.send(
      'Runtime.evaluate',
      {
        expression: `(() => {
          const btn = document.getElementById('btn-about-ok');
          if (btn && btn.offsetParent !== null) {
            btn.click();
            return true;
          }
          return false;
        })()`,
        returnByValue: true,
      },
      sessionId
    );
    await sleep(300);

    const shot = await cdp.send('Page.captureScreenshot', { format: 'png' }, sessionId);
    fs.writeFileSync(screenshotPath, Buffer.from(shot.data, 'base64'));

    const evalRes = await cdp.send(
      'Runtime.evaluate',
      {
        expression: buildLayoutCheckExpression(),
        returnByValue: true,
        awaitPromise: true,
      },
      sessionId
    );

    const layout = evalRes.result?.value || {
      viewport: { width: vp.width, height: vp.height },
      visibleHudCount: 0,
      visibleHudSelectors: [],
      overflows: [],
      overlaps: [],
    };

    const passed =
      pageErrors.length === 0 &&
      consoleErrors.length === 0 &&
      layout.overflows.length === 0 &&
      layout.overlaps.length === 0;

    return {
      case: `${view.key}_${vp.name}`,
      view: view.key,
      viewport: vp.name,
      size: `${vp.width}x${vp.height}`,
      url,
      screenshot: screenshotPath,
      passed,
      loadTimedOut: !loadResolved,
      pageErrors,
      consoleErrors,
      overflows: layout.overflows,
      overlaps: layout.overlaps,
      visibleHudSelectors: layout.visibleHudSelectors,
    };
  } finally {
    for (const off of unsubs) off();
    await cdp.send('Target.closeTarget', { targetId }).catch(() => {});
  }
}

function pad(str, len) {
  const s = String(str);
  return s.length >= len ? s : s + ' '.repeat(len - s.length);
}

function printSummary(results) {
  const header = [
    pad('CASE', 18),
    pad('SIZE', 10),
    pad('STATUS', 6),
    pad('PAGE_ERR', 8),
    pad('CONS_ERR', 8),
    pad('OVERFLOW', 8),
    pad('OVERLAP', 7),
    'SCREENSHOT',
  ].join(' | ');

  console.log('\n' + header);
  console.log('-'.repeat(header.length + 12));
  for (const r of results) {
    console.log(
      [
        pad(r.case, 18),
        pad(r.size, 10),
        pad(r.passed ? 'PASS' : 'FAIL', 6),
        pad(r.pageErrors.length, 8),
        pad(r.consoleErrors.length, 8),
        pad(r.overflows.length, 8),
        pad(r.overlaps.length, 7),
        r.screenshot,
      ].join(' | ')
    );
  }

  for (const r of results) {
    if (r.passed) continue;
    console.log(`\n[FAIL] ${r.case} (${r.url})`);
    for (const err of r.pageErrors) {
      console.log(`  pageerror: ${err.message}${err.url ? ` (${err.url}:${err.line})` : ''}`);
    }
    for (const err of r.consoleErrors) {
      console.log(`  console[${err.source}]: ${err.message}${err.url ? ` (${err.url})` : ''}`);
    }
    for (const ov of r.overflows) {
      console.log(
        `  overflow: ${ov.selector} scrollWidth=${ov.scrollWidth} clientWidth=${ov.clientWidth} (+${ov.overflowPx}px)`
      );
    }
    for (const op of r.overlaps) {
      console.log(
        `  overlap: ${op.a} <-> ${op.b} area=${op.overlapArea}px^2 (${op.overlapW}x${op.overlapH}) ` +
          `rectA=${JSON.stringify(op.rectA)} rectB=${JSON.stringify(op.rectB)}`
      );
    }
  }
}

async function killChrome(proc, userDataDir) {
  if (proc && proc.exitCode === null && !proc.killed) {
    proc.kill('SIGTERM');
    await Promise.race([
      new Promise((resolve) => proc.once('exit', resolve)),
      sleep(3000),
    ]);
    if (proc.exitCode === null) {
      proc.kill('SIGKILL');
    }
  }
  if (userDataDir) {
    fs.rmSync(userDataDir, { recursive: true, force: true });
  }
}

async function main() {
  const baseUrl = process.argv[2] || DEFAULT_BASE_URL;
  const outDir = process.argv[3] || DEFAULT_OUT_DIR;
  fs.mkdirSync(outDir, { recursive: true });

  const chromeBin = findChromeBinary();
  const userDataDir = fs.mkdtempSync(path.join(os.tmpdir(), 'arus-qa-chrome-'));

  let proc = null;
  let cdp = null;

  try {
    const launched = await launchChrome(chromeBin, userDataDir);
    proc = launched.proc;
    cdp = await CDPClient.connect(launched.wsUrl);

    const results = [];
    for (const vp of VIEWPORTS) {
      for (const view of VIEWS) {
        const res = await runCase(cdp, baseUrl, outDir, view, vp);
        results.push(res);
      }
    }

    const report = {
      baseUrl,
      outDir,
      timestamp: new Date().toISOString(),
      passed: results.every((r) => r.passed),
      summary: {
        total: results.length,
        passed: results.filter((r) => r.passed).length,
        failed: results.filter((r) => !r.passed).length,
      },
      results,
    };

    const reportPath = path.join(outDir, 'report.json');
    fs.writeFileSync(reportPath, JSON.stringify(report, null, 2) + '\n');

    printSummary(results);
    console.log('\nJSON_SUMMARY:');
    console.log(JSON.stringify(report, null, 2));

    process.exitCode = report.passed ? 0 : 1;
  } finally {
    if (cdp) cdp.close();
    await killChrome(proc, userDataDir);
  }
}

main().catch((err) => {
  console.error(err.stack || err.message);
  process.exit(1);
});
